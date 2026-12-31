// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SQLGetData implementation with incremental row materialization.

use tokio::io::ReadBuf;
use tracing::{debug, error, trace};

use std::sync::MutexGuard;

use super::odbc_types::{
    SQL_C_BINARY, SQL_C_BIT, SQL_C_CHAR, SQL_C_DEFAULT, SQL_C_DOUBLE, SQL_C_FLOAT, SQL_C_GUID,
    SQL_C_SBIGINT, SQL_C_SLONG, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET, SQL_C_SS_VECTOR,
    SQL_C_SSHORT, SQL_C_TYPE_DATE, SQL_C_TYPE_TIMESTAMP, SQL_C_UTINYINT, SQL_C_WCHAR, SQL_ERROR,
    SQL_INVALID_HANDLE, SQL_NO_DATA, SQL_NO_TOTAL, SQL_NULL_DATA, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SqlDateStruct, SqlGuid, SqlHandle, SqlLen, SqlPointer, SqlReturn,
    SqlSmallInt, SqlSsTime2Struct, SqlSsTimestampoffsetStruct, SqlTimestampStruct, SqlUSmallInt,
};
use super::sqlstate::*;
use crate::api::describe_col::odbc_sql_type;
use crate::api::exec_common::post_claim_error;
use crate::api::exec_common::{
    ReleaseOutcome, finish_cancelled_cursor, release_busy_if_row_exhausted,
};
use crate::api::fetch_scroll::{
    RowOutcome, deliver_number_text, element_stride, typed_plp_chunk_fits, write_number_text,
};
use crate::api::odbc_types::SqlWChar;
use crate::api::type_rules::{canonical_c_type, is_valid_c_type, resolve_default_c_type};
use crate::api::util::{
    copy_cp1252_with_nul, copy_utf16le_with_nul, copy_with_nul, is_cp1252, is_high_surrogate,
    write_if_some,
};
use crate::error::{free_errors, post_sql_error};
use crate::handles::stmt::{
    ActivePlpStream, CapturedPlpWire, NUMERIC_TEXT_DRAINED, STMT_STATE_CURSOR_OPEN, StmtState,
};
use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};
use crate::handles::{HandleType, OdbcVersion, StmtHandle, handle_from_raw};
use mssql_tds::connection::tds_client::{CursorColumn, CursorPoll, PlpChunk};
use mssql_tds::core::TdsResult;
use mssql_tds::encoding_rs;

use crate::conversion::client_encoding::ClientEncoding;
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::fetch_convert::{
    TextOutput, convert_datetime_c, convert_float_c, convert_guid_c, convert_integer_c, date_parts,
    datetime2_parts, datetimeoffset_parts, extract_datetime_parts, format_datetime_parts,
    is_float_c_target, is_integer_c_target, is_typed_c_target, time_parts,
};
use crate::conversion::numeric_text::{ExactNumeric, TextFit, fit_text};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::decoder::DECIMAL_STR_LEN;
use mssql_tds::datatypes::sql_string::{
    EncodingType, ResolvedDecoder, ResolvedEncoding, SqlString,
};
use mssql_tds::datatypes::sqldatatypes::TdsDataType;
use mssql_tds::query::metadata::PlpEncoding;
use mssql_tds::token::tokens::SqlCollation;

/// Maximum speculative PLP read-ahead retained by one `SQLGetData` stream.
///
/// Larger tails remain on the wire so one call cannot allocate in proportion
/// to an arbitrarily large MAX value.
const MAX_PLP_PREFETCH_BYTES: usize = 64 * 1024;

const TYPED_PLP_CHUNK_BYTES: usize = 8 * 1024;

/// Implements SQLGetData for current-row retrieval.
///
/// Current scope:
/// - Requires an open cursor and a current fetched row.
/// - Supports `SQL_C_CHAR` and `SQL_C_WCHAR` for text retrieval.
/// - Supports incremental row resume and chunked PLP retrieval via
///   `read_active_plp_chunk`.
///
/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `target_value_ptr`, when non-null, must be writable for `buffer_length`
/// bytes for variable-width targets, including `SQL_C_WCHAR`, where the length
/// is still measured in bytes. For a fixed-width target it must be writable for
/// the full size of `target_type`, even when `buffer_length` is zero or smaller.
/// `strlen_or_ind_ptr`, when non-null, must be writable for one `SqlLen`.
pub(crate) unsafe fn sql_get_data(
    statement_handle: SqlHandle,
    column_number: SqlUSmallInt,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLGetData",
        statement_handle,
        debug!(
            ?statement_handle,
            column_number,
            target_type,
            ?target_value_ptr,
            buffer_length,
            ?strlen_or_ind_ptr,
            "SQLGetData called",
        ),
        unsafe {
            sql_get_data_impl(
                statement_handle,
                column_number,
                target_type,
                target_value_ptr,
                buffer_length,
                strlen_or_ind_ptr,
            )
        }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `target_value_ptr`, when non-null, must be writable for `buffer_length`
/// bytes for variable-width targets, including `SQL_C_WCHAR`, where the length
/// is still measured in bytes. For a fixed-width target it must be writable for
/// the full size of `target_type`, even when `buffer_length` is zero or smaller.
/// `strlen_or_ind_ptr`, when non-null, must be writable for one `SqlLen`.
unsafe fn sql_get_data_impl(
    statement_handle: SqlHandle,
    column_number: SqlUSmallInt,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLGetData: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLGetData: handle is not a STMT"
    );

    sql_get_data_safe(
        statement_handle,
        stmt,
        column_number,
        target_type,
        target_value_ptr,
        buffer_length,
        strlen_or_ind_ptr,
    )
}

fn sql_get_data_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    column_number: SqlUSmallInt,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = sql_get_data_operation(
        statement_handle,
        stmt,
        column_number,
        target_type,
        target_value_ptr,
        buffer_length,
        strlen_or_ind_ptr,
    );
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

fn sql_get_data_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    column_number: SqlUSmallInt,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    debug_assert!(
        buffer_length >= 0,
        "SQLGetData: DM should reject negative buffer_length (HY090)"
    );

    // The declared ODBC version selects the SQL_C_DEFAULT table, so it is only
    // needed for a defaulted retrieval.
    let default_odbc_version =
        (target_type == SQL_C_DEFAULT).then(|| stmt.parent_dbc().odbc_version());

    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLGetData: stmt mutex poisoned");
        return SQL_ERROR;
    };

    free_errors(&mut stmt_state);
    let text_output = stmt_state.text_output;

    if !stmt_state.has_state(STMT_STATE_CURSOR_OPEN) {
        post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
        return SQL_ERROR;
    }
    if stmt_state.error_result {
        post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
        return SQL_ERROR;
    }

    let col_index = usize::from(column_number);
    let metadata_len = stmt_state.column_metadata.len();
    if col_index == 0 || col_index > metadata_len {
        post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
        return SQL_ERROR;
    }

    // Whether the target is a C type at all is a property of the request, not
    // of the column, so it is settled before the captured/PLP dispatch below:
    // the same TargetType must give the same SQLSTATE whichever way the column
    // is delivered. Each path's own HYC00 check then covers valid target types
    // it cannot deliver yet. msodbcsql draws the same line in `IsValidCType`.
    //
    // Known gap: `SQL_ARD_TYPE` (-99) lands here. It is the ODBC spec's other
    // placeholder `TargetType` for this argument — "use the type already on the
    // ARD record" — and this driver does not implement it, so it falls through
    // to `HY003`. That inverts the SQLSTATE: the spec defines `HY003` as
    // *TargetType* being none of {a valid type, `SQL_C_DEFAULT`,
    // `SQL_ARD_TYPE`}, so returning it *for* `SQL_ARD_TYPE` reports an
    // application error for a documented spelling. msodbcsql resolves it itself
    // in `GetColData` (`Sql/Ntdbms/sqlncli/odbc/sqlcdata.cpp:209`), reading
    // `fCType` off the column's ARD binding — the same function whose
    // `Sql2CDefault` call the `SQL_C_DEFAULT` resolution below mirrors — and
    // reports `07009` for an unbound column. Deliberately not re-spelled to
    // `HYC00` here: that would make the gap look handled without implementing
    // it. Implementing it needs the ARD-record lookup, the unbound-column case,
    // and `SQL_C_NUMERIC` precision/scale from that same binding. Raised in
    // review of AB#47815; needs its own work item.
    if !is_valid_c_type(canonical_c_type(target_type)) {
        post_diag(&mut stmt_state, ERR_INVALID_C_DATA_TYPE);
        return SQL_ERROR;
    }

    // Resolved once, ahead of every dispatch below, so the captured, PLP, and
    // continuation paths all see a concrete C type and cannot disagree about
    // what the placeholder meant for this column.
    let requested_type = target_type;
    let target_type = match default_odbc_version {
        Some(version) => resolve_default_target(&stmt_state, col_index, version, buffer_length),
        None => target_type,
    };

    if stmt_state
        .column_metadata
        .get(col_index - 1)
        .is_some_and(|meta| meta.data_type == TdsDataType::Json)
        && !matches!(target_type, SQL_C_CHAR | SQL_C_WCHAR | SQL_C_BINARY)
    {
        post_diag(
            &mut stmt_state,
            crate::api::sqlstate::ERR_RESTRICTED_DATA_TYPE,
        );
        return SQL_ERROR;
    }
    // msodbcsql makes these checks on the requested C type (`sqlcdata.cpp:269`,
    // `:521`), so a `SQL_C_DEFAULT` request skips them: a NULL then returns
    // `SQL_NULL_DATA`, and an undersized value fails in the conversion.
    if let Some(diagnostic) = stmt_state
        .column_metadata
        .get(col_index - 1)
        .and_then(|meta| {
            crate::conversion::vector::column_target_error(meta, requested_type, buffer_length)
        })
    {
        post_diag(&mut stmt_state, diagnostic);
        return SQL_ERROR;
    }

    // Continuation: app is calling SQLGetData again on the same PLP column to
    // get the next chunk from the active wire stream.
    if let Some(active_plp) = stmt_state
        .active_plp
        .as_ref()
        .filter(|stream| stream.column == col_index)
    {
        let prepared_stream = PreparedPlpStream {
            encoding: active_plp.encoding,
            widen_carry_len: active_plp.pending_units.len(),
            utf8_carry_len: active_plp.pending_bytes.len(),
            narrow_encoding: active_plp.narrow_encoding,
            narrow_verbatim: active_plp.narrow_verbatim,
        };
        return stream_active_plp_chunk(
            stmt,
            statement_handle,
            col_index,
            target_type,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
            false,
            Some(prepared_stream),
            Some(stmt_state),
        );
    }

    // If the app jumps to a different column while a PLP stream was open —
    // incorrect usage per the ODBC spec — clear the stale stream state.
    if stmt_state.active_plp.is_some() {
        stmt_state.active_plp = None;
    }

    // Enforce forward-only column access within a row.
    let last_col = stmt_state.current_row_last_col;
    if last_col > 0 {
        if col_index < last_col {
            post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            return SQL_ERROR;
        }
        if col_index == last_col {
            // msodbcsql answers an unconvertible C type with 07006 first (AB#52427).
            return SQL_NO_DATA;
        }
    }

    if !stmt_state.row_positioned {
        post_sql_error(&mut stmt_state, SQLSTATE_24000, 0, "No current row");
        return SQL_ERROR;
    }

    // If we already captured this column (e.g., prior HYC00 on same column), skip the resume.
    let already_captured = stmt_state
        .last_captured
        .as_ref()
        .is_some_and(|(c, _)| *c == col_index);

    if already_captured {
        let rc = write_captured_column(
            &mut stmt_state,
            col_index,
            target_type,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
        );
        return finish_get_data(stmt, statement_handle, stmt_state, col_index, rc);
    }
    stmt_state.captured_plp_wire = None;

    let mut try_complete_buffered_plp = false;
    if let Some(row) = stmt_state.buffered_get_data_row.as_mut() {
        row.discard_before(col_index - 1);
        let binary_probe = target_type == SQL_C_BINARY && buffer_length == 0;
        // No partial-read offset to subtract here, unlike `write_captured_column`:
        // a binary continuation leaves the value in `last_captured`, so it takes
        // the `already_captured` branch above and never reaches this site. Any
        // offset still set for this column belongs to a text continuation and is
        // not in bytes.
        //
        // Length and base type are lifted out of the row before any
        // `stmt_state` mutation, so the row borrow ends here.
        let probe = if binary_probe {
            row.values
                .get(col_index - 1)
                .and_then(Option::as_ref)
                .filter(|value| !matches!(value, ColumnValues::Null | ColumnValues::Vector(_)))
                .map(|value| {
                    (
                        binary_length(value),
                        row.variant_bases.get(col_index - 1).copied().flatten(),
                    )
                })
        } else {
            None
        };
        if let Some((available, variant_base)) = probe {
            // Routed through the shared helper rather than answering here, so
            // this path and `write_captured_column` cannot disagree about what a
            // probe means. They did once, and it reopened AB#47537 (see
            // `answer_binary_probe`): this is the site mssql-python's
            // `arrow_batch` actually reaches, because its unbound single-row
            // fetch is exactly what makes a row buffered.
            //
            // SAFETY: per the SQLGetData contract `strlen_or_ind_ptr` is null or
            // writable for one `SqlLen`; `write_if_some` null-checks.
            let rc = unsafe { answer_binary_probe(&mut stmt_state, available, strlen_or_ind_ptr) };
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            if rc == SQL_SUCCESS {
                // Fully delivered, so retire the column the same way the
                // complete-delivery arms below do.
                if let Some(row) = stmt_state.buffered_get_data_row.as_mut() {
                    row.consumed = row.consumed.max(col_index);
                }
                stmt_state.current_row_last_col = col_index;
                stmt_state.partial_text_offset = None;
                return finish_get_data(stmt, statement_handle, stmt_state, col_index, rc);
            }
            // Bytes remain: leave the column readable so the caller can grow its
            // buffer and come back for the value.
            return rc;
        }

        // The eight-column cutoff is only a performance gate: below it, the
        // extra complete-value probe costs more than the allocation it avoids.
        let direct_buffered = row.values.len() >= 8
            || row
                .variant_bases
                .get(col_index - 1)
                .is_some_and(Option::is_some);
        let direct_string = direct_buffered
            && matches!(target_type, SQL_C_CHAR | SQL_C_WCHAR)
            && row
                .values
                .get(col_index - 1)
                .and_then(Option::as_ref)
                .is_some_and(|value| unsafe {
                    // SAFETY: forwards the SQLGetData buffer contract —
                    // `target_value_ptr` is null or writable for `buffer_length`
                    // bytes and `strlen_or_ind_ptr` null or writable for one
                    // `SqlLen`. `value` is borrowed from the buffered row, which
                    // the application buffer cannot alias.
                    (target_type != SQL_C_CHAR || can_copy_narrow_value(text_output, value))
                        && try_write_complete_buffered_string(
                            value,
                            target_type,
                            target_value_ptr,
                            buffer_length,
                            strlen_or_ind_ptr,
                        )
                });
        if direct_string {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            row.consumed = row.consumed.max(col_index);
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            stmt_state.current_row_last_col = col_index;
            stmt_state.partial_text_offset = None;
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, SQL_SUCCESS);
        }
        let direct_number = direct_buffered
            && matches!(target_type, SQL_C_CHAR | SQL_C_WCHAR)
            && row
                .values
                .get(col_index - 1)
                .and_then(Option::as_ref)
                .is_some_and(|value| unsafe {
                    // SAFETY: same SQLGetData buffer contract as the string path
                    // above, with `value` borrowed from the non-aliasing row.
                    try_write_complete_buffered_number(
                        value,
                        target_type,
                        target_value_ptr,
                        buffer_length,
                        strlen_or_ind_ptr,
                        text_output,
                    )
                });
        if direct_number {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            row.consumed = row.consumed.max(col_index);
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            stmt_state.current_row_last_col = col_index;
            stmt_state.partial_text_offset = None;
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, SQL_SUCCESS);
        }
        let direct_scalar = row
            .values
            .get(col_index - 1)
            .and_then(Option::as_ref)
            .is_some_and(|value| unsafe {
                // SAFETY: the fixed-size arms only write when `target_type`
                // names a C type the DM sized `target_value_ptr` for, and
                // `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
                // `value` is borrowed from the non-aliasing buffered row.
                try_write_exact_buffered_scalar(
                    value,
                    target_type,
                    target_value_ptr,
                    strlen_or_ind_ptr,
                )
            });
        if direct_scalar {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            row.consumed = row.consumed.max(col_index);
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            stmt_state.current_row_last_col = col_index;
            stmt_state.partial_text_offset = None;
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, SQL_SUCCESS);
        }
        let typed_buffered = is_typed_c_target(target_type)
            && row
                .values
                .get(col_index - 1)
                .and_then(Option::as_ref)
                .is_some_and(|value| !matches!(value, ColumnValues::Null));
        if typed_buffered {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            let converted =
                row.values
                    .get(col_index - 1)
                    .and_then(Option::as_ref)
                    .map(|value| unsafe {
                        // SAFETY: `is_typed_c_target` restricts `target_type` to
                        // the fixed-size C types the DM sized `target_value_ptr`
                        // for; `strlen_or_ind_ptr` is null or writable for one
                        // `SqlLen`.
                        convert_typed_c(value, target_type, target_value_ptr, strlen_or_ind_ptr)
                    });
            let Some(converted) = converted else {
                post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
                return SQL_ERROR;
            };
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            let rc = finish_typed_conv(&mut stmt_state, converted);
            if rc != SQL_ERROR {
                if let Some(row) = stmt_state.buffered_get_data_row.as_mut()
                    && let Some(value) = row.values.get_mut(col_index - 1)
                {
                    *value = None;
                    row.consumed = row.consumed.max(col_index);
                }
                stmt_state.current_row_last_col = col_index;
                stmt_state.partial_text_offset = None;
            }
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, rc);
        }

        let captured = row.values.get_mut(col_index - 1).and_then(Option::take);
        if let Some(value) = captured {
            row.consumed = row.consumed.max(col_index);
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            stmt_state.last_captured = Some((col_index, value));
            stmt_state.captured_narrow_copy = None;
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            let rc = write_captured_column(
                &mut stmt_state,
                col_index,
                target_type,
                target_value_ptr,
                buffer_length,
                strlen_or_ind_ptr,
            );
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, rc);
        }

        // A deferred slot marks the first PLP or a later column. The TDS cursor
        // is already paused at that boundary, so discard the now-inaccessible
        // prefix and continue through the ordinary streaming/resume path.
        if let Some(row) = stmt_state.buffered_get_data_row.as_mut() {
            for value in row.values.iter_mut().take(row.consumed) {
                *value = None;
            }
            // A fetch parks the next row only after capturing every column, and
            // the wire cursor is then on that next row.
            debug_assert!(
                !row.next_row_parked,
                "deferred slot in a parked-row capture"
            );
            row.wire_deferred = true;
        }
        try_complete_buffered_plp = target_type == SQL_C_WCHAR
            && !strlen_or_ind_ptr.is_null()
            && buffer_length >= SqlLen::try_from(std::mem::size_of::<SqlWChar>()).unwrap_or(2)
            && stmt_state
                .column_metadata
                .get(col_index - 1)
                .and_then(|metadata| metadata.plp_encoding())
                == Some(PlpEncoding::Utf16Text);
    }

    // Resume the decoder to the requested column then write output.
    drop(stmt_state);
    if try_complete_buffered_plp
        && let Some(rc) = try_deliver_complete_buffered_unicode_plp(
            stmt,
            statement_handle,
            col_index,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
        )
    {
        return rc;
    }
    let rc = resume_row_to_column(stmt, statement_handle, col_index);
    if rc != SQL_SUCCESS {
        return rc;
    }
    let Ok(mut reopened_stmt_state) = stmt.inner.lock() else {
        error!("SQLGetData: stmt mutex poisoned after row resume");
        return SQL_ERROR;
    };
    // last_captured is None only when the decoder paused at a PLP column.
    if reopened_stmt_state.last_captured.is_none() && !reopened_stmt_state.row_exhausted {
        return stream_active_plp_chunk(
            stmt,
            statement_handle,
            col_index,
            target_type,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
            true,
            None,
            Some(reopened_stmt_state),
        );
    }
    let rc = write_captured_column(
        &mut reopened_stmt_state,
        col_index,
        target_type,
        target_value_ptr,
        buffer_length,
        strlen_or_ind_ptr,
    );
    finish_get_data(stmt, statement_handle, reopened_stmt_state, col_index, rc)
}

fn can_copy_narrow_value(output: TextOutput, value: &ColumnValues) -> bool {
    output.encoding.is_utf8()
        || matches!(
            value,
            ColumnValues::String(value)
                if output.can_copy_utf8(&value.bytes)
                    || (output.encoding.is_ascii_compatible()
                        && matches!(value.encoding_type(), EncodingType::Utf16)
                        && is_utf16_ascii(&value.bytes))
        )
}

fn captured_can_copy_narrow(state: &mut StmtState) -> bool {
    let encoding = state.text_output.encoding;
    if encoding.is_utf8() {
        return true;
    }
    if let Some((cached_encoding, direct)) = state.captured_narrow_copy
        && cached_encoding == encoding
    {
        return direct;
    }
    let direct = state
        .last_captured
        .as_ref()
        .is_some_and(|(_, value)| can_copy_narrow_value(state.text_output, value));
    state.captured_narrow_copy = Some((encoding, direct));
    #[cfg(test)]
    {
        state.captured_narrow_copy_scans += 1;
    }
    direct
}

fn is_utf16_ascii(bytes: &[u8]) -> bool {
    bytes.len().is_multiple_of(2)
        && bytes
            .as_chunks::<2>()
            .0
            .iter()
            .all(|&[low, high]| low.is_ascii() && high == 0)
}

/// Delivers a buffered string straight into the application buffer when the
/// stored encoding matches `target_type` or is CP1252 widened to UTF-16,
/// skipping the intermediate allocations of the general conversion path.
///
/// Returns `false` when the value cannot be delivered completely, leaving the
/// application buffer untouched so the caller can fall back.
///
/// # Safety
/// - `target_value_ptr`, if non-null, must be writable for `buffer_length`
///   bytes. `buffer_length` is a byte count for both `SQL_C_CHAR` and
///   `SQL_C_WCHAR`, per the ODBC contract.
/// - `strlen_or_ind_ptr`, if non-null, must be writable for one `SqlLen`.
/// - Neither pointer may alias `value`.
#[inline(never)]
unsafe fn try_write_complete_buffered_string(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> bool {
    let ColumnValues::String(value) = value else {
        return false;
    };
    let bytes = &value.bytes;
    let direct_char = target_type == SQL_C_CHAR
        && (matches!(value.encoding_type(), EncodingType::Utf8)
            && std::str::from_utf8(bytes).is_ok()
            || matches!(value.encoding_type(), EncodingType::LcidBased(_)) && bytes.is_ascii());
    if direct_char && (buffer_length as usize) > bytes.len() {
        // SAFETY: the caller guarantees `target_value_ptr` is null or writable
        // for `buffer_length` bytes and `strlen_or_ind_ptr` null or writable for
        // one `SqlLen`. `buffer_length > bytes.len()` leaves room for the
        // terminator `copy_with_nul` reserves, and both helpers null-check.
        unsafe {
            write_if_some(
                strlen_or_ind_ptr,
                SqlLen::try_from(bytes.len()).unwrap_or(SqlLen::MAX),
            );
            copy_with_nul(target_value_ptr.cast::<u8>(), buffer_length as usize, bytes);
        }
        return true;
    }

    let utf16_ascii = target_type == SQL_C_CHAR
        && matches!(value.encoding_type(), EncodingType::Utf16)
        && is_utf16_ascii(bytes);
    let utf16_ascii_len = bytes.len() / 2;
    if utf16_ascii && (buffer_length as usize) > utf16_ascii_len {
        // SAFETY: same caller contract; `buffer_length > utf16_ascii_len` leaves
        // room for the narrowed bytes plus the terminator written below.
        unsafe {
            write_if_some(
                strlen_or_ind_ptr,
                SqlLen::try_from(utf16_ascii_len).unwrap_or(SqlLen::MAX),
            );
            if !target_value_ptr.is_null() {
                let target = target_value_ptr.cast::<u8>();
                for (index, unit) in bytes.as_chunks::<2>().0.iter().enumerate() {
                    target.add(index).write_unaligned(unit[0]);
                }
                target.add(utf16_ascii_len).write_unaligned(0);
            }
        }
        return true;
    }

    let direct_wchar = target_type == SQL_C_WCHAR
        && matches!(value.encoding_type(), EncodingType::Utf16)
        && bytes.len().is_multiple_of(2);
    let Ok(buffer_bytes) = usize::try_from(buffer_length) else {
        return false;
    };
    // Check capacity before resolving the LCID: a failed complete-value probe
    // must not duplicate the fallback warning from captured delivery.
    let cp1252 = target_type == SQL_C_WCHAR
        && buffer_bytes >= bytes.len().saturating_mul(2).saturating_add(2)
        && is_cp1252(value.encoding_type());
    let byte_len = if cp1252 {
        bytes.len().saturating_mul(2)
    } else {
        bytes.len()
    };
    let required = byte_len.saturating_add(std::mem::size_of::<SqlWChar>());
    if !(direct_wchar || cp1252) || buffer_bytes < required {
        return false;
    }

    // SAFETY: same caller contract; the check above proved `buffer_length >=
    // byte_len + size_of::<SqlWChar>()`, so the copy and its terminator both
    // fit. `bytes` belongs to `value`, which the caller guarantees does not
    // alias the application buffer.
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(byte_len).unwrap_or(SqlLen::MAX),
        );
        let capacity = buffer_bytes / std::mem::size_of::<SqlWChar>();
        let truncated = if cp1252 {
            copy_cp1252_with_nul(target_value_ptr.cast(), capacity, bytes)
        } else {
            copy_utf16le_with_nul(target_value_ptr.cast(), capacity, bytes)
        };
        debug_assert!(!truncated, "complete buffered wide string must fit");
    }
    true
}

/// Renders a buffered exact numeric into a `SQL_C_CHAR` or `SQL_C_WCHAR`
/// buffer through a stack scratch array, avoiding the `String` (and, for the
/// wide target, `Vec<u16>`) the general path would allocate.
///
/// Delivers only a value that [`fit_text`] fits, which may drop trailing
/// fractional zeros. Anything else returns `false` with both outputs
/// untouched, so the captured path posts any `01004` or `22003` and keeps the
/// column state.
///
/// # Safety
/// - `target_value_ptr`, if non-null, must be writable for `buffer_length` bytes.
/// - `strlen_or_ind_ptr`, if non-null, must be writable for one `SqlLen`.
/// - Neither pointer may alias `value`.
#[inline(never)]
unsafe fn try_write_complete_buffered_number(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
    text_output: TextOutput,
) -> bool {
    let mut buf = [0_u8; DECIMAL_STR_LEN];
    let Some(number) = number_text(value, target_type, target_value_ptr, text_output, &mut buf)
    else {
        return false;
    };
    let unit = if number.wide {
        std::mem::size_of::<SqlWChar>()
    } else {
        1
    };
    let capacity = (buffer_length as usize) / unit;
    let TextFit::Fits(shown) = fit_text(number.text, number.money, capacity) else {
        return false;
    };
    // SAFETY: `target_value_ptr` is non-null and writable for `buffer_length`
    // bytes, which is `capacity` elements of the target, and `shown` fits them
    // with its terminator; `strlen_or_ind_ptr` is null or writable for one
    // `SqlLen`.
    unsafe {
        write_number_text(
            target_value_ptr.cast(),
            capacity,
            number.wide,
            strlen_or_ind_ptr,
            shown,
            shown.len(),
        );
    }
    true
}

/// Writes a buffered scalar whose stored representation is bit-identical to the
/// requested C type, so no conversion is needed.
///
/// Only exact type pairs match; anything else returns `false` with the
/// application buffer untouched. There is no length parameter because each arm
/// writes a fixed-size value that ODBC defines as needing no buffer length.
///
/// # Safety
/// - `target_value_ptr`, if non-null, must be writable for the size of the C
///   type named by `target_type`.
/// - `strlen_or_ind_ptr`, if non-null, must be writable for one `SqlLen`.
/// - Neither pointer may alias `value`.
#[inline(never)]
unsafe fn try_write_exact_buffered_scalar(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> bool {
    macro_rules! write_exact {
        ($value:expr) => {{
            let value = $value;
            // SAFETY: this arm only runs once `target_type` matched the C type of
            // `value`, which the caller guarantees `target_value_ptr` is sized
            // for; `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
            unsafe {
                write_if_some(target_value_ptr.cast(), value);
                write_if_some(
                    strlen_or_ind_ptr,
                    SqlLen::try_from(std::mem::size_of_val(&value)).unwrap_or(SqlLen::MAX),
                );
            }
            return true;
        }};
    }

    match (value, target_type) {
        (ColumnValues::Bit(value), SQL_C_BIT) => write_exact!(u8::from(*value)),
        (ColumnValues::TinyInt(value), SQL_C_UTINYINT) => write_exact!(*value),
        (ColumnValues::SmallInt(value), SQL_C_SSHORT) => write_exact!(*value),
        (ColumnValues::Int(value), SQL_C_SLONG) => write_exact!(*value),
        (ColumnValues::BigInt(value), SQL_C_SBIGINT) => write_exact!(*value),
        (ColumnValues::Real(value), SQL_C_FLOAT) => write_exact!(*value),
        (ColumnValues::Float(value), SQL_C_DOUBLE) => write_exact!(*value),
        (ColumnValues::Date(value), SQL_C_TYPE_DATE) => {
            let Ok(parts) = date_parts(value) else {
                return false;
            };
            write_exact!(SqlDateStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
            })
        }
        (ColumnValues::Time(value), SQL_C_SS_TIME2) => {
            let Ok(parts) = time_parts(value) else {
                return false;
            };
            write_exact!(SqlSsTime2Struct {
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
            })
        }
        (ColumnValues::DateTime2(value), SQL_C_TYPE_TIMESTAMP) => {
            let Ok(parts) = datetime2_parts(value) else {
                return false;
            };
            write_exact!(SqlTimestampStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
            })
        }
        (ColumnValues::DateTimeOffset(value), SQL_C_SS_TIMESTAMPOFFSET) => {
            let Ok(parts) = datetimeoffset_parts(value) else {
                return false;
            };
            write_exact!(SqlSsTimestampoffsetStruct {
                year: parts.year,
                month: parts.month,
                day: parts.day,
                hour: parts.hour,
                minute: parts.minute,
                second: parts.second,
                fraction: parts.fraction_ns,
                timezone_hour: parts.tz_hour,
                timezone_minute: parts.tz_minute,
            })
        }
        (ColumnValues::Uuid(value), SQL_C_GUID) => {
            let (data1, data2, data3, data4) = value.as_fields();
            write_exact!(SqlGuid {
                data1,
                data2,
                data3,
                data4: *data4,
            })
        }
        _ => false,
    }
}

/// Delivers a complete buffered UTF-16 PLP value directly as `SQL_C_WCHAR`.
///
/// Returns `None` when the value is not fully buffered or the connection cannot
/// be used synchronously, leaving the caller to resume normal PLP streaming.
/// `Some` means the column was consumed, including SQL NULL (reported through
/// `strlen_or_ind_ptr` without modifying the destination buffer).
///
/// The caller guarantees room for at least one `SqlWChar` terminator and a
/// non-null indicator pointer before selecting this path.
#[allow(clippy::too_many_arguments)]
fn try_deliver_complete_buffered_unicode_plp(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    col_index: usize,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Option<SqlReturn> {
    let payload_capacity = (buffer_length as usize).saturating_sub(std::mem::size_of::<SqlWChar>());
    let mut payload = [0_u8; 256];
    let out_len = payload_capacity.min(payload.len()) & !1;
    let dbc = stmt.parent_dbc();
    let mut dbc_state = dbc.inner.lock().ok()?;
    let poll = dbc_state
        .wire
        .parked_client_mut(
            WireOwner::Statement(statement_handle),
            ClaimPolicy::IdleOrOwn,
        )
        .ok()?
        .try_read_row_plp_complete(col_index - 1, &mut payload[..out_len])
        .ok()?;
    let value = match poll {
        CursorPoll::Pending => return None,
        CursorPoll::Ready(value) => value,
    };
    dbc_state.wire.reserve(statement_handle);
    drop(dbc_state);

    let Ok(mut stmt_state) = stmt.inner.lock() else {
        return Some(SQL_ERROR);
    };
    let rc = if let Some(chunk) = value {
        if !target_value_ptr.is_null() {
            // SAFETY: `chunk.read <= out_len <= buffer_length -
            // size_of::<SqlWChar>()`, so the payload and the terminator that
            // follows it both fit in the application buffer. `payload` is a
            // local array and cannot alias it.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    target_value_ptr.cast::<u8>(),
                    chunk.read,
                );
                target_value_ptr
                    .cast::<u8>()
                    .add(chunk.read)
                    .cast::<SqlWChar>()
                    .write_unaligned(0);
            }
        }
        // SAFETY: the caller selects this path only with a non-null indicator
        // pointer, which is writable for one `SqlLen`.
        unsafe { write_if_some(strlen_or_ind_ptr, chunk.read as SqlLen) };
        SQL_SUCCESS
    } else {
        // SAFETY: as above for the indicator. NULL leaves the data buffer untouched.
        unsafe { write_if_some(strlen_or_ind_ptr, SQL_NULL_DATA) };
        SQL_SUCCESS
    };
    stmt_state.current_row_last_col = col_index;
    stmt_state.last_captured = None;
    stmt_state.active_plp = None;
    Some(finish_get_data(
        stmt,
        statement_handle,
        stmt_state,
        col_index,
        rc,
    ))
}

/// After `SQLGetData` finishes delivering `col_index`, peeks one token past
/// the current row if that was the result set's last column — mirroring
/// `fetch_scroll.rs`'s bound-column fetch path. Safe here because every
/// column has now been read (whether via `SQLBindCol` earlier or
/// `SQLGetData` just now), so nothing remains on the wire for this row that
/// a later `SQLGetData` call could still legitimately retrieve. Releases the
/// connection's busy claim immediately if the peek confirms no more rows
/// follow, instead of waiting for this cursor to be explicitly closed
/// (matches msodbcsql's wire-state busy gate; see AB#47508).
///
/// Out of scope for now: a column still mid-PLP-stream (`active_plp` set) is
/// excluded even when `col_index` is the last column, since the stream may
/// not have reached the wire's end yet; the peek only runs once it completes
/// naturally on a later `SQLGetData` call.
///
/// `ready` alone decides whether to peek, not `rc`. Captured-conversion errors
/// keep the column resident and re-readable. A rejected typed PLP value,
/// however, is drained: stream initialization already advanced the column,
/// so clearing `active_plp` makes a terminal error eligible to release busy.
fn finish_get_data(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut stmt_state: MutexGuard<'_, StmtState>,
    col_index: usize,
    rc: SqlReturn,
) -> SqlReturn {
    if stmt_state.current_row_last_col >= col_index
        || stmt_state
            .last_captured
            .as_ref()
            .is_none_or(|(column, _)| *column != col_index)
    {
        stmt_state.captured_plp_wire = None;
    }
    let ready = stmt_state.current_row_last_col == col_index
        && col_index == stmt_state.column_metadata.len()
        && stmt_state.active_plp.is_none();
    let mut next_row_parked = false;
    // A buffered fetch deferred the set's completion; msodbcsql reads its DONE
    // once SQLGetData reaches the last column, unless an ERROR token follows
    // the row, which it leaves for the next fetch (measured on 18.6.2.1).
    let deferred_array_update = if ready {
        let row = stmt_state.buffered_get_data_row.take();
        next_row_parked = row.as_ref().is_some_and(|row| row.next_row_parked);
        stmt_state.spare_get_data_row = row;
        if stmt_state
            .deferred_array_update
            .as_ref()
            .is_some_and(|update| !update.has_failed_set())
        {
            stmt_state.deferred_array_update.take()
        } else {
            None
        }
    } else {
        None
    };
    drop(stmt_state);
    if !ready {
        return rc;
    }
    let rc = match deferred_array_update {
        None => rc,
        Some(update) => {
            match super::execute::publish_deferred_parameter_array(stmt, Some(update)) {
                Err(_) => return SQL_ERROR,
                Ok(SQL_SUCCESS) => rc,
                Ok(_) if rc == SQL_SUCCESS => SQL_SUCCESS_WITH_INFO,
                Ok(_) => rc,
            }
        }
    };
    // The fetch's own release peek already parked the next row, and a buffered
    // row is read without the wire, so peeking again would only re-park it.
    // Every path that could touch the wire in between (fetch, close, cancel,
    // SQLMoreResults) drops the buffered row, and the flag with it.
    if next_row_parked {
        return rc;
    }

    let dbc = stmt.parent_dbc();
    let Ok(mut dbc_state) = dbc.inner.lock() else {
        return rc;
    };
    if dbc_state.wire.statement_owner() != Some(statement_handle) {
        return rc;
    }
    let Ok(client) = dbc_state.wire.claim(
        WireOwner::Statement(statement_handle),
        ClaimPolicy::IdleOrOwn,
    ) else {
        return rc;
    };
    drop(dbc_state);
    // A row's column was genuinely captured to reach this point (`ready`
    // requires it), so a row was always delivered here — unlike
    // `fetch_scroll.rs`'s zero-row fetch case.
    let Ok(ReleaseOutcome {
        has_server_info,
        cancelled,
        ..
    }) = release_busy_if_row_exhausted(
        dbc,
        stmt,
        statement_handle,
        client,
        super::exec_common::RowDelivery::Read,
        |_| false,
    )
    else {
        return SQL_ERROR;
    };
    if cancelled {
        SQL_ERROR
    } else if rc == SQL_SUCCESS && has_server_info {
        SQL_SUCCESS_WITH_INFO
    } else {
        rc
    }
}

/// The C type a `SQL_C_DEFAULT` retrieval of `col_index` names, taken from the
/// column's own SQL type.
///
/// The mapping is [`resolve_default_c_type`], shared with `SQLBindParameter`
/// and `SQLFetchScroll` so the driver gives one answer to what `SQL_C_DEFAULT`
/// means however an application reads a column — the invariant msodbcsql keeps
/// by consulting `Sql2CDefault` on the `GetColData` path that serves both bound
/// and unbound retrieval. Its two registered deviations (the wide character
/// types resolve to `SQL_C_WCHAR`, `SQL_GUID` to `SQL_C_GUID`) therefore reach
/// `SQLGetData` too.
///
/// The placeholder is kept in two cases, which the caller's own target gate
/// then reports as `HYC00` rather than this driver guessing:
///
/// - The column's SQL type has no default (`SQL_UNKNOWN_TYPE` from
///   [`odbc_sql_type`] for a TDS type this driver does not map).
/// - The resolved target is fixed-width and the `BufferLength` the application
///   declared cannot hold it. `BufferLength` is otherwise ignored for a
///   fixed-width target, which is safe when the application *named* that type
///   and so accepted its width contract; a defaulted retrieval names nothing,
///   so honouring the C type's width would put the 16 bytes a
///   `uniqueidentifier` column resolves to into a 4-byte buffer — where
///   msodbcsql resolves to `SQL_C_CHAR` and stays inside `BufferLength`.
///
/// **A NULL is the exception, in both cases.** [`write_captured_column`]
/// answers NULL from the indicator before it computes `deliverable_target`, so
/// an unresolved placeholder over a NULL column reports `SQL_NULL_DATA` and
/// `SQL_SUCCESS` rather than `HYC00`. That is the correct answer and matches
/// msodbcsql: nothing is written, so a target this driver cannot deliver — and
/// a buffer too narrow to hold it — are both moot. The refusals above exist to
/// prevent a *write*, and there is no write to prevent.
///
/// `BufferLength` 0 is **not** exempt here, unlike in `SQLFetchScroll`'s
/// resolver. On a binding, 0 is the documented idiom for a fixed-width target
/// and makes no width claim; on `SQLGetData` it is *also* how an application
/// asks for a length without wanting a value written, which is how this file
/// already reads it for `SQL_C_BINARY` (see `binary_probe`). Honouring the C
/// type's width on that spelling would write up to 20 bytes into a buffer the
/// caller declared as holding none, in a process this driver was loaded into.
/// Refusing costs nothing an application had before: the same call answered
/// `HYC00` prior to AB#47815.
///
/// A `varbinary` / `image` column resolves to `SQL_C_BINARY`, which both
/// delivery paths now implement (AB#47239), so a real read through the resolved
/// target returns the bytes, matching msodbcsql. The zero-length length probe
/// works on both too: non-PLP through [`write_captured_column`]'s `binary_probe`,
/// PLP through [`stream_active_plp_chunk`]. A NULL never enters the streaming
/// path at all.
///
/// Only kinds whose byte form is fixed by the value alone are delivered -- see
/// [`column_value_to_bytes`]. A fixed-width scalar (`int`, `money`,
/// `uniqueidentifier`, `date`) is still `HYC00`; that was never part of this
/// target's contract here, and msodbcsql's own answers for those are
/// inconsistent enough to need their own decision.
///
/// The width check above never fires for `SQL_C_BINARY`, which is
/// application-sized and so has no fixed width to test.
fn resolve_default_target(
    stmt_state: &StmtState,
    col_index: usize,
    odbc_version: OdbcVersion,
    buffer_length: SqlLen,
) -> SqlSmallInt {
    let Some(target_type) = stmt_state
        .column_metadata
        .get(col_index - 1)
        .map(odbc_sql_type)
        .and_then(|sql_type| resolve_default_c_type(sql_type, odbc_version))
    else {
        return SQL_C_DEFAULT;
    };

    // Zero for a character or binary target, which the application sizes. A
    // vector target checks its own capacity before writing (`22027`, as in
    // msodbcsql's conversion).
    let fixed_width = element_stride(target_type, 0);
    if target_type != SQL_C_SS_VECTOR
        && fixed_width > 0
        && (buffer_length.max(0) as usize) < fixed_width
    {
        error!(
            col_index,
            target_type,
            buffer_length,
            fixed_width,
            "SQLGetData: SQL_C_DEFAULT resolved to a fixed-width target the caller's buffer \
             cannot hold; leaving it unresolved rather than overrunning it"
        );
        return SQL_C_DEFAULT;
    }
    target_type
}

fn prepare_captured_plp_text(
    state: &mut StmtState,
    col_index: usize,
    target_type: SqlSmallInt,
) -> Result<(), DiagMsg> {
    normalize_captured_plp_suffix(state, col_index, target_type)?;
    if state
        .captured_plp_wire
        .as_ref()
        .is_none_or(|wire| wire.column != col_index)
    {
        return Ok(());
    }
    let encoding = match target_type {
        SQL_C_WCHAR => EncodingType::Utf16,
        SQL_C_CHAR => EncodingType::Utf8,
        _ => return Ok(()),
    };
    let Some((_, ColumnValues::String(value))) = state.last_captured.as_mut() else {
        return Err(ERR_INTERNAL_CONVERSION);
    };
    if value.encoding_type() == &encoding {
        return Ok(());
    }
    let mut bytes = Vec::new();
    if target_type == SQL_C_WCHAR {
        let text = std::str::from_utf8(&value.bytes).map_err(|_| ERR_INVALID_CHARACTER_VALUE)?;
        reserve_typed_plp_bytes(&mut bytes, text.encode_utf16().count() * 2)?;
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    } else {
        let units = value
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair));
        let chars = char::decode_utf16(units).map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER));
        reserve_typed_plp_bytes(&mut bytes, chars.clone().map(char::len_utf8).sum())?;
        for ch in chars {
            bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    *value = SqlString::new(bytes, encoding);
    state.captured_narrow_copy = None;
    state.direct_text_target = Some((col_index, target_type));
    Ok(())
}

fn normalize_captured_plp_suffix(
    state: &mut StmtState,
    col_index: usize,
    target_type: SqlSmallInt,
) -> Result<(), DiagMsg> {
    let Some(previous_target) = state
        .captured_plp_wire
        .as_ref()
        .filter(|wire| wire.column == col_index)
        .and_then(|wire| wire.text_target)
    else {
        return Ok(());
    };
    if target_type == SQL_C_BINARY || target_type == previous_target {
        return Ok(());
    }
    let offset = state
        .partial_text_offset
        .filter(|(column, _)| *column == col_index)
        .map_or(0, |(_, offset)| offset);
    let Some((_, ColumnValues::String(value))) = state.last_captured.as_mut() else {
        return Err(ERR_INTERNAL_CONVERSION);
    };
    // Normalize only on a target switch; same-target chunking keeps its offset
    // and avoids repeatedly moving the remainder of a large value.
    if offset != 0 {
        let encoding = if previous_target == SQL_C_WCHAR {
            EncodingType::Utf16
        } else {
            EncodingType::Utf8
        };
        if value.encoding_type() != &encoding {
            return Err(ERR_INTERNAL_CONVERSION);
        }
        let byte_offset = if previous_target == SQL_C_WCHAR {
            offset.saturating_mul(2)
        } else {
            offset
        };
        if previous_target == SQL_C_CHAR && !state.text_output.encoding.is_utf8() {
            let text =
                std::str::from_utf8(&value.bytes).map_err(|_| ERR_INVALID_CHARACTER_VALUE)?;
            let source_offset = state
                .text_output
                .encoding
                .utf8_offset_for_client_bytes(text, byte_offset)?;
            value.bytes.drain(..source_offset);
        } else {
            value.bytes.drain(..byte_offset.min(value.bytes.len()));
        }
        // A byte/surrogate fragment is still readable in its original target.
        // A different encoding or typed conversion must validate that fragment.
        state.direct_text_target = Some((col_index, previous_target));
        state.captured_narrow_copy = None;
    }
    state.partial_text_offset = None;
    if let Some(wire) = state.captured_plp_wire.as_mut() {
        wire.text_target = None;
    }
    Ok(())
}

fn write_captured_column(
    stmt_state: &mut crate::handles::stmt::StmtState,
    col_index: usize,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    // C-type legality (HY003) is settled by the caller before dispatch; what is
    // left here is whether this driver can deliver a value into a valid target.

    if stmt_state.last_captured.is_none() {
        post_sql_error(
            stmt_state,
            SQLSTATE_24000,
            0,
            "Requested column is not available in the current row",
        );
        return SQL_ERROR;
    }

    if let Err(diag) = prepare_captured_plp_text(stmt_state, col_index, target_type) {
        post_diag(stmt_state, diag);
        return SQL_ERROR;
    }

    // Output buffer capacity in element units (u8 for SQL_C_CHAR, SqlWChar for
    // SQL_C_WCHAR). buffer_length is always in bytes per the ODBC spec.
    let buf_elements = if target_type == SQL_C_WCHAR {
        (buffer_length as usize) / std::mem::size_of::<SqlWChar>()
    } else {
        buffer_length as usize
    };

    // NULL is answered before the conversion question is asked, because there is
    // no value to convert: the indicator carries the whole result.
    if matches!(
        stmt_state.last_captured.as_ref(),
        Some((_, ColumnValues::Null))
    ) {
        // ODBC spec: "If [StrLen_or_IndPtr] is a null pointer, no length or
        // indicator value is returned. This returns an error when the data
        // being fetched is NULL" (SQLSTATE 22002). There is nowhere to report
        // the NULL, and leaving the target buffer untouched would hand the
        // caller whatever was already there. Mirrors the identical check in
        // fetch_scroll.rs::deliver_bound for bound columns. Leave the value
        // resident so a retry with a real indicator can still succeed.
        if strlen_or_ind_ptr.is_null() {
            post_diag(stmt_state, ERR_INDICATOR_REQUIRED);
            return SQL_ERROR;
        }
        // msodbcsql's InternalGetColData (sqlcdata.h) skips character termination
        // on fIsNullData by jumping to Return2, not Return3.
        unsafe { write_if_some(strlen_or_ind_ptr, SQL_NULL_DATA) };
        stmt_state.last_captured = None;
        stmt_state.partial_text_offset = None;
        stmt_state.current_row_last_col = col_index;
        return SQL_SUCCESS;
    }

    if stmt_state.partial_text_offset == Some((col_index, NUMERIC_TEXT_DRAINED))
        // SAFETY: forwards the SQLGetData buffer contract; `buf_elements` is
        // `buffer_length` in `target_type`'s element unit.
        && let Some(rc) = unsafe {
            answer_drained_number(
                stmt_state,
                col_index,
                target_type,
                target_value_ptr,
                buf_elements,
                strlen_or_ind_ptr,
            )
        }
    {
        return rc;
    }

    // SAFETY: forwards the SQLGetData buffer contract, as above.
    if let Some(rc) = unsafe {
        try_deliver_captured_number(
            stmt_state,
            col_index,
            target_type,
            target_value_ptr,
            buf_elements,
            strlen_or_ind_ptr,
        )
    } {
        return rc;
    }

    // A zero-length SQL_C_BINARY read is a length probe rather than a data read;
    // mssql-python issues one per sql_variant column to expose the underlying
    // type to SQLColAttribute, and one per binary column on its Arrow fetch
    // path. It is kept separate from delivery because a zero-length read must
    // report the length without consuming the value.
    let binary_probe = target_type == SQL_C_BINARY && buffer_length == 0;
    let typed_target = is_typed_c_target(target_type);
    let deliverable_target = typed_target
        || target_type == SQL_C_SS_VECTOR
        || target_type == SQL_C_CHAR
        || target_type == SQL_C_WCHAR
        || target_type == SQL_C_BINARY;

    // Rejected before the value is borrowed, so it stays resident and the caller
    // can retry with a target this driver does deliver.
    if !deliverable_target {
        post_sql_error(
            stmt_state,
            SQLSTATE_HYC00,
            0,
            "Target type not yet implemented",
        );
        return SQL_ERROR;
    }

    // Borrow — not take — so a partial (truncated) read or an unconvertible
    // column type leaves the value resident and re-readable on the next call.
    // The presence check above already returned 24000; repeating it here keeps
    // the failure a diagnostic rather than a panic across the FFI boundary.
    let direct = target_type != SQL_C_CHAR || captured_can_copy_narrow(stmt_state);
    let Some((_, value)) = stmt_state.last_captured.as_ref() else {
        post_sql_error(
            stmt_state,
            SQLSTATE_24000,
            0,
            "Requested column is not available in the current row",
        );
        return SQL_ERROR;
    };

    if let ColumnValues::Vector(value) = value {
        if !matches!(target_type, SQL_C_SS_VECTOR | SQL_C_BINARY) {
            post_diag(stmt_state, ERR_RESTRICTED_DATA_TYPE);
            return SQL_ERROR;
        }
        // SAFETY: SQLGetData retains the application buffers through this call.
        if let Err(error) = unsafe {
            crate::conversion::vector::write(
                value,
                target_type,
                target_value_ptr,
                buffer_length,
                strlen_or_ind_ptr,
            )
        } {
            post_diag(stmt_state, error.diag());
            return SQL_ERROR;
        }
        stmt_state.current_row_last_col = col_index;
        stmt_state.last_captured = None;
        stmt_state.partial_text_offset = None;
        return SQL_SUCCESS;
    }
    if target_type == SQL_C_SS_VECTOR {
        post_diag(stmt_state, ERR_RESTRICTED_DATA_TYPE);
        return SQL_ERROR;
    }

    // Fixed / typed C targets deliver the whole value in one call through the
    // shared conversion core; only the character targets chunk.
    if binary_probe {
        // Measured on msodbcsql 18.6.2.1: `binary(9)` answers
        // `SQLGetData(SQL_C_BINARY, NULL, 0)` with `SQL_SUCCESS_WITH_INFO` /
        // `01004` / indicator 9, while an empty `varbinary` answers
        // `SQL_SUCCESS` and reports `SQL_NO_DATA` on a repeat.
        let offset = captured_binary_offset(stmt_state, col_index);
        let available = captured_column_bytes(stmt_state, col_index).map_or_else(
            || remaining_binary_length(value, offset),
            |bytes| SqlLen::try_from(bytes.len().saturating_sub(offset)).unwrap_or(SqlLen::MAX),
        );
        // SAFETY: `strlen_or_ind_ptr` is null or valid for one `SqlLen` write
        // per the SQLGetData contract.
        let rc = unsafe { answer_binary_probe(stmt_state, available, strlen_or_ind_ptr) };
        if rc == SQL_SUCCESS {
            // Fully delivered, so the column is done: consume it, letting a
            // repeat report SQL_NO_DATA and a last-column read reach
            // `finish_get_data`'s completion path.
            stmt_state.current_row_last_col = col_index;
            stmt_state.last_captured = None;
            stmt_state.partial_text_offset = None;
        }
        // Otherwise bytes remain and the value stays resident, so the caller can
        // grow its buffer and read it for real.
        return rc;
    }

    if target_type == SQL_C_BINARY {
        // SAFETY: `target_value_ptr` is null or writable for `buffer_length`
        // bytes per the SQLGetData contract, and `strlen_or_ind_ptr` is null or
        // writable for one `SqlLen`. Neither aliases the captured value.
        return unsafe {
            deliver_captured_binary(
                stmt_state,
                col_index,
                target_value_ptr,
                buffer_length,
                strlen_or_ind_ptr,
            )
        };
    }

    if typed_target {
        let converted =
            unsafe { convert_typed_c(value, target_type, target_value_ptr, strlen_or_ind_ptr) };
        let rc = finish_typed_conv(stmt_state, converted);
        if rc != SQL_ERROR {
            stmt_state.current_row_last_col = col_index;
            stmt_state.last_captured = None;
            stmt_state.partial_text_offset = None;
        }
        return rc;
    }

    let offset = stmt_state
        .partial_text_offset
        .filter(|(c, _)| *c == col_index)
        .map(|(_, o)| o)
        .unwrap_or(0);
    let direct_validated = stmt_state.direct_text_target == Some((col_index, target_type))
        || stmt_state
            .captured_plp_wire
            .as_ref()
            .is_some_and(|wire| wire.column == col_index);
    // SAFETY: `buf_elements` is `buffer_length` converted to the element unit of
    // `target_type`, so `target_value_ptr` is null or writable for that many
    // elements; `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
    // `value` is a captured column that neither pointer aliases.
    if let Some((truncated, consumed, remaining)) = direct
        .then(|| unsafe {
            try_write_direct_captured_string_chunk(
                value,
                target_type,
                target_value_ptr,
                buf_elements,
                strlen_or_ind_ptr,
                offset,
                direct_validated,
            )
        })
        .flatten()
    {
        let rc = if truncated {
            post_diag(stmt_state, WARN_STRING_TRUNCATION);
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_SUCCESS
        };
        if truncated && consumed < remaining {
            stmt_state.partial_text_offset = Some((col_index, offset + consumed));
            stmt_state.direct_text_target = Some((col_index, target_type));
            if let Some(wire) = stmt_state.captured_plp_wire.as_mut() {
                wire.text_target = Some(target_type);
            }
        } else {
            stmt_state.current_row_last_col = col_index;
            retain_completed_buffered_value(stmt_state, col_index);
            stmt_state.partial_text_offset = None;
            stmt_state.direct_text_target = None;
        }
        return rc;
    }
    stmt_state.direct_text_target = None;

    let hex_rendered = matches!(value, ColumnValues::Bytes(_));
    let as_text = match column_value_to_text(value) {
        Ok(t) => t,
        Err(TextError::Malformed) => {
            // Leave the value resident so the column stays re-readable. A caller
            // that wants the undecodable bytes can re-read the column as
            // SQL_C_BINARY, which delivers them verbatim.
            // `trace!`, not `error!`: this is a per-value failure on a path
            // called once per column per row, so malformed data in a large
            // result set would emit it for every row at the default level.
            // `post_diag` below is the bounded, caller-facing channel.
            trace!("SQLGetData: column payload could not be decoded as text");
            post_diag(stmt_state, ERR_INVALID_CHARACTER_VALUE);
            return SQL_ERROR;
        }
        Err(TextError::Unsupported) => {
            // Unconvertible *column* type: HYC00 is a soft failure. Leave the value
            // in place (do not consume) so a retry with another C type can work.
            post_sql_error(
                stmt_state,
                SQLSTATE_HYC00,
                0,
                "Column type conversion not yet implemented",
            );
            return SQL_ERROR;
        }
    };
    // `value` borrow ends here — `as_text` is owned.

    let buf_elements = if hex_rendered && target_type == SQL_C_CHAR {
        let pair_bytes = match stmt_state.text_output.encoding.encode("00") {
            Ok(encoded) => encoded.bytes.len(),
            Err(diag) => {
                post_diag(stmt_state, diag.into());
                return SQL_ERROR;
            }
        };
        if buf_elements == 0 {
            0
        } else {
            (buf_elements - 1) / pair_bytes * pair_bytes + 1
        }
    } else if hex_rendered {
        hex_buffer_elements(buf_elements)
    } else {
        buf_elements
    };

    // Resume from where a prior truncated read of this column left off. The
    // offset unit matches the target C type (bytes for CHAR, UTF-16 code units
    // for WCHAR); a single column's chunk loop uses one target type throughout.
    let (rc, consumed, remaining) = if target_type == SQL_C_WCHAR {
        let utf16: Vec<u16> = as_text.encode_utf16().skip(offset).collect();
        let consumed = buf_elements.saturating_sub(1).min(utf16.len());
        let rc = write_string_result(
            stmt_state,
            &utf16,
            target_value_ptr as *mut SqlWChar,
            buf_elements,
            strlen_or_ind_ptr,
        );
        (rc, consumed, utf16.len())
    } else {
        let encoded = match stmt_state.text_output.encoding.encode(&as_text) {
            Ok(encoded) => encoded,
            Err(diag) => {
                post_diag(stmt_state, diag.into());
                return SQL_ERROR;
            }
        };
        let all = encoded.bytes.as_ref();
        let bytes = &all[offset.min(all.len())..];
        let consumed = buf_elements.saturating_sub(1).min(bytes.len());
        let rc = write_string_result(
            stmt_state,
            bytes,
            target_value_ptr as *mut u8,
            buf_elements,
            strlen_or_ind_ptr,
        );
        if encoded.had_loss && stmt_state.text_output.warn_on_loss && rc == SQL_SUCCESS_WITH_INFO {
            match stmt_state
                .text_output
                .range_has_loss(&as_text, offset, consumed)
            {
                Ok(true) => post_diag(stmt_state, WARN_CODE_PAGE_CONVERSION_LOSS),
                Ok(false) => {}
                Err(diag) => {
                    post_diag(stmt_state, diag.into());
                    return SQL_ERROR;
                }
            }
        }
        (rc, consumed, bytes.len())
    };

    if rc == SQL_SUCCESS_WITH_INFO && consumed < remaining {
        // Truncated: remember where to resume and keep the column addressable —
        // do NOT mark it consumed, so the next SQLGetData continues it.
        stmt_state.partial_text_offset = Some((col_index, offset + consumed));
        if let Some(wire) = stmt_state.captured_plp_wire.as_mut() {
            wire.text_target = Some(target_type);
        }
    } else if rc != SQL_ERROR {
        // Fully delivered: the column is done.
        stmt_state.current_row_last_col = col_index;
        stmt_state.last_captured = None;
        stmt_state.partial_text_offset = None;
    }
    rc
}

/// An exact numeric's ASCII text, rendered for a `SQL_C_CHAR` or `SQL_C_WCHAR`
/// target.
struct NumberText<'a> {
    text: &'a [u8],
    money: bool,
    wide: bool,
}

/// Renders `value` into `buf` when both `SQLGetData` number paths can deliver
/// it, or `None` to leave it to the general text conversion: another value or
/// target type, a null target pointer, or a narrow client encoding that does
/// not take ASCII digits verbatim.
fn number_text<'a>(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    text_output: TextOutput,
    buf: &'a mut [u8; DECIMAL_STR_LEN],
) -> Option<NumberText<'a>> {
    let wide = match target_type {
        SQL_C_WCHAR => true,
        SQL_C_CHAR => false,
        _ => return None,
    };
    // The rendered digits are ASCII, so an ASCII-compatible encoding needs no
    // scan of them (`TextOutput::can_copy_utf8`).
    if target_value_ptr.is_null() || (!wide && !text_output.encoding.is_ascii_compatible()) {
        return None;
    }
    let number = ExactNumeric::from_value(value)?;
    Some(NumberText {
        text: number.render(buf),
        money: number.is_money(),
        wide,
    })
}

/// Delivers the captured value as number text without allocating, or `None`
/// for the general path.
///
/// # Safety
/// `target_value_ptr` is null or writable for `buf_elements` elements of
/// `target_type`; `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
unsafe fn try_deliver_captured_number(
    stmt_state: &mut StmtState,
    col_index: usize,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Option<SqlReturn> {
    let mut buf = [0_u8; DECIMAL_STR_LEN];
    let (_, value) = stmt_state.last_captured.as_ref()?;
    let number = number_text(
        value,
        target_type,
        target_value_ptr,
        stmt_state.text_output,
        &mut buf,
    )?;
    // SAFETY: the caller's contract, with the one length pointer passed as
    // both `indicator` and `octet_length` so it is written once.
    let outcome = unsafe {
        deliver_number_text(
            target_value_ptr.cast(),
            buf_elements,
            number.wide,
            strlen_or_ind_ptr,
            strlen_or_ind_ptr,
            number.text,
            number.money,
        )
    };
    Some(finish_number_text(stmt_state, col_index, outcome))
}

/// Settles a number delivered as text: success consumes the column, a `22003`
/// consumes it too (msodbcsql answers the next call with `SQL_NO_DATA`), and a
/// `01004` leaves it drained for [`answer_drained_number`].
fn finish_number_text(
    stmt_state: &mut StmtState,
    col_index: usize,
    outcome: RowOutcome,
) -> SqlReturn {
    let rc = match outcome {
        RowOutcome::Info(_) => {
            post_diag(stmt_state, WARN_STRING_TRUNCATION);
            stmt_state.partial_text_offset = Some((col_index, NUMERIC_TEXT_DRAINED));
            return SQL_SUCCESS_WITH_INFO;
        }
        RowOutcome::Success => SQL_SUCCESS,
        RowOutcome::Error(_) => {
            post_diag(stmt_state, ERR_NUMERIC_OUT_OF_RANGE);
            SQL_ERROR
        }
    };
    stmt_state.current_row_last_col = col_index;
    stmt_state.last_captured = None;
    stmt_state.partial_text_offset = None;
    rc
}

/// Answers a call on a number whose text an earlier call truncated, or `None`
/// to let a target this path does not cover take its usual route.
///
/// msodbcsql converts the value once and discards what did not fit, so nothing
/// is left whatever the target: an empty success, then `SQL_NO_DATA`. Measured
/// against 18.7.1.1: a character target gets only its terminator, a binary or
/// integer target nothing, each with length 0; a character buffer with no room
/// for the terminator reports `01004` and leaves the column drained; a target
/// the value cannot convert to (`SQL_C_TYPE_DATE`, `SQL_C_GUID`) reports
/// `07006` and leaves it drained too. A first call that resolved
/// `SQL_C_DEFAULT` differs there (parity deviation 59).
///
/// # Safety
/// `target_value_ptr` is null or writable for `buf_elements` elements of a
/// character `target_type` (for other targets it is not touched);
/// `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
unsafe fn answer_drained_number(
    stmt_state: &mut StmtState,
    col_index: usize,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Option<SqlReturn> {
    match target_type {
        SQL_C_CHAR | SQL_C_WCHAR if buf_elements == 0 => {
            // SAFETY: `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
            unsafe { write_if_some(strlen_or_ind_ptr, 0) };
            post_diag(stmt_state, WARN_STRING_TRUNCATION);
            return Some(SQL_SUCCESS_WITH_INFO);
        }
        // SAFETY: a non-null target holds at least one element.
        SQL_C_CHAR if !target_value_ptr.is_null() => unsafe {
            target_value_ptr.cast::<u8>().write(0);
        },
        SQL_C_WCHAR if !target_value_ptr.is_null() => unsafe {
            target_value_ptr.cast::<SqlWChar>().write_unaligned(0);
        },
        SQL_C_CHAR | SQL_C_WCHAR | SQL_C_BINARY => {}
        _ if is_typed_c_target(target_type) => {
            // Only whether the conversion is allowed matters, so it runs into
            // scratch the application never sees.
            const _: () = assert!(
                std::mem::size_of::<SqlSsTimestampoffsetStruct>() <= 32
                    && std::mem::size_of::<SqlTimestampStruct>() <= 32
                    && std::mem::size_of::<SqlGuid>() <= 32
            );
            let mut scratch = [0_u64; 4];
            let mut scratch_length: SqlLen = 0;
            let value = &stmt_state.last_captured.as_ref()?.1;
            // SAFETY: `scratch` is 32 aligned bytes, larger than any typed C
            // target (asserted above), and `scratch_length` is one `SqlLen`.
            let converted = unsafe {
                convert_typed_c(
                    value,
                    target_type,
                    scratch.as_mut_ptr().cast(),
                    &mut scratch_length,
                )
            };
            if matches!(converted, Err(ConvError::Restricted)) {
                post_diag(stmt_state, ConvError::Restricted.into());
                return Some(SQL_ERROR);
            }
        }
        _ => return None,
    }
    // SAFETY: `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
    unsafe { write_if_some(strlen_or_ind_ptr, 0) };
    stmt_state.current_row_last_col = col_index;
    stmt_state.last_captured = None;
    stmt_state.partial_text_offset = None;
    Some(SQL_SUCCESS)
}

/// Delivers one chunk of an already-buffered string from `offset` onward without
/// decoding its prefix again. The general path rebuilds and re-transcodes the whole value on
/// every call, which is quadratic across a chunked `SQLGetData` loop.
///
/// `validated` reports that eligibility was already established for this
/// column and target type, so the encoding scan is skipped on later chunks;
/// see `StmtState::direct_text_target`.
///
/// Returns `None` for unsupported encodings, leaving the
/// application buffer untouched. On success returns whether the chunk was
/// truncated, how many elements were consumed, and how many remained.
///
/// # Safety
/// - `target_value_ptr`, if non-null, must be writable for `buf_elements`
///   elements: bytes for `SQL_C_CHAR`, `SqlWChar`s for `SQL_C_WCHAR`. Note this
///   is an element count, unlike the byte-count `buffer_length` elsewhere.
/// - `strlen_or_ind_ptr`, if non-null, must be writable for one `SqlLen`.
/// - Neither pointer may alias `value`.
unsafe fn try_write_direct_captured_string_chunk(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
    offset: usize,
    validated: bool,
) -> Option<(bool, usize, usize)> {
    let ColumnValues::String(value) = value else {
        return None;
    };
    let bytes = &value.bytes;
    if target_type == SQL_C_CHAR {
        let direct = match value.encoding_type() {
            EncodingType::Utf8 => validated || std::str::from_utf8(bytes).is_ok(),
            EncodingType::LcidBased(_) => validated || bytes.is_ascii(),
            _ => false,
        };
        if !direct {
            return None;
        }
        let remaining = bytes.get(offset.min(bytes.len())..)?;
        // SAFETY: the caller guarantees `strlen_or_ind_ptr` is null or writable
        // for one `SqlLen`.
        unsafe {
            write_if_some(
                strlen_or_ind_ptr,
                SqlLen::try_from(remaining.len()).unwrap_or(SqlLen::MAX),
            );
        }
        let consumed = buf_elements.saturating_sub(1).min(remaining.len());
        // SAFETY: for `SQL_C_CHAR` the element unit is the byte, so the caller's
        // contract makes `target_value_ptr` null or writable for `buf_elements`
        // bytes — exactly the bound `copy_with_nul` respects, terminator
        // included. `remaining` borrows `value`, which cannot alias the buffer.
        let truncated =
            unsafe { copy_with_nul(target_value_ptr.cast::<u8>(), buf_elements, remaining) };
        return Some((truncated, consumed, remaining.len()));
    }

    if target_type != SQL_C_WCHAR {
        return None;
    }
    let cp1252 = matches!(value.encoding_type(), EncodingType::LcidBased(_))
        && (validated || is_cp1252(value.encoding_type()));
    if !(cp1252
        || matches!(value.encoding_type(), EncodingType::Utf16) && bytes.len().is_multiple_of(2))
    {
        return None;
    }

    let source_unit_size = if cp1252 { 1 } else { 2 };
    let total_units = bytes.len() / source_unit_size;
    let offset = offset.min(total_units);
    let remaining_units = total_units - offset;
    let remaining_bytes = remaining_units.saturating_mul(std::mem::size_of::<SqlWChar>());
    // SAFETY: the caller guarantees `strlen_or_ind_ptr` is null or writable for
    // one `SqlLen`.
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(remaining_bytes).unwrap_or(SqlLen::MAX),
        );
    }
    let consumed = buf_elements.saturating_sub(1).min(remaining_units);
    // SAFETY: the source has complete units; the caller provides `buf_elements`
    // writable units, without aliasing the captured source.
    let truncated = unsafe {
        let remaining = &bytes[offset * source_unit_size..];
        if cp1252 {
            copy_cp1252_with_nul(target_value_ptr.cast(), buf_elements, remaining)
        } else {
            copy_utf16le_with_nul(target_value_ptr.cast(), buf_elements, remaining)
        }
    };
    Some((truncated, consumed, remaining_units))
}

/// Returns a fully delivered captured value to its buffered-row slot.
///
/// Keeping the value allocation in the row allows the next fetch to recycle it;
/// values not captured from `col_index` are discarded instead.
fn retain_completed_buffered_value(stmt_state: &mut StmtState, col_index: usize) {
    let Some((captured_column, value)) = stmt_state.last_captured.take() else {
        return;
    };
    if captured_column != col_index {
        return;
    }
    let Some(slot_index) = col_index.checked_sub(1) else {
        return;
    };
    let Some(slot) = stmt_state
        .buffered_get_data_row
        .as_mut()
        .and_then(|row| row.values.get_mut(slot_index))
    else {
        return;
    };
    *slot = Some(value);
}

fn resume_row_to_column(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    column_number: usize,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    {
        // validate row is positioned before resuming
        let Ok(stmt_state) = stmt.inner.lock() else {
            error!("SQLGetData: stmt mutex poisoned while preparing row resume");
            return SQL_ERROR;
        };
        if !stmt_state.row_positioned {
            // Unreachable today — the `!row_positioned` check in the caller
            // fires first — but return a diagnostic rather than a bare
            // SQL_ERROR so a future guard reorder can't yield an empty
            // SQLGetDiagRec.
            let mut stmt_state = stmt_state;
            post_sql_error(
                &mut stmt_state,
                SQLSTATE_24000,
                0,
                "Statement is not positioned on a row",
            );
            return SQL_ERROR;
        }
    };

    let target = column_number - 1; // 0-based
    let Ok(mut dbc_state) = dbc.inner.lock() else {
        error!("SQLGetData: dbc mutex poisoned while resuming row");
        return SQL_ERROR;
    };

    let owner = WireOwner::Statement(statement_handle);
    let cursor_poll = match dbc_state
        .wire
        .parked_client_mut(owner, ClaimPolicy::IdleOrOwn)
    {
        Ok(client) => client.try_read_row_column(target),
        Err(claim_error) => {
            post_claim_error(dbc_state, stmt, claim_error);
            return SQL_ERROR;
        }
    };

    dbc_state.wire.reserve(statement_handle);
    let cursor_result = match cursor_poll {
        Ok(CursorPoll::Ready(column)) => {
            drop(dbc_state);
            Ok(column)
        }
        Err(error) => {
            drop(dbc_state);
            Err(error)
        }
        Ok(CursorPoll::Pending) => {
            let mut client = match dbc_state.wire.claim(owner, ClaimPolicy::IdleOrOwn) {
                Ok(lease) => lease,
                Err(claim_error) => {
                    post_claim_error(dbc_state, stmt, claim_error);
                    return SQL_ERROR;
                }
            };
            drop(dbc_state);

            let result = dbc.runtime.block_on(client.read_row_column(target));

            if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                return SQL_ERROR;
            }
            result
        }
    };

    apply_cursor_result(stmt, statement_handle, column_number, cursor_result)
}

/// Applies one TDS cursor result to the statement's `SQLGetData` state.
///
/// Materialized values are captured for conversion, PLP values leave the
/// transport stream active, and terminal/error states update diagnostics and
/// row-exhaustion bookkeeping.
fn apply_cursor_result(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    column_number: usize,
    cursor_result: TdsResult<CursorColumn>,
) -> SqlReturn {
    match cursor_result {
        Ok(CursorColumn::Value {
            value,
            variant_base,
        }) => {
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = Some((column_number, value));
                stmt_state.captured_narrow_copy = None;
                stmt_state.last_variant_base = variant_base.map(|base| (column_number, base));
                stmt_state.row_exhausted = false;
                stmt_state.partial_text_offset = None;
                return SQL_SUCCESS;
            }
            SQL_ERROR
        }
        Ok(CursorColumn::PlpStreaming { .. }) => {
            // Target is a PLP column: leave last_captured empty so the caller
            // switches to chunked streaming via stream_active_plp_chunk.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = None;
                stmt_state.row_exhausted = false;
                return SQL_SUCCESS;
            }
            SQL_ERROR
        }
        Ok(CursorColumn::AlreadyConsumed) => {
            // Forward-only violation. The caller's own last-column guard should
            // catch this first; treat any residual case as no-data.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = None;
                post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            }
            SQL_ERROR
        }
        Ok(CursorColumn::RowEnded) => {
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = None;
                stmt_state.row_exhausted = true;
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_24000,
                    0,
                    "Result set exhausted while resuming current row",
                );
            }
            SQL_ERROR
        }
        Err(e) => {
            if matches!(e, mssql_tds::error::Error::OperationCancelledError(_)) {
                return finish_cancelled_cursor(stmt, statement_handle, &e);
            }
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.reset_row_stream();
                stmt_state.clear_state(STMT_STATE_CURSOR_OPEN);
                post_tds_error(&mut stmt_state, &e, SQLSTATE_HY000);
            }
            SQL_ERROR
        }
    }
}

/// Continuation state of an open stream, read under the statement lock.
struct PreparedPlpStream {
    encoding: PlpEncoding,
    /// Pending UTF-16 units from a wide conversion.
    widen_carry_len: usize,
    /// Pending converted bytes.
    utf8_carry_len: usize,
    narrow_encoding: Option<ResolvedEncoding>,
    /// Narrow `SQL_C_CHAR` delivery copies wire bytes unconverted.
    narrow_verbatim: bool,
}

/// Whether a narrow PLP column's wire bytes can be delivered to `SQL_C_CHAR`
/// unconverted. msodbcsql skips CHAR->CHAR conversion when the column's
/// collation code page is the client's (`FIsConversionNeeded`,
/// `sqlcdata.cpp`), comparing code pages rather than decoders: an unmapped
/// collation does not qualify even though values decode as Windows-1252.
///
/// Limited to cp1252 on Windows, where Windows-1252 decoding followed by
/// `WideCharToMultiByte` is already the identity for every byte. Elsewhere
/// verbatim output differs from today's conversion (iconv's CP1252 has no
/// 0x81, 0x8D, 0x8F, 0x90 or 0x9D; DBCS pages differ in unmapped and
/// vendor-extension sequences), so those stay converted until that change is
/// taken as a parity fix (AB#49624).
fn narrow_plp_copies_verbatim(collation: Option<SqlCollation>, client: ClientEncoding) -> bool {
    #[cfg(test)]
    if tests::FORCE_NARROW_TRANSCODE.with(std::cell::Cell::get) {
        return false;
    }
    cfg!(windows)
        && client.code_page() == 1252
        && collation.and_then(|collation| collation.code_page()) == Some(1252)
}

#[derive(Default)]
struct PlpReadProgress {
    written: usize,
    code_page_loss: bool,
    wire_read: usize,
    carry_before: usize,
    retry_bytes: usize,
    completing_surrogate: bool,
    completing_narrow: bool,
    typed_bytes: Vec<u8>,
    typed_wire: Vec<u8>,
    typed_scratch: Vec<u8>,
    typed_error: Option<DiagMsg>,
}

/// Reads and returns one SQLGetData chunk directly from the active PLP stream.
///
/// Small known-length values may carry their remaining wire bytes in the
/// statement after the first async read. Larger values continue to stream
/// directly from the TDS client.
#[allow(clippy::too_many_arguments)]
fn stream_active_plp_chunk<'a>(
    stmt: &'a StmtHandle,
    statement_handle: SqlHandle,
    col_index: usize,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
    mut starting_new_stream: bool,
    mut prepared_stream: Option<PreparedPlpStream>,
    mut retained_stmt_state: Option<MutexGuard<'a, StmtState>>,
) -> SqlReturn {
    let mut progress = PlpReadProgress::default();
    loop {
        let rc = stream_active_plp_chunk_once(
            stmt,
            statement_handle,
            col_index,
            target_type,
            target_value_ptr,
            buffer_length,
            strlen_or_ind_ptr,
            starting_new_stream,
            prepared_stream.take(),
            retained_stmt_state.take(),
            &mut progress,
        );
        if progress.retry_bytes == 0 {
            return rc;
        }
        starting_new_stream = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_active_plp_chunk_once<'a>(
    stmt: &'a StmtHandle,
    statement_handle: SqlHandle,
    col_index: usize,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
    starting_new_stream: bool,
    prepared_stream: Option<PreparedPlpStream>,
    mut retained_stmt_state: Option<MutexGuard<'a, StmtState>>,
    progress: &mut PlpReadProgress,
) -> SqlReturn {
    let retry_bytes = std::mem::take(&mut progress.retry_bytes);
    let completing_surrogate = std::mem::take(&mut progress.completing_surrogate);
    let completing_narrow = std::mem::take(&mut progress.completing_narrow);
    let text_output = if let Some(state) = retained_stmt_state.as_ref() {
        state.text_output
    } else {
        let Ok(state) = stmt.inner.lock() else {
            error!("SQLGetData: stmt mutex poisoned while reading output encoding");
            return SQL_ERROR;
        };
        state.text_output
    };
    let narrow_hex_pair_bytes = if text_output.encoding.is_ascii_compatible() {
        2
    } else {
        match text_output.encoding.encode("00") {
            Ok(encoded) => encoded.bytes.len(),
            Err(diag) => {
                if let Some(state) = retained_stmt_state.as_mut() {
                    post_diag(&mut **state, diag.into());
                } else if let Ok(mut state) = stmt.inner.lock() {
                    post_diag(&mut state, diag.into());
                }
                return SQL_ERROR;
            }
        }
    };
    let typed_target = is_typed_c_target(target_type);
    if !typed_target
        && target_type != SQL_C_CHAR
        && target_type != SQL_C_WCHAR
        && target_type != SQL_C_BINARY
    {
        if let Some(mut state) = retained_stmt_state.take() {
            post_sql_error(
                &mut state,
                SQLSTATE_HYC00,
                0,
                "Target type not yet implemented",
            );
        } else if let Ok(mut state) = stmt.inner.lock() {
            post_sql_error(
                &mut state,
                SQLSTATE_HYC00,
                0,
                "Target type not yet implemented",
            );
        }
        return SQL_ERROR;
    }

    let (plp_encoding, widen_carry_len, utf8_carry_len, narrow_encoding, narrow_verbatim) =
        if let Some(PreparedPlpStream {
            encoding,
            widen_carry_len,
            utf8_carry_len,
            narrow_encoding,
            narrow_verbatim,
        }) = prepared_stream
        {
            let decoder_ready = narrow_encoding.is_some();
            let compatible = match (target_type, encoding) {
                (_, PlpEncoding::Utf16Text | PlpEncoding::Utf8Text) if typed_target => true,
                (_, PlpEncoding::SingleByteText) if typed_target => decoder_ready,
                (SQL_C_WCHAR, PlpEncoding::Utf16Text) => true,
                (SQL_C_WCHAR, PlpEncoding::SingleByteText | PlpEncoding::Utf8Text) => decoder_ready,
                (
                    SQL_C_CHAR,
                    PlpEncoding::SingleByteText | PlpEncoding::Utf8Text | PlpEncoding::Utf16Text,
                ) => true,
                // Mirrors the first-chunk gate: binary is the wire bytes whatever
                // the encoding. The two must agree or a chunked read is admitted on
                // its first call and refused on its second.
                (SQL_C_BINARY, _) => true,
                // A binary column read as characters is rendered as hex (AB#47240).
                (SQL_C_CHAR | SQL_C_WCHAR, PlpEncoding::Binary) => true,
                _ => false,
            };
            if !compatible {
                if let Some(mut stmt_state) = retained_stmt_state.take() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HYC00,
                        0,
                        "Target type not yet implemented for this column",
                    );
                } else if let Ok(mut stmt_state) = stmt.inner.lock() {
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HYC00,
                        0,
                        "Target type not yet implemented for this column",
                    );
                }
                return SQL_ERROR;
            }
            (
                Some(encoding),
                widen_carry_len,
                utf8_carry_len,
                narrow_encoding,
                narrow_verbatim,
            )
        } else {
            let mut stmt_state = match retained_stmt_state.take() {
                Some(state) => state,
                None => {
                    let Ok(state) = stmt.inner.lock() else {
                        error!("SQLGetData: stmt mutex poisoned while preparing PLP stream read");
                        return SQL_ERROR;
                    };
                    state
                }
            };

            if starting_new_stream {
                let column_meta = stmt_state.column_metadata.get(col_index - 1);
                let encoding = column_meta
                    .and_then(|m| m.plp_encoding())
                    .unwrap_or(PlpEncoding::SingleByteText);
                // Narrow text is decoded through the column's own collation,
                // matching what the non-PLP path already does via
                // `SqlString::to_utf8_string`. The *encoding* is resolved once
                // per stream and the decoder is built on first need, so it
                // survives a target-type switch across continuation calls.
                //
                // The encoding is derived here rather than through
                // `get_encoding_type`, which unwraps the collation and would panic
                // on a `json` column (UTF-8 on the wire, no collation) — a panic
                // across the FFI boundary is UB.
                let narrow_encoding = match encoding {
                    // json is UTF-8 on the wire and carries no collation.
                    PlpEncoding::Utf8Text => Some(encoding_rs::UTF_8.into()),
                    PlpEncoding::SingleByteText => column_meta
                        .and_then(|m| m.get_collation())
                        .and_then(|collation| {
                            EncodingType::LcidBased(collation).resolved_encoding()
                        }),
                    _ => None,
                };
                let narrow_verbatim = encoding == PlpEncoding::SingleByteText
                    && narrow_plp_copies_verbatim(
                        column_meta.and_then(|m| m.get_collation()),
                        text_output.encoding,
                    );
                // The TDS cursor is already paused inside this value. Preserve
                // that position even if conversion is rejected, so a retry does
                // not resume the row cursor and drain the unread value.
                let mut stream = ActivePlpStream::new(col_index, encoding, narrow_encoding);
                stream.narrow_verbatim = narrow_verbatim;
                stmt_state.active_plp = Some(stream);
                stmt_state.current_row_last_col = col_index;
            }

            if stmt_state
                .active_plp
                .as_ref()
                .is_none_or(|s| s.column != col_index)
            {
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_24000,
                    0,
                    "No active PLP stream for this column",
                );
                return SQL_ERROR;
            }

            // Supported text deliveries:
            //   SQL_C_WCHAR  <- nvarchar(max)/xml, already UTF-16LE on the wire
            //   SQL_C_WCHAR  <- varchar(max)/json, widened through the column's
            //                   collation (or UTF-8 for json, which has none)
            //   SQL_C_CHAR   <- any of the three, encoded for the client
            // Binary columns stream through this same loop, with no terminator
            // and the raw wire bytes (AB#47239).
            //
            // Narrow output uses the client encoding. UTF-8 wire text is copied
            // only when that encoding is UTF-8; otherwise it is transcoded like
            // the other character sources.
            let stream = stmt_state.active_plp.as_ref();
            let encoding = stream.map(|s| s.encoding);
            // A narrow column can only be converted when its collation resolved to a
            // concrete encoding; without one there is nothing to decode through.
            // Keyed on the column's encoding rather than on whether a decoder exists,
            // so a stream opened by a `SQL_C_BINARY` read (which builds none) can
            // still convert when a later call asks for text.
            let narrow_encoding = stream.and_then(|s| s.narrow_encoding);
            let decoder_ready = narrow_encoding.is_some();
            let compatible = match (target_type, encoding) {
                (_, Some(PlpEncoding::Utf16Text | PlpEncoding::Utf8Text)) if typed_target => true,
                (_, Some(PlpEncoding::SingleByteText)) if typed_target => decoder_ready,
                (SQL_C_WCHAR, Some(PlpEncoding::Utf16Text)) => true,
                (SQL_C_WCHAR, Some(PlpEncoding::SingleByteText | PlpEncoding::Utf8Text)) => {
                    decoder_ready
                }
                (
                    SQL_C_CHAR,
                    Some(
                        PlpEncoding::SingleByteText
                        | PlpEncoding::Utf8Text
                        | PlpEncoding::Utf16Text,
                    ),
                ) => true,
                // Binary delivery is the wire bytes whatever the column holds, so
                // every encoding qualifies -- varbinary(max) and image, and the UDT
                // types (hierarchyid, geometry, geography) that arrive as PLP.
                (SQL_C_BINARY, Some(_)) => true,
                // A binary column read as characters is rendered as hex (AB#47240).
                (SQL_C_CHAR | SQL_C_WCHAR, Some(PlpEncoding::Binary)) => true,
                _ => false,
            };
            if !compatible {
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HYC00,
                    0,
                    "Target type not yet implemented for this column",
                );
                return SQL_ERROR;
            }
            let stream_state = (
                stream.map(|s| s.encoding),
                stream.map_or(0, |s| s.pending_units.len()),
                stream.map_or(0, |s| s.pending_bytes.len()),
                narrow_encoding,
                stream.is_some_and(|s| s.narrow_verbatim),
            );
            retained_stmt_state = Some(stmt_state);
            stream_state
        };
    let is_unicode_plp = matches!(plp_encoding, Some(PlpEncoding::Utf16Text));
    // Character delivery decodes the wire incrementally to Unicode, then
    // encodes complete text into the client code page.
    let transcode_utf16_to_utf8 = target_type == SQL_C_CHAR && is_unicode_plp;
    // UTF-8 wire text (including json) is verbatim only for a UTF-8 client.
    // Other narrow sources still decode through their own collation (AB#47566)
    // unless their code page is the client's.
    let transcode_narrow_to_utf8 = target_type == SQL_C_CHAR
        && !narrow_verbatim
        && matches!(
            plp_encoding,
            Some(PlpEncoding::SingleByteText | PlpEncoding::Utf8Text)
        )
        && narrow_encoding.is_some_and(|encoding| {
            encoding != encoding_rs::UTF_8.into() || !text_output.encoding.is_utf8()
        });
    // SQL_C_WCHAR delivery of a narrow (codepage or UTF-8) PLP column must
    // widen on the fly. Mirrors the compatibility gate above so the two cannot
    // drift: a Binary column never reaches here.
    let widen_narrow_to_utf16 = target_type == SQL_C_WCHAR
        && matches!(
            plp_encoding,
            Some(PlpEncoding::SingleByteText | PlpEncoding::Utf8Text)
        );

    // Room the caller left for payload, once the terminator every character
    // target needs is set aside.
    // A binary column read as characters: every wire byte becomes two hex
    // characters, so the caller's capacity bounds the read at half (CHAR) or a
    // quarter (WCHAR) of itself, and a byte's pair is never split.
    let hex_stream = matches!(plp_encoding, Some(PlpEncoding::Binary))
        && (target_type == SQL_C_CHAR || target_type == SQL_C_WCHAR);
    // Lengths for a hex rendering are reported in the target's own units: two
    // characters per wire byte, and twice that again in bytes for SQL_C_WCHAR.
    let hex_scale: SqlLen = if !hex_stream {
        1
    } else if target_type == SQL_C_WCHAR {
        2 * std::mem::size_of::<SqlWChar>() as SqlLen
    } else {
        narrow_hex_pair_bytes as SqlLen
    };

    let terminator_bytes = if target_type == SQL_C_WCHAR {
        std::mem::size_of::<SqlWChar>()
    } else if target_type == SQL_C_BINARY {
        // Binary is not a string: the whole buffer is payload.
        0
    } else {
        1
    };
    let buffer_length =
        buffer_length.saturating_sub(SqlLen::try_from(progress.written).unwrap_or(SqlLen::MAX));
    let target_value_ptr: SqlPointer = if target_value_ptr.is_null() {
        target_value_ptr
    } else {
        target_value_ptr
            .cast::<u8>()
            .wrapping_add(progress.written)
            .cast()
    };
    let payload_capacity = if typed_target {
        TYPED_PLP_CHUNK_BYTES
    } else {
        (buffer_length as usize).saturating_sub(terminator_bytes)
    };
    let widen_out_units = if widen_narrow_to_utf16 {
        payload_capacity / std::mem::size_of::<SqlWChar>()
    } else {
        usize::MAX
    };
    let max_read_for = |payload_capacity: usize, widen_carry_len: usize, utf8_carry_len: usize| {
        let widen_out_units = payload_capacity / std::mem::size_of::<SqlWChar>();
        if hex_stream {
            if target_type == SQL_C_WCHAR {
                payload_capacity / (2 * std::mem::size_of::<SqlWChar>())
            } else {
                payload_capacity / narrow_hex_pair_bytes
            }
        } else if widen_narrow_to_utf16 {
            // Wire bytes in, UTF-16 code units out, so the caller's capacity does
            // not bound the read directly.
            //
            // Do not convert unrelated characters merely to complete a partial
            // sequence: a later target switch must find them still on the wire.
            // The outer loop completes partial characters and fills remaining
            // output slots without reading ahead after the buffer is full.
            widen_out_units.saturating_sub(widen_carry_len)
        } else if target_type == SQL_C_WCHAR {
            // Whole UTF-16 code units only.
            payload_capacity & !1
        } else if transcode_utf16_to_utf8 {
            utf16le_max_read(payload_capacity, utf8_carry_len)
        } else if transcode_narrow_to_utf8 {
            // Without carry, read the whole room: delivery decodes only what fits
            // and returns the rest to the stream unconverted.
            if utf8_carry_len == 0 {
                payload_capacity
            } else {
                narrow_max_read(payload_capacity, utf8_carry_len)
            }
        } else {
            payload_capacity
        }
    };
    let max_read = max_read_for(payload_capacity, widen_carry_len, utf8_carry_len);

    // A buffer with no payload room at all is a length probe: the application
    // asking how much is there before sizing a real one. `SQLDescribeCol`
    // reports ColumnSize 0 for a MAX column, so a caller sizing as
    // `(ColumnSize + 1) * sizeof(SQLWCHAR)` arrives with 2 bytes. The read
    // consumes nothing (`PlpColumnStream::read_into` returns early on an empty
    // buffer), so the value stays resident while the terminator, the bytes
    // available and 01004 are reported as usual. msodbcsql answers this shape
    // the same way.
    //
    // For text, too little room for one whole wide character is a different
    // case: a SQL_C_WCHAR buffer of 1 or 3 bytes cannot make progress and is
    // rejected with HY090. UTF-8 output has a byte carry, so any SQL_C_CHAR
    // buffer with payload room can make progress.
    //
    // Text probes use a zero-length buffer or one sized for the terminator.
    // Hex also treats buffers too small for a complete pair as probes.
    // Other text buffers that cannot make progress are errors -- widening sizes
    // its read from output units rather than byte capacity, so its own
    // zero-progress shapes have to be spelled out rather than inferred from
    // `max_read`.
    let is_length_probe = buffer_length == 0 || buffer_length as usize == terminator_bytes;
    let makes_no_progress = if widen_narrow_to_utf16 {
        widen_out_units == 0
    } else if transcode_utf16_to_utf8 || transcode_narrow_to_utf8 {
        max_read == 0 && utf8_carry_len == 0
    } else {
        max_read == 0
    };
    if makes_no_progress && !is_length_probe && !hex_stream && retry_bytes == 0 {
        if let Some(mut state) = retained_stmt_state.take() {
            post_sql_error(
                &mut state,
                SQLSTATE_HY090,
                0,
                "Buffer length too small to hold a single character and null terminator",
            );
        } else if let Ok(mut s) = stmt.inner.lock() {
            post_sql_error(
                &mut s,
                SQLSTATE_HY090,
                0,
                "Buffer length too small to hold a single character and null terminator",
            );
        }
        return SQL_ERROR;
    }

    // msodbcsql's InternalGetColData (sqlcdata.h) copies its conversion
    // overflow verbatim before either text target, even after a type switch.
    // Binary bypasses that overflow and completes on wire exhaustion.
    let carried_bytes = utf8_carry_len.saturating_add(widen_carry_len.saturating_mul(2));
    if retry_bytes == 0 {
        progress.carry_before = carried_bytes;
    }
    let prefix_bytes = if !typed_target && target_type != SQL_C_BINARY && carried_bytes > 0 {
        let mut state = match retained_stmt_state.take() {
            Some(state) => state,
            None => {
                let Ok(state) = stmt.inner.lock() else {
                    error!("SQLGetData: stmt mutex poisoned while delivering PLP carry");
                    return SQL_ERROR;
                };
                state
            }
        };
        let Some(stream) = state.active_plp.as_mut() else {
            error!("SQLGetData: PLP stream vanished while delivering carry");
            return SQL_ERROR;
        };
        let capacity = if target_type == SQL_C_WCHAR {
            payload_capacity & !1
        } else {
            payload_capacity
        };
        let emit = if target_value_ptr.is_null() {
            0
        } else {
            carried_bytes.min(capacity)
        };
        if emit > 0 {
            if !stream.pending_units.is_empty() {
                debug_assert!(stream.pending_bytes.is_empty() || stream.pending_bytes_utf16);
                stream.pending_bytes_utf16 = true;
            }
            stream
                .pending_bytes
                .extend(stream.pending_units.drain(..).flat_map(u16::to_le_bytes));
            // SAFETY: the DM guarantees buffer_length writable bytes and emit
            // reserves the target's terminator. Copy bytes, not aligned units:
            // a target switch can leave an odd number of converted bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    stream.pending_bytes.as_ptr(),
                    target_value_ptr.cast::<u8>(),
                    emit,
                );
            }
            let loss = stream.drain_pending_bytes(emit);
            progress.code_page_loss |= target_type == SQL_C_CHAR && loss;
            if stream.pending_bytes.is_empty() {
                stream.pending_bytes_utf16 = false;
                stream.pending_bytes_encoding = ClientEncoding::UTF8;
            }
        }
        retained_stmt_state = Some(state);
        emit
    } else {
        0
    };
    let text_capacity = if target_type == SQL_C_WCHAR {
        payload_capacity & !1
    } else {
        payload_capacity
    };
    let prefix_fills_buffer =
        target_type != SQL_C_BINARY && carried_bytes > 0 && prefix_bytes == text_capacity;
    let buffer_length = buffer_length - SqlLen::try_from(prefix_bytes).unwrap_or(SqlLen::MAX);
    let target_value_ptr: SqlPointer = if target_value_ptr.is_null() {
        target_value_ptr
    } else {
        target_value_ptr
            .cast::<u8>()
            .wrapping_add(prefix_bytes)
            .cast()
    };
    let payload_capacity = (buffer_length as usize).saturating_sub(terminator_bytes);
    let widen_out_units = payload_capacity / std::mem::size_of::<SqlWChar>();
    let max_read = if retry_bytes > 0 {
        retry_bytes
    } else if prefix_bytes > 0 {
        max_read_for(payload_capacity, 0, carried_bytes - prefix_bytes)
    } else {
        max_read
    };
    let application_indicator = strlen_or_ind_ptr;
    let mut chunk_indicator: SqlLen = 0;
    let strlen_or_ind_ptr = &mut chunk_indicator as *mut SqlLen;

    // Whether the wire bytes are already in the shape the caller asked for, so
    // the read can land straight in their buffer. A transcoding read never can:
    // the wire bytes are the decoder's input, not its output, so they need
    // storage of their own. That also disables the read-ahead below for this
    // path, which is a throughput cost rather than a correctness one.
    // Hex rendering is excluded too: it expands two characters per wire byte.
    let wire_shaped_output = matches!(
        (target_type, plp_encoding),
        (SQL_C_WCHAR, Some(PlpEncoding::Utf16Text))
            | (
                SQL_C_CHAR,
                Some(PlpEncoding::SingleByteText | PlpEncoding::Utf8Text)
            )
            | (SQL_C_BINARY, Some(_))
    ) && !transcode_narrow_to_utf8;
    let direct_wire_output = max_read > 0 && !target_value_ptr.is_null() && wire_shaped_output;
    // Keep binary read-ahead limited to continuations without text carry.
    let read_ahead = direct_wire_output
        && !(target_type == SQL_C_BINARY && (starting_new_stream || carried_bytes > 0));
    let mut inline_payload = [0_u8; 256];
    let mut heap_payload = if typed_target {
        std::mem::take(&mut progress.typed_scratch)
    } else {
        Vec::new()
    };
    let mut payload = if typed_target {
        if heap_payload.is_empty()
            && progress
                .typed_error
                .is_none_or(|diag| diag.state != SQLSTATE_HY001)
        {
            if heap_payload
                .try_reserve_exact(TYPED_PLP_CHUNK_BYTES)
                .is_ok()
            {
                heap_payload.resize(TYPED_PLP_CHUNK_BYTES, 0);
            } else {
                progress.typed_error.get_or_insert(ERR_MEMORY_ALLOCATION);
            }
        }
        if heap_payload.is_empty() {
            // Allocation failure must still drain without allocating again.
            ReadBuf::new(&mut inline_payload)
        } else {
            ReadBuf::new(&mut heap_payload)
        }
    } else if direct_wire_output {
        // SAFETY: the caller lends this non-null, writable range exclusively
        // for the call. `max_read` excludes any prefix and terminator. The
        // byte-aligned storage need not be initialized, even on a short read.
        ReadBuf::uninit(unsafe {
            std::slice::from_raw_parts_mut(target_value_ptr.cast(), max_read)
        })
    } else if max_read <= inline_payload.len() {
        ReadBuf::new(&mut inline_payload[..max_read])
    } else {
        heap_payload.resize(max_read, 0);
        ReadBuf::new(&mut heap_payload)
    };
    let (prefetch_error, prefetched_read) = if let Some(stmt_state) = retained_stmt_state.as_mut() {
        if let Some(stream) = stmt_state.active_plp.as_mut() {
            (
                stream.take_prefetch_error(),
                stream.read_prefetched_wire(&mut payload),
            )
        } else {
            (None, None)
        }
    } else {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLGetData: stmt mutex poisoned while reading prefetched PLP bytes");
            return SQL_ERROR;
        };
        if let Some(stream) = stmt_state.active_plp.as_mut() {
            (
                stream.take_prefetch_error(),
                stream.read_prefetched_wire(&mut payload),
            )
        } else {
            (None, None)
        }
    };

    let read_result = if let Some(error) = prefetch_error {
        Err(error)
    } else if let Some((read, reached_end, known_total, total_read)) = prefetched_read
        && (reached_end || payload.remaining() == 0)
    {
        Ok(PlpChunk {
            read,
            reached_end,
            known_total,
            total_read,
        })
    } else {
        drop(retained_stmt_state.take());
        // Read-ahead that ran dry short of the budget is topped up from the wire,
        // as an unbuffered read would have been.
        match read_plp_wire(stmt, statement_handle, &mut payload, read_ahead) {
            Ok(Ok(chunk)) => Ok(PlpChunk {
                read: payload.filled().len(),
                ..chunk
            }),
            Ok(Err(error)) => Err(error),
            Err(rc) => return rc,
        }
    };

    let PlpChunk {
        mut read,
        mut reached_end,
        known_total,
        mut total_read,
    } = match read_result {
        Ok(chunk) => chunk,
        Err(e) => {
            if matches!(e, mssql_tds::error::Error::OperationCancelledError(_)) {
                drop(retained_stmt_state.take());
                return finish_cancelled_cursor(stmt, statement_handle, &e);
            }
            if let Some(mut s) = retained_stmt_state.take() {
                s.clear_state(STMT_STATE_CURSOR_OPEN);
                post_tds_error(&mut s, &e, SQLSTATE_HY000);
            } else if let Ok(mut s) = stmt.inner.lock() {
                s.clear_state(STMT_STATE_CURSOR_OPEN);
                post_tds_error(&mut s, &e, SQLSTATE_HY000);
            }
            return SQL_ERROR;
        }
    };

    let payload = payload.filled();
    if typed_target {
        let mut state = match retained_stmt_state.take() {
            Some(state) => state,
            None => {
                let Ok(state) = stmt.inner.lock() else {
                    return SQL_ERROR;
                };
                state
            }
        };
        if progress.typed_error.is_none() {
            // The PLP header includes bytes consumed by earlier character reads.
            let consumed_before = total_read
                .saturating_sub(read)
                .saturating_sub(progress.wire_read);
            let remaining_total = known_total
                .and_then(|total| total.checked_sub(u64::try_from(consumed_before).ok()?));
            if typed_plp_chunk_fits(progress.wire_read, read, remaining_total) {
                progress.wire_read += read;
                let Some(stream) = state.active_plp.as_mut() else {
                    post_diag(&mut state, ERR_INTERNAL_CONVERSION);
                    return SQL_ERROR;
                };
                progress.typed_error = reserve_typed_plp_bytes(&mut progress.typed_wire, read)
                    .and_then(|()| {
                        progress.typed_wire.extend_from_slice(&payload[..read]);
                        append_typed_plp_text(
                            stream,
                            &payload[..read],
                            reached_end,
                            &mut progress.typed_bytes,
                        )
                    })
                    .err();
            } else {
                progress.typed_error = Some(ERR_PLP_TYPED_LIMIT);
            }
        }
        progress.typed_scratch = heap_payload;
        if !reached_end {
            progress.retry_bytes = TYPED_PLP_CHUNK_BYTES;
            return SQL_SUCCESS_WITH_INFO;
        }
        state.active_plp = None;
        if let Some(diag) = progress.typed_error {
            post_diag(&mut state, diag);
            return finish_get_data(stmt, statement_handle, state, col_index, SQL_ERROR);
        }
        state.last_captured = Some((
            col_index,
            ColumnValues::String(SqlString::new(
                std::mem::take(&mut progress.typed_bytes),
                EncodingType::Utf8,
            )),
        ));
        state.captured_narrow_copy = None;
        state.captured_plp_wire = Some(CapturedPlpWire {
            column: col_index,
            bytes: std::mem::take(&mut progress.typed_wire),
            offset: 0,
            text_target: None,
        });
        state.current_row_last_col = col_index - 1;
        state.partial_text_offset = None;
        let rc = write_captured_column(
            &mut state,
            col_index,
            target_type,
            target_value_ptr,
            buffer_length,
            application_indicator,
        );
        return finish_get_data(stmt, statement_handle, state, col_index, rc);
    }

    if widen_narrow_to_utf16 || transcode_utf16_to_utf8 || transcode_narrow_to_utf8 {
        drop(retained_stmt_state.take());
    }

    let mut decoded_output = false;
    if widen_narrow_to_utf16 {
        // varchar(max)/json wire bytes are narrow; widen them to UTF-16LE for
        // SQL_C_WCHAR. The decoder lives in the stream state so a character
        // split across a chunk boundary is carried rather than corrupted.
        let buf_elements = (buffer_length as usize) / std::mem::size_of::<SqlWChar>();
        let emitted = {
            let Ok(mut ss) = stmt.inner.lock() else {
                return SQL_ERROR;
            };
            let Some(stream) = ss.active_plp.as_mut() else {
                error!("SQLGetData: narrow PLP stream vanished mid-call");
                return SQL_ERROR;
            };
            stream.ensure_narrow_decoder();
            let ActivePlpStream {
                narrow_decoder,
                narrow_decoder_finished,
                pending_units,
                ..
            } = stream;
            let Some(decoder) = narrow_decoder.as_mut() else {
                error!("SQLGetData: narrow PLP stream has no encoding to widen through");
                return SQL_ERROR;
            };
            let pending_before = pending_units.len();
            let emit = widen_into_pending(
                decoder,
                narrow_decoder_finished,
                pending_units,
                &payload[..read],
                reached_end,
                widen_out_units,
            );
            decoded_output = pending_units.len() > pending_before;
            unsafe {
                copy_with_nul(
                    target_value_ptr as *mut SqlWChar,
                    buf_elements,
                    &pending_units[..emit],
                );
                write_if_some(
                    strlen_or_ind_ptr,
                    (emit * std::mem::size_of::<SqlWChar>()) as SqlLen,
                );
            }
            pending_units.drain(..emit);
            emit
        };
        // Reading at least one whole character's worth of bytes, plus the carry,
        // is what keeps every truncated call carrying a payload. A zero-length
        // one would look to an application like a stream that stopped advancing.
        // The exception is a caller whose buffer has no payload room at all —
        // that is a length probe, and answering it with an empty chunk is the
        // point.
        debug_assert!(
            emitted > 0 || read > 0 || reached_end || widen_out_units == 0,
            "narrow PLP widening made no forward progress"
        );
    } else if target_type == SQL_C_WCHAR && !hex_stream {
        let usable = read & !1;
        let buf_elements = (buffer_length as usize) / std::mem::size_of::<SqlWChar>();
        if buf_elements > 0 && !target_value_ptr.is_null() {
            let copy_bytes = usable.min((buf_elements - 1) * std::mem::size_of::<SqlWChar>());
            // SAFETY: `target_value_ptr` is non-null and writable for
            // `buffer_length` bytes, and `copy_bytes <= (buf_elements - 1) *
            // size_of::<SqlWChar>()`, so the payload and the terminator that
            // follows it stay in bounds. The copy is skipped for
            // `direct_wire_output`, where `payload` already aliases this buffer.
            unsafe {
                if !direct_wire_output {
                    std::ptr::copy_nonoverlapping(
                        payload.as_ptr(),
                        target_value_ptr.cast::<u8>(),
                        copy_bytes,
                    );
                }
                target_value_ptr
                    .cast::<u8>()
                    .add(copy_bytes)
                    .cast::<SqlWChar>()
                    .write_unaligned(0);
            }
        }
        // SAFETY: per the SQLGetData contract `strlen_or_ind_ptr` is null or
        // writable for one `SqlLen`.
        unsafe { write_if_some(strlen_or_ind_ptr, usable as SqlLen) };
    } else if transcode_utf16_to_utf8 {
        // Preserve split UTF-16 units/surrogates on input. The complete
        // Unicode chunk is then encoded to client bytes; overflow stays in
        // pending_bytes and is not encoded again on a continuation.
        {
            let Ok(mut ss) = stmt.inner.lock() else {
                return SQL_ERROR;
            };
            let Some(stream) = ss.active_plp.as_mut() else {
                return SQL_ERROR;
            };
            let ActivePlpStream {
                pending_byte,
                pending_high_surrogate,
                pending_bytes: pending_utf8,
                pending_loss_ranges,
                pending_narrow_source,
                ..
            } = stream;
            let pending_before = pending_utf8.len();
            let emit = transcode_utf16le_into_pending(
                &payload[..read],
                reached_end,
                pending_byte,
                pending_high_surrogate,
                pending_utf8,
                payload_capacity,
            );
            let emit = if text_output.encoding.is_utf8() {
                emit
            } else {
                // Old carry was drained before reading wire bytes. Only this
                // newly decoded, complete Unicode chunk is encoded here.
                match encode_plp_pending_with_loss(
                    pending_utf8,
                    pending_loss_ranges,
                    pending_narrow_source,
                    pending_before,
                    text_output.encoding,
                    payload_capacity,
                ) {
                    Ok(()) => {
                        stream.pending_bytes_encoding = text_output.encoding;
                        payload_capacity.min(stream.pending_bytes.len())
                    }
                    Err(diag) => {
                        post_diag(&mut ss, diag);
                        return SQL_ERROR;
                    }
                }
            };
            unsafe {
                copy_with_nul(
                    target_value_ptr as *mut u8,
                    buffer_length as usize,
                    &stream.pending_bytes[..emit],
                );
                write_if_some(
                    strlen_or_ind_ptr,
                    SqlLen::try_from(emit).unwrap_or(SqlLen::MAX),
                );
            }
            progress.code_page_loss |= stream.drain_pending_bytes(emit);
            // Forward progress, mirroring the widening branch's guard. The
            // extra read > 0 term is the UTF-16 difference: a chunk can be a
            // lone carried high surrogate (the #211 straddle), consuming wire
            // input while emitting nothing yet -- progress, not a stall.
            debug_assert!(
                emit > 0 || read > 0 || reached_end || payload_capacity == 0,
                "UTF-16 to UTF-8 transcode made no forward progress"
            );
        };
    } else if hex_stream {
        // Two characters per wire byte, so `max_read` already capped the read at
        // what the caller's buffer can hold and nothing is carried between calls.
        let hex = bytes_to_hex(&payload[..read]);
        unsafe {
            if target_type == SQL_C_WCHAR {
                let units: Vec<u16> = hex.encode_utf16().collect();
                copy_with_nul(
                    target_value_ptr as *mut SqlWChar,
                    buffer_length as usize / std::mem::size_of::<SqlWChar>(),
                    &units,
                );
            } else {
                let encoded = match text_output.encoding.encode(&hex) {
                    Ok(encoded) => encoded,
                    Err(diag) => {
                        if let Some(state) = retained_stmt_state.as_mut() {
                            post_diag(&mut **state, diag.into());
                        } else if let Ok(mut state) = stmt.inner.lock() {
                            post_diag(&mut state, diag.into());
                        }
                        return SQL_ERROR;
                    }
                };
                copy_with_nul(
                    target_value_ptr as *mut u8,
                    buffer_length as usize,
                    &encoded.bytes,
                );
            }
            // Overwritten with the remaining count if this chunk truncates.
            write_if_some(
                strlen_or_ind_ptr,
                (read as SqlLen).saturating_mul(hex_scale),
            );
        }
    } else if target_type == SQL_C_BINARY {
        // Binary payload lands directly in the caller's buffer without a terminator.
        debug_assert!(
            direct_wire_output || read == 0,
            "binary chunk read {read} bytes without a caller buffer to put them in"
        );
        unsafe {
            write_if_some(strlen_or_ind_ptr, read as SqlLen);
        }
    } else if transcode_narrow_to_utf8 {
        // The source decoder carries split wire characters. Only its newly
        // produced Unicode suffix is encoded, leaving existing client-byte
        // carry unchanged even when a caller buffer splits a DBCS character.
        {
            let Ok(mut ss) = stmt.inner.lock() else {
                return SQL_ERROR;
            };
            let Some(stream) = ss.active_plp.as_mut() else {
                return SQL_ERROR;
            };
            stream.ensure_narrow_decoder();
            let finished = stream.narrow_decoder_finished;
            let Some(held_partial) = stream
                .narrow_decoder
                .as_ref()
                .map(|decoder| !finished && narrow_decoder_has_partial_character(decoder))
            else {
                error!("SQLGetData: narrow PLP stream has no encoding to convert through");
                return SQL_ERROR;
            };
            let pending_before = stream.pending_bytes.len();
            let fit = narrow_source_fit(
                &payload[..read],
                payload_capacity.saturating_sub(pending_before),
                held_partial,
            );
            if fit < read {
                // Unconverted source stays on the stream so a target switch
                // still finds it raw.
                stream.restore_source_prefix(
                    &payload[fit..read],
                    total_read,
                    known_total,
                    reached_end,
                );
                total_read = total_read.saturating_sub(read - fit);
                read = fit;
                reached_end = false;
            }
            let ActivePlpStream {
                narrow_decoder,
                narrow_decoder_finished,
                pending_bytes: pending_utf8,
                pending_loss_ranges,
                pending_narrow_source,
                ..
            } = stream;
            let Some(decoder) = narrow_decoder.as_mut() else {
                return SQL_ERROR;
            };
            let emit = transcode_narrow_into_pending(
                decoder,
                narrow_decoder_finished,
                pending_utf8,
                &payload[..read],
                reached_end,
                payload_capacity,
            );
            decoded_output = pending_utf8.len() > pending_before;
            let emit = if text_output.encoding.is_utf8() {
                emit
            } else {
                match encode_plp_pending_with_loss(
                    pending_utf8,
                    pending_loss_ranges,
                    pending_narrow_source,
                    pending_before,
                    text_output.encoding,
                    payload_capacity,
                ) {
                    Ok(()) => {
                        stream.pending_bytes_encoding = text_output.encoding;
                        payload_capacity.min(stream.pending_bytes.len())
                    }
                    Err(diag) => {
                        post_diag(&mut ss, diag);
                        return SQL_ERROR;
                    }
                }
            };
            unsafe {
                copy_with_nul(
                    target_value_ptr as *mut u8,
                    buffer_length as usize,
                    &stream.pending_bytes[..emit],
                );
                write_if_some(
                    strlen_or_ind_ptr,
                    SqlLen::try_from(emit).unwrap_or(SqlLen::MAX),
                );
            }
            progress.code_page_loss |= stream.drain_pending_bytes(emit);
            // Same forward-progress guard as the widening branch: consuming wire
            // while emitting nothing is progress (the decoder is holding a
            // partial sequence); doing neither is a stalled stream.
            debug_assert!(
                emit > 0 || read > 0 || reached_end || payload_capacity == 0,
                "narrow to UTF-8 transcode made no forward progress"
            );
        }
    } else {
        // SQL_C_CHAR delivery of a text PLP column whose wire bytes are already
        // in the client encoding, copied verbatim. `SingleByteText` reaches here
        // only when its collation is UTF-8, its code page is the client's
        // (`narrow_plp_copies_verbatim`), or it did not resolve, where there is
        // nothing to decode through; anything else took the transcode branch
        // above. The two arms are kept separate so the distinction stays
        // recorded: `json` (`Utf8Text`) carries no collation at all and must
        // never be folded into the conversion logic: it has no collation, but
        // still needs transcoding when the client encoding is not UTF-8.
        let copy_verbatim = || unsafe {
            if direct_wire_output {
                target_value_ptr.cast::<u8>().add(read).write_unaligned(0);
            } else {
                copy_with_nul(
                    target_value_ptr as *mut u8,
                    buffer_length as usize,
                    &payload[..read],
                );
            }
            write_if_some(strlen_or_ind_ptr, read as SqlLen);
        };
        match plp_encoding {
            // varchar(max)/char/text under a UTF-8 collation, or one whose code
            // page is the client's -- already in the client encoding.
            Some(PlpEncoding::SingleByteText) => copy_verbatim(),
            // json — UTF-8 on the wire with no collation; this branch is reached
            // only when the client encoding also permits verbatim delivery.
            Some(PlpEncoding::Utf8Text) => copy_verbatim(),
            // Utf16Text/Binary/None never reach this branch: the compatibility
            // gate rejects them or an earlier arm handles them. Assert the
            // invariant in debug/tests; fall back to a verbatim copy in release
            // rather than panicking across the FFI boundary (which would be UB).
            other => {
                debug_assert!(
                    false,
                    "SQL_C_CHAR PLP delivery reached with unexpected encoding {other:?}"
                );
                copy_verbatim();
            }
        }
    }

    let mut stmt_state = match retained_stmt_state {
        Some(state) => state,
        None => {
            let Ok(state) = stmt.inner.lock() else {
                error!("SQLGetData: stmt mutex poisoned while finalizing PLP stream read");
                return SQL_ERROR;
            };
            state
        }
    };

    let chunk_written = usize::try_from(chunk_indicator).unwrap_or(usize::MAX);
    progress.written = progress
        .written
        .saturating_add(prefix_bytes.saturating_add(chunk_written));
    progress.wire_read = progress.wire_read.saturating_add(read);
    if !reached_end
        && read > 0
        && let Some(stream) = stmt_state.active_plp.as_mut()
    {
        let mut source_prefix = [0; 2];
        let mut source_prefix_len = 0;
        if completing_surrogate
            && stream.pending_byte.is_none()
            && let Some(high) = stream.pending_high_surrogate.take()
        {
            // The old high surrogate became U+FFFD; this one starts a new
            // character. Leave it raw for the next read, not in decoder state.
            source_prefix = high.to_le_bytes();
            source_prefix_len = 2;
        } else if completing_narrow
            && decoded_output
            && stream
                .narrow_decoder
                .as_ref()
                .is_some_and(narrow_decoder_has_partial_character)
        {
            // Completion reads one byte. Output plus a non-neutral decoder
            // means that byte started a new character after malformed input.
            let Some(&byte) = payload.first() else {
                error!("SQLGetData: narrow character completion has no source byte");
                return SQL_ERROR;
            };
            source_prefix[0] = byte;
            source_prefix_len = 1;
            stream.narrow_decoder = None;
        }
        if source_prefix_len > 0 {
            stream.restore_source_prefix(
                &source_prefix[..source_prefix_len],
                total_read,
                known_total,
                reached_end,
            );
            total_read = total_read.saturating_sub(source_prefix_len);
            progress.wire_read = progress.wire_read.saturating_sub(source_prefix_len);
        }
        progress.retry_bytes = if transcode_utf16_to_utf8 {
            progress.completing_surrogate = stream.pending_high_surrogate.is_some();
            if stream.pending_byte.is_some() {
                1
            } else if stream.pending_high_surrogate.is_some() {
                2
            } else {
                0
            }
        } else if (widen_narrow_to_utf16 || transcode_narrow_to_utf8)
            && stream
                .narrow_decoder
                .as_ref()
                .is_some_and(narrow_decoder_has_partial_character)
        {
            progress.completing_narrow = true;
            1
        } else {
            0
        };
        if progress.retry_bytes == 0
            && (widen_narrow_to_utf16 || transcode_utf16_to_utf8 || transcode_narrow_to_utf8)
            && stream.pending_units.is_empty()
            && stream.pending_bytes.is_empty()
        {
            // Multibyte input can leave output slots unused by the conservative
            // wire budget. Refill only those slots before reporting truncation.
            progress.retry_bytes =
                max_read_for(payload_capacity.saturating_sub(chunk_written), 0, 0);
        }
        if progress.retry_bytes > 0 {
            return SQL_SUCCESS_WITH_INFO;
        }
    }

    // The wire being exhausted is not the same as the value being delivered:
    // converted output can remain after the caller's buffer fills.
    let converted_data_still_held = stmt_state
        .active_plp
        .as_ref()
        .is_some_and(|s| !s.pending_units.is_empty() || !s.pending_bytes.is_empty());

    if reached_end
        && (target_type == SQL_C_BINARY || !converted_data_still_held)
        && !prefix_fills_buffer
    {
        // SAFETY: the application indicator is null or writable for one SqlLen.
        unsafe {
            write_if_some(
                application_indicator,
                SqlLen::try_from(progress.written).unwrap_or(SqlLen::MAX),
            );
        }
        if let Some(mut stream) = stmt_state.active_plp.take() {
            let buffer = stream.take_prefetch_buffer();
            if buffer.capacity() > stmt_state.plp_prefetch_scratch.capacity() {
                stmt_state.plp_prefetch_scratch = buffer;
            }
        }
        return finish_get_data(stmt, statement_handle, stmt_state, col_index, SQL_SUCCESS);
    }

    // active_plp already holds this column's stream state; leave it in place so
    // the next SQLGetData call continues from where this one stopped.
    //
    // StrLen_or_Ind reports the bytes still available *before* this call's copy,
    // matching the reference msodbcsql driver: for a known-length PLP value the
    // server sends the total up front, so each truncated chunk reports a concrete
    // decreasing remaining count rather than SQL_NO_TOTAL. Count all internal
    // reads together: the remaining-before-this-call count is
    // `known_total - (total_read - progress.wire_read)`.
    //
    // Two cases still report SQL_NO_TOTAL, and both match msodbcsql:
    //   * unknown-length (streamed) PLP, where `known_total` is None; and
    //   * the nvarchar->SQL_C_CHAR transcode path, where delivered UTF-8 bytes do
    //     not equal wire UTF-16 bytes, so the wire-byte remaining count would be
    //     the wrong unit. msodbcsql behaves identically here: its GetColData
    //     length logic (sqlcdata.h) deliberately reports SQL_NO_TOTAL whenever the
    //     source and destination C types differ in encoding (SQL_C_WCHAR<->
    //     SQL_C_CHAR), because "we can't know the full size of the converted data
    //     value until we have converted all of it ... as per spec." Its own tests
    //     assert this (RegressionsODBC nvarchar->SQL_C_TCHAR under an ANSI client,
    //     and SQLVariantODBC's "Mplat driver conversion to UTF8 results in
    //     SQL_NO_TOTAL").
    //
    // The varchar->SQL_C_WCHAR widening falls under the same rule and for the
    // same reason: delivered UTF-16 code units are not wire bytes, so it reports
    // SQL_NO_TOTAL too.
    //
    // CHAR->CHAR estimates unread wire bytes 1:1, but counts already converted
    // bytes in their output encoding, including carry drained after a switch.
    // Replayed source prefixes have already been removed from total_read.
    //
    // WCHAR on a UTF-16 source follows msodbcsql's !fConvNeeded branch in
    // InternalGetColData: truncation reports only the wire length, even when
    // carry remains. Retail 18.6.2.1 reports 01004 + indicator 0 for a WCHAR
    // probe after CHAR exhausts the wire; a buffer with payload room drains it.
    // Binary also omits carry, but bypasses its delivery altogether.
    let held_converted_bytes = if target_type == SQL_C_CHAR {
        progress.carry_before as u64
    } else {
        0
    };
    let remaining_indicator = if transcode_utf16_to_utf8 || widen_narrow_to_utf16 {
        SQL_NO_TOTAL
    } else if transcode_narrow_to_utf8 {
        let pending = stmt_state.active_plp.as_ref().map_or(0, |s| {
            s.pending_bytes
                .len()
                .saturating_add(s.pending_units.len().saturating_mul(2))
        });
        converted_narrow_indicator(
            known_total,
            total_read,
            progress.written.saturating_add(pending),
        )
    } else if let Some(total) = known_total {
        let consumed_before = total_read.saturating_sub(progress.wire_read) as u64;
        let wire_remaining = total.saturating_sub(consumed_before);
        SqlLen::try_from(wire_remaining.saturating_add(held_converted_bytes))
            .unwrap_or(SqlLen::MAX)
            .saturating_mul(hex_scale)
    } else {
        SQL_NO_TOTAL
    };
    unsafe { write_if_some(application_indicator, remaining_indicator) };
    post_diag(&mut stmt_state, WARN_STRING_TRUNCATION);
    if progress.code_page_loss && text_output.warn_on_loss {
        post_diag(&mut stmt_state, WARN_CODE_PAGE_CONVERSION_LOSS);
    }

    SQL_SUCCESS_WITH_INFO
}

/// Reads the next PLP bytes for `statement_handle` from the connection into
/// `payload`, filling the stream's read-ahead when the output is wire-shaped.
///
/// The outer `Err` is the return code after a diagnostic was posted; the inner
/// result is the TDS read outcome.
fn read_plp_wire(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    payload: &mut ReadBuf<'_>,
    read_ahead: bool,
) -> Result<TdsResult<PlpChunk>, SqlReturn> {
    #[cfg(test)]
    tests::PLP_WIRE_READS.with(|reads| reads.set(reads.get() + 1));
    let dbc = stmt.parent_dbc();
    let mut dbc_state = match dbc.inner.lock() {
        Ok(state) => state,
        Err(_) => {
            error!("SQLGetData: dbc mutex poisoned while reading PLP stream");
            return Err(SQL_ERROR);
        }
    };
    let owner = WireOwner::Statement(statement_handle);
    let buffered_read = match dbc_state
        .wire
        .parked_client_mut(owner, ClaimPolicy::IdleOrOwn)
    {
        Ok(client) => client.try_read_active_plp_chunk_into(payload),
        Err(claim_error) => {
            post_claim_error(dbc_state, stmt, claim_error);
            return Err(SQL_ERROR);
        }
    };
    dbc_state.wire.reserve(statement_handle);
    Ok(match buffered_read {
        Ok(CursorPoll::Ready(chunk)) => {
            drop(dbc_state);
            Ok(chunk)
        }
        Err(error) => {
            drop(dbc_state);
            Err(error)
        }
        Ok(CursorPoll::Pending) => {
            let mut client = match dbc_state.wire.claim(owner, ClaimPolicy::IdleOrOwn) {
                Ok(lease) => lease,
                Err(claim_error) => {
                    post_claim_error(dbc_state, stmt, claim_error);
                    return Err(SQL_ERROR);
                }
            };
            drop(dbc_state);
            let mut prefetch_scratch = {
                let Ok(mut stmt_state) = stmt.inner.lock() else {
                    error!("SQLGetData: stmt mutex poisoned while taking PLP prefetch buffer");
                    return Err(SQL_ERROR);
                };
                std::mem::take(&mut stmt_state.plp_prefetch_scratch)
            };
            let result = dbc.runtime.block_on(async {
                let chunk = client.read_active_plp_chunk_into(payload).await?;
                let remaining = chunk
                    .known_total
                    .and_then(|total| total.checked_sub(chunk.total_read as u64))
                    .and_then(|bytes| usize::try_from(bytes).ok());
                let prefetch_len = remaining.filter(|remaining| {
                    read_ahead
                        && *remaining > 0
                        && *remaining <= MAX_PLP_PREFETCH_BYTES
                        && !chunk.reached_end
                });
                let Some(prefetch_len) = prefetch_len else {
                    return Ok((chunk, None, Some(prefetch_scratch), None));
                };

                prefetch_scratch.resize(prefetch_len, 0);
                match client.read_active_plp_chunk(&mut prefetch_scratch).await {
                    Ok(tail) => {
                        let carry = (prefetch_scratch, tail, chunk.total_read);
                        Ok((chunk, Some(carry), None, None))
                    }
                    Err(error @ mssql_tds::error::Error::OperationCancelledError(_)) => Err(error),
                    Err(error) => Ok((chunk, None, Some(prefetch_scratch), Some(error))),
                }
            });
            if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                return Err(SQL_ERROR);
            }
            match result {
                Ok((chunk, carry, unused_scratch, prefetch_error)) => {
                    let Ok(mut stmt_state) = stmt.inner.lock() else {
                        error!("SQLGetData: stmt mutex poisoned while saving PLP prefetch buffer");
                        return Err(SQL_ERROR);
                    };
                    if let Some((bytes, tail, total_read_before)) = carry {
                        let Some(stream) = stmt_state.active_plp.as_mut() else {
                            error!("SQLGetData: PLP stream vanished while saving prefetched bytes");
                            return Err(SQL_ERROR);
                        };
                        stream.set_prefetched_wire(
                            bytes,
                            tail.read,
                            total_read_before,
                            tail.known_total,
                            tail.reached_end,
                        );
                    } else if let Some(buffer) = unused_scratch {
                        stmt_state.plp_prefetch_scratch = buffer;
                    }
                    if let Some(error) = prefetch_error {
                        let Some(stream) = stmt_state.active_plp.as_mut() else {
                            error!("SQLGetData: PLP stream vanished while saving prefetch error");
                            return Err(SQL_ERROR);
                        };
                        stream.set_prefetch_error(error);
                    }
                    Ok(chunk)
                }
                Err(error) => Err(error),
            }
        }
    })
}

fn narrow_decoder_has_partial_character(decoder: &ResolvedDecoder) -> bool {
    decoder.has_pending_narrow_character()
}

fn encode_plp_pending_with_loss(
    pending: &mut Vec<u8>,
    loss_ranges: &mut Vec<std::ops::Range<usize>>,
    source: &mut Option<(Vec<u8>, usize)>,
    start: usize,
    encoding: ClientEncoding,
    payload_capacity: usize,
) -> Result<(), DiagMsg> {
    let text = std::str::from_utf8(&pending[start..]).map_err(|_| ERR_INVALID_CHARACTER_VALUE)?;
    let encoded = encoding.encode(text)?;
    if encoded.had_loss {
        let mut offset = start;
        let mut scalar = [0; 4];
        for ch in text.chars() {
            let character = encoding.encode(ch.encode_utf8(&mut scalar))?;
            let end = offset.saturating_add(character.bytes.len());
            if character.had_loss {
                if let Some(previous) = loss_ranges.last_mut().filter(|range| range.end == offset) {
                    previous.end = end;
                } else {
                    loss_ranges
                        .try_reserve(1)
                        .map_err(|_| ERR_MEMORY_ALLOCATION)?;
                    loss_ranges.push(offset..end);
                }
            }
            offset = end;
        }
    }
    if let std::borrow::Cow::Owned(bytes) = encoded.bytes {
        if start == 0 {
            let retain_source = bytes.len() > payload_capacity;
            let original = std::mem::replace(pending, bytes);
            *source = retain_source.then_some((original, 0));
        } else {
            pending.truncate(start);
            pending.extend_from_slice(&bytes);
        }
    }
    Ok(())
}

/// Converted bytes include both emitted output and decoded bytes withheld by
/// truncation. `total_read` must precede any discard-only drain of the wire.
/// Bound delivery also excludes any unconverted source abandoned in its decoder.
pub(crate) fn converted_narrow_indicator(
    known_total: Option<u64>,
    total_read: usize,
    converted_bytes: usize,
) -> SqlLen {
    known_total.map_or(SQL_NO_TOTAL, |total| {
        let remaining = total.saturating_sub(u64::try_from(total_read).unwrap_or(u64::MAX));
        let converted = u64::try_from(converted_bytes).unwrap_or(u64::MAX);
        SqlLen::try_from(remaining.saturating_add(converted)).unwrap_or(SqlLen::MAX)
    })
}

fn reserve_typed_plp_bytes(bytes: &mut Vec<u8>, additional: usize) -> Result<(), DiagMsg> {
    #[cfg(test)]
    let additional = tests::typed_plp_reserve_size(additional);
    bytes
        .try_reserve(additional)
        .map_err(|_| ERR_MEMORY_ALLOCATION)
}

fn append_typed_plp_text(
    stream: &mut ActivePlpStream,
    payload: &[u8],
    reached_end: bool,
    bytes: &mut Vec<u8>,
) -> Result<(), DiagMsg> {
    if stream.pending_bytes_utf16 {
        // An odd carry starts with the high byte of a unit whose low byte
        // was already delivered. Do not pair it with the next code unit.
        let partial_unit = stream.pending_bytes.len() % 2;
        if partial_unit != 0 {
            reserve_typed_plp_bytes(bytes, char::REPLACEMENT_CHARACTER.len_utf8())?;
            bytes.extend_from_slice(
                char::REPLACEMENT_CHARACTER
                    .encode_utf8(&mut [0; 4])
                    .as_bytes(),
            );
        }
        append_typed_utf16(
            &stream.pending_bytes[partial_unit..],
            true,
            &mut None,
            &mut None,
            bytes,
        )?;
    } else if !stream.pending_bytes_encoding.is_utf8() {
        let skip = if let Some((source, delivered)) = stream.pending_narrow_source.as_ref() {
            let text = std::str::from_utf8(source).map_err(|_| ERR_INVALID_CHARACTER_VALUE)?;
            let offset = stream
                .pending_bytes_encoding
                .utf8_offset_for_client_bytes(text, *delivered)?;
            stream
                .pending_bytes_encoding
                .encode(&text[..offset])?
                .bytes
                .len()
                .saturating_sub(*delivered)
                .min(stream.pending_bytes.len())
        } else {
            0
        };
        let text = stream
            .pending_bytes_encoding
            .decode(&stream.pending_bytes[skip..])?;
        reserve_typed_plp_bytes(bytes, text.len())?;
        bytes.extend_from_slice(text.as_bytes());
    } else {
        reserve_typed_plp_bytes(bytes, stream.pending_bytes.len())?;
        bytes.extend_from_slice(&stream.pending_bytes);
    }
    stream.pending_bytes.clear();
    stream.pending_loss_ranges.clear();
    stream.pending_narrow_source = None;
    stream.pending_bytes_utf16 = false;
    stream.pending_bytes_encoding = ClientEncoding::UTF8;
    if !stream.pending_units.is_empty() {
        let bound = stream
            .pending_units
            .len()
            .checked_mul(3)
            .ok_or(ERR_MEMORY_ALLOCATION)?;
        reserve_typed_plp_bytes(bytes, bound)?;
        for ch in char::decode_utf16(stream.pending_units.iter().copied()) {
            bytes.extend_from_slice(
                ch.unwrap_or(char::REPLACEMENT_CHARACTER)
                    .encode_utf8(&mut [0; 4])
                    .as_bytes(),
            );
        }
        stream.pending_units.clear();
    }
    match stream.encoding {
        PlpEncoding::Utf16Text => {
            append_typed_utf16(
                payload,
                reached_end,
                &mut stream.pending_byte,
                &mut stream.pending_high_surrogate,
                bytes,
            )?;
        }
        PlpEncoding::SingleByteText | PlpEncoding::Utf8Text => {
            if stream.narrow_decoder.is_none() {
                #[cfg(test)]
                if tests::typed_plp_decoder_allocation_fails() {
                    return Err(ERR_MEMORY_ALLOCATION);
                }
                stream.narrow_decoder = Some(
                    stream
                        .narrow_encoding
                        .ok_or(ERR_INTERNAL_CONVERSION)?
                        .try_new_decoder_without_bom_handling()
                        .ok_or(ERR_MEMORY_ALLOCATION)?,
                );
                stream.narrow_decoder_finished = false;
            }
            if stream.narrow_decoder_finished {
                return if payload.is_empty() && reached_end {
                    Ok(())
                } else {
                    Err(ERR_INTERNAL_CONVERSION)
                };
            }
            let decoder = stream
                .narrow_decoder
                .as_mut()
                .ok_or(ERR_INTERNAL_CONVERSION)?;
            let bound = decoder
                .max_utf8_buffer_length(payload.len())
                .ok_or(ERR_MEMORY_ALLOCATION)?;
            reserve_typed_plp_bytes(bytes, bound)?;
            let base = bytes.len();
            bytes.resize(base + bound, 0);
            let (result, consumed, written, _) =
                decoder.decode_to_utf8(payload, &mut bytes[base..], reached_end);
            bytes.truncate(base + written);
            if result != encoding_rs::CoderResult::InputEmpty || consumed != payload.len() {
                return Err(ERR_INTERNAL_CONVERSION);
            }
            // Unlike the character helpers, typed decoding flushes empty final
            // input too; the guard above prevents finalizing that decoder twice.
            stream.narrow_decoder_finished = reached_end;
        }
        PlpEncoding::Binary => return Err(ERR_INTERNAL_CONVERSION),
    }
    Ok(())
}

fn append_typed_utf16(
    payload: &[u8],
    reached_end: bool,
    pending_byte: &mut Option<u8>,
    pending_high: &mut Option<u16>,
    output: &mut Vec<u8>,
) -> Result<(), DiagMsg> {
    let bound = payload
        .len()
        .checked_add(2)
        .and_then(|len| len.checked_mul(3))
        .ok_or(ERR_MEMORY_ALLOCATION)?;
    reserve_typed_plp_bytes(output, bound)?;
    let mut emit = |ch: char| {
        output.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
    };
    for &byte in payload {
        let Some(low) = pending_byte.take() else {
            *pending_byte = Some(byte);
            continue;
        };
        let unit = u16::from_le_bytes([low, byte]);
        if let Some(high) = pending_high.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar =
                    0x10000 + ((u32::from(high) - 0xd800) << 10) + u32::from(unit) - 0xdc00;
                emit(char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER));
                continue;
            }
            emit(char::REPLACEMENT_CHARACTER);
        }
        if is_high_surrogate(unit) {
            *pending_high = Some(unit);
        } else {
            emit(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }
    if reached_end {
        if pending_high.take().is_some() {
            emit(char::REPLACEMENT_CHARACTER);
        }
        if pending_byte.take().is_some() {
            emit(char::REPLACEMENT_CHARACTER);
        }
    }
    Ok(())
}

/// Decodes one chunk of narrow PLP wire bytes to UTF-16 for `SQL_C_WCHAR`
/// delivery, accumulating into `pending`, and returns how many code units the
/// caller's buffer can take.
///
/// The caller emits `pending[..n]` and drains it. Keeping the emit out of here
/// leaves this a pure decode-and-accumulate step over the two pieces of stream
/// state, so the chunk-boundary rules can be tested without a live wire.
///
/// `decoder` carries a character split across a chunk boundary; `pending`
/// carries code units the caller's buffer had no room for. Both are needed:
/// the wire and the caller advance at rates that are unrelated when the
/// encoding is variable-width.
/// `decoder_finalized` is caller-owned state that must live with `decoder`; it
/// is set once when `reached_end` first arrives and must not be reset.
pub(crate) fn widen_into_pending(
    decoder: &mut ResolvedDecoder,
    decoder_finalized: &mut bool,
    pending: &mut Vec<u16>,
    payload: &[u8],
    reached_end: bool,
    out_units: usize,
) -> usize {
    // Decode onto the tail of `pending` rather than into the caller's buffer.
    // The decoder is asked for its own worst-case bound, so the output slice
    // cannot be short and `OutputFull` cannot arise -- which matters because
    // the consumed-byte count is discarded below, so a short slice would drop
    // wire bytes silently. `max_utf16_buffer_length` also accounts for a
    // partial sequence already held by the decoder, which a fixed constant
    // could not. `None` means the length would overflow `usize`, unreachable
    // here since the read is bounded by the caller's buffer.
    //
    // Decoding into `pending` rather than the caller's buffer is deliberate
    // beyond avoiding a per-call allocation: a decoder that hits `OutputFull`
    // can return having consumed nothing (`encoding_rs::GBK` does exactly that
    // with one unit of room), and the caller's buffer may legitimately be that
    // small.
    //
    // `reached_end` flushes any half-formed sequence to U+FFFD. It can arrive
    // with no payload, so finalization is tracked separately from pending
    // output: later calls may still need to drain decoded units without using
    // the decoder again.
    if !*decoder_finalized && (!payload.is_empty() || reached_end) {
        let base = pending.len();
        let headroom = decoder
            .max_utf16_buffer_length(payload.len())
            .unwrap_or_else(|| payload.len().saturating_add(2));
        pending.resize(base + headroom, 0);
        let (result, _, written, _) =
            decoder.decode_to_utf16(payload, &mut pending[base..], reached_end);
        debug_assert_eq!(
            result,
            encoding_rs::CoderResult::InputEmpty,
            "widening output slice was too short, so input bytes were dropped"
        );
        pending.truncate(base + written);
        *decoder_finalized = reached_end;
    } else if *decoder_finalized {
        debug_assert!(
            payload.is_empty() && reached_end,
            "widening decoder used after finalization: expected a drain-only call"
        );
    }
    out_units.min(pending.len())
}

/// Picks how many narrow wire bytes to read for the UTF-8 room still free.
///
/// A single wire byte can decode to three UTF-8 bytes — CP1252 0x80 is U+20AC —
/// and a DBCS lead/trail pair is two bytes in for at most three out, so `room /
/// 3` is the ratio that does not overshoot within a single chunk. It is not an
/// absolute bound: `encoding_rs::GBK` decodes gb18030, so a 4-byte sequence
/// whose first three bytes are already carried emits 4 UTF-8 bytes from the one
/// byte fed on the next call. Overshoot is harmless — it lands in `pending_utf8`
/// like any other surplus — so the ratio only has to be right often enough to
/// keep the carry small.
///
/// Never below one byte, so a buffer with any payload room still consumes wire
/// rather than stalling.
fn narrow_max_read(payload_capacity: usize, pending_utf8_len: usize) -> usize {
    let remaining = payload_capacity.saturating_sub(pending_utf8_len);
    if remaining == 0 {
        0
    } else {
        (remaining / 3).max(1)
    }
}

/// How many of `source`'s narrow bytes to decode into `room` UTF-8 bytes.
///
/// A leading ASCII run decodes one byte to one byte, so it is taken whole; the
/// rest gets the worst-case budget of [`narrow_max_read`]. A decoder already
/// holding part of a character may expand its first byte, so it gets only the
/// worst-case budget. Never below one byte of non-empty input, so a call always
/// makes progress.
fn narrow_source_fit(source: &[u8], room: usize, held_partial: bool) -> usize {
    let ascii = if held_partial {
        0
    } else {
        encoding_rs::Encoding::ascii_valid_up_to(source).min(room)
    };
    let fit = ascii + narrow_max_read(room - ascii, 0);
    fit.max(1).min(source.len())
}

/// Decodes one chunk of narrow PLP wire bytes to UTF-8 for `SQL_C_CHAR`
/// delivery, accumulating into `pending`, and returns how many bytes the
/// caller's buffer can take.
///
/// The UTF-8 counterpart of [`widen_into_pending`], and split the same way: the
/// caller emits `pending[..n]` and drains it, leaving this a pure
/// decode-and-accumulate step that can be tested without a live wire.
///
/// `decoder` carries a character split across a chunk boundary; `pending`
/// carries bytes the caller's buffer had no room for. Both are needed: the wire
/// and the caller advance at unrelated rates once the encoding is
/// variable-width on either side.
/// `decoder_finalized` is caller-owned state that must live with `decoder`; it
/// is set once when `reached_end` first arrives and must not be reset.
pub(crate) fn transcode_narrow_into_pending(
    decoder: &mut ResolvedDecoder,
    decoder_finalized: &mut bool,
    pending: &mut Vec<u8>,
    payload: &[u8],
    reached_end: bool,
    out_bytes: usize,
) -> usize {
    // `reached_end` can arrive with no payload. Finalize exactly once so an
    // incomplete source character becomes U+FFFD, then let later calls drain
    // pending output without reusing the decoder.
    if !*decoder_finalized && (!payload.is_empty() || reached_end) {
        decode_narrow_into_pending(decoder, pending, payload, reached_end);
        *decoder_finalized = reached_end;
    } else if *decoder_finalized {
        debug_assert!(
            payload.is_empty() && reached_end,
            "narrow decoder used after finalization: expected a drain-only call"
        );
    }
    // A character may be split across two SQLGetData calls at the byte level,
    // exactly as the UTF-16 transcode does it: the application concatenates the
    // chunks, so a boundary anywhere in the byte stream is lossless.
    out_bytes.min(pending.len())
}

/// Appends all decoded output, finalizing the decoder when `last` is true.
/// The caller must not reuse a finalized decoder, even for an empty input.
pub(crate) fn decode_narrow_into_pending(
    decoder: &mut ResolvedDecoder,
    pending: &mut Vec<u8>,
    payload: &[u8],
    last: bool,
) {
    let base = pending.len();
    // The decoder's bound includes held source bytes; a fixed expansion ratio
    // alone can leave too little room when a chunk completes a partial character.
    let headroom = decoder
        .max_utf8_buffer_length(payload.len())
        .unwrap_or_else(|| payload.len().saturating_mul(3).saturating_add(3));
    pending.resize(base + headroom, 0);
    let (result, read, written, _) = decoder.decode_to_utf8(payload, &mut pending[base..], last);
    debug_assert_eq!(result, encoding_rs::CoderResult::InputEmpty);
    debug_assert_eq!(read, payload.len());
    pending.truncate(base + written);
}

/// Picks how many UTF-16LE wire bytes to read for the UTF-8 room still free.
///
/// Two wire bytes make one UTF-16 code unit, and a Basic Multilingual Plane
/// code unit is at most three UTF-8 bytes, so `room / 3` code units (floored,
/// two wire bytes each) is the most whose output still fits -- which keeps whole
/// characters inside a single returned buffer instead of splitting one across
/// calls. Never below one code unit; the streaming loop reads again if that
/// unit is a high surrogate, without over-reading a second unrelated character.
///
/// `pending_utf8` still absorbs the two shapes that overshoot the room anyway: a
/// surrogate pair is four UTF-8 bytes, one past the three the `/ 3` floor budgets
/// per unit, and a single code unit can exceed a one-byte payload slot.
fn utf16le_max_read(payload_capacity: usize, pending_utf8_len: usize) -> usize {
    let remaining = payload_capacity.saturating_sub(pending_utf8_len);
    if remaining == 0 {
        0
    } else {
        (remaining / 3).saturating_mul(2).max(2)
    }
}

/// Appends one transcoded UTF-16LE chunk and returns the UTF-8 prefix that fits.
fn transcode_utf16le_into_pending(
    new_bytes: &[u8],
    reached_end: bool,
    pending_byte: &mut Option<u8>,
    pending_high_surrogate: &mut Option<u16>,
    pending_utf8: &mut Vec<u8>,
    out_bytes: usize,
) -> usize {
    let utf8 = utf16le_chunk_to_utf8(new_bytes, reached_end, pending_byte, pending_high_surrogate);
    pending_utf8.extend_from_slice(utf8.as_bytes());
    out_bytes.min(pending_utf8.len())
}

/// Transcodes a chunk of UTF-16LE PLP wire bytes to UTF-8 for SQL_C_CHAR
/// delivery. A trailing odd byte (half a code unit) and an unpaired high
/// surrogate are carried in `pending_byte` / `pending_high_surrogate` so that
/// neither a split code unit nor a split surrogate pair corrupts the output.
/// At end-of-stream any carried half is genuinely malformed and becomes U+FFFD.
pub(crate) fn utf16le_chunk_to_utf8(
    new_bytes: &[u8],
    reached_end: bool,
    pending_byte: &mut Option<u8>,
    pending_high_surrogate: &mut Option<u16>,
) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(new_bytes.len() + 1);
    if let Some(b) = pending_byte.take() {
        bytes.push(b);
    }
    bytes.extend_from_slice(new_bytes);

    // Hold back a trailing odd byte; it is the low half of a code unit whose
    // high half arrives in the next chunk.
    let even = bytes.len() & !1;
    if even != bytes.len() {
        *pending_byte = Some(bytes[even]);
    }

    let mut units: Vec<u16> = Vec::with_capacity(even / 2 + 1);
    if let Some(high) = pending_high_surrogate.take() {
        units.push(high);
    }
    for pair in bytes[..even].as_chunks::<2>().0 {
        units.push(u16::from_le_bytes(*pair));
    }

    // Hold back a trailing lone high surrogate so it can pair with the low
    // surrogate arriving next chunk rather than decode to U+FFFD now.
    if !reached_end
        && let Some(&last) = units.last()
        && is_high_surrogate(last)
    {
        *pending_high_surrogate = Some(last);
        units.pop();
    }

    let mut out = String::with_capacity(units.len());
    for r in char::decode_utf16(units.iter().copied()) {
        out.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    if reached_end {
        let leftover = pending_byte.take().is_some() | pending_high_surrogate.take().is_some();
        if leftover {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    out
}

fn write_string_result<T: Copy + Default>(
    stmt_state: &mut crate::handles::stmt::StmtState,
    src: &[T],
    target_value_ptr: *mut T,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    let byte_len = std::mem::size_of_val(src) as SqlLen;
    unsafe { write_if_some(strlen_or_ind_ptr, byte_len) };
    let truncated = unsafe { copy_with_nul(target_value_ptr, buf_elements, src) };
    if truncated {
        post_diag(stmt_state, WARN_STRING_TRUNCATION);
        SQL_SUCCESS_WITH_INFO
    } else {
        SQL_SUCCESS
    }
}

/// Why a column value could not be rendered as text.
// Shared with the bound fetch path in `fetch_scroll`.
pub(crate) enum TextError {
    /// No text rendering is defined for this column type.
    Unsupported,
    /// The server payload could not be decoded (bad UTF-8/UTF-16 or a truncated
    /// UTF-16 code unit).
    Malformed,
}

/// `true` for the C targets served by the shared conversion core in one call.
/// Raw bytes a value delivers for `SQL_C_BINARY`, or `None` when this driver
/// has no byte form for it.
///
/// Only the byte-shaped kinds are answered: these are the columns whose
/// `SQL_C_BINARY` form is the payload itself, so there is nothing to decide.
/// msodbcsql additionally converts the fixed-width kinds, and does so
/// inconsistently -- `int` and `money` deliver their wire bytes, `date` and
/// `datetime2` deliver the ODBC C *struct* (6 and 16 bytes), and `decimal` is
/// refused outright with 22003. Guessing that per-type table is how a
/// conversion silently goes wrong, so those keep returning `HYC00` until each
/// is measured (AB#47239 follow-up).
pub(crate) fn column_value_to_bytes(value: &ColumnValues) -> Option<&[u8]> {
    match value {
        ColumnValues::Bytes(b) => Some(b),
        // The wire bytes, which is what msodbcsql delivers here: UTF-16LE for
        // the wide types and codepage bytes for the narrow ones.
        ColumnValues::String(s) => Some(&s.bytes),
        ColumnValues::Xml(x) => Some(&x.bytes),
        ColumnValues::Json(j) => Some(&j.bytes),
        _ => None,
    }
}

fn captured_column_bytes(stmt_state: &StmtState, col_index: usize) -> Option<&[u8]> {
    if let Some(wire) = stmt_state
        .captured_plp_wire
        .as_ref()
        .filter(|wire| wire.column == col_index)
    {
        return Some(&wire.bytes);
    }
    stmt_state
        .last_captured
        .as_ref()
        .filter(|(column, _)| *column == col_index)
        .and_then(|(_, value)| column_value_to_bytes(value))
}

fn captured_binary_offset(stmt_state: &StmtState, col_index: usize) -> usize {
    if let Some(wire) = stmt_state
        .captured_plp_wire
        .as_ref()
        .filter(|wire| wire.column == col_index)
    {
        return wire.offset;
    }
    stmt_state
        .partial_text_offset
        .filter(|(column, _)| *column == col_index)
        .map_or(0, |(_, offset)| offset)
}

/// Byte count a value would occupy in its `SQL_C_BINARY` form, for the length
/// probe. `SQL_NO_TOTAL` where the binary encoding is not fixed by the value
/// alone, so there is no length to promise for those; `column_value_to_bytes`
/// refuses the same kinds at delivery time.
fn binary_length(value: &ColumnValues) -> SqlLen {
    let len = match value {
        ColumnValues::Bytes(b) => b.len(),
        ColumnValues::String(s) => s.bytes.len(),
        ColumnValues::Xml(x) => x.bytes.len(),
        ColumnValues::Json(j) => j.bytes.len(),
        ColumnValues::Bit(_) | ColumnValues::TinyInt(_) => 1,
        ColumnValues::SmallInt(_) => 2,
        ColumnValues::Int(_) | ColumnValues::Real(_) | ColumnValues::SmallMoney(_) => 4,
        ColumnValues::BigInt(_) | ColumnValues::Float(_) | ColumnValues::Money(_) => 8,
        ColumnValues::Uuid(_) => 16,
        _ => return SQL_NO_TOTAL,
    };
    SqlLen::try_from(len).unwrap_or(SqlLen::MAX)
}

fn remaining_binary_length(value: &ColumnValues, offset: usize) -> SqlLen {
    let length = binary_length(value);
    if length == SQL_NO_TOTAL || column_value_to_bytes(value).is_none() {
        return length;
    }
    length.saturating_sub(SqlLen::try_from(offset).unwrap_or(SqlLen::MAX))
}

/// Delivers a captured column as `SQL_C_BINARY`, chunking across calls.
///
/// The contract is the one msodbcsql answers, measured against 18.6: the
/// indicator carries the bytes remaining *before* this call rather than the
/// bytes written, truncation is `01004` with the value left resident, and the
/// final chunk returns `SQL_SUCCESS`. Binary carries no terminator, so the
/// whole buffer is payload.
///
/// # Safety
/// `target_value_ptr` is null or valid for `buffer_length` bytes;
/// `strlen_or_ind_ptr` is null or valid for one `SqlLen`.
unsafe fn deliver_captured_binary(
    stmt_state: &mut StmtState,
    col_index: usize,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    if stmt_state.last_captured.is_none() {
        post_sql_error(
            stmt_state,
            SQLSTATE_24000,
            0,
            "Requested column is not available in the current row",
        );
        return SQL_ERROR;
    }
    let Some(bytes) = captured_column_bytes(stmt_state, col_index) else {
        // Left resident so a retry with a target this driver delivers can work.
        post_sql_error(
            stmt_state,
            SQLSTATE_HYC00,
            0,
            "Target type not yet implemented for this column",
        );
        return SQL_ERROR;
    };

    let offset = captured_binary_offset(stmt_state, col_index).min(bytes.len());
    let remaining = bytes.len() - offset;
    let capacity = usize::try_from(buffer_length).unwrap_or(0);
    let take = remaining.min(capacity);

    if take > 0 && !target_value_ptr.is_null() {
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes[offset..].as_ptr(),
                target_value_ptr.cast::<u8>(),
                take,
            );
        }
    }
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(remaining).unwrap_or(SqlLen::MAX),
        )
    };

    if take < remaining {
        if let Some(wire) = stmt_state
            .captured_plp_wire
            .as_mut()
            .filter(|wire| wire.column == col_index)
        {
            wire.offset = offset + take;
        } else {
            stmt_state.partial_text_offset = Some((col_index, offset + take));
        }
        stmt_state.direct_text_target = None;
        post_diag(stmt_state, WARN_STRING_TRUNCATION);
        return SQL_SUCCESS_WITH_INFO;
    }

    stmt_state.current_row_last_col = col_index;
    stmt_state.last_captured = None;
    stmt_state.partial_text_offset = None;
    stmt_state.direct_text_target = None;
    SQL_SUCCESS
}

/// Answers a zero-length `SQL_C_BINARY` length probe: writes the indicator and
/// says whether the probe delivered the whole value.
///
/// **Both probe sites must route through this.** `SQLGetData` answers the probe
/// in two places — the buffered fast path in `sql_get_data_safe` and
/// `write_captured_column` — and they have already drifted apart once: the
/// buffered path kept returning a bare `SQL_SUCCESS` after the captured path was
/// fixed, which silently reopened AB#47537 on the exact shape that first hit it.
/// The two blocks sit ~750 lines apart in different functions, so nothing about
/// a textual merge or a unit test on one of them catches the other.
///
/// The return code carries the disposition, so callers must not re-derive it:
/// - `SQL_SUCCESS` — nothing was left behind, the value is fully delivered, and
///   the caller must mark the column consumed so a repeat reports
///   `SQL_NO_DATA`.
/// - `SQL_SUCCESS_WITH_INFO` (with `01004`) — bytes remain, so the value must
///   stay resident for the caller to grow its buffer and re-read.
///
/// Reporting plain success while bytes remain is the AB#47537 crash: it tells
/// the application its buffer holds the value, and mssql-python then copies
/// `indicator` bytes out of the zero-length buffer it passed. `SQL_NO_TOTAL`
/// counts as bytes remaining — the count is merely unknown.
///
/// # Safety
/// `strlen_or_ind_ptr` must be null or valid for one `SqlLen` write.
unsafe fn answer_binary_probe(
    stmt_state: &mut StmtState,
    available: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    unsafe { write_if_some(strlen_or_ind_ptr, available) };
    if available == 0 {
        return SQL_SUCCESS;
    }
    post_diag(stmt_state, WARN_STRING_TRUNCATION);
    SQL_SUCCESS_WITH_INFO
}

/// Routes a captured value to the matching converter.
///
/// # Safety
/// `target_value_ptr` must be valid for the target C type's size when non-null,
/// and `strlen_or_ind_ptr` null or valid for a `SqlLen` write.
pub(crate) unsafe fn convert_typed_c(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    strlen_or_ind_ptr: *mut SqlLen,
) -> Result<ConvOk, ConvError> {
    if matches!(value, ColumnValues::String(text) if text.bytes.is_empty())
        && (is_integer_c_target(target_type)
            || is_float_c_target(target_type)
            || target_type == SQL_C_GUID)
    {
        unsafe { write_if_some(strlen_or_ind_ptr, 0) };
        return Ok(ConvOk::Exact);
    }
    unsafe {
        if is_integer_c_target(target_type) {
            convert_integer_c(value, target_type, target_value_ptr, strlen_or_ind_ptr)
        } else if is_float_c_target(target_type) {
            convert_float_c(value, target_type, target_value_ptr, strlen_or_ind_ptr)
        } else if target_type == SQL_C_GUID {
            convert_guid_c(value, target_type, target_value_ptr, strlen_or_ind_ptr)
        } else {
            convert_datetime_c(value, target_type, target_value_ptr, strlen_or_ind_ptr)
        }
    }
}

/// Maps a conversion outcome to an ODBC return code, posting the matching
/// diagnostic on the statement.
fn finish_typed_conv(
    stmt_state: &mut crate::handles::stmt::StmtState,
    r: Result<ConvOk, ConvError>,
) -> SqlReturn {
    match r {
        Ok(ConvOk::Exact) => SQL_SUCCESS,
        Ok(ConvOk::Truncated) => {
            post_diag(stmt_state, WARN_FRACTIONAL_TRUNCATION);
            SQL_SUCCESS_WITH_INFO
        }
        Err(error) => {
            post_diag(stmt_state, error.into());
            SQL_ERROR
        }
    }
}

/// Formats a SQL Server `vector` as a JSON-style array of its float elements.
fn format_vector(v: &mssql_tds::datatypes::sql_vector::SqlVector) -> String {
    use mssql_tds::datatypes::sql_vector::VectorData;
    let floats = match &v.data {
        VectorData::Float32(xs) | VectorData::Float16(xs) => xs,
    };
    let mut s = String::from("[");
    for (i, f) in floats.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&f.to_string());
    }
    s.push(']');
    s
}

/// Decodes UTF-16LE `xml` bytes without the panicking indexing/unwrap in
/// `SqlXml::as_string`.
fn xml_to_text(bytes: &[u8]) -> Result<String, TextError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(TextError::Malformed);
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16(&units).map_err(|_| TextError::Malformed)
}

/// Capacity including the terminator, rounded down to preserve whole hex pairs.
pub(crate) fn hex_buffer_elements(buf_elements: usize) -> usize {
    if buf_elements == 0 {
        0
    } else {
        ((buf_elements - 1) & !1) + 1
    }
}

/// One byte as its two upper-case hex characters.
pub(crate) fn hex_pair(byte: u8) -> [u8; 2] {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    [
        DIGITS[usize::from(byte >> 4)],
        DIGITS[usize::from(byte & 0x0F)],
    ]
}

/// Upper-case hex, two characters per byte and no `0x` prefix, matching what
/// msodbcsql renders for a binary column read as characters.
fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let pair = hex_pair(*b);
        // ASCII hex digits are valid UTF-8.
        out.push(char::from(pair[0]));
        out.push(char::from(pair[1]));
    }
    out
}

pub(crate) fn column_value_to_text(v: &ColumnValues) -> Result<String, TextError> {
    match v {
        ColumnValues::TinyInt(_)
        | ColumnValues::SmallInt(_)
        | ColumnValues::Int(_)
        | ColumnValues::BigInt(_)
        | ColumnValues::Bit(_)
        | ColumnValues::Decimal(_)
        | ColumnValues::Numeric(_)
        | ColumnValues::Money(_)
        | ColumnValues::SmallMoney(_) => {
            let mut buf = [0_u8; DECIMAL_STR_LEN];
            Ok(ExactNumeric::from_value(v)
                .map(|number| String::from_utf8_lossy(number.render(&mut buf)).into_owned())
                .unwrap_or_default())
        }
        ColumnValues::Real(x) => Ok(x.to_string()),
        ColumnValues::Float(x) => Ok(x.to_string()),
        ColumnValues::String(s) => Ok(s.to_utf8_string()),
        ColumnValues::Xml(x) => xml_to_text(&x.bytes),
        // `SqlJson::as_string` unwraps; decode fallibly.
        ColumnValues::Json(j) => {
            String::from_utf8(j.bytes.clone()).map_err(|_| TextError::Malformed)
        }
        // msodbcsql renders a uniqueidentifier in upper case; uuid's Display is
        // lower case.
        ColumnValues::Uuid(u) => {
            let mut buffer = uuid::Uuid::encode_buffer();
            Ok(u.hyphenated().encode_upper(&mut buffer).to_string())
        }
        // ODBC Appendix D makes binary -> character mandatory; msodbcsql renders
        // upper-case hex with no `0x` prefix, two characters per byte.
        ColumnValues::Bytes(b) => Ok(bytes_to_hex(b)),
        ColumnValues::Vector(vec) => Ok(format_vector(vec)),
        ColumnValues::Date(_)
        | ColumnValues::Time(_)
        | ColumnValues::DateTime(_)
        | ColumnValues::DateTime2(_)
        | ColumnValues::DateTimeOffset(_)
        | ColumnValues::SmallDateTime(_) => extract_datetime_parts(v)
            .map(|p| format_datetime_parts(&p))
            .map_err(|_| TextError::Unsupported),
        ColumnValues::Null => Ok(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::get_info::assert_getdata_extension_not_advertised;
    use crate::api::odbc_types::{
        SQL_ATTR_ROW_ARRAY_SIZE, SQL_GD_ANY_COLUMN, SQL_GD_ANY_ORDER, SQL_GD_BLOCK, SQL_GD_BOUND,
        SQL_NO_DATA, SQL_NTS, SQL_NULL_HANDLE, SqlInteger,
    };
    use crate::api::odbc_types::{SQL_C_SLONG, SQL_C_TYPE_TIMESTAMP, SqlSsTime2Struct};
    use crate::handles::DbcHandle;
    use crate::handles::stmt::BufferedGetDataRow;
    use crate::test_support::TestHandles;
    use crate::test_support::assert_last_diag;
    use mssql_tds::datatypes::sql_string::SqlString;
    use mssql_tds::datatypes::sqldatatypes::TdsDataType;
    use mssql_tds::test_client_support::{
        done_select_no_more, info, int_columns, tds_client_from_int_rows,
        tds_client_from_int_rows_with_trailing_tokens,
    };

    thread_local! {
        static FAIL_TYPED_PLP_RESERVE_AFTER: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
        static FAIL_TYPED_PLP_DECODER_ALLOCATION: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    pub(super) fn typed_plp_decoder_allocation_fails() -> bool {
        FAIL_TYPED_PLP_DECODER_ALLOCATION.replace(false)
    }

    pub(super) fn typed_plp_reserve_size(additional: usize) -> usize {
        if additional == 0 {
            return additional;
        }
        FAIL_TYPED_PLP_RESERVE_AFTER.with(|remaining| match remaining.get() {
            Some(0) => {
                remaining.set(None);
                // Trigger a real TryReserveError without exhausting process memory.
                usize::MAX
            }
            Some(count) => {
                remaining.set(Some(count - 1));
                additional
            }
            None => additional,
        })
    }

    #[test]
    fn temporal_overflow_backstop_maps_to_22008() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        assert_eq!(
            finish_typed_conv(&mut state, Err(ConvError::DatetimeFieldOverflow)),
            SQL_ERROR
        );
        assert_last_diag(&state.diag_records, ERR_DATETIME_FIELD_OVERFLOW);
    }

    #[test]
    fn internal_typed_conversion_failure_posts_driver_error() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();

        assert_eq!(
            finish_typed_conv(&mut state, Err(ConvError::Internal)),
            SQL_ERROR
        );
        assert_last_diag(&state.diag_records, ERR_INTERNAL_CONVERSION);
    }

    #[test]
    fn unhandled_typed_conversion_preserves_unsupported_diagnostic() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        assert_eq!(
            finish_typed_conv(&mut state, Err(ConvError::NotHandledHere)),
            SQL_ERROR
        );
        assert_last_diag(&state.diag_records, ERR_COLUMN_CONVERSION_NOT_IMPLEMENTED);
    }

    #[test]
    fn client_codec_failure_preserves_captured_data_for_retry() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};

        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 932, false);
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::new(utf16le("\u{3042}"), EncodingType::Utf16)),
        );
        let mut output = [0xcc; 8];
        let mut length = -99;
        let mut read = || unsafe {
            crate::api::exports::SQLGetData(
                h.stmt,
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                8,
                &mut length,
            )
        };
        assert_eq!(with_failure(Call::Encode, 0, &mut read), SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_INTERNAL_CONVERSION,
        );
        assert_eq!(read(), SQL_SUCCESS);
        assert_eq!(&output[..3], b"\x82\xa0\0");
        assert_eq!(length, 2);
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn client_codec_failure_during_loss_reporting_is_not_a_truncation_success() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};

        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 1252, true);
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::new(
                utf16le("\u{3042}\u{3044}"),
                EncodingType::Utf16,
            )),
        );
        let mut output = [0xcc; 4];
        let mut length = -99;
        let rc = with_failure(Call::Encode, 1, || unsafe {
            crate::api::exports::SQLGetData(
                h.stmt,
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                2,
                &mut length,
            )
        });
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_INTERNAL_CONVERSION,
        );
    }

    #[cfg(unix)]
    #[test]
    fn client_codec_hex_failures_report_hy000_for_captured_and_streamed_values() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};

        for streamed in [false, true] {
            for retained in [false, true] {
                for after in 0..=usize::from(streamed) {
                    let h = TestHandles::with_env_dbc_stmt();
                    client_code_page(&h, 12000, false);
                    if streamed {
                        prefetched_text_stream(&h, PlpEncoding::Binary, None, vec![0xab], Some(1));
                    } else {
                        stmt_with_captured(&h, ColumnValues::Bytes(vec![0xab]));
                    }
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let mut output = [0xcc; 16];
                    let mut length = -99;
                    let rc = with_failure(Call::Encode, after, || {
                        if !streamed || retained {
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    h.stmt,
                                    1,
                                    SQL_C_CHAR,
                                    output.as_mut_ptr().cast(),
                                    16,
                                    &mut length,
                                )
                            }
                        } else {
                            stream_active_plp_chunk(
                                stmt,
                                h.stmt,
                                1,
                                SQL_C_CHAR,
                                output.as_mut_ptr().cast(),
                                16,
                                &mut length,
                                false,
                                None,
                                None,
                            )
                        }
                    });
                    assert_eq!(rc, SQL_ERROR);
                    assert_eq!(output, [0xcc; 16]);
                    assert_last_diag(
                        &stmt.inner.lock().unwrap().diag_records,
                        ERR_INTERNAL_CONVERSION,
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn client_codec_hex_failure_after_wire_read_reacquires_diagnostics() {
        use crate::conversion::client_encoding::test_support::{Call, with_failure};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        let (h, _server) = open_mock_plp_column(
            ColumnDefinition::new("value", SqlDataType::VarBinaryMax),
            ColumnValue::VarBinaryMax(vec![vec![0xab]]),
        );
        client_code_page(&h, 12000, false);
        let mut output = [0xcc_u8; 16];
        let mut length = -99;
        let rc = with_failure(Call::Encode, 1, || unsafe {
            crate::api::exports::SQLGetData(
                h.stmt,
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                16,
                &mut length,
            )
        });
        assert_eq!(rc, SQL_ERROR);
        assert_eq!(output, [0xcc; 16]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_INTERNAL_CONVERSION,
        );
        let mut following = 0_i32;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&raw mut following).cast(),
                    4,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(following, 42);
        assert_eq!(length, 4);
    }

    #[test]
    fn empty_text_typed_outputs_match_the_target_family() {
        for encoding in [EncodingType::Utf8, EncodingType::Utf16] {
            for target in [SQL_C_SLONG, SQL_C_DOUBLE, SQL_C_GUID, SQL_C_TYPE_TIMESTAMP] {
                let handles = TestHandles::with_env_dbc_stmt();
                stmt_with_buffered_string(&handles, SqlString::new(Vec::new(), encoding));
                let mut output = [0xcc_u8; 32];
                let mut indicator = -99;
                let result = unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        0,
                        &mut indicator,
                    )
                };
                assert_eq!(output, [0xcc; 32]);
                if target == SQL_C_TYPE_TIMESTAMP {
                    assert_eq!(result, SQL_ERROR);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                    assert_last_diag(
                        &stmt.inner.lock().unwrap().diag_records,
                        ERR_INVALID_CHARACTER_VALUE,
                    );
                } else {
                    assert_eq!(result, SQL_SUCCESS);
                    assert_eq!(indicator, 0);
                }
            }
        }
    }

    #[test]
    fn direct_captured_utf8_chunks_without_transcoding() {
        let value = ColumnValues::String(SqlString::new(b"abcdef".to_vec(), EncodingType::Utf8));
        let mut first = [0_u8; 4];
        let mut indicator = 0;

        let result = unsafe {
            try_write_direct_captured_string_chunk(
                &value,
                SQL_C_CHAR,
                first.as_mut_ptr().cast(),
                first.len(),
                &mut indicator,
                0,
                false,
            )
        };
        assert_eq!(result, Some((true, 3, 6)));
        assert_eq!(indicator, 6);
        assert_eq!(first, [b'a', b'b', b'c', 0]);

        let mut second = [0_u8; 4];
        let result = unsafe {
            try_write_direct_captured_string_chunk(
                &value,
                SQL_C_CHAR,
                second.as_mut_ptr().cast(),
                second.len(),
                &mut indicator,
                3,
                true,
            )
        };
        assert_eq!(result, Some((false, 3, 3)));
        assert_eq!(indicator, 3);
        assert_eq!(second, [b'd', b'e', b'f', 0]);
    }

    #[test]
    fn direct_captured_utf16_chunks_in_code_units() {
        let units: Vec<u16> = "a😀b".encode_utf16().collect();
        let value = ColumnValues::String(SqlString::new(
            units.iter().flat_map(|unit| unit.to_le_bytes()).collect(),
            EncodingType::Utf16,
        ));
        let mut first = [0_u16; 3];
        let mut indicator = 0;

        let result = unsafe {
            try_write_direct_captured_string_chunk(
                &value,
                SQL_C_WCHAR,
                first.as_mut_ptr().cast(),
                first.len(),
                &mut indicator,
                0,
                false,
            )
        };
        assert_eq!(result, Some((true, 2, 4)));
        assert_eq!(indicator, 8);
        assert_eq!(first, [units[0], units[1], 0]);

        let mut second = [0_u16; 3];
        let result = unsafe {
            try_write_direct_captured_string_chunk(
                &value,
                SQL_C_WCHAR,
                second.as_mut_ptr().cast(),
                second.len(),
                &mut indicator,
                2,
                true,
            )
        };
        assert_eq!(result, Some((false, 2, 2)));
        assert_eq!(indicator, 4);
        assert_eq!(second, [units[2], units[3], 0]);
    }

    #[test]
    fn direct_captured_string_requires_a_matching_encoding_and_complete_units() {
        let mut indicator = 0;
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &ColumnValues::Int(1),
                    SQL_C_CHAR,
                    std::ptr::null_mut(),
                    0,
                    &mut indicator,
                    0,
                    false,
                )
            },
            None
        );

        let invalid_utf8 = ColumnValues::String(SqlString::new(vec![0xFF], EncodingType::Utf8));
        let mut narrow = [0_u8; 2];
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &invalid_utf8,
                    SQL_C_CHAR,
                    narrow.as_mut_ptr().cast(),
                    narrow.len(),
                    &mut indicator,
                    0,
                    false,
                )
            },
            None
        );
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &invalid_utf8,
                    SQL_C_CHAR,
                    narrow.as_mut_ptr().cast(),
                    narrow.len(),
                    &mut indicator,
                    0,
                    true,
                )
            },
            Some((false, 1, 1))
        );
        assert_eq!(narrow, [0xFF, 0]);

        let odd_utf16 = ColumnValues::String(SqlString::new(vec![b'a'], EncodingType::Utf16));
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &odd_utf16,
                    SQL_C_WCHAR,
                    std::ptr::null_mut(),
                    2,
                    &mut indicator,
                    0,
                    true,
                )
            },
            None
        );

        let unpaired_surrogate = ColumnValues::String(SqlString::new(
            0xD800_u16.to_le_bytes().to_vec(),
            EncodingType::Utf16,
        ));
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &unpaired_surrogate,
                    SQL_C_WCHAR,
                    std::ptr::null_mut(),
                    2,
                    &mut indicator,
                    0,
                    false,
                )
            },
            Some((false, 1, 1))
        );
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &unpaired_surrogate,
                    SQL_C_WCHAR,
                    std::ptr::null_mut(),
                    2,
                    &mut indicator,
                    0,
                    true,
                )
            },
            Some((false, 1, 1))
        );

        let mut wide = [0xAAAA_u16; 1];
        assert_eq!(
            unsafe {
                try_write_direct_captured_string_chunk(
                    &unpaired_surrogate,
                    SQL_C_WCHAR,
                    wide.as_mut_ptr().cast(),
                    0,
                    &mut indicator,
                    0,
                    true,
                )
            },
            Some((true, 0, 1))
        );
        assert_eq!(wide, [0xAAAA]);
        assert_eq!(indicator, 2);
    }

    #[test]
    fn get_data_null_handle() {
        let ret = unsafe {
            sql_get_data(
                SQL_NULL_HANDLE,
                1,
                SQL_C_CHAR,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn get_data_without_cursor_returns_24000() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = h.stmt;
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(stmt) };
        let mut buf = [0u8; 16];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = stmt_handle.inner.lock().unwrap();
        assert_last_diag(&s.diag_records, ERR_INVALID_CURSOR_STATE);
    }

    /// CURSOR_OPEN with column 0 requested: an invalid descriptor index
    /// (07009) regardless of row state, since ordinal 0 is the bookmark column
    /// which this driver does not support.
    #[test]
    fn get_data_column_zero_is_invalid() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(2);
        }

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                0,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = stmt_handle.inner.lock().unwrap();
        assert_last_diag(&s.diag_records, ERR_INVALID_DESCRIPTOR_INDEX);
    }

    /// Cursor is open but no row is positioned (SQLGetData before a successful
    /// SQLFetch): expect SQL_ERROR with SQLSTATE 24000.
    #[test]
    fn get_data_cursor_open_but_no_active_row_returns_24000() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(2);
            // row_positioned stays false: no SQLFetch has landed on a row yet.
        }

        let mut buf = [0u8; 16];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = stmt_handle.inner.lock().unwrap();
        let d = s.diag_records.last().unwrap();
        assert_eq!(d.sql_state, SQLSTATE_24000);
        assert!(
            d.message.contains("No current row"),
            "message was: {}",
            d.message
        );
    }

    /// Columns 1..=3 were consumed (cursor at 3). Requesting an earlier column
    /// (2) is backward retrieval, which this driver rejects with 07009 — the
    /// guard fires on statement state alone, before any wire access.
    #[test]
    fn get_data_backward_column_is_rejected() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(4);
            s.row_positioned = true;
            s.current_row_last_col = 3; // columns 1..=3 already consumed
        }

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                2,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = stmt_handle.inner.lock().unwrap();
        assert_last_diag(&s.diag_records, ERR_INVALID_DESCRIPTOR_INDEX);
    }

    // AB#49810: `SQL_GETDATA_EXTENSIONS` advertises no `SQL_GD_*` extension.
    // Each `getdata_extensions_*` test drives one through the exported API,
    // pins the refusal, and checks that the reported mask leaves its bit clear,
    // so the refusal and the mask can only change together. Every call returns
    // from the statement or cursor state, so the mock answers only the one
    // query.

    const GETDATA_EXTENSIONS_QUERY: &str = "SELECT getdata_extensions";

    /// Three int columns over two rows, `[10, 20, 30]` and `[11, 21, 31]`.
    fn getdata_extensions_server(h: &TestHandles) -> crate::test_support::MockServer {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let columns = ["c1", "c2", "c3"]
            .map(|name| ColumnDefinition::new(name, SqlDataType::Int))
            .to_vec();
        let rows = [[10, 20, 30], [11, 21, 31]]
            .map(|row| Row::new(row.map(ColumnValue::Int).to_vec()))
            .to_vec();
        crate::test_support::connect_mock_server(
            dbc,
            GETDATA_EXTENSIONS_QUERY,
            QueryResponse::new(columns, rows),
        )
    }

    fn getdata_extensions_execute(h: &TestHandles) {
        let sql: Vec<u16> = GETDATA_EXTENSIONS_QUERY.encode_utf16().collect();
        let rc = unsafe {
            crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len() as SqlInteger)
        };
        assert_eq!(rc, SQL_SUCCESS);
    }

    fn getdata_extensions_bind(
        h: &TestHandles,
        column: SqlUSmallInt,
        values: &mut [i32],
        indicators: &mut [SqlLen],
    ) {
        let rc = unsafe {
            crate::api::exports::SQLBindCol(
                h.stmt,
                column,
                SQL_C_SLONG,
                values.as_mut_ptr().cast(),
                0,
                indicators.as_mut_ptr(),
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
    }

    /// `SQLGetData` of one column as `SQL_C_SLONG` into sentinel-filled outputs.
    fn getdata_extensions_read(h: &TestHandles, column: SqlUSmallInt) -> (SqlReturn, i32, SqlLen) {
        let mut value = -1_i32;
        let mut indicator: SqlLen = -99;
        let rc = unsafe {
            crate::api::exports::SQLGetData(
                h.stmt,
                column,
                SQL_C_SLONG,
                (&raw mut value).cast(),
                0,
                &mut indicator,
            )
        };
        (rc, value, indicator)
    }

    fn getdata_extensions_last_state(h: &TestHandles) -> [u8; 5] {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .diag_records
            .last()
            .unwrap()
            .sql_state
    }

    /// No `SQL_GD_ANY_ORDER`: unbound columns are read in increasing order.
    /// Matches msodbcsql's default (`sqlcdata.cpp:415-430`).
    #[test]
    fn getdata_extensions_any_order_refuses_an_earlier_column() {
        let h = TestHandles::with_env_dbc_stmt();
        let _server = getdata_extensions_server(&h);
        getdata_extensions_execute(&h);
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );

        assert_eq!(getdata_extensions_read(&h, 2), (SQL_SUCCESS, 20, 4));
        assert_eq!(getdata_extensions_read(&h, 1), (SQL_ERROR, -1, -99));
        assert_eq!(getdata_extensions_last_state(&h), *b"07009");
        assert_getdata_extension_not_advertised(h.dbc, SQL_GD_ANY_ORDER);
    }

    /// No `SQL_GD_ANY_COLUMN`: an unbound column before the last bound one is
    /// refused, while one after it is still read. Matches msodbcsql's default.
    #[test]
    fn getdata_extensions_any_column_refuses_a_column_before_a_bound_one() {
        let h = TestHandles::with_env_dbc_stmt();
        let _server = getdata_extensions_server(&h);
        let (mut bound, mut indicator) = ([-1_i32], [-99 as SqlLen]);
        getdata_extensions_bind(&h, 2, &mut bound, &mut indicator);
        getdata_extensions_execute(&h);
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!((bound, indicator), ([20], [4]));

        assert_eq!(getdata_extensions_read(&h, 1), (SQL_ERROR, -1, -99));
        assert_eq!(getdata_extensions_last_state(&h), *b"07009");
        assert_eq!(getdata_extensions_read(&h, 3), (SQL_SUCCESS, 30, 4));
        assert_getdata_extension_not_advertised(h.dbc, SQL_GD_ANY_COLUMN);
    }

    /// No `SQL_GD_BOUND`: a bound column is not returned. A bound column
    /// before the last one the fetch read is `07009`, as in msodbcsql. The last
    /// bound column answers `SQL_NO_DATA`, as for a column `SQLGetData` already
    /// finished; msodbcsql answers `07009` (AB#51614).
    #[test]
    fn getdata_extensions_bound_does_not_return_a_bound_column() {
        let h = TestHandles::with_env_dbc_stmt();
        let _server = getdata_extensions_server(&h);
        let (mut first, mut first_indicator) = ([-1_i32], [-99 as SqlLen]);
        let (mut second, mut second_indicator) = ([-1_i32], [-99 as SqlLen]);
        getdata_extensions_bind(&h, 1, &mut first, &mut first_indicator);
        getdata_extensions_bind(&h, 2, &mut second, &mut second_indicator);
        getdata_extensions_execute(&h);
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!((first, second), ([10], [20]));

        assert_eq!(getdata_extensions_read(&h, 1), (SQL_ERROR, -1, -99));
        assert_eq!(getdata_extensions_last_state(&h), *b"07009");
        assert_eq!(getdata_extensions_read(&h, 2), (SQL_NO_DATA, -1, -99));
        assert_eq!(getdata_extensions_read(&h, 3), (SQL_SUCCESS, 30, 4));
        assert_getdata_extension_not_advertised(h.dbc, SQL_GD_BOUND);
    }

    /// No `SQL_GD_BLOCK`: a multi-row rowset leaves no row for `SQLGetData`.
    /// This driver answers `24000`; msodbcsql answers `HY109` for a
    /// forward-only cursor (`sqlcdata.cpp:275-281`, AB#51614).
    #[test]
    fn getdata_extensions_block_refuses_a_multi_row_rowset() {
        let h = TestHandles::with_env_dbc_stmt();
        let _server = getdata_extensions_server(&h);
        let rc = unsafe {
            crate::api::exports::SQLSetStmtAttrW(
                h.stmt,
                SQL_ATTR_ROW_ARRAY_SIZE,
                std::ptr::without_provenance_mut(2),
                0,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        let (mut bound, mut indicators) = ([-1_i32; 2], [-99 as SqlLen; 2]);
        getdata_extensions_bind(&h, 1, &mut bound, &mut indicators);
        getdata_extensions_execute(&h);
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!((bound, indicators), ([10, 11], [4, 4]));

        assert_eq!(getdata_extensions_read(&h, 2), (SQL_ERROR, -1, -99));
        assert_eq!(getdata_extensions_last_state(&h), *b"24000");
        assert_getdata_extension_not_advertised(h.dbc, SQL_GD_BLOCK);
    }

    /// Re-requesting the most recently retrieved column (cursor == its ordinal)
    /// reports end-of-data, matching the SQLGetData streaming contract. This is
    /// a clean SQL_NO_DATA — no diagnostic is posted.
    #[test]
    fn get_data_reread_just_consumed_column_returns_no_data() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(4);
            s.row_positioned = true;
            s.current_row_last_col = 3; // column 3 was the last consumed
        }

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                3,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_NO_DATA);
        let s = stmt_handle.inner.lock().unwrap();
        assert!(
            s.diag_records.is_empty(),
            "SQL_NO_DATA must not post a diagnostic, got: {:?}",
            s.diag_records
        );
    }

    /// AB#49225: reading a column while another owner holds the wire is busy,
    /// not a missing client.
    #[test]
    fn get_data_while_another_owner_holds_the_wire_is_busy() {
        use crate::handles::wire::LeaseReturn;
        use crate::test_support::connection_lease_for_test;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        for connection_operation in [false, true] {
            let mut h = TestHandles::with_env_dbc_stmt();
            let other = h.alloc_extra_stmt();
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut s = stmt_handle.inner.lock().unwrap();
                s.set_state(STMT_STATE_CURSOR_OPEN);
                s.column_metadata = int_columns(1);
                s.row_positioned = true;
            }
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let lease = if connection_operation {
                Some(connection_lease_for_test(
                    dbc,
                    tds_client_from_tokens(Vec::new()),
                ))
            } else {
                let mut ds = dbc.inner.lock().unwrap();
                ds.wire
                    .put_client_for_test(tds_client_from_tokens(Vec::new()));
                ds.wire.set_owner_for_test(Some(other));
                None
            };

            let mut value: i32 = 0;
            let mut ind: SqlLen = 0;
            let ret = unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut ind,
                )
            };
            assert_eq!(ret, SQL_ERROR);
            assert_last_diag(
                &stmt_handle.inner.lock().unwrap().diag_records,
                ERR_CONNECTION_BUSY,
            );
            if let Some(lease) = lease {
                dbc.return_lease(lease, LeaseReturn::Release);
            }
        }
    }

    /// Helper: transcode a full UTF-16LE buffer delivered in one chunk with no
    /// carried state, asserting both carries end empty.
    fn transcode_whole(bytes: &[u8]) -> String {
        let mut pending_byte = None;
        let mut pending_high = None;
        let out = utf16le_chunk_to_utf8(bytes, true, &mut pending_byte, &mut pending_high);
        assert!(pending_byte.is_none() && pending_high.is_none());
        out
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// A single-chunk ASCII buffer transcodes verbatim with no leftover state.
    #[test]
    fn utf16_chunk_ascii_roundtrips() {
        assert_eq!(transcode_whole(&utf16le("Hello")), "Hello");
    }

    /// A BMP code unit split across a chunk boundary is held in `pending_byte`
    /// and completed by the next chunk — the character appears once, intact.
    #[test]
    fn utf16_chunk_splits_code_unit_across_boundary() {
        // 'Z' = U+005A -> LE bytes [0x5A, 0x00]. Feed the low half, then the high.
        let mut pb = None;
        let mut ph = None;
        let first = utf16le_chunk_to_utf8(&[0x5A], false, &mut pb, &mut ph);
        assert_eq!(first, "");
        assert_eq!(pb, Some(0x5A));
        let second = utf16le_chunk_to_utf8(&[0x00], true, &mut pb, &mut ph);
        assert_eq!(second, "Z");
        assert!(pb.is_none() && ph.is_none());
    }

    /// A surrogate pair split across a chunk boundary is held in
    /// `pending_high_surrogate` so it pairs with the low surrogate next chunk
    /// instead of decoding to U+FFFD prematurely.
    #[test]
    fn utf16_chunk_splits_surrogate_pair_across_boundary() {
        // U+1F600 (😀) = surrogate pair D83D DE00.
        let full = utf16le("😀");
        let (high, low) = full.split_at(2);
        let mut pb = None;
        let mut ph = None;
        let first = utf16le_chunk_to_utf8(high, false, &mut pb, &mut ph);
        assert_eq!(first, "", "lone high surrogate must not emit yet");
        assert_eq!(ph, Some(0xD83D));
        let second = utf16le_chunk_to_utf8(low, true, &mut pb, &mut ph);
        assert_eq!(second, "😀");
        assert!(pb.is_none() && ph.is_none());
    }

    #[test]
    fn utf16_transcode_retains_surrogate_straddle_overflow() {
        let wire = utf16le("A\u{10437}你");
        let mut pending_byte = None;
        let mut pending_high = None;
        let mut pending_utf8 = Vec::new();
        let mut delivered = Vec::new();
        let payload_capacity = 6;

        let first_read = utf16le_max_read(payload_capacity, pending_utf8.len());
        assert_eq!(first_read, 4);
        let first_emit = transcode_utf16le_into_pending(
            &wire[..first_read],
            false,
            &mut pending_byte,
            &mut pending_high,
            &mut pending_utf8,
            payload_capacity,
        );
        delivered.extend_from_slice(&pending_utf8[..first_emit]);
        pending_utf8.drain(..first_emit);
        assert_eq!(delivered, b"A");

        let second_read = utf16le_max_read(payload_capacity, pending_utf8.len());
        assert_eq!(second_read, 4);
        let second_emit = transcode_utf16le_into_pending(
            &wire[first_read..first_read + second_read],
            true,
            &mut pending_byte,
            &mut pending_high,
            &mut pending_utf8,
            payload_capacity,
        );
        assert_eq!(pending_utf8.len(), 7);
        assert_eq!(second_emit, payload_capacity);
        delivered.extend_from_slice(&pending_utf8[..second_emit]);
        pending_utf8.drain(..second_emit);
        assert_eq!(pending_utf8.len(), 1);

        let final_emit = transcode_utf16le_into_pending(
            &[],
            true,
            &mut pending_byte,
            &mut pending_high,
            &mut pending_utf8,
            payload_capacity,
        );
        delivered.extend_from_slice(&pending_utf8[..final_emit]);
        pending_utf8.drain(..final_emit);

        assert_eq!(String::from_utf8(delivered).unwrap(), "A\u{10437}你");
        assert!(pending_utf8.is_empty());
    }

    #[test]
    fn utf16_transcode_drains_multibyte_output_one_byte_at_a_time() {
        let wire = utf16le("你");
        let mut pending_byte = None;
        let mut pending_high = None;
        let mut pending_utf8 = Vec::new();
        let mut delivered = Vec::new();

        let emit = transcode_utf16le_into_pending(
            &wire,
            true,
            &mut pending_byte,
            &mut pending_high,
            &mut pending_utf8,
            1,
        );
        delivered.extend_from_slice(&pending_utf8[..emit]);
        pending_utf8.drain(..emit);

        let mut iterations = 0;
        while !pending_utf8.is_empty() {
            assert_eq!(utf16le_max_read(1, pending_utf8.len()), 0);
            let emit = transcode_utf16le_into_pending(
                &[],
                true,
                &mut pending_byte,
                &mut pending_high,
                &mut pending_utf8,
                1,
            );
            delivered.extend_from_slice(&pending_utf8[..emit]);
            pending_utf8.drain(..emit);
            iterations += 1;
            assert!(
                iterations < 10_000,
                "transcode drain made no forward progress"
            );
        }

        assert_eq!(String::from_utf8(delivered).unwrap(), "你");
    }

    #[test]
    fn utf16le_max_read_floors_to_whole_characters() {
        // (payload_capacity, pending_utf8_len) -> expected wire bytes to read.
        // Floor sizing bounds a read to whole characters; the sizes not
        // divisible by three (7, 8191) would read two bytes more under the old
        // div_ceil, so they pin floor-vs-ceil. The rest pin the .max(2) one-unit
        // floor and the carry shrinking the room (or filling it, draining only).
        let cases = [
            ((1, 0), 2),
            ((3, 0), 2),
            ((5, 0), 2),
            ((6, 0), 4),
            ((7, 0), 4),       // div_ceil would read 6
            ((8191, 0), 5460), // div_ceil would read 5462
            ((10, 4), 4),      // carry shrinks the room to 6
            ((3, 3), 0),       // carry fills the room: drain only
            ((3, 5), 0),       // carry over-fills, saturating to no read
        ];
        for ((capacity, carry), expected) in cases {
            assert_eq!(
                utf16le_max_read(capacity, carry),
                expected,
                "utf16le_max_read({capacity}, {carry})"
            );
        }
    }

    /// A dangling half code unit at true end-of-stream is genuinely malformed
    /// and becomes a single U+FFFD.
    #[test]
    fn utf16_chunk_trailing_odd_byte_at_end_is_replacement() {
        let mut pb = None;
        let mut ph = None;
        let out = utf16le_chunk_to_utf8(&[0x41], true, &mut pb, &mut ph);
        assert_eq!(out, "\u{FFFD}");
        assert!(pb.is_none() && ph.is_none());
    }

    /// An unpaired high surrogate at true end-of-stream decodes to U+FFFD (the
    /// end-of-stream guard skips the hold-back).
    #[test]
    fn utf16_chunk_lone_high_surrogate_at_end_is_replacement() {
        let out = transcode_whole(&[0x3D, 0xD8]); // D83D, no low surrogate
        assert_eq!(out, "\u{FFFD}");
    }

    /// Drives `widen_into_pending` the way `stream_active_plp_chunk` does:
    /// feed a chunk, take what the caller's buffer holds, drain it, repeat.
    /// Returns the assembled string and the units delivered per call.
    fn drain_widening(
        encoding: &'static encoding_rs::Encoding,
        wire: &[u8],
        chunk_bytes: usize,
        out_units: usize,
    ) -> (String, Vec<usize>) {
        let mut decoder = ResolvedEncoding::from(encoding).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending: Vec<u16> = Vec::new();
        let mut delivered: Vec<u16> = Vec::new();
        let mut per_call = Vec::new();
        let mut offset = 0;

        loop {
            let end = (offset + chunk_bytes).min(wire.len());
            let payload = &wire[offset..end];
            let reached_end = end == wire.len();
            offset = end;

            let emit = widen_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                payload,
                reached_end,
                out_units,
            );
            delivered.extend_from_slice(&pending[..emit]);
            pending.drain(..emit);
            per_call.push(emit);

            if reached_end && pending.is_empty() {
                break;
            }
            assert!(per_call.len() < 10_000, "widening made no forward progress");
        }
        (String::from_utf16(&delivered).unwrap(), per_call)
    }

    /// A multi-byte character split across a chunk boundary is rejoined by the
    /// carried decoder rather than each half becoming U+FFFD. GBK puts two
    /// bytes on the wire per CJK character, so an odd chunk size splits one on
    /// almost every call.
    #[test]
    fn widening_carries_a_character_across_a_chunk_boundary() {
        let wire = encoding_rs::GBK.encode("你好世界abc").0.into_owned();
        let (got, _) = drain_widening(encoding_rs::GBK, &wire, 3, 64);
        assert_eq!(got, "你好世界abc");
    }

    #[test]
    fn widening_flushes_partial_character_on_empty_final_payload() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::GBK).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();

        assert_eq!(
            widen_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                b"\xD0",
                false,
                usize::MAX,
            ),
            0
        );
        assert!(narrow_decoder_has_partial_character(&decoder));

        assert_eq!(
            widen_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                &[],
                true,
                usize::MAX,
            ),
            1
        );
        assert_eq!(pending, vec![0xFFFD]);
        assert!(decoder_finalized);

        pending.clear();
        assert_eq!(
            widen_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                &[],
                true,
                usize::MAX,
            ),
            0
        );
        assert!(pending.is_empty());
    }

    /// The caller's buffer does not bound the decode. `encoding_rs::GBK`
    /// returns `OutputFull` having consumed nothing when given a single unit of
    /// room, so decoding straight into a one-unit caller buffer would stall;
    /// accumulating into `pending` keeps every call delivering exactly one unit.
    #[test]
    fn widening_serves_a_one_unit_buffer_without_stalling() {
        let wire = encoding_rs::GBK.encode("你好世界abc").0.into_owned();
        let (got, per_call) = drain_widening(encoding_rs::GBK, &wire, 8, 1);
        assert_eq!(got, "你好世界abc");
        assert!(
            per_call.iter().take(per_call.len() - 1).all(|&n| n == 1),
            "every call but the last must deliver one unit: {per_call:?}"
        );
    }

    /// Surplus code units the caller had no room for outlive the wire: once
    /// `reached_end` is reported the decoder is spent, and later calls drain
    /// what is already decoded rather than feeding it again.
    #[test]
    fn widening_drains_pending_units_after_the_wire_is_exhausted() {
        let wire = b"abcdef";
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::UTF_8).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();

        // Whole value arrives at once, but the caller can only take two units.
        let emit = widen_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            wire,
            true,
            2,
        );
        assert_eq!(emit, 2);
        assert_eq!(pending.len(), 6, "the surplus must be held, not dropped");
        pending.drain(..emit);

        // No wire left: the decoder must not be flushed twice, and the rest is
        // still delivered.
        let emit = widen_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            &[],
            true,
            2,
        );
        assert_eq!(emit, 2);
        pending.drain(..emit);
        let emit = widen_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            &[],
            true,
            2,
        );
        assert_eq!(emit, 2);
        pending.drain(..emit);
        assert!(pending.is_empty());
    }

    /// An astral character is two UTF-16 code units, so a buffer with room for
    /// one splits the pair across calls. That is legal — SQL_C_WCHAR chunking
    /// is in code units — and the assembled value must still round-trip.
    #[test]
    fn widening_splits_a_surrogate_pair_across_calls_without_corruption() {
        let wire = "😀ab😀".as_bytes();
        let (got, per_call) = drain_widening(encoding_rs::UTF_8, wire, 16, 1);
        assert_eq!(got, "😀ab😀");
        assert!(per_call.iter().take(per_call.len() - 1).all(|&n| n == 1));
    }

    /// A caller with no payload room is a length probe: nothing is emitted, and
    /// nothing decoded is lost.
    #[test]
    fn widening_emits_nothing_for_a_zero_capacity_buffer() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::UTF_8).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();
        let emit = widen_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            b"abc",
            false,
            0,
        );
        assert_eq!(emit, 0);
        assert_eq!(pending, vec![b'a' as u16, b'b' as u16, b'c' as u16]);
    }

    #[test]
    fn hex_buffer_elements_reserves_terminator_and_whole_pairs() {
        let cases = [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 3),
            (4, 3),
            (5, 5),
            (6, 5),
            (7, 7),
            (8, 7),
            (usize::MAX - 1, usize::MAX - 2),
            (usize::MAX, usize::MAX),
        ];
        for (capacity, expected) in cases {
            assert_eq!(
                hex_buffer_elements(capacity),
                expected,
                "capacity {capacity}"
            );
        }
    }

    #[test]
    fn hex_pair_renders_every_byte_as_two_uppercase_digits() {
        for byte in 0..=u8::MAX {
            let expected = format!("{byte:02X}");
            assert_eq!(
                hex_pair(byte).as_slice(),
                expected.as_bytes(),
                "byte {byte}"
            );
        }
    }

    #[test]
    fn bytes_to_hex_preserves_order_and_zero_bytes_without_a_prefix() {
        assert_eq!(bytes_to_hex(&[]), "");
        assert_eq!(bytes_to_hex(&[0]), "00");
        assert_eq!(
            bytes_to_hex(&[0x00, 0x01, 0x0A, 0x10, 0xAB, 0xFF, 0x00]),
            "00010A10ABFF00"
        );
    }

    /// Drives `transcode_narrow_into_pending` the way `stream_active_plp_chunk`
    /// does: feed a chunk, take what the caller's buffer holds, drain it,
    /// repeat. Returns the assembled UTF-8 and the bytes delivered per call.
    fn drain_narrow_transcode(
        encoding: &'static encoding_rs::Encoding,
        wire: &[u8],
        chunk_bytes: usize,
        out_bytes: usize,
    ) -> (String, Vec<usize>) {
        let mut decoder = ResolvedEncoding::from(encoding).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending: Vec<u8> = Vec::new();
        let mut delivered: Vec<u8> = Vec::new();
        let mut per_call = Vec::new();
        let mut offset = 0;

        loop {
            let end = (offset + chunk_bytes).min(wire.len());
            let payload = &wire[offset..end];
            let reached_end = end == wire.len();
            offset = end;

            let emit = transcode_narrow_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                payload,
                reached_end,
                out_bytes,
            );
            delivered.extend_from_slice(&pending[..emit]);
            pending.drain(..emit);
            per_call.push(emit);

            if reached_end && pending.is_empty() {
                break;
            }
            assert!(
                per_call.len() < 10_000,
                "narrow transcode made no forward progress"
            );
        }
        (String::from_utf8(delivered).unwrap(), per_call)
    }

    /// A malformed narrow sequence at true end-of-stream becomes U+FFFD rather
    /// than being dropped or panicking — the UTF-8 counterpart of
    /// `utf16_chunk_trailing_odd_byte_at_end_is_replacement`. A GBK lead byte
    /// with no trail byte is reachable from SQL: `CAST(0xD0 AS VARCHAR(MAX))`
    /// under a DBCS collation puts exactly that on the wire.
    #[test]
    fn narrow_transcode_malformed_sequence_at_end_is_replacement() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::GBK).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending: Vec<u8> = Vec::new();

        let emit = transcode_narrow_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            b"abc\xD0",
            true,
            usize::MAX,
        );

        assert_eq!(emit, pending.len());
        assert_eq!(
            String::from_utf8(pending).unwrap(),
            "abc\u{FFFD}",
            "a dangling DBCS lead byte must become U+FFFD, not vanish"
        );
    }

    #[test]
    fn narrow_transcode_flushes_partial_character_on_empty_final_payload() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::GBK).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();

        assert_eq!(
            transcode_narrow_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                b"\xD0",
                false,
                usize::MAX,
            ),
            0
        );
        assert!(narrow_decoder_has_partial_character(&decoder));

        assert_eq!(
            transcode_narrow_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                &[],
                true,
                usize::MAX,
            ),
            "\u{FFFD}".len()
        );
        assert_eq!(pending, "\u{FFFD}".as_bytes());
        assert!(decoder_finalized);

        pending.clear();
        assert_eq!(
            transcode_narrow_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                &[],
                true,
                usize::MAX,
            ),
            0
        );
        assert!(pending.is_empty());
    }

    /// The regression this path exists for (AB#47566 / AB#47875): a CP1252
    /// `varchar(max)` must arrive as UTF-8, not as the raw codepage bytes. The
    /// wire is one byte per character here, so a verbatim copy would deliver
    /// the right *length* and the wrong bytes — which is exactly how the
    /// original defect hid.
    #[test]
    fn narrow_transcode_converts_cp1252_to_utf8() {
        let text = "café René señor Müller Größe naïve ";
        let wire = encoding_rs::WINDOWS_1252.encode(text).0.into_owned();
        assert_eq!(wire.len(), text.chars().count(), "CP1252 is single-byte");
        assert_ne!(wire, text.as_bytes(), "the defect delivered these bytes");

        let (got, _) = drain_narrow_transcode(encoding_rs::WINDOWS_1252, &wire, 7, 64);
        assert_eq!(got, text);
    }

    /// A DBCS collation puts two wire bytes on a CJK character, so an odd chunk
    /// size splits one across almost every call. The decoder must rejoin the
    /// halves rather than emit two U+FFFD. A single-chunk test cannot catch
    /// this.
    #[test]
    fn narrow_transcode_carries_a_character_across_a_chunk_boundary() {
        let wire = encoding_rs::GBK.encode("你好世界abc").0.into_owned();
        let (got, _) = drain_narrow_transcode(encoding_rs::GBK, &wire, 3, 64);
        assert_eq!(got, "你好世界abc");
    }

    /// Decoding expands, so the caller's buffer fills before the wire does:
    /// CP1252 0x80 is one byte in and three out. The surplus has to be held in
    /// `pending`, and a one-byte-at-a-time caller must still make progress.
    #[test]
    fn narrow_transcode_holds_back_output_that_does_not_fit() {
        let text = "€€€€";
        let wire = encoding_rs::WINDOWS_1252.encode(text).0.into_owned();
        assert_eq!(wire.len(), 4);

        let (got, per_call) = drain_narrow_transcode(encoding_rs::WINDOWS_1252, &wire, 4, 3);
        assert_eq!(got, text);
        assert!(
            per_call.iter().take(per_call.len() - 1).all(|&n| n == 3),
            "every call but the last must fill the buffer: {per_call:?}"
        );
    }

    /// Chunking must be invisible: the same wire read at any chunk size and any
    /// caller buffer size assembles what a single whole-buffer decode produces.
    /// Comparing against the one-shot decode rather than the source text keeps
    /// this honest for characters an encoding cannot represent.
    #[test]
    fn narrow_transcode_is_chunk_size_invariant() {
        let cases = [
            (encoding_rs::WINDOWS_1252, "café René € naïve Größe"),
            (encoding_rs::GBK, "你好世界 café abc 你"),
        ];
        for (encoding, text) in cases {
            let wire = encoding.encode(text).0.into_owned();
            let expected = encoding.decode(&wire).0.into_owned();
            for chunk in 1..=9 {
                for out in [1_usize, 2, 3, 5, 64] {
                    let (got, _) = drain_narrow_transcode(encoding, &wire, chunk, out);
                    assert_eq!(got, expected, "{} chunk={chunk} out={out}", encoding.name());
                }
            }
        }
    }

    /// Surplus bytes the caller had no room for outlive the wire: once
    /// `reached_end` is reported the decoder is spent, and later calls drain
    /// what is already decoded rather than flushing it again.
    #[test]
    fn narrow_transcode_drains_pending_after_the_wire_is_exhausted() {
        let wire = encoding_rs::WINDOWS_1252.encode("abcdef").0.into_owned();
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::WINDOWS_1252).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();

        let emit = transcode_narrow_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            &wire,
            true,
            2,
        );
        assert_eq!(emit, 2);
        assert_eq!(pending.len(), 6, "the surplus must be held, not dropped");
        pending.drain(..emit);

        for _ in 0..2 {
            let emit = transcode_narrow_into_pending(
                &mut decoder,
                &mut decoder_finalized,
                &mut pending,
                &[],
                true,
                2,
            );
            assert_eq!(emit, 2);
            pending.drain(..emit);
        }
        assert!(pending.is_empty());
    }

    /// A caller with no payload room is a length probe: nothing is emitted, and
    /// nothing decoded is lost.
    #[test]
    fn narrow_transcode_emits_nothing_for_a_zero_capacity_buffer() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::WINDOWS_1252).new_decoder_without_bom_handling();
        let mut decoder_finalized = false;
        let mut pending = Vec::new();
        let emit = transcode_narrow_into_pending(
            &mut decoder,
            &mut decoder_finalized,
            &mut pending,
            b"abc",
            false,
            0,
        );
        assert_eq!(emit, 0);
        assert_eq!(pending, b"abc");
    }

    #[test]
    fn narrow_max_read_floors_to_whole_characters() {
        // (payload_capacity, pending_utf8_len) -> expected wire bytes to read.
        // One wire byte can expand to three UTF-8 bytes, so room/3 is the ratio
        // that cannot overshoot; the .max(1) floor keeps a buffer too small for
        // that ratio consuming wire instead of stalling.
        let cases = [
            ((0, 0), 0),
            ((1, 0), 1),
            ((2, 0), 1),
            ((3, 0), 1),
            ((9, 0), 3),
            ((8192, 0), 2730),
            ((10, 4), 2), // carry shrinks the room to 6
            ((3, 3), 0),  // carry fills the room: drain only
            ((3, 5), 0),  // carry over-fills, saturating to no read
        ];
        for ((capacity, carry), expected) in cases {
            assert_eq!(
                narrow_max_read(capacity, carry),
                expected,
                "narrow_max_read({capacity}, {carry})"
            );
        }
    }

    /// Option-returning shim so these tests read the same as before the
    /// conversion core started distinguishing malformed payloads.
    fn column_value_to_text_opt(v: &ColumnValues) -> Option<String> {
        column_value_to_text(v).ok()
    }

    /// `column_value_to_text` renders scalar column values as text and returns
    /// `None` for types with no textual SQLGetData rendering.
    #[test]
    fn column_value_to_text_renders_scalars() {
        use mssql_tds::datatypes::sql_string::SqlString;
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::TinyInt(7)).as_deref(),
            Some("7")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::SmallInt(-3)).as_deref(),
            Some("-3")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::Int(42)).as_deref(),
            Some("42")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::BigInt(-9)).as_deref(),
            Some("-9")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::Bit(true)).as_deref(),
            Some("1")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::Bit(false)).as_deref(),
            Some("0")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::Null).as_deref(),
            Some("")
        );
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::String(SqlString::from_utf8_string(
                "hi".into()
            )))
            .as_deref(),
            Some("hi")
        );
        // Binary renders as upper-case hex, two characters per byte (AB#47240).
        assert_eq!(
            column_value_to_text_opt(&ColumnValues::Bytes(vec![1, 0x2A, 0xFF])).as_deref(),
            Some("012AFF")
        );
    }

    /// Seeds a statement as positioned on a row with `value` already captured
    /// for column 1, which is the state `SQLGetData` sees after the row decoder
    /// has resumed to that column.
    fn stmt_with_captured(h: &TestHandles, value: ColumnValues) {
        stmt_with_captured_columns(h, int_columns(2), value);
    }

    fn stmt_with_captured_columns(
        h: &TestHandles,
        columns: Vec<mssql_tds::query::metadata::ColumnMetadata>,
        value: ColumnValues,
    ) {
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut s = stmt_handle.inner.lock().unwrap();
        s.set_state(STMT_STATE_CURSOR_OPEN);
        s.column_metadata = columns;
        s.row_positioned = true;
        s.last_captured = Some((1, value));
        s.captured_narrow_copy = None;
    }

    #[test]
    fn vector_get_data_uses_native_struct_and_retains_value_after_small_buffer() {
        use crate::api::odbc_types::SqlSsVectorLayout;
        use crate::conversion::vector::buffer_size;
        use mssql_tds::datatypes::sql_vector::SqlVector;
        for value in [
            SqlVector::try_from_f32(vec![1.0, -2.0, 3.5]).unwrap(),
            SqlVector::try_from_f16(vec![1.0, -2.0, 3.5]).unwrap(),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            stmt_with_captured_columns(
                &h,
                vec![crate::conversion::vector::vector_column(
                    3,
                    value.base_type(),
                )],
                ColumnValues::Vector(value.clone()),
            );
            let mut elements = [99.0f32; 3];
            let mut header = SqlSsVectorLayout {
                dimensions: 0,
                base_type: 0,
                data: elements.as_mut_ptr(),
            };
            let mut indicator = -1;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_SS_VECTOR,
                        (&raw mut header).cast(),
                        buffer_size(2) as SqlLen,
                        &raw mut indicator,
                    )
                },
                SQL_ERROR
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                ERR_VECTOR_BUFFER_SIZE,
            );
            assert_eq!(elements, [99.0; 3]);
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_SS_VECTOR,
                        (&raw mut header).cast(),
                        buffer_size(3) as SqlLen,
                        &raw mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(elements, [1.0, -2.0, 3.5]);
            assert_eq!(indicator, buffer_size(3) as SqlLen);
            assert_eq!(header.dimensions, 3);
            assert_eq!(
                header.base_type,
                i32::from(
                    value.base_type()
                        == mssql_tds::datatypes::sqldatatypes::VectorBaseType::Float16
                )
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_SS_VECTOR,
                        (&raw mut header).cast(),
                        buffer_size(3) as SqlLen,
                        &raw mut indicator,
                    )
                },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn vector_get_data_rejects_text_and_delivers_null_without_touching_struct() {
        use mssql_tds::datatypes::sql_vector::SqlVector;
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        let h = TestHandles::with_env_dbc_stmt();
        let vector_column = || {
            vec![crate::conversion::vector::vector_column(
                1,
                VectorBaseType::Float32,
            )]
        };
        stmt_with_captured_columns(
            &h,
            vector_column(),
            ColumnValues::Vector(SqlVector::try_from_f32(vec![1.0]).unwrap()),
        );
        let mut buffer = [0xcc_u8; 32];
        let mut indicator = -1;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    buffer.as_mut_ptr().cast(),
                    32,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_RESTRICTED_DATA_TYPE,
        );
        stmt_with_captured_columns(&h, vector_column(), ColumnValues::Null);
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_SS_VECTOR,
                    buffer.as_mut_ptr().cast(),
                    32,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(indicator, SQL_NULL_DATA);
        assert_eq!(buffer, [0xcc; 32]);
    }

    /// msodbcsql checks the conversion and the vector buffer size from the
    /// column's metadata before reading the value (`sqlcdata.cpp:269`, `:520`),
    /// so a non-variant NULL row fails exactly as a value would. Variants defer
    /// validation until the value is known (`sqlcresl.cpp:389-391`).
    #[test]
    fn vector_get_data_checks_a_null_row_from_column_metadata() {
        use crate::api::sqlstate::SQLSTATE_07006;
        use crate::conversion::vector::{buffer_size, vector_column};
        use mssql_tds::datatypes::sqldatatypes::{TdsDataType, TypeInfo, VectorBaseType};
        let cases = [
            (
                "vector as char",
                1,
                SQL_C_CHAR,
                64,
                ColumnValues::Null,
                Some(SQLSTATE_07006),
            ),
            (
                "undersized vector",
                1,
                SQL_C_SS_VECTOR,
                4,
                ColumnValues::Null,
                Some(*b"22027"),
            ),
            (
                "binary probe",
                1,
                SQL_C_BINARY,
                0,
                ColumnValues::Null,
                Some(*b"22027"),
            ),
            (
                "int as vector",
                2,
                SQL_C_SS_VECTOR,
                64,
                ColumnValues::Null,
                Some(SQLSTATE_07006),
            ),
            (
                "vector",
                1,
                SQL_C_SS_VECTOR,
                buffer_size(3),
                ColumnValues::Null,
                None,
            ),
            (
                "float16 sized by its wire length",
                1,
                SQL_C_SS_VECTOR,
                22,
                ColumnValues::Null,
                None,
            ),
            (
                "NULL variant as vector",
                3,
                SQL_C_SS_VECTOR,
                64,
                ColumnValues::Null,
                None,
            ),
            (
                "int variant as vector",
                3,
                SQL_C_SS_VECTOR,
                64,
                ColumnValues::Int(42),
                Some(SQLSTATE_07006),
            ),
        ];
        for (name, column, target, length, value, expected) in cases {
            let h = TestHandles::with_env_dbc_stmt();
            let base = if length == 22 {
                VectorBaseType::Float16
            } else {
                VectorBaseType::Float32
            };
            let mut columns = vec![vector_column(3, base)];
            columns.extend(int_columns(1));
            let mut variant = int_columns(1).remove(0);
            variant.data_type = TdsDataType::SsVariant;
            variant.type_info = TypeInfo::var_len(TdsDataType::SsVariant, 8016).unwrap();
            columns.push(variant);
            stmt_with_captured_columns(&h, columns, value.clone());
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().last_captured = Some((column.into(), value));
            let mut buffer = [0xccu8; 64];
            let mut indicator: SqlLen = -7;
            let rc = unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    column,
                    target,
                    buffer.as_mut_ptr().cast(),
                    length as SqlLen,
                    &mut indicator,
                )
            };
            match expected {
                Some(state) => {
                    assert_eq!(rc, SQL_ERROR, "{name}");
                    assert_eq!(
                        stmt.inner.lock().unwrap().diag_records[0].sql_state,
                        state,
                        "{name}"
                    );
                    assert_eq!(indicator, -7, "{name}: nothing is written");
                }
                None => {
                    assert_eq!(rc, SQL_SUCCESS, "{name}");
                    assert_eq!(indicator, SQL_NULL_DATA, "{name}");
                }
            }
            assert_eq!(buffer, [0xcc; 64], "{name}: nothing is written");
        }
    }

    /// msodbcsql makes the metadata checks on the requested C type, so a
    /// `SQL_C_DEFAULT` read skips them: a NULL returns `SQL_NULL_DATA` whatever
    /// the buffer, and an undersized value fails in the vector conversion with
    /// `22027` (`VectorConverter.h:94-100`, `:119`) without writing anything.
    #[test]
    fn vector_get_data_default_target_checks_capacity_only_for_a_value() {
        use crate::conversion::vector::{buffer_size, vector_column};
        use mssql_tds::datatypes::sql_vector::SqlVector;
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        let value = ColumnValues::Vector(SqlVector::try_from_f32(vec![1.0, 2.0, 3.0]).unwrap());
        for (row, length, expected) in [
            (ColumnValues::Null, 4, None),
            (ColumnValues::Null, 20, None),
            (value.clone(), 4, Some(ERR_VECTOR_BUFFER_SIZE)),
            (value.clone(), 20, Some(ERR_VECTOR_BUFFER_SIZE)),
            (value, buffer_size(3), None),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let is_null = matches!(row, ColumnValues::Null);
            stmt_with_captured_columns(&h, vec![vector_column(3, VectorBaseType::Float32)], row);
            let mut elements = [99.0f32; 3];
            let mut buffer = [0xccu8; 64];
            unsafe {
                buffer
                    .as_mut_ptr()
                    .cast::<crate::api::odbc_types::SqlSsVectorLayout>()
                    .write_unaligned(crate::api::odbc_types::SqlSsVectorLayout {
                        dimensions: 0,
                        base_type: 0,
                        data: elements.as_mut_ptr(),
                    })
            };
            let before = buffer;
            let mut indicator: SqlLen = -7;
            let rc = unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_DEFAULT,
                    buffer.as_mut_ptr().cast(),
                    length as SqlLen,
                    &mut indicator,
                )
            };
            let case = format!("null={is_null} length={length}");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            match expected {
                Some(diagnostic) => {
                    assert_eq!(rc, SQL_ERROR, "{case}");
                    assert_last_diag(&stmt.inner.lock().unwrap().diag_records, diagnostic);
                    assert_eq!(buffer, before, "{case}: nothing is written");
                    assert_eq!(elements, [99.0; 3], "{case}");
                }
                None if is_null => {
                    assert_eq!(rc, SQL_SUCCESS, "{case}");
                    assert_eq!(indicator, SQL_NULL_DATA, "{case}");
                }
                None => {
                    assert_eq!(rc, SQL_SUCCESS, "{case}");
                    assert_eq!(elements, [1.0, 2.0, 3.0], "{case}");
                }
            }
        }
    }

    fn client_code_page(h: &TestHandles, code_page: u32, warn: bool) {
        let encoding = ClientEncoding::for_code_page(code_page).unwrap();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut state = dbc.inner.lock().unwrap();
        state.client_encoding = encoding;
        state.warn_on_cp_error = warn;
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().text_output = TextOutput {
            encoding,
            warn_on_loss: warn,
        };
    }

    #[test]
    fn client_pending_conversion_preserves_emitted_prefix_and_reports_bad_utf8() {
        let encoding = ClientEncoding::for_code_page(932).unwrap();
        let mut loss_ranges = Vec::new();
        let mut source = None;
        for start in [0, 2] {
            let mut pending = b"OK".to_vec();
            pending.extend_from_slice("あ".as_bytes());
            encode_plp_pending_with_loss(
                &mut pending,
                &mut loss_ranges,
                &mut source,
                start,
                encoding,
                usize::MAX,
            )
            .unwrap();
            assert!(loss_ranges.is_empty());
            assert_eq!(pending, b"OK\x82\xa0");
        }
        let mut pending = b"OK\xff".to_vec();
        assert_eq!(
            encode_plp_pending_with_loss(
                &mut pending,
                &mut loss_ranges,
                &mut source,
                2,
                encoding,
                usize::MAX
            )
            .unwrap_err()
            .state,
            ERR_INVALID_CHARACTER_VALUE.state
        );
        assert_eq!(pending, b"OK\xff");
        let mut pending = b"OK".to_vec();
        encode_plp_pending_with_loss(
            &mut pending,
            &mut loss_ranges,
            &mut source,
            2,
            encoding,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(pending, b"OK");
    }

    #[cfg(unix)]
    #[test]
    fn client_utf32_binary_hex_get_data_resumes_in_encoded_pairs() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 12000, false);
        stmt_with_captured(&h, ColumnValues::Bytes(vec![0xab, 0xcd]));
        let mut output = [0xcc; 11];
        let mut indicator = -99;
        for (expected, remaining, rc) in [
            (b"A\0\0\0B\0\0\0".as_slice(), 16, SQL_SUCCESS_WITH_INFO),
            (b"C\0\0\0D\0\0\0".as_slice(), 8, SQL_SUCCESS),
        ] {
            output.fill(0xcc);
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        10,
                        &mut indicator,
                    )
                },
                rc
            );
            assert_eq!(indicator, remaining);
            assert_eq!(&output[..8], expected);
            assert_eq!(output[8], 0);
            assert_eq!(&output[9..], &[0xcc; 2]);
        }
    }

    #[test]
    fn client_code_page_applies_to_captured_and_direct_buffered_text() {
        for buffered in [false, true] {
            for source in [
                SqlString::new("caf\u{e9} \u{20ac}".as_bytes().to_vec(), EncodingType::Utf8),
                SqlString::new(utf16le("caf\u{e9} \u{20ac}"), EncodingType::Utf16),
            ] {
                let h = TestHandles::with_env_dbc_stmt();
                client_code_page(&h, 1252, false);
                if buffered {
                    stmt_with_buffered_string(&h, source);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let mut state = stmt.inner.lock().unwrap();
                    state.column_metadata = int_columns(8);
                    state
                        .buffered_get_data_row
                        .as_mut()
                        .unwrap()
                        .values
                        .resize(8, None);
                } else {
                    stmt_with_captured(&h, ColumnValues::String(source));
                }
                let mut output = [0xcc; 16];
                let mut indicator = -99;
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            output.as_mut_ptr().cast(),
                            16,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(indicator, 6);
                assert_eq!(&output[..7], b"caf\xe9 \x80\0");
                assert_eq!(output[7], 0xcc);
            }
        }
    }

    #[test]
    fn client_code_page_lengths_and_offsets_are_output_bytes() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 932, false);
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::new(
                utf16le("A\u{3042}B\u{3044}"),
                EncodingType::Utf16,
            )),
        );
        let expected = b"A\x82\xa0B\x82\xa2";
        for (offset, &byte) in expected.iter().enumerate() {
            let mut output = [0xcc; 3];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        2,
                        &mut indicator,
                    )
                },
                if offset + 1 == expected.len() {
                    SQL_SUCCESS
                } else {
                    SQL_SUCCESS_WITH_INFO
                }
            );
            assert_eq!(indicator, (expected.len() - offset) as SqlLen);
            assert_eq!(output, [byte, 0, 0xcc]);
        }
    }

    #[test]
    fn client_code_page_chunk_warnings_only_cover_delivered_loss() {
        for columns in [0, 2, 8] {
            for warn in [false, true] {
                for text in ["ABC你DEF", "A😀BC"] {
                    let h = TestHandles::with_env_dbc_stmt();
                    client_code_page(&h, 1252, warn);
                    let source = SqlString::new(utf16le(text), EncodingType::Utf16);
                    if columns != 0 {
                        stmt_with_buffered_string(&h, source);
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        let mut state = stmt.inner.lock().unwrap();
                        state.column_metadata = int_columns(columns);
                        state
                            .buffered_get_data_row
                            .as_mut()
                            .unwrap()
                            .values
                            .resize(columns, None);
                    } else {
                        stmt_with_captured(&h, ColumnValues::String(source));
                    }
                    let mut probe = [0xcc; 2];
                    let mut probe_length = -99;
                    assert_eq!(
                        unsafe {
                            sql_get_data(
                                h.stmt,
                                1,
                                SQL_C_CHAR,
                                probe.as_mut_ptr().cast(),
                                1,
                                &mut probe_length,
                            )
                        },
                        SQL_SUCCESS_WITH_INFO
                    );
                    assert_eq!(probe, [0, 0xcc]);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    assert_eq!(stmt.inner.lock().unwrap().diag_records.len(), 1);
                    let encoding = ClientEncoding::for_code_page(1252).unwrap();
                    let expected = encoding.encode(text).unwrap();
                    for (offset, &byte) in expected.bytes.iter().enumerate() {
                        let mut output = [0xcc; 3];
                        let mut indicator = -99;
                        let truncated = offset + 1 < expected.bytes.len();
                        assert_eq!(
                            unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_CHAR,
                                    output.as_mut_ptr().cast(),
                                    2,
                                    &mut indicator,
                                )
                            },
                            if truncated {
                                SQL_SUCCESS_WITH_INFO
                            } else {
                                SQL_SUCCESS
                            }
                        );
                        assert_eq!(output, [byte, 0, 0xcc]);
                        assert_eq!(
                            indicator,
                            SqlLen::try_from(expected.bytes.len() - offset).unwrap()
                        );
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        let state = stmt.inner.lock().unwrap();
                        let losses = state
                            .diag_records
                            .iter()
                            .filter(|d| d.sql_state == WARN_CODE_PAGE_CONVERSION_LOSS.state)
                            .count();
                        let loss_start = if text.starts_with("ABC") { 3 } else { 1 };
                        let loss_end =
                            expected.bytes.len() - if text.ends_with("DEF") { 3 } else { 2 };
                        let expected_loss = warn
                            && truncated
                            && expected.had_loss
                            && (loss_start..loss_end).contains(&offset);
                        assert_eq!(
                            losses,
                            usize::from(expected_loss),
                            "{text:?} at byte {offset}"
                        );
                        assert_eq!(
                            state.diag_records.len(),
                            usize::from(truncated) + usize::from(expected_loss)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn client_code_page_loss_is_silent_when_the_result_fits() {
        for warn in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, 1252, warn);
            stmt_with_captured(
                &h,
                ColumnValues::String(SqlString::new(utf16le("\u{4f60}"), EncodingType::Utf16)),
            );
            let mut output = [0xcc; 8];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(indicator, 1);
            #[cfg(target_env = "musl")]
            assert_eq!(&output[..2], b"*\0");
            #[cfg(not(target_env = "musl"))]
            assert_eq!(&output[..2], b"?\0");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                assert!(state.diag_records.is_empty());
            }
            stmt_with_captured(
                &h,
                ColumnValues::String(SqlString::new(b"OK".to_vec(), EncodingType::Utf8)),
            );
            stmt.inner.lock().unwrap().current_row_last_col = 0;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        }
    }

    // Retail Linux msodbcsql 18.7.1.1 reports only 01004 for successful
    // ISO-8859-1 iconv substitution, even with WARN_ON_CP_ERROR enabled.
    #[cfg(any(target_env = "gnu", target_env = "musl"))]
    #[test]
    fn successful_iconv_substitution_matches_native_get_data_diagnostics() {
        for warn in [false, true] {
            for text in ["ABCD", "éABC", "你ABC"] {
                for capacity in [2, 16] {
                    for plp in [false, true] {
                        let h = TestHandles::with_env_dbc_stmt();
                        client_code_page(&h, 28591, warn);
                        if plp {
                            prefetched_text_stream(
                                &h,
                                PlpEncoding::Utf16Text,
                                None,
                                utf16le(text),
                                None,
                            );
                        } else {
                            stmt_with_captured(
                                &h,
                                ColumnValues::String(SqlString::new(
                                    utf16le(text),
                                    EncodingType::Utf16,
                                )),
                            );
                        }
                        let mut output = [0xcc_u8; 17];
                        let mut indicator = -99;
                        let rc = unsafe {
                            crate::api::exports::SQLGetData(
                                h.stmt,
                                1,
                                SQL_C_CHAR,
                                output.as_mut_ptr().cast(),
                                capacity,
                                &mut indicator,
                            )
                        };
                        let expected: &[u8] = match text {
                            "ABCD" => b"ABCD",
                            "éABC" => b"\xe9ABC",
                            #[cfg(target_env = "musl")]
                            _ => b"*ABC",
                            #[cfg(not(target_env = "musl"))]
                            _ => b"?ABC",
                        };
                        let delivered = if capacity == 2 { 1 } else { 4 };
                        assert_eq!(
                            rc,
                            if capacity == 2 {
                                SQL_SUCCESS_WITH_INFO
                            } else {
                                SQL_SUCCESS
                            }
                        );
                        assert_eq!(&output[..delivered], &expected[..delivered]);
                        assert_eq!(output[delivered], 0);
                        assert_eq!(output[capacity as usize], 0xcc);
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        let state = stmt.inner.lock().unwrap();
                        assert_eq!(
                            state
                                .diag_records
                                .iter()
                                .map(|diag| diag.sql_state)
                                .collect::<Vec<_>>(),
                            if capacity == 2 {
                                vec![SQLSTATE_01004]
                            } else {
                                vec![]
                            },
                        );
                        assert_eq!(
                            indicator,
                            if plp && capacity == 2 {
                                SQL_NO_TOTAL
                            } else {
                                4
                            }
                        );
                    }
                }
            }
        }
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 28591, true);
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::new(vec![0xff], EncodingType::Utf8)),
        );
        let mut output = [0xcc_u8; 4];
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    4,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS,
        );
        // Invalid UTF-8 decodes to U+FFFD, which iconv then substitutes.
        #[cfg(target_env = "musl")]
        assert_eq!(&output[..2], b"*\0");
        #[cfg(not(target_env = "musl"))]
        assert_eq!(&output[..2], b"?\0");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    #[test]
    fn client_code_page_does_not_change_wide_or_binary_fetches() {
        for target in [SQL_C_WCHAR, SQL_C_BINARY] {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, 1252, true);
            let wire = utf16le("\u{4f60}\u{1f600}");
            stmt_with_captured(
                &h,
                ColumnValues::String(SqlString::new(wire.clone(), EncodingType::Utf16)),
            );
            let mut output = [0xcc; 16];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        16,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(indicator, wire.len() as SqlLen);
            assert_eq!(&output[..wire.len()], wire.as_slice());
        }
    }

    fn stmt_with_buffered_ints(h: &TestHandles, values: Vec<i32>) {
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(values.len());
            state.row_positioned = true;
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![values]);
        dbc.runtime
            .block_on(client.execute("SELECT buffered row".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.wire.set_owner_for_test(Some(h.stmt));
    }

    fn stmt_with_buffered_values(h: &TestHandles, values: Vec<ColumnValues>) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        state.set_state(STMT_STATE_CURSOR_OPEN);
        state.column_metadata = int_columns(values.len());
        state.row_positioned = true;
        state.buffered_get_data_row = Some(BufferedGetDataRow {
            variant_bases: vec![None; values.len()],
            values: values.into_iter().map(Some).collect(),
            consumed: 0,
            wire_deferred: false,
            next_row_parked: false,
        });
    }

    fn stmt_with_buffered_get_data_row(h: &TestHandles, values: Vec<i32>) {
        stmt_with_buffered_values(h, values.into_iter().map(ColumnValues::Int).collect());
    }

    fn stmt_with_buffered_string(h: &TestHandles, value: SqlString) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        state.set_state(STMT_STATE_CURSOR_OPEN);
        state.column_metadata = int_columns(1);
        state.row_positioned = true;
        state.buffered_get_data_row = Some(BufferedGetDataRow {
            variant_bases: vec![None],
            values: vec![Some(ColumnValues::String(value))],
            consumed: 0,
            wire_deferred: false,
            next_row_parked: false,
        });
    }

    fn stmt_with_buffered_prefix_and_deferred_client(h: &TestHandles) {
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(2);
            state.row_positioned = true;
            state.buffered_get_data_row = Some(BufferedGetDataRow {
                values: vec![Some(ColumnValues::Int(10)), None],
                variant_bases: vec![None, None],
                consumed: 0,
                wire_deferred: false,
                next_row_parked: false,
            });
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows(vec![vec![10, 20]]);
        dbc.runtime
            .block_on(client.execute("SELECT deferred column".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        assert!(matches!(
            client.try_read_row_column(0).unwrap(),
            CursorPoll::Ready(CursorColumn::Value {
                value: ColumnValues::Int(10),
                ..
            })
        ));
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.wire.set_owner_for_test(Some(h.stmt));
    }

    #[test]
    fn terminal_info_promotes_clean_get_data_success() {
        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(1);
            state.row_positioned = true;
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows_with_trailing_tokens(
            vec![vec![7]],
            vec![
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_select_no_more(),
            ],
        );
        dbc.runtime
            .block_on(client.execute("SELECT 7;".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        let mut value = 0_i32;
        let mut indicator = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut value as *mut i32).cast(),
                0,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_SUCCESS_WITH_INFO, "SQLGetData diagnostics: {:?}", {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().diag_records.clone()
        });
        assert_eq!((value, indicator), (7, 4));
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, *b"01003");
        assert_eq!(state.diag_records[0].native_error, 8153);
    }

    #[test]
    fn terminal_info_preserves_existing_get_data_return_codes() {
        for expected in [SQL_SUCCESS_WITH_INFO, SQL_ERROR] {
            let h = TestHandles::with_env_dbc_stmt();
            {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let mut state = stmt.inner.lock().unwrap();
                state.column_metadata = int_columns(1);
                state.current_row_last_col = 1;
            }
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut client = tds_client_from_int_rows_with_trailing_tokens(
                vec![vec![7]],
                vec![info(8153, 10, "terminal warning"), done_select_no_more()],
            );
            dbc.runtime
                .block_on(client.execute("SELECT 7;".to_string(), ()))
                .unwrap();
            assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
            {
                let mut state = dbc.inner.lock().unwrap();
                state.wire.put_client_for_test(client);
                state.wire.set_owner_for_test(Some(h.stmt));
            }

            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            let rc = finish_get_data(stmt, h.stmt, state, 1, expected);

            assert_eq!(rc, expected);
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1);
            assert_eq!(state.diag_records[0].sql_state, *b"01003");
            assert_eq!(state.diag_records[0].native_error, 8153);
        }
    }

    /// `finish_get_data` is reached with a literal `SQL_SUCCESS` from the PLP
    /// completion arm too — the final chunk of a streamed long-data read, not
    /// just the fixed-scalar arms the other terminal-INFO tests cover. That
    /// return is what a classic chunking loop
    /// (`while (rc == SQL_SUCCESS_WITH_INFO) SQLGetData(...)`) reads as
    /// "truncated, call again", so promoting it has to stay safe: the state is
    /// `01003`, not the `01004` that means truncation, and a loop driven by the
    /// return code alone makes one further call that ends on `SQL_NO_DATA`.
    #[test]
    fn terminal_info_promotes_a_completed_plp_read() {
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, InfoMessage, QueryResponse, Row, SqlDataType,
        };

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // One column only: the release peek needs every column of the row read,
        // so a trailing scalar would keep the claim and never reach the INFO.
        let response = QueryResponse::new(
            vec![ColumnDefinition::new("value", SqlDataType::NVarCharMax)],
            vec![Row::new(vec![ColumnValue::NVarCharMax(vec![vec![
                0x41, 0x42, 0x43,
            ]])])],
        );
        let _server = crate::test_support::connect_mock_server_with_trailing_info(
            dbc,
            "SELECT plp_info",
            response,
            vec![InfoMessage::new(
                8153,
                10,
                "Null value is eliminated by an aggregate.",
            )],
        );
        let sql: Vec<u16> = "SELECT plp_info\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into())
            },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);

        // Buffer sized to hold the whole value plus its terminator, so this
        // call completes the stream rather than truncating it.
        let mut buffer = [0_u8; 16];
        let mut indicator = -99;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buffer.as_mut_ptr().cast(),
                buffer.len() as SqlLen,
                &mut indicator,
            )
        };
        assert_eq!(
            rc, SQL_SUCCESS_WITH_INFO,
            "the completed PLP read must carry the terminal INFO"
        );
        assert_eq!(&buffer[..3], b"ABC");

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1);
            assert_eq!(
                state.diag_records[0].sql_state, *b"01003",
                "01003, not the 01004 a chunking loop would read as truncation"
            );
            assert_eq!(state.diag_records[0].native_error, 8153);
        }

        // What a `while (rc == SQL_SUCCESS_WITH_INFO)` loop does next: one more
        // call, which must terminate the loop rather than re-reading the value.
        let mut tail = [0_u8; 16];
        let mut tail_indicator = -99;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    tail.as_mut_ptr().cast(),
                    tail.len() as SqlLen,
                    &mut tail_indicator,
                )
            },
            SQL_NO_DATA,
            "the chunking loop must terminate on the next call"
        );
    }

    /// The terminal-column `SQLGetData` promotion must also hold with a second
    /// result set pending: the peek consumes the INFO before this result set's
    /// DONE, so this call owns it even though the claim is kept.
    #[test]
    fn terminal_info_before_a_second_result_promotes_get_data_success() {
        use mssql_tds::test_client_support::{col_metadata_empty, done_more};

        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(1);
            state.row_positioned = true;
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = tds_client_from_int_rows_with_trailing_tokens(
            vec![vec![7]],
            vec![
                info(8153, 10, "Null value is eliminated by an aggregate."),
                done_more(),
                col_metadata_empty(),
                done_select_no_more(),
            ],
        );
        dbc.runtime
            .block_on(client.execute("SELECT 7; SELECT 1;".to_string(), ()))
            .unwrap();
        assert!(dbc.runtime.block_on(client.next_row_cursor()).unwrap());
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(client);
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        let mut value = 0_i32;
        let mut indicator = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut value as *mut i32).cast(),
                0,
                &mut indicator,
            )
        };
        assert_eq!(
            rc, SQL_SUCCESS_WITH_INFO,
            "the warning belongs to this SQLGetData, not to a later SQLMoreResults"
        );
        assert_eq!(value, 7);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, *b"01003");
        assert_eq!(state.diag_records[0].native_error, 8153);
    }

    #[test]
    fn get_data_reads_complete_buffered_row_without_a_client() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![10, 20, 30]);
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 20);
        assert_eq!(indicator, 4);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.current_row_last_col, 2);
        assert!(state.last_captured.is_none());
        assert!(state.diag_records.is_empty());
    }

    #[test]
    fn buffered_utf16_ascii_delivers_in_one_call() {
        let h = TestHandles::with_env_dbc_stmt();
        let utf16 = "hi"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut values = vec![ColumnValues::Null; 8];
        values[0] = ColumnValues::String(SqlString::new(utf16, EncodingType::Utf16));
        stmt_with_buffered_values(&h, values);
        let mut output = [0_u8; 3];
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    SqlLen::try_from(output.len()).unwrap(),
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(&output, b"hi\0");
        assert_eq!(indicator, 2);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        let row = state.buffered_get_data_row.as_ref().unwrap();
        assert_eq!(row.consumed, 1);
        assert!(state.last_captured.is_none());
    }

    #[test]
    fn cp1252_get_data_resumes_in_source_bytes_and_resets() {
        use mssql_tds::token::tokens::SqlCollation;
        let encoding = EncodingType::LcidBased(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0x0409,
            col_flags: 0,
            sort_id: 0,
        });
        assert!(is_cp1252(&encoding));
        let mut bytes: Vec<u8> = (0..=255).cycle().take(769).collect();
        bytes.splice(0..0, [0xEF, 0xBB, 0xBF, 0xFF, 0xFE, 0xFE, 0xFF]);
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        for source in [bytes, b"ASCII\0tail\0".to_vec(), vec![]] {
            let units: Vec<u16> = SqlString::decode(&source, encoding)
                .encode_utf16()
                .collect();
            assert_eq!(units.len(), source.len());
            for columns in [0, 2, 8] {
                for initial_capacity in [0, 1, 2, 3, 4, 33, 513, source.len() * 2 + 2] {
                    for _ in 0..2 {
                        stmt.inner.lock().unwrap().reset_row_stream();
                        let value = ColumnValues::String(SqlString::new(source.clone(), encoding));
                        if columns == 0 {
                            stmt_with_captured(&h, value);
                        } else {
                            let mut values = vec![ColumnValues::Null; columns];
                            values[0] = value;
                            stmt_with_buffered_values(&h, values);
                        }
                        let mut offset = 0;
                        let mut capacity = initial_capacity;
                        let mut calls = 0;
                        loop {
                            let mut storage = crate::test_support::AlignedBuffer([0xA5_u8; 1604]);
                            let output = storage.0.as_mut_ptr().wrapping_add(1);
                            assert!(!output.cast::<u16>().is_aligned());
                            let mut indicator = -99;
                            let rc = unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_WCHAR,
                                    output.cast(),
                                    capacity as SqlLen,
                                    &mut indicator,
                                )
                            };
                            let remaining = units.len() - offset;
                            let copied = remaining.min((capacity / 2).saturating_sub(1));
                            assert_eq!(indicator, (remaining * 2) as SqlLen);
                            let mut expected = [0xA5_u8; 1604];
                            if capacity >= 2 {
                                for (i, unit) in units[offset..offset + copied]
                                    .iter()
                                    .copied()
                                    .chain(std::iter::once(0))
                                    .enumerate()
                                {
                                    expected[1 + i * 2..3 + i * 2]
                                        .copy_from_slice(&unit.to_ne_bytes());
                                }
                            }
                            assert_eq!(storage.0, expected);
                            offset += copied;
                            calls += 1;
                            let state = stmt.inner.lock().unwrap();
                            if copied == remaining {
                                assert_eq!(rc, SQL_SUCCESS);
                                assert!(state.diag_records.is_empty());
                                assert_eq!(state.partial_text_offset, None);
                                assert_eq!(state.direct_text_target, None);
                                break;
                            }
                            assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
                            assert_eq!(state.diag_records.len(), 1);
                            assert_last_diag(&state.diag_records, WARN_STRING_TRUNCATION);
                            assert_eq!(state.partial_text_offset, Some((1, offset)));
                            assert_eq!(state.direct_text_target, Some((1, SQL_C_WCHAR)));
                            assert!(calls <= units.len() + 2, "chunking must make progress");
                            // Repeat no-progress probes before providing payload capacity.
                            if calls >= 2 {
                                capacity = capacity.max(4);
                            }
                        }
                        assert_eq!(offset, units.len());
                        assert_eq!(
                            unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_WCHAR,
                                    std::ptr::null_mut(),
                                    0,
                                    std::ptr::null_mut(),
                                )
                            },
                            SQL_NO_DATA
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cp1252_probe_does_not_duplicate_unknown_lcid_warning() {
        use mssql_tds::token::tokens::SqlCollation;
        use std::sync::{Arc, Mutex};
        struct LogWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for LogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let logs = Arc::new(Mutex::new(Vec::new()));
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || LogWriter(writer.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let h = TestHandles::with_env_dbc_stmt();
            for capacity in [4, 8, 4, 8] {
                logs.lock().unwrap().clear();
                let value = ColumnValues::String(SqlString::new(
                    vec![0x80, 0x91],
                    EncodingType::LcidBased(SqlCollation {
                        info: 0xFFFFF,
                        lcid_language_id: 0xFFFFF,
                        col_flags: 0,
                        sort_id: 0,
                    }),
                ));
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                stmt.inner.lock().unwrap().reset_row_stream();
                let mut values = vec![ColumnValues::Null; 8];
                values[0] = value;
                stmt_with_buffered_values(&h, values);
                let mut output = [0xAAAA_u16; 4];
                let mut indicator = -99;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_WCHAR,
                        output.as_mut_ptr().cast(),
                        capacity,
                        &mut indicator,
                    )
                };
                assert_eq!(
                    rc,
                    if capacity == 4 {
                        SQL_SUCCESS_WITH_INFO
                    } else {
                        SQL_SUCCESS
                    }
                );
                assert_eq!(indicator, 4);
                assert_eq!(output[0], 0x20AC);
                if capacity == 4 {
                    for (bytes, expected_rc) in [(2, SQL_SUCCESS_WITH_INFO), (4, SQL_SUCCESS)] {
                        output.fill(0xAAAA);
                        assert_eq!(
                            unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_WCHAR,
                                    output.as_mut_ptr().cast(),
                                    bytes,
                                    &mut indicator,
                                )
                            },
                            expected_rc
                        );
                        assert_eq!(indicator, 2);
                        if bytes == 2 {
                            assert_eq!(output, [0, 0xAAAA, 0xAAAA, 0xAAAA]);
                        } else {
                            assert_eq!(output, [0x2018, 0, 0xAAAA, 0xAAAA]);
                        }
                    }
                }
                let log = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
                assert_eq!(log.matches("Unsupported LCID").count(), 1, "{log}");
                assert_eq!(log.lines().count(), 1, "{log}");
            }
        });
    }

    #[test]
    fn cp1252_fast_path_keeps_other_encodings_and_replaces_invalid_utf8() {
        use mssql_tds::token::tokens::SqlCollation;
        let lcid = |info| {
            EncodingType::LcidBased(SqlCollation {
                info,
                lcid_language_id: info as i32,
                col_flags: 0,
                sort_id: 0,
            })
        };
        for (encoding, bytes, expected) in [
            (lcid(0x0419), vec![0xC0], vec![0x0410]),
            (lcid(0x0411), vec![0x82, 0xA0], vec![0x3042]),
            (
                EncodingType::Utf8,
                vec![0xF0, 0x9F, 0x98, 0x80],
                vec![0xD83D, 0xDE00],
            ),
            (EncodingType::Utf8, vec![0x41, 0xFF], vec![0x41, 0xFFFD]),
        ] {
            for columns in [2, 8] {
                let h = TestHandles::with_env_dbc_stmt();
                let mut values = vec![ColumnValues::Null; columns];
                values[0] = ColumnValues::String(SqlString::new(bytes.clone(), encoding));
                stmt_with_buffered_values(&h, values);
                let mut output = [0xAAAA_u16; 4];
                let mut indicator = -99;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_WCHAR,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut indicator,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(indicator, (expected.len() * 2) as SqlLen);
                assert_eq!(&output[..expected.len()], &expected);
                assert_eq!(output[expected.len()], 0);
            }
        }
    }

    #[test]
    fn cp1252_complete_probe_requires_room_and_keeps_other_encodings_out() {
        use mssql_tds::token::tokens::SqlCollation;
        for (encoding, accepted) in [
            (
                EncodingType::LcidBased(SqlCollation {
                    info: 0x0409,
                    lcid_language_id: 0x0409,
                    col_flags: 0,
                    sort_id: 0,
                }),
                true,
            ),
            (
                EncodingType::LcidBased(SqlCollation {
                    info: 0x0419,
                    lcid_language_id: 0x0419,
                    col_flags: 0,
                    sort_id: 0,
                }),
                false,
            ),
            (EncodingType::Utf8, false),
        ] {
            let value = ColumnValues::String(SqlString::new(vec![0x80, 0x91], encoding));
            for capacity in 0..=7 {
                let mut output = [0xAAAA_u16; 4];
                let mut indicator = -99;
                let delivered = unsafe {
                    try_write_complete_buffered_string(
                        &value,
                        SQL_C_WCHAR,
                        output.as_mut_ptr().cast(),
                        capacity,
                        &mut indicator,
                    )
                };
                assert_eq!(delivered, accepted && capacity >= 6);
                if delivered {
                    assert_eq!(output, [0x20AC, 0x2018, 0, 0xAAAA]);
                    assert_eq!(indicator, 4);
                } else {
                    assert_eq!(output, [0xAAAA; 4]);
                    assert_eq!(indicator, -99);
                }
            }
        }
    }

    #[test]
    fn wide_get_data_preserves_raw_units_and_progress() {
        for units in [
            vec![0xD800_u16],
            vec![0xDC00],
            vec![0xFEFF, 0xFFFE, 0, 0xD800, 0x61, 0xDC00, 0],
            vec![0xD83D, 0xDE00],
            vec![],
        ] {
            for columns in [0, 2, 8] {
                for capacity in [2, units.len() + 1, units.len() + 2] {
                    let h = TestHandles::with_env_dbc_stmt();
                    let value = ColumnValues::String(SqlString::new(
                        units.iter().flat_map(|unit| unit.to_le_bytes()).collect(),
                        EncodingType::Utf16,
                    ));
                    if columns > 0 {
                        let mut values = vec![ColumnValues::Null; columns];
                        values[0] = value;
                        stmt_with_buffered_values(&h, values);
                    } else {
                        stmt_with_captured(&h, value);
                    }
                    let mut offset = 0;
                    loop {
                        let mut output = vec![0xAAAA_u16; capacity + 1];
                        let mut indicator = -99;
                        let rc = unsafe {
                            sql_get_data(
                                h.stmt,
                                1,
                                SQL_C_WCHAR,
                                output.as_mut_ptr().cast(),
                                (capacity * 2) as SqlLen,
                                &mut indicator,
                            )
                        };
                        let remaining = units.len() - offset;
                        let consumed = remaining.min(capacity - 1);
                        assert_eq!(indicator, (remaining * 2) as SqlLen);
                        assert_eq!(&output[..consumed], &units[offset..offset + consumed]);
                        assert_eq!(output[consumed], 0);
                        assert!(output[consumed + 1..].iter().all(|unit| *unit == 0xAAAA));
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        let state = stmt.inner.lock().unwrap();
                        if consumed == remaining {
                            assert_eq!(rc, SQL_SUCCESS);
                            assert!(state.diag_records.is_empty());
                            assert_eq!(state.partial_text_offset, None);
                            assert_eq!(state.direct_text_target, None);
                            break;
                        }
                        assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
                        assert_last_diag(&state.diag_records, WARN_STRING_TRUNCATION);
                        assert!(consumed > 0);
                        offset += consumed;
                        assert_eq!(state.partial_text_offset, Some((1, offset)));
                        assert_eq!(state.direct_text_target, Some((1, SQL_C_WCHAR)));
                    }
                    for _ in 0..2 {
                        let mut output = [0xAAAA_u16; 2];
                        let mut indicator = -99;
                        assert_eq!(
                            unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_WCHAR,
                                    output.as_mut_ptr().cast(),
                                    4,
                                    &mut indicator,
                                )
                            },
                            SQL_NO_DATA
                        );
                        assert_eq!(output, [0xAAAA; 2]);
                        assert_eq!(indicator, -99);
                    }
                }
            }
        }
    }

    #[test]
    fn complete_wide_copy_rejects_odd_bytes_without_writing() {
        for bytes in [vec![0], vec![0, 0xD8, 0]] {
            let value = ColumnValues::String(SqlString::new(bytes, EncodingType::Utf16));
            let mut output = [0xAAAA_u16; 4];
            let mut indicator = -99;
            assert!(!unsafe {
                try_write_complete_buffered_string(
                    &value,
                    SQL_C_WCHAR,
                    output.as_mut_ptr().cast(),
                    8,
                    &mut indicator,
                )
            });
            assert_eq!(output, [0xAAAA; 4]);
            assert_eq!(indicator, -99);
        }
    }

    #[test]
    fn narrow_get_data_keeps_lossy_surrogate_conversion() {
        for unit in [0xD800_u16, 0xDC00] {
            let h = TestHandles::with_env_dbc_stmt();
            stmt_with_captured(
                &h,
                ColumnValues::String(SqlString::new(
                    unit.to_le_bytes().to_vec(),
                    EncodingType::Utf16,
                )),
            );
            let mut output = [0xAA_u8; 5];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        output.len() as SqlLen,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(indicator, 3);
            assert_eq!(output, [0xEF, 0xBF, 0xBD, 0, 0xAA]);
        }
    }

    #[test]
    fn buffered_decimal_delivers_odbc_text_in_one_call() {
        use mssql_tds::datatypes::decoder::DecimalParts;

        let h = TestHandles::with_env_dbc_stmt();
        let mut values = vec![ColumnValues::Null; 8];
        values[0] = ColumnValues::Decimal(DecimalParts::from_string("0.4500", 18, 4).unwrap());
        stmt_with_buffered_values(&h, values);
        let mut output = [0_u8; 6];
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    SqlLen::try_from(output.len()).unwrap(),
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(&output, b".4500\0");
        assert_eq!(indicator, 5);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner
                .lock()
                .unwrap()
                .buffered_get_data_row
                .as_ref()
                .unwrap()
                .consumed,
            1
        );
    }

    #[test]
    fn buffered_typed_conversion_handles_a_non_exact_target() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_values(&h, vec![ColumnValues::Int(42)]);
        let mut output = 0_i64;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SBIGINT,
                    (&mut output as *mut i64).cast(),
                    SqlLen::try_from(std::mem::size_of_val(&output)).unwrap(),
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(output, 42);
        assert_eq!(
            indicator,
            SqlLen::try_from(std::mem::size_of::<i64>()).unwrap()
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        let row = state.spare_get_data_row.as_ref().unwrap();
        assert_eq!(row.values[0], None);
        assert_eq!(row.consumed, 1);
    }

    #[test]
    fn completed_direct_string_returns_its_allocation_to_the_spare_row() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_string(&h, SqlString::new(b"abcdef".to_vec(), EncodingType::Utf8));
        let mut first = [0_u8; 4];
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    first.as_mut_ptr().cast(),
                    first.len() as SqlLen,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.partial_text_offset, Some((1, 3)));
            assert_eq!(state.direct_text_target, Some((1, SQL_C_CHAR)));
        }
        let mut second = [0_u8; 4];
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    second.as_mut_ptr().cast(),
                    second.len() as SqlLen,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.direct_text_target, None);
        let value = state
            .spare_get_data_row
            .as_ref()
            .and_then(|row| row.values.first())
            .and_then(Option::as_ref);
        assert!(matches!(value, Some(ColumnValues::String(value)) if value.bytes == b"abcdef"));
    }

    #[test]
    fn buffered_get_data_soft_failure_keeps_value_for_retry() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_BINARY,
                    (&mut value as *mut i32).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 42);
    }

    #[test]
    fn buffered_get_data_preserves_variant_base_for_probe() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .buffered_get_data_row
            .as_mut()
            .unwrap()
            .variant_bases[0] = Some(TdsDataType::Int4);
        let mut probe = 0_u8;
        let mut indicator = 0;

        // The probe reports truncation because the 4-byte value is still
        // undelivered (AB#47537); this assertion was SQL_SUCCESS until that was
        // fixed. Everything this test is actually about -- the base type
        // surviving, and the value staying resident and re-readable -- is
        // unchanged.
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_BINARY,
                    (&mut probe as *mut u8).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(indicator, 4);
        assert_eq!(
            stmt.inner
                .lock()
                .unwrap()
                .diag_records
                .last()
                .unwrap()
                .sql_state,
            SQLSTATE_01004
        );
        assert_eq!(
            stmt.inner.lock().unwrap().last_variant_base,
            Some((1, TdsDataType::Int4))
        );
        {
            let state = stmt.inner.lock().unwrap();
            assert!(state.last_captured.is_none());
            assert!(state.buffered_get_data_row.as_ref().unwrap().values[0].is_some());
        }
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_BINARY,
                    (&mut probe as *mut u8).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );

        let mut value = 0_i32;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 42);
    }

    #[test]
    fn buffered_vector_binary_probe_is_a_buffer_size_error_and_retains_value() {
        use crate::conversion::vector::buffer_size;
        let h = TestHandles::with_env_dbc_stmt();
        let value =
            mssql_tds::datatypes::sql_vector::SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap();
        stmt_with_buffered_values(&h, vec![ColumnValues::Vector(value)]);
        let mut indicator: SqlLen = -7;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                std::ptr::null_mut(),
                0,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_VECTOR_BUFFER_SIZE,
        );

        let mut bytes = vec![0u8; buffer_size(2)];
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                bytes.as_mut_ptr().cast(),
                bytes.len() as SqlLen,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(indicator, buffer_size(2) as SqlLen);
        let result =
            unsafe { crate::conversion::vector::read(bytes.as_mut_ptr().cast(), indicator) }
                .unwrap();
        assert_eq!(result.as_f32(), Some(&[1.0, -2.0][..]));
    }

    /// The buffered fast path in `sql_get_data_safe` answers the probe before
    /// `write_captured_column` is ever reached, so it needs its own coverage:
    /// the tests around `write_captured_column` all kept passing while this site
    /// silently reopened AB#47537 after #446 landed. Asserts the same contract
    /// on the same shape mssql-python hits.
    #[test]
    fn buffered_binary_probe_reports_truncation_and_leaves_value_resident() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        let mut probe = 0_u8;
        let mut indicator: SqlLen = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                (&mut probe as *mut u8).cast(),
                0,
                &mut indicator,
            )
        };
        assert_eq!(
            rc, SQL_SUCCESS_WITH_INFO,
            "a buffered-row probe must report truncation, not claim delivery"
        );
        assert_eq!(indicator, 4);
        assert_eq!(
            stmt.inner
                .lock()
                .unwrap()
                .diag_records
                .last()
                .unwrap()
                .sql_state,
            SQLSTATE_01004
        );

        // Bytes remain, so the column must not have been retired.
        let mut value = 0_i32;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                crate::api::odbc_types::SQL_C_SLONG,
                (&mut value as *mut i32).cast(),
                0,
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(value, 42);
    }

    #[test]
    fn buffered_typed_get_data_preserves_variant_base() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .buffered_get_data_row
            .as_mut()
            .unwrap()
            .variant_bases[0] = Some(TdsDataType::Int4);
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 42);
        assert_eq!(
            stmt.inner.lock().unwrap().last_variant_base,
            Some((1, TdsDataType::Int4))
        );
    }

    #[test]
    fn get_data_serves_prefix_then_resumes_deferred_column() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_prefix_and_deferred_client(&h);
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 10);

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 20);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert!(state.buffered_get_data_row.is_none());
        let row = state.spare_get_data_row.as_ref().unwrap();
        assert!(row.wire_deferred);
        assert!(row.values.iter().all(Option::is_none));
        assert_eq!(row.consumed, 1);
    }

    #[test]
    fn direct_deferred_access_discards_buffered_prefix() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_prefix_and_deferred_client(&h);
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 20);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert!(state.buffered_get_data_row.is_none());
        let row = state.spare_get_data_row.as_ref().unwrap();
        assert!(row.wire_deferred);
        assert!(row.values.iter().all(Option::is_none));
        assert_eq!(state.current_row_last_col, 2);
        drop(state);
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
    }

    #[test]
    fn resume_row_to_column_keeps_ready_client_installed_and_captures_value() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_ints(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };

        assert_eq!(resume_row_to_column(stmt, h.stmt, 1), SQL_SUCCESS);

        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.wire.client().is_some());
            assert_eq!(state.wire.statement_owner(), Some(h.stmt));
        }
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.last_captured, Some((1, ColumnValues::Int(42))));
        assert_eq!(state.last_variant_base, None);
        assert!(!state.row_exhausted);
        assert_eq!(state.partial_text_offset, None);
    }

    #[test]
    fn get_data_resolves_a_buffered_cursor_column() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_ints(&h, vec![42]);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut value = 0_i32;
        let mut indicator = 0;

        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 42);
        assert_eq!(indicator, 4);
        assert!(dbc.inner.lock().unwrap().wire.client().is_some());
    }

    #[test]
    fn resume_row_to_column_restores_client_after_pending_fallback() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_ints(&h, vec![10, 17]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };

        assert_eq!(resume_row_to_column(stmt, h.stmt, 1), SQL_SUCCESS);

        let dbc_state = dbc.inner.lock().unwrap();
        assert!(dbc_state.wire.client().is_some());
        assert_eq!(dbc_state.wire.statement_owner(), Some(h.stmt));
        drop(dbc_state);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.last_captured, Some((1, ColumnValues::Int(10))));
        assert!(state.has_state(STMT_STATE_CURSOR_OPEN));
        assert!(state.diag_records.is_empty());
    }

    /// The byte count a probe reports for each value kind. Variable-length
    /// values report their real size; fixed-width values report their wire
    /// width; anything without a defined binary form reports SQL_NO_TOTAL so
    /// the caller falls back to reading without a size hint.
    #[test]
    fn binary_length_covers_the_value_kinds() {
        use mssql_tds::datatypes::column_values::{
            SqlDate, SqlDateTime2, SqlMoney, SqlSmallMoney, SqlTime, SqlXml,
        };
        use mssql_tds::datatypes::decoder::DecimalParts;
        use mssql_tds::datatypes::sql_string::SqlString;

        let cases: &[(ColumnValues, SqlLen)] = &[
            (ColumnValues::Bytes(vec![1, 2, 3]), 3),
            // A SqlString holds the bytes as they came off the wire, so a
            // four-character UTF-16 string is eight bytes.
            (
                ColumnValues::String(SqlString::from_utf8_string("abcd".to_string())),
                8,
            ),
            (
                ColumnValues::Xml(SqlXml {
                    bytes: vec![0x41, 0x42],
                }),
                2,
            ),
            (ColumnValues::Bit(true), 1),
            (ColumnValues::TinyInt(1), 1),
            (ColumnValues::SmallInt(1), 2),
            (ColumnValues::Int(1), 4),
            (ColumnValues::Real(1.0), 4),
            (ColumnValues::BigInt(1), 8),
            (ColumnValues::Float(1.0), 8),
            (ColumnValues::Uuid(uuid::Uuid::nil()), 16),
            (ColumnValues::Null, SQL_NO_TOTAL),
            // The catch-all group. It is not only the temporal types: decimal
            // and numeric land here too, because this driver has no binary
            // encoding for them either. The parity note in
            // `.github/instructions/mssql-odbc.instructions.md` names this exact
            // set, so pin it here rather than leaving the doc as the only record.
            (
                ColumnValues::Decimal(DecimalParts::new(true, 10, 2, 123)),
                SQL_NO_TOTAL,
            ),
            (
                ColumnValues::Numeric(DecimalParts::new(true, 18, 4, 123_456)),
                SQL_NO_TOTAL,
            ),
            (
                ColumnValues::Date(SqlDate::create(738_685).unwrap()),
                SQL_NO_TOTAL,
            ),
            (
                ColumnValues::Time(SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                }),
                SQL_NO_TOTAL,
            ),
            (
                ColumnValues::DateTime2(SqlDateTime2 {
                    days: 738_685,
                    time: SqlTime {
                        time_nanoseconds: 0,
                        scale: 7,
                    },
                }),
                SQL_NO_TOTAL,
            ),
            // Money is the counter-example that keeps the boundary honest: it is
            // a fixed-source type like the rows above, but it *does* have an
            // explicit arm, so it reports a byte count rather than SQL_NO_TOTAL.
            (
                ColumnValues::Money(SqlMoney {
                    lsb_part: 123_400,
                    msb_part: 0,
                }),
                8,
            ),
            (
                ColumnValues::SmallMoney(SqlSmallMoney { int_val: 123_400 }),
                4,
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(binary_length(value), *expected, "{value:?}");
        }
    }

    #[test]
    fn remaining_binary_length_applies_offsets_only_to_deliverable_bytes() {
        assert_eq!(
            remaining_binary_length(&ColumnValues::Bytes(vec![1, 2, 3, 4, 5]), 2),
            3
        );
        assert_eq!(remaining_binary_length(&ColumnValues::Int(1), 2), 4);
        assert_eq!(
            remaining_binary_length(&ColumnValues::Null, 2),
            SQL_NO_TOTAL
        );
    }

    #[test]
    fn complete_buffered_strings_copy_only_for_matching_full_buffers() {
        use mssql_tds::datatypes::sql_string::SqlString;

        let narrow = ColumnValues::String(SqlString::new(b"hello".to_vec(), EncodingType::Utf8));
        let mut narrow_out = [0_u8; 6];
        let mut indicator = 0;
        assert!(unsafe {
            try_write_complete_buffered_string(
                &narrow,
                SQL_C_CHAR,
                narrow_out.as_mut_ptr().cast(),
                narrow_out.len() as SqlLen,
                &mut indicator,
            )
        });
        assert_eq!(&narrow_out, b"hello\0");
        assert_eq!(indicator, 5);
        assert!(!unsafe {
            try_write_complete_buffered_string(
                &narrow,
                SQL_C_CHAR,
                narrow_out.as_mut_ptr().cast(),
                5,
                &mut indicator,
            )
        });

        let wide_bytes = "hi"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let wide = ColumnValues::String(SqlString::new(wide_bytes, EncodingType::Utf16));
        let mut wide_out = [0_u16; 3];
        assert!(unsafe {
            try_write_complete_buffered_string(
                &wide,
                SQL_C_WCHAR,
                wide_out.as_mut_ptr().cast(),
                std::mem::size_of_val(&wide_out) as SqlLen,
                &mut indicator,
            )
        });
        assert_eq!(wide_out, [b'h' as u16, b'i' as u16, 0]);
        assert_eq!(indicator, 4);

        for buffer_length in -1..SqlLen::try_from(std::mem::size_of_val(&wide_out)).unwrap() {
            wide_out.fill(0xAAAA);
            indicator = -99;
            assert!(!unsafe {
                try_write_complete_buffered_string(
                    &wide,
                    SQL_C_WCHAR,
                    wide_out.as_mut_ptr().cast(),
                    buffer_length,
                    &mut indicator,
                )
            });
            assert_eq!(wide_out, [0xAAAA; 3]);
            assert_eq!(indicator, -99);
        }

        let mut utf8_out = [0_u8; 3];
        assert!(unsafe {
            try_write_complete_buffered_string(
                &wide,
                SQL_C_CHAR,
                utf8_out.as_mut_ptr().cast(),
                utf8_out.len() as SqlLen,
                &mut indicator,
            )
        });
        assert_eq!(&utf8_out, b"hi\0");
        assert_eq!(indicator, 2);

        let non_ascii_bytes = "\u{e9}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let non_ascii = ColumnValues::String(SqlString::new(non_ascii_bytes, EncodingType::Utf16));
        assert!(!unsafe {
            try_write_complete_buffered_string(
                &non_ascii,
                SQL_C_CHAR,
                utf8_out.as_mut_ptr().cast(),
                utf8_out.len() as SqlLen,
                &mut indicator,
            )
        });

        let empty = ColumnValues::String(SqlString::new(Vec::new(), EncodingType::Utf16));
        let mut empty_out = [0xAA_u8; 2];
        for buffer_length in [0, 1] {
            assert!(!unsafe {
                try_write_complete_buffered_string(
                    &empty,
                    SQL_C_WCHAR,
                    empty_out.as_mut_ptr().cast(),
                    buffer_length,
                    &mut indicator,
                )
            });
            assert_eq!(empty_out, [0xAA, 0xAA]);
        }
        assert!(unsafe {
            try_write_complete_buffered_string(
                &empty,
                SQL_C_WCHAR,
                empty_out.as_mut_ptr().cast(),
                std::mem::size_of_val(&empty_out) as SqlLen,
                &mut indicator,
            )
        });
        assert_eq!(empty_out, [0, 0]);
        assert_eq!(indicator, 0);
    }

    #[test]
    fn complete_buffered_number_uses_odbc_text_without_allocating() {
        use mssql_tds::datatypes::decoder::DecimalParts;

        for (input, expected) in [
            ("0.4500", ".4500"),
            ("-0.1250", "-.1250"),
            ("42.0000", "42.0000"),
        ] {
            let decimal = ColumnValues::Decimal(DecimalParts::from_string(input, 18, 4).unwrap());
            let mut output = [0_u8; 16];
            let mut indicator = 0;

            assert!(unsafe {
                try_write_complete_buffered_number(
                    &decimal,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    output.len() as SqlLen,
                    &mut indicator,
                    TextOutput::UTF8,
                )
            });
            assert_eq!(
                std::str::from_utf8(&output[..expected.len()]).unwrap(),
                expected
            );
            assert_eq!(output[expected.len()], 0);
            assert_eq!(indicator, expected.len() as SqlLen);
        }
    }

    /// The direct helper delivers only what fits: a value that would truncate
    /// or overflow must leave both outputs untouched, because the captured path
    /// then answers it. A wide value lands whole at an odd address, and a null
    /// indicator is skipped.
    #[test]
    fn complete_buffered_number_writes_nothing_unless_it_fits() {
        let value = number_value_dec("12.3400", 18, 4);
        for (target_type, buffer_length) in [
            (SQL_C_CHAR, 5),
            (SQL_C_CHAR, 1),
            (SQL_C_CHAR, 0),
            (SQL_C_WCHAR, 11),
            (SQL_C_WCHAR, 3),
        ] {
            let mut output = [0xAA_u8; 16];
            let mut indicator: SqlLen = -7;
            assert!(!unsafe {
                try_write_complete_buffered_number(
                    &value,
                    target_type,
                    output.as_mut_ptr().cast(),
                    buffer_length,
                    &mut indicator,
                    TextOutput::UTF8,
                )
            });
            assert_eq!(output, [0xAA; 16], "{target_type} {buffer_length}");
            assert_eq!(indicator, -7, "{target_type} {buffer_length}");
        }

        // 12.3400 into 6 wide characters drops two zeros and fits.
        let mut output = [0xAA_u8; 16];
        assert!(unsafe {
            try_write_complete_buffered_number(
                &value,
                SQL_C_WCHAR,
                output.as_mut_ptr().add(1).cast(),
                13,
                std::ptr::null_mut(),
                TextOutput::UTF8,
            )
        });
        let mut expected = vec![0xAA];
        expected.extend("12.34\0".bytes().flat_map(|b| [b, 0]));
        expected.resize(16, 0xAA);
        assert_eq!(output.as_slice(), expected.as_slice());
    }

    fn number_value_dec(text: &str, precision: u8, scale: u8) -> ColumnValues {
        use mssql_tds::datatypes::decoder::DecimalParts;
        ColumnValues::Decimal(DecimalParts::from_string(text, precision, scale).unwrap())
    }

    fn number_value_num(text: &str, precision: u8, scale: u8) -> ColumnValues {
        use mssql_tds::datatypes::decoder::DecimalParts;
        ColumnValues::Numeric(DecimalParts::from_string(text, precision, scale).unwrap())
    }

    fn number_value_money(scaled: i64) -> ColumnValues {
        ColumnValues::Money(mssql_tds::datatypes::column_values::SqlMoney {
            lsb_part: scaled as i32,
            msb_part: (scaled >> 32) as i32,
        })
    }

    /// Positions `h`'s statement on a fresh buffered row holding `value` in
    /// column 1, padded to `width` columns.
    fn number_row(h: &TestHandles, value: &ColumnValues, width: usize) {
        let mut values = vec![ColumnValues::Int(0); width];
        values[0] = value.clone();
        stmt_with_buffered_values(h, values);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        state.current_row_last_col = 0;
        state.last_captured = None;
        state.partial_text_offset = None;
    }

    const UNTOUCHED_LENGTH: SqlLen = -12_345;

    #[derive(Debug)]
    struct NumberRead {
        rc: SqlReturn,
        state: Option<[u8; 5]>,
        length: SqlLen,
        bytes: Vec<u8>,
    }

    /// One `SQLGetData` of column 1 into a `buffer_length`-byte buffer of
    /// `0xAA`, through the exported entry point.
    fn read_number(h: &TestHandles, target_type: SqlSmallInt, buffer_length: usize) -> NumberRead {
        let mut bytes = vec![0xAA_u8; buffer_length.max(1)];
        let mut length = UNTOUCHED_LENGTH;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                target_type,
                bytes.as_mut_ptr().cast(),
                buffer_length as SqlLen,
                &mut length,
            )
        };
        bytes.truncate(buffer_length);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = (rc != SQL_SUCCESS && rc != SQL_NO_DATA).then(|| {
            stmt.inner
                .lock()
                .unwrap()
                .diag_records
                .last()
                .unwrap()
                .sql_state
        });
        NumberRead {
            rc,
            state,
            length,
            bytes,
        }
    }

    /// `text` and its terminator as `target_type` bytes, then `0xAA` up to
    /// `buffer_length`.
    fn number_bytes(text: &str, target_type: SqlSmallInt, buffer_length: usize) -> Vec<u8> {
        let mut bytes: Vec<u8> = if target_type == SQL_C_WCHAR {
            text.bytes().chain([0]).flat_map(|b| [b, 0]).collect()
        } else {
            text.bytes().chain([0]).collect()
        };
        bytes.resize(buffer_length, 0xAA);
        bytes
    }

    /// msodbcsql 18.7.1.1's own answers (`SQL_DRIVER_VER` 18.07.0001), copied
    /// from a probe over odbc32 that called `SQLGetData` on `SELECT CAST(...)`
    /// into every buffer size from 0 bytes up: `E` is `22003`, `F<text>` is
    /// `SQL_SUCCESS` with that text and its own length, `T<length>:<text>` is
    /// `01004` with that text and the full length in bytes. `D` marks parity
    /// deviation 58: msodbcsql returns `SQL_SUCCESS` with integer digits cut
    /// off, where this driver reports `22003`.
    #[allow(clippy::type_complexity)]
    fn msodbcsql_get_data_number_text() -> Vec<(ColumnValues, SqlSmallInt, &'static str)> {
        use mssql_tds::datatypes::column_values::SqlSmallMoney;
        let dec = number_value_dec;
        let num = number_value_num;
        let money = number_value_money;
        vec![
            (
                dec("12.3400", 18, 4),
                SQL_C_CHAR,
                "E E T7:1 T7:12 T7:12 T7:12.3 F12.34 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                dec("12.3400", 18, 4),
                SQL_C_WCHAR,
                "E E E E T14:1 T14:1 T14:12 T14:12 T14:12 T14:12 T14:12.3 T14:12.3 F12.34 F12.34 F12.340 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                dec("123.4567", 18, 4),
                SQL_C_CHAR,
                "E E T8:1 T8:12 T8:123 T8:123 T8:123.4 T8:123.45 T8:123.456 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567",
            ),
            (
                dec("123.4567", 18, 4),
                SQL_C_WCHAR,
                "E E E E T16:1 T16:1 T16:12 T16:12 T16:123 T16:123 T16:123 T16:123 T16:123.4 T16:123.4 T16:123.45 T16:123.45 T16:123.456 T16:123.456 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567 F123.4567",
            ),
            (
                dec("-12.3400", 18, 4),
                SQL_C_CHAR,
                "E E T8:- T8:-1 T8:-12 T8:-12 T8:-12.3 F-12.34 F-12.340 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400",
            ),
            (
                dec("-12.3400", 18, 4),
                SQL_C_WCHAR,
                "E E E E T16:- T16:- T16:-1 T16:-1 T16:-12 T16:-12 T16:-12 T16:-12 T16:-12.3 T16:-12.3 F-12.34 F-12.34 F-12.340 F-12.340 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400 F-12.3400",
            ),
            (
                dec("0.5000", 18, 4),
                SQL_C_CHAR,
                "E E T5:0 F.5 F.50 F.500 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000",
            ),
            (
                dec("0.5000", 18, 4),
                SQL_C_WCHAR,
                "E E E E T10:0 T10:0 F.5 F.5 F.50 F.50 F.500 F.500 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000",
            ),
            (
                dec("-0.5000", 18, 4),
                SQL_C_CHAR,
                "E E T6:0 T6:0 F-.5 F-.50 F-.500 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000",
            ),
            (
                dec("-0.5000", 18, 4),
                SQL_C_WCHAR,
                "E E E E T12:0 T12:0 T12:0 T12:0 F-.5 F-.5 F-.50 F-.50 F-.500 F-.500 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000 F-.5000",
            ),
            (
                dec("1234567.0000", 18, 4),
                SQL_C_CHAR,
                "E E E E E E E E F1234567 F1234567 F1234567.0 F1234567.00 F1234567.000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000",
            ),
            (
                dec("1234567.0000", 18, 4),
                SQL_C_WCHAR,
                "E E E E D D D D D D D D D D D D F1234567 F1234567 F1234567 F1234567 F1234567.0 F1234567.0 F1234567.00 F1234567.00 F1234567.000 F1234567.000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000 F1234567.0000",
            ),
            (
                dec("12345", 5, 0),
                SQL_C_CHAR,
                "E E E E E E F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345",
            ),
            (
                dec("12345", 5, 0),
                SQL_C_WCHAR,
                "E E E E D D D D D D D D F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345",
            ),
            (
                dec("-1.2345678901234567890123456789012345678", 38, 37),
                SQL_C_CHAR,
                "E E T40:- T40:-1 T40:-1 T40:-1.2 T40:-1.23 T40:-1.234 T40:-1.2345 T40:-1.23456 T40:-1.234567 T40:-1.2345678 T40:-1.23456789 T40:-1.234567890 T40:-1.2345678901 T40:-1.23456789012 T40:-1.234567890123 T40:-1.2345678901234 T40:-1.23456789012345 T40:-1.234567890123456 T40:-1.2345678901234567 T40:-1.23456789012345678 T40:-1.234567890123456789 T40:-1.2345678901234567890",
            ),
            (
                dec("-1.2345678901234567890123456789012345678", 38, 37),
                SQL_C_WCHAR,
                "E E E E T80:- T80:- T80:-1 T80:-1 T80:-1 T80:-1 T80:-1.2 T80:-1.2 T80:-1.23 T80:-1.23 T80:-1.234 T80:-1.234 T80:-1.2345 T80:-1.2345 T80:-1.23456 T80:-1.23456 T80:-1.234567 T80:-1.234567 T80:-1.2345678 T80:-1.2345678 T80:-1.23456789 T80:-1.23456789 T80:-1.234567890 T80:-1.234567890 T80:-1.2345678901 T80:-1.2345678901 T80:-1.23456789012 T80:-1.23456789012 T80:-1.234567890123 T80:-1.234567890123 T80:-1.2345678901234 T80:-1.2345678901234 T80:-1.23456789012345 T80:-1.23456789012345 T80:-1.234567890123456 T80:-1.234567890123456 T80:-1.2345678901234567 T80:-1.2345678901234567 T80:-1.23456789012345678 T80:-1.23456789012345678 T80:-1.234567890123456789 T80:-1.234567890123456789 T80:-1.2345678901234567890",
            ),
            (
                num("12.3400", 18, 4),
                SQL_C_CHAR,
                "E E T7:1 T7:12 T7:12 T7:12.3 F12.34 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                num("12.3400", 18, 4),
                SQL_C_WCHAR,
                "E E E E T14:1 T14:1 T14:12 T14:12 T14:12 T14:12 T14:12.3 T14:12.3 F12.34 F12.34 F12.340 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                money(123_400),
                SQL_C_CHAR,
                "E E E T7:12 T7:12. T7:12.3 F12.34 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                money(123_400),
                SQL_C_WCHAR,
                "E E E E E E T14:12 T14:12 T14:12. T14:12. T14:12.3 T14:12.3 F12.34 F12.34 F12.340 F12.340 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400 F12.3400",
            ),
            (
                money(i64::MIN),
                SQL_C_CHAR,
                "E E E E E E E E E E E E E E E E E T21:-922337203685477 T21:-922337203685477. T21:-922337203685477.5 T21:-922337203685477.58 T21:-922337203685477.580 F-922337203685477.5808 F-922337203685477.5808",
            ),
            (
                money(i64::MIN),
                SQL_C_WCHAR,
                "E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E E T42:-922337203685477 T42:-922337203685477 T42:-922337203685477. T42:-922337203685477. T42:-922337203685477.5 T42:-922337203685477.5 T42:-922337203685477.58 T42:-922337203685477.58 T42:-922337203685477.580 T42:-922337203685477.580 F-922337203685477.5808 F-922337203685477.5808 F-922337203685477.5808",
            ),
            (
                ColumnValues::SmallMoney(SqlSmallMoney { int_val: 5_000 }),
                SQL_C_CHAR,
                "E E T5:0 F.5 F.50 F.500 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000",
            ),
            (
                ColumnValues::SmallMoney(SqlSmallMoney { int_val: 5_000 }),
                SQL_C_WCHAR,
                "E E E E T10:0 T10:0 F.5 F.5 F.50 F.50 F.500 F.500 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000 F.5000",
            ),
            (
                ColumnValues::Int(12_345),
                SQL_C_CHAR,
                "E E E E E E F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345",
            ),
            (
                ColumnValues::Int(12_345),
                SQL_C_WCHAR,
                "E E E E E E E E E E E E F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345 F12345",
            ),
            (
                ColumnValues::Bit(true),
                SQL_C_CHAR,
                "E E F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1",
            ),
            (
                ColumnValues::Bit(true),
                SQL_C_WCHAR,
                "E E E E F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1 F1",
            ),
        ]
    }

    /// Every probed value, target and buffer size, through a one-column row
    /// (the captured path) and a nine-column row (the direct path), against
    /// msodbcsql's literal answers. The call after a `01004` finds nothing
    /// left (an empty success), and the one after that, or after a success or
    /// a `22003`, is `SQL_NO_DATA`.
    #[test]
    fn get_data_number_text_matches_msodbcsql() {
        let mut checked = 0;
        for width in [1, 9] {
            for (value, target_type, answers) in msodbcsql_get_data_number_text() {
                let h = TestHandles::with_env_dbc_stmt();
                let unit = if target_type == SQL_C_WCHAR { 2 } else { 1 };
                for (buffer_length, answer) in answers.split(' ').enumerate() {
                    let case = format!("{value:?} {target_type} {buffer_length} {width}");
                    number_row(&h, &value, width);
                    let read = read_number(&h, target_type, buffer_length);
                    let truncated = match answer.as_bytes()[0] {
                        b'E' | b'D' => {
                            assert_eq!(read.rc, SQL_ERROR, "{case}");
                            assert_eq!(read.state, Some(*b"22003"), "{case}");
                            assert_eq!(read.length, UNTOUCHED_LENGTH, "{case}");
                            assert!(read.bytes.iter().all(|&b| b == 0xAA), "{case}");
                            false
                        }
                        b'F' => {
                            let text = &answer[1..];
                            assert_eq!(read.rc, SQL_SUCCESS, "{case}");
                            assert_eq!(read.length, (text.len() * unit) as SqlLen, "{case}");
                            assert_eq!(
                                read.bytes,
                                number_bytes(text, target_type, buffer_length),
                                "{case}"
                            );
                            false
                        }
                        _ => {
                            let (length, text) = answer[1..].split_once(':').unwrap();
                            assert_eq!(read.rc, SQL_SUCCESS_WITH_INFO, "{case}");
                            assert_eq!(read.state, Some(*b"01004"), "{case}");
                            assert_eq!(read.length, length.parse::<SqlLen>().unwrap(), "{case}");
                            assert_eq!(
                                read.bytes,
                                number_bytes(text, target_type, buffer_length),
                                "{case}"
                            );
                            true
                        }
                    };
                    if truncated {
                        let rest = read_number(&h, target_type, 64);
                        assert_eq!(rest.rc, SQL_SUCCESS, "{case}");
                        assert_eq!(rest.length, 0, "{case}");
                        assert_eq!(rest.bytes, number_bytes("", target_type, 64), "{case}");
                    }
                    assert_eq!(read_number(&h, target_type, 64).rc, SQL_NO_DATA, "{case}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 1_900, "{checked}");
    }

    /// What msodbcsql answers after a `01004` on a number, measured against
    /// 18.7.1.1 for each follow-up target: an empty success whatever the type,
    /// except a character buffer with no room for the terminator (`01004`,
    /// still drained) and a type the number cannot convert to (`07006`, still
    /// drained). `SQL_C_NUMERIC` is not implemented for `SQLGetData` here at
    /// all (`HYC00`), drained or not.
    #[test]
    fn get_data_after_a_truncated_number_finds_nothing_left() {
        use crate::api::odbc_types::SQL_C_NUMERIC;

        let value = number_value_dec("12.3400", 18, 4);
        let empty_char = |read: &NumberRead, target_type, buffer_length| {
            assert_eq!(read.rc, SQL_SUCCESS);
            assert_eq!(read.length, 0);
            assert_eq!(read.bytes, number_bytes("", target_type, buffer_length));
        };
        for width in [1, 9] {
            let h = TestHandles::with_env_dbc_stmt();
            let truncate = |target_type, buffer_length| {
                number_row(&h, &value, width);
                assert_eq!(
                    read_number(&h, target_type, buffer_length).rc,
                    SQL_SUCCESS_WITH_INFO
                );
            };

            let short = |target_type| if target_type == SQL_C_WCHAR { 6 } else { 3 };
            for target_type in [SQL_C_CHAR, SQL_C_WCHAR] {
                truncate(target_type, short(target_type));
                let no_room = read_number(&h, target_type, 0);
                assert_eq!(no_room.rc, SQL_SUCCESS_WITH_INFO);
                assert_eq!(no_room.state, Some(*b"01004"));
                assert_eq!(no_room.length, 0);
                let one_unit = if target_type == SQL_C_WCHAR { 2 } else { 1 };
                empty_char(
                    &read_number(&h, target_type, one_unit),
                    target_type,
                    one_unit,
                );
                assert_eq!(read_number(&h, target_type, 64).rc, SQL_NO_DATA);
            }

            for (first, then) in [(SQL_C_CHAR, SQL_C_WCHAR), (SQL_C_WCHAR, SQL_C_CHAR)] {
                truncate(first, short(first));
                empty_char(&read_number(&h, then, 64), then, 64);
                assert_eq!(read_number(&h, first, 64).rc, SQL_NO_DATA);
            }

            for target_type in [SQL_C_SLONG, SQL_C_BINARY] {
                truncate(SQL_C_CHAR, 3);
                let read = read_number(&h, target_type, 8);
                assert_eq!(read.rc, SQL_SUCCESS, "{target_type}");
                assert_eq!(read.length, 0, "{target_type}");
                assert_eq!(read.bytes, [0xAA; 8], "{target_type}");
                assert_eq!(read_number(&h, SQL_C_CHAR, 64).rc, SQL_NO_DATA);
            }

            for (target_type, state) in [
                (SQL_C_TYPE_DATE, *b"07006"),
                (SQL_C_GUID, *b"07006"),
                (SQL_C_NUMERIC, *b"HYC00"),
            ] {
                truncate(SQL_C_CHAR, 3);
                let read = read_number(&h, target_type, 32);
                assert_eq!(read.rc, SQL_ERROR, "{target_type}");
                assert_eq!(read.state, Some(state), "{target_type}");
                assert_eq!(read.bytes, [0xAA; 32], "{target_type}");
                empty_char(&read_number(&h, SQL_C_CHAR, 64), SQL_C_CHAR, 64);
            }

            // A 22003 consumes the column whatever is asked next.
            for target_type in [SQL_C_CHAR, SQL_C_SLONG, SQL_C_BINARY] {
                number_row(&h, &value, width);
                assert_eq!(read_number(&h, SQL_C_CHAR, 1).rc, SQL_ERROR);
                assert_eq!(read_number(&h, target_type, 64).rc, SQL_NO_DATA);
            }

            // No length pointer: msodbcsql truncates and drains all the same.
            number_row(&h, &value, width);
            let mut output = [0xAA_u8; 3];
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        3,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(&output, b"12\0");
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        3,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(&output, b"\x002\0");
        }
    }

    /// A nine-column row delivers a fitting number straight from the buffered
    /// row, leaving the value there; one that truncates, a one-column row and
    /// a null target take it into the captured path instead.
    #[test]
    fn get_data_number_routes_a_fitting_wide_row_value_directly() {
        let value = number_value_dec("12.3400", 18, 4);
        let h = TestHandles::with_env_dbc_stmt();
        let value_left_in_row = || {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            state
                .buffered_get_data_row
                .as_ref()
                .is_some_and(|row| row.values[0].is_some())
        };
        for (width, target_type, buffer_length, direct) in [
            (9, SQL_C_CHAR, 64, true),
            (9, SQL_C_WCHAR, 128, true),
            (9, SQL_C_CHAR, 6, true),
            (9, SQL_C_CHAR, 5, false),
            (1, SQL_C_CHAR, 64, false),
        ] {
            let case = format!("{width} {target_type} {buffer_length}");
            number_row(&h, &value, width);
            let read = read_number(&h, target_type, buffer_length);
            assert!(
                read.rc == SQL_SUCCESS || read.rc == SQL_SUCCESS_WITH_INFO,
                "{case}"
            );
            assert_eq!(value_left_in_row(), direct, "{case}");
        }

        number_row(&h, &value, 9);
        let mut length = UNTOUCHED_LENGTH;
        let rc =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_CHAR, std::ptr::null_mut(), 64, &mut length) };
        assert_eq!(rc, SQL_SUCCESS);
        assert!(!value_left_in_row());
    }

    /// msodbcsql 18.7.1.1's typed follow-ups after a `01004`, on values out of
    /// range for most of those types: an empty success for every type the
    /// number converts to, without the `22003` or `01S07` a first call would
    /// report, and `07006`, still drained, for the time types.
    #[test]
    fn get_data_after_a_truncated_number_converts_nothing() {
        use crate::api::odbc_types::{
            SQL_C_BIT, SQL_C_DOUBLE, SQL_C_FLOAT, SQL_C_SBIGINT, SQL_C_SSHORT, SQL_C_STINYINT,
            SQL_C_TYPE_TIME, SQL_C_UTINYINT,
        };

        let values = [
            (number_value_dec("12345678901.5", 18, 1), 12),
            (number_value_money(3_002_500), 6),
            (number_value_num("-40000.75", 10, 2), 7),
        ];
        for width in [1, 9] {
            let h = TestHandles::with_env_dbc_stmt();
            for (value, short) in &values {
                let case = |target_type| format!("{value:?} {target_type} {width}");
                for target_type in [
                    SQL_C_STINYINT,
                    SQL_C_UTINYINT,
                    SQL_C_SSHORT,
                    SQL_C_SLONG,
                    SQL_C_SBIGINT,
                    SQL_C_BIT,
                    SQL_C_FLOAT,
                    SQL_C_DOUBLE,
                ] {
                    number_row(&h, value, width);
                    let first = read_number(&h, SQL_C_CHAR, *short);
                    assert_eq!(first.rc, SQL_SUCCESS_WITH_INFO, "{}", case(target_type));
                    let read = read_number(&h, target_type, 32);
                    assert_eq!(read.rc, SQL_SUCCESS, "{}", case(target_type));
                    assert_eq!(read.length, 0, "{}", case(target_type));
                    assert_eq!(read.bytes, [0xAA; 32], "{}", case(target_type));
                    assert_eq!(read_number(&h, SQL_C_CHAR, 64).rc, SQL_NO_DATA);
                }
                for target_type in [SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP] {
                    number_row(&h, value, width);
                    read_number(&h, SQL_C_CHAR, *short);
                    let read = read_number(&h, target_type, 32);
                    assert_eq!(read.rc, SQL_ERROR, "{}", case(target_type));
                    assert_eq!(read.state, Some(*b"07006"), "{}", case(target_type));
                    assert_eq!(read.bytes, [0xAA; 32], "{}", case(target_type));
                    assert_eq!(read_number(&h, SQL_C_CHAR, 64).length, 0);
                }
            }
        }
    }

    /// A NULL target pointer keeps the general text path, unchanged by
    /// AB#52304: the full length is reported (not the length `12.3400` would
    /// have after dropping zeros to fit 6 bytes) and the column consumed.
    /// Windows' Driver Manager answers this call with `HY009` before it
    /// reaches a driver.
    #[test]
    fn get_data_number_into_a_null_target_keeps_the_general_path() {
        let h = TestHandles::with_env_dbc_stmt();
        for width in [1, 9] {
            for buffer_length in [10, 6] {
                number_row(&h, &number_value_dec("12.3400", 18, 4), width);
                let mut length = UNTOUCHED_LENGTH;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        std::ptr::null_mut(),
                        buffer_length,
                        &mut length,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS, "{width} {buffer_length}");
                assert_eq!(length, 7, "{width} {buffer_length}");
                assert_eq!(
                    read_number(&h, SQL_C_CHAR, 64).rc,
                    SQL_NO_DATA,
                    "{width} {buffer_length}"
                );
            }

            // A follow-up after a 01004 has nothing left whatever the target
            // pointer: a null one reports length 0 like any other follow-up,
            // and still `01004` with no room for the terminator.
            number_row(&h, &number_value_dec("12.3400", 18, 4), width);
            assert_eq!(
                read_number(&h, SQL_C_CHAR, 3).rc,
                SQL_SUCCESS_WITH_INFO,
                "{width}"
            );
            for (buffer_length, expected) in [(0, SQL_SUCCESS_WITH_INFO), (10, SQL_SUCCESS)] {
                let mut length = UNTOUCHED_LENGTH;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        std::ptr::null_mut(),
                        buffer_length,
                        &mut length,
                    )
                };
                assert_eq!(rc, expected, "{width} {buffer_length}");
                assert_eq!(length, 0, "{width} {buffer_length}");
            }
            assert_eq!(read_number(&h, SQL_C_CHAR, 64).rc, SQL_NO_DATA, "{width}");
        }
    }

    /// A narrow client whose text is not ASCII keeps the general path's plain
    /// truncation: UTF-32LE text, its full length, `01004` and no `22003`, and
    /// the next call returns the rest of the text, as it always has.
    #[cfg(unix)]
    #[test]
    fn get_data_number_for_a_non_ascii_narrow_client_keeps_plain_truncation() {
        let encoding =
            crate::conversion::client_encoding::ClientEncoding::for_code_page(12000).unwrap();
        let h = TestHandles::with_env_dbc_stmt_encoding(encoding);
        for width in [1, 9] {
            number_row(&h, &ColumnValues::Int(12_345), width);
            let read = read_number(&h, SQL_C_CHAR, 9);
            assert_eq!(read.rc, SQL_SUCCESS_WITH_INFO, "{width}");
            assert_eq!(read.length, 20, "{width}");
            assert_eq!(&read.bytes[..8], b"1\0\0\x002\0\0\0", "{width}");
            let rest = read_number(&h, SQL_C_CHAR, 64);
            assert_eq!(rest.rc, SQL_SUCCESS, "{width}");
            assert_eq!(rest.length, 12, "{width}");
            assert_eq!(&rest.bytes[..12], b"3\0\0\x004\0\0\x005\0\0\0", "{width}");
            assert_eq!(read_number(&h, SQL_C_CHAR, 64).rc, SQL_NO_DATA, "{width}");
        }
    }

    /// No number delivered as text allocates on a buffered row, through either
    /// path: a fit cold, and a truncation, an out-of-range and the drained
    /// follow-up once diagnostic storage is warm (`post_diag` pushes into a
    /// `Vec` whose capacity `free_errors` keeps).
    #[test]
    #[cfg_attr(miri, ignore = "allocations are not counted under Miri")]
    fn get_data_number_text_does_not_allocate() {
        use crate::test_support::allocations_during;
        use mssql_tds::datatypes::column_values::SqlSmallMoney;

        let (_, counted) = allocations_during(|| String::from("counter check"));
        assert!(
            counted.is_some_and(|n| n > 0),
            "the allocation counter works"
        );
        let values = [
            number_value_dec("-12.3400", 18, 4),
            number_value_num("0.5000", 18, 4),
            number_value_money(-123_400),
            ColumnValues::SmallMoney(SqlSmallMoney { int_val: 5_000 }),
            ColumnValues::Int(-12_345),
            ColumnValues::Bit(true),
        ];
        let mut checked = 0;
        let mut outcomes = std::collections::BTreeSet::new();
        for width in [1, 9] {
            for value in &values {
                for target_type in [SQL_C_CHAR, SQL_C_WCHAR] {
                    let h = TestHandles::with_env_dbc_stmt();
                    let unit = if target_type == SQL_C_WCHAR { 2 } else { 1 };
                    number_row(&h, value, width);
                    let mut output = [0xAA_u8; 128];
                    let mut length: SqlLen = 0;
                    let read = |buffer_length: usize,
                                output: &mut [u8; 128],
                                length: &mut SqlLen| unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            target_type,
                            output.as_mut_ptr().cast(),
                            buffer_length as SqlLen,
                            length,
                        )
                    };
                    let (rc, fits) = allocations_during(|| read(128, &mut output, &mut length));
                    assert_eq!(rc, SQL_SUCCESS);
                    assert_eq!(fits, Some(0), "{value:?} {target_type} {width}");
                    // Warm the diagnostic storage, then measure each outcome.
                    number_row(&h, value, width);
                    let _ = read(unit, &mut output, &mut length);
                    for buffer_length in [unit, 3 * unit, 4 * unit] {
                        number_row(&h, value, width);
                        let (rc, allocations) =
                            allocations_during(|| read(buffer_length, &mut output, &mut length));
                        assert_eq!(
                            allocations,
                            Some(0),
                            "{value:?} {target_type} {buffer_length}"
                        );
                        outcomes.insert(rc);
                        if rc == SQL_SUCCESS_WITH_INFO {
                            let (rc, allocations) =
                                allocations_during(|| read(128, &mut output, &mut length));
                            assert_eq!(rc, SQL_SUCCESS);
                            assert_eq!(allocations, Some(0), "drained {value:?} {target_type}");
                        }
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 6 * 2 * 3);
        assert_eq!(
            outcomes,
            [SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SQL_ERROR].into()
        );
    }

    /// While the wire still holds unread data, a truncated number keeps the
    /// statement's claim on it until the follow-up consumes the column, as a
    /// truncated string does; a fit or a `22003` consumes it at once.
    #[test]
    fn get_data_number_text_releases_busy_when_the_column_is_consumed() {
        for (first_buffer, follow_up) in [(3, true), (1, false), (64, false)] {
            let h = TestHandles::with_env_dbc_stmt();
            stmt_with_buffered_values(&h, vec![number_value_dec("12.3400", 18, 4)]);
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![
                mssql_tds::test_client_support::col_metadata_empty(),
                mssql_tds::test_client_support::done_no_more(),
            ]);
            dbc.runtime
                .block_on(client.execute("SELECT 12.34;".to_string(), ()))
                .unwrap();
            {
                let mut dbc_state = dbc.inner.lock().unwrap();
                dbc_state.wire.put_client_for_test(client);
                dbc_state.wire.set_owner_for_test(Some(h.stmt));
            }
            let owner = || dbc.inner.lock().unwrap().wire.statement_owner();

            read_number(&h, SQL_C_CHAR, first_buffer);
            if follow_up {
                assert_eq!(owner(), Some(h.stmt), "{first_buffer}");
                assert_eq!(read_number(&h, SQL_C_CHAR, 64).rc, SQL_SUCCESS);
            }
            assert!(owner().is_none(), "{first_buffer}");
        }
    }

    #[test]
    fn exact_buffered_scalar_writes_only_matching_c_type() {
        let mut bytes = [0_u8; 9];
        let target = unsafe { bytes.as_mut_ptr().add(1).cast() };
        let mut indicator = 0;

        assert!(unsafe {
            try_write_exact_buffered_scalar(
                &ColumnValues::Int(42),
                SQL_C_SLONG,
                target,
                &mut indicator,
            )
        });
        assert_eq!(unsafe { target.cast::<i32>().read_unaligned() }, 42);
        assert_eq!(indicator, std::mem::size_of::<i32>() as SqlLen);
        assert!(!unsafe {
            try_write_exact_buffered_scalar(
                &ColumnValues::Int(42),
                SQL_C_SBIGINT,
                target,
                &mut indicator,
            )
        });
    }

    #[test]
    fn exact_buffered_scalars_write_each_supported_layout() {
        use std::mem::MaybeUninit;

        use mssql_tds::datatypes::column_values::{
            SqlDate, SqlDateTime2, SqlDateTimeOffset, SqlTime,
        };

        macro_rules! check {
            ($value:expr, $target_type:expr, $target_rust_type:ty, $expected:expr) => {{
                let value = $value;
                let mut output = MaybeUninit::<$target_rust_type>::uninit();
                let mut indicator = 0;
                assert!(unsafe {
                    try_write_exact_buffered_scalar(
                        &value,
                        $target_type,
                        output.as_mut_ptr().cast(),
                        &mut indicator,
                    )
                });
                assert_eq!(
                    indicator,
                    SqlLen::try_from(std::mem::size_of::<$target_rust_type>()).unwrap()
                );
                assert_eq!(unsafe { output.assume_init() }, $expected);
            }};
        }

        check!(ColumnValues::Bit(true), SQL_C_BIT, u8, 1);
        check!(ColumnValues::TinyInt(2), SQL_C_UTINYINT, u8, 2);
        check!(ColumnValues::SmallInt(-3), SQL_C_SSHORT, i16, -3);
        check!(ColumnValues::BigInt(-4), SQL_C_SBIGINT, i64, -4);
        check!(ColumnValues::Real(5.5), SQL_C_FLOAT, f32, 5.5);
        check!(ColumnValues::Float(-6.5), SQL_C_DOUBLE, f64, -6.5);

        let date = SqlDate::create(0).unwrap();
        check!(
            ColumnValues::Date(date),
            SQL_C_TYPE_DATE,
            SqlDateStruct,
            SqlDateStruct {
                year: 1,
                month: 1,
                day: 1,
            }
        );
        let time = SqlTime {
            time_nanoseconds: 0,
            scale: 7,
        };
        check!(
            ColumnValues::Time(time.clone()),
            SQL_C_SS_TIME2,
            SqlSsTime2Struct,
            SqlSsTime2Struct::default()
        );
        let datetime2 = SqlDateTime2 {
            days: 0,
            time: time.clone(),
        };
        check!(
            ColumnValues::DateTime2(datetime2.clone()),
            SQL_C_TYPE_TIMESTAMP,
            SqlTimestampStruct,
            SqlTimestampStruct {
                year: 1,
                month: 1,
                day: 1,
                ..SqlTimestampStruct::default()
            }
        );
        let datetimeoffset = SqlDateTimeOffset {
            datetime2,
            offset: 90,
        };
        check!(
            ColumnValues::DateTimeOffset(datetimeoffset),
            SQL_C_SS_TIMESTAMPOFFSET,
            SqlSsTimestampoffsetStruct,
            SqlSsTimestampoffsetStruct {
                year: 1,
                month: 1,
                day: 1,
                hour: 1,
                minute: 30,
                timezone_hour: 1,
                timezone_minute: 30,
                ..SqlSsTimestampoffsetStruct::default()
            }
        );

        let uuid = uuid::Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
        let (data1, data2, data3, data4) = uuid.as_fields();
        check!(
            ColumnValues::Uuid(uuid),
            SQL_C_GUID,
            SqlGuid,
            SqlGuid {
                data1,
                data2,
                data3,
                data4: *data4,
            }
        );
    }

    /// A zero-length SQL_C_BINARY read reports the available length and leaves
    /// the value resident, so the caller can still read it for real afterwards.
    /// This is the probe mssql-python issues on every sql_variant column, and on
    /// every binary column of its Arrow fetch path.
    ///
    /// Bytes were left undelivered, so it is a truncation: reporting plain
    /// SQL_SUCCESS told mssql-python the value had landed in the zero-length
    /// buffer it passed, which it then read out of bounds (AB#47537).
    #[test]
    fn get_data_binary_probe_reports_length_without_consuming() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Int(7));

        let mut ind: SqlLen = 0;
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 4);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_01004);
        }

        // The value survived the probe.
        let mut out: i32 = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                crate::api::odbc_types::SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(out, 7);
    }

    /// A value with no bytes has nothing left to deliver, so the probe is not a
    /// truncation — and it consumed the column, so a repeat reports
    /// SQL_NO_DATA. msodbcsql 18.6.2.1 answers an empty `varbinary` the same
    /// way.
    #[test]
    fn get_data_binary_probe_on_empty_value_succeeds_and_consumes_the_column() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Bytes(Vec::new()));

        let mut ind: SqlLen = 1;
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, 0);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert!(s.diag_records.is_empty());
        }

        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_NO_DATA);
    }

    /// The shape mssql-python's Arrow fetch hits on a `binary(9)` column: the
    /// probe must not report the bytes as delivered, and the column stays
    /// readable so the caller can grow its buffer and come back.
    #[test]
    fn get_data_binary_probe_on_bytes_reports_truncation() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Bytes(b"asdfghjkl".to_vec()));

        let mut ind: SqlLen = 0;
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 9);

        // Bytes are still pending, so a repeat repeats the answer rather than
        // reporting the column consumed.
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 9);
    }

    #[test]
    fn get_data_binary_probe_after_a_partial_read_reports_remaining_bytes() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Bytes(b"asdfghjkl".to_vec()));

        let mut out = [0_u8; 4];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                out.as_mut_ptr().cast(),
                out.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 9);
        assert_eq!(&out, b"asdf");

        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 5);

        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                out.as_mut_ptr().cast(),
                out.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, 5);
        assert_eq!(&out, b"ghjk");

        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                out.as_mut_ptr().cast(),
                out.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, 1);
        assert_eq!(out[0], b'l');
    }

    /// `SQL_NO_TOTAL` is a third case, distinct from both a byte count and
    /// zero: the value has bytes but this driver cannot say how many, which is
    /// still a truncation. `binary_length` returns it for every temporal
    /// variant.
    ///
    /// Without this the `available == 0` gate could be loosened to
    /// `available <= 0` and the suite would stay green while `SQL_NO_TOTAL`
    /// silently started consuming the column and claiming full delivery — the
    /// exact confusion that caused AB#47537.
    #[test]
    fn get_data_binary_probe_on_unknown_length_reports_truncation() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(
            &h,
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 738_685,
                time: SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                },
            }),
        );
        // Guard the premise: this test is only meaningful while the value maps
        // to SQL_NO_TOTAL rather than a byte count.
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            let (_, value) = s.last_captured.as_ref().unwrap();
            assert_eq!(binary_length(value), SQL_NO_TOTAL);
        }

        let mut ind: SqlLen = 0;
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, SQL_NO_TOTAL);
        {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = stmt.inner.lock().unwrap();
            assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_01004);
        }

        // Unknown length means bytes remain, so the value stays resident.
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        assert_eq!(ind, SQL_NO_TOTAL);
    }

    #[test]
    fn get_data_binary_probe_reports_null() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);

        let mut ind: SqlLen = 0;
        let ret =
            unsafe { sql_get_data(h.stmt, 1, SQL_C_BINARY, std::ptr::null_mut(), 0, &mut ind) };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, SQL_NULL_DATA);
    }

    #[test]
    fn get_data_null_preserves_character_buffers_and_retry_state() {
        for target in [SQL_C_CHAR, SQL_C_WCHAR] {
            for capacity in [0, 1, 2, 3, 32] {
                for buffered in [false, true] {
                    let h = TestHandles::with_env_dbc_stmt();
                    if buffered {
                        stmt_with_buffered_values(
                            &h,
                            vec![ColumnValues::Null, ColumnValues::Int(42)],
                        );
                    } else {
                        stmt_with_captured(&h, ColumnValues::Null);
                    }
                    let mut buffer = [0x7Eu8; 34];
                    let ptr = unsafe { buffer.as_mut_ptr().add(1) }.cast();
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                h.stmt,
                                1,
                                target,
                                ptr,
                                capacity,
                                std::ptr::null_mut(),
                            )
                        },
                        SQL_ERROR
                    );
                    assert_eq!(buffer, [0x7E; 34]);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    {
                        let state = stmt.inner.lock().unwrap();
                        assert_last_diag(&state.diag_records, ERR_INDICATOR_REQUIRED);
                        assert_eq!(state.current_row_last_col, 0);
                    }
                    let mut indicator = -99;
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                h.stmt,
                                1,
                                target,
                                ptr,
                                capacity,
                                &mut indicator,
                            )
                        },
                        SQL_SUCCESS
                    );
                    assert_eq!(indicator, SQL_NULL_DATA);
                    assert_eq!(buffer, [0x7E; 34]);
                    {
                        let state = stmt.inner.lock().unwrap();
                        assert!(state.diag_records.is_empty());
                        assert!(state.last_captured.is_none());
                        assert!(state.partial_text_offset.is_none());
                        assert_eq!(state.current_row_last_col, 1);
                    }
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                h.stmt,
                                1,
                                target,
                                ptr,
                                capacity,
                                &mut indicator,
                            )
                        },
                        SQL_NO_DATA
                    );
                    assert_eq!(buffer, [0x7E; 34]);
                }
            }
        }
    }

    /// SQLGetData on a NULL reports SQL_NULL_DATA for any valid C target and
    /// leaves a fixed-width buffer untouched. The buffer is nonzero-length, so
    /// this is a data fetch rather than the SQL_C_BINARY length probe above.
    #[test]
    fn get_data_null_reports_null_data_for_any_valid_target() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);

        let mut buf = [0xAAu8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, SQL_NULL_DATA);

        // A fixed-width target's buffer is left untouched on NULL.
        assert_eq!(buf, [0xAAu8; 8]);

        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert!(
            s.diag_records.is_empty(),
            "NULL must not raise a diagnostic: {:?}",
            s.diag_records
        );
    }

    /// C-type legality is settled before the value is looked at, so an invalid
    /// TargetType is HY003 even over a NULL. msodbcsql behaves the same way.
    #[test]
    fn get_data_null_still_rejects_invalid_target_type() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                9999,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HY003);
    }

    /// Only the zero-length probe is supported; asking for binary data is still
    /// unimplemented.
    #[test]
    fn get_data_binary_with_buffer_is_not_implemented() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Int(7));

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_BINARY,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HYC00);
    }

    #[test]
    fn get_data_typed_integer_target() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Int(-2_000_000));

        let mut out: i32 = 0;
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                std::mem::size_of::<i32>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(out, -2_000_000);
        assert_eq!(ind, std::mem::size_of::<i32>() as SqlLen);
    }

    /// Seeds column 1 with `metadata` and an already-captured `value`, for the
    /// `SQL_C_DEFAULT` tests below, which need a column whose SQL type is
    /// something other than the `int` [`stmt_with_captured`] describes.
    fn stmt_with_captured_column(
        h: &TestHandles,
        metadata: Vec<mssql_tds::query::metadata::ColumnMetadata>,
        value: ColumnValues,
    ) {
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut s = stmt_handle.inner.lock().unwrap();
        s.set_state(STMT_STATE_CURSOR_OPEN);
        s.column_metadata = metadata;
        s.row_positioned = true;
        s.last_captured = Some((1, value));
    }

    /// `int_columns(1)` retyped as `column_type` on the wire, so `odbc_sql_type`
    /// reports the SQL type that column would carry.
    fn column_of(column_type: TdsDataType) -> Vec<mssql_tds::query::metadata::ColumnMetadata> {
        let mut metadata = int_columns(1);
        metadata[0].data_type = column_type;
        metadata[0].type_info.tds_type = column_type;
        metadata
    }

    /// AB#47815: `SQL_C_DEFAULT` resolves from the column's SQL type instead of
    /// being rejected with `HYC00`, so an `int` column delivers through
    /// `SQL_C_SLONG` exactly as if the application had named it — the same
    /// answer `SQLBindCol` + `SQLFetch` gives for the same placeholder.
    #[test]
    fn get_data_default_resolves_from_the_column_type() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Int(-2_000_000));

        let mut out: i32 = 0;
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                (&mut out as *mut i32).cast(),
                std::mem::size_of::<i32>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(out, -2_000_000);
        assert_eq!(ind, std::mem::size_of::<i32>() as SqlLen);
    }

    /// The resolver is shared with `SQLBindParameter` and `SQLFetchScroll`, so
    /// its registered deviation from msodbcsql's `Sql2CDefault` reaches this
    /// path too: a wide character column resolves to `SQL_C_WCHAR`, where
    /// msodbcsql resolves to its ANSI `SQL_C_CHAR`.
    #[test]
    fn get_data_default_resolves_a_wide_column_to_wchar() {
        use mssql_tds::datatypes::sql_string::SqlString;

        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured_column(
            &h,
            column_of(TdsDataType::NVarChar),
            ColumnValues::String(SqlString::from_utf8_string("hi".into())),
        );

        let mut out = [0 as SqlWChar; 8];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                out.as_mut_ptr().cast(),
                std::mem::size_of_val(&out) as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(&out[..2], "hi".encode_utf16().collect::<Vec<_>>());
        assert_eq!(out[2], 0, "SQL_C_WCHAR delivery is nul-terminated");
        // UTF-16 bytes, not the two UTF-8 ones SQL_C_CHAR would report.
        assert_eq!(ind, 4);
    }

    /// The declared ODBC version has to reach the resolver through
    /// `SQLGetData`, not just through `resolve_default_c_type` itself.
    /// `SQL_SS_TIME2` is the mapping that moves with it: `SQL_C_SS_TIME2` at
    /// 3.8, `SQL_C_BINARY` below it. Hardcoding either version flips one of the
    /// two assertions below.
    fn get_data_time_column_as_default(version: OdbcVersion) -> (SqlReturn, SqlSsTime2Struct) {
        use mssql_tds::datatypes::column_values::SqlTime;

        let h = TestHandles::with_env_dbc_stmt_version(version as u32);
        // 13:45:30.1234567 in 100 ns ticks since midnight.
        let ticks = (13 * 3600 + 45 * 60 + 30) * 10_000_000 + 1_234_567;
        stmt_with_captured_column(
            &h,
            column_of(TdsDataType::TimeN),
            ColumnValues::Time(SqlTime {
                time_nanoseconds: ticks,
                scale: 7,
            }),
        );

        let mut out = SqlSsTime2Struct::default();
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                (&mut out as *mut SqlSsTime2Struct).cast(),
                std::mem::size_of::<SqlSsTime2Struct>() as SqlLen,
                &mut ind,
            )
        };
        (ret, out)
    }

    #[test]
    fn get_data_default_follows_the_declared_odbc_version() {
        assert_eq!(
            get_data_time_column_as_default(OdbcVersion::Odbc3_80),
            (
                SQL_SUCCESS,
                SqlSsTime2Struct {
                    hour: 13,
                    minute: 45,
                    second: 30,
                    fraction: 123_456_700,
                }
            ),
            "3.8 resolves SQL_SS_TIME2 to the typed SQL_C_SS_TIME2"
        );
        assert_eq!(
            get_data_time_column_as_default(OdbcVersion::Odbc3),
            (SQL_ERROR, SqlSsTime2Struct::default()),
            "3.0 resolves SQL_SS_TIME2 to SQL_C_BINARY, which is not delivered yet"
        );
    }

    /// A column whose TDS type has no ODBC SQL type — and so no default C type —
    /// keeps the placeholder and reports it through the existing target gate,
    /// rather than the driver picking something it cannot deliver.
    #[test]
    fn get_data_default_without_a_mapping_is_hyc00() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut metadata = column_of(TdsDataType::IntN);
        // No ODBC integer is three bytes wide, so `odbc_sql_type` reports
        // SQL_UNKNOWN_TYPE.
        metadata[0].type_info.length = 3;
        stmt_with_captured_column(&h, metadata, ColumnValues::Int(7));

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HYC00);
    }

    /// `SQL_C_DEFAULT` names no C type, so it carries no width contract:
    /// resolving a `uniqueidentifier` column to `SQL_C_GUID` must not write
    /// `sizeof(SQLGUID)` into a buffer the application declared as 4 bytes.
    /// `SQLFetchScroll` refuses the same shape. The backing array is
    /// deliberately larger than the declared length so a regression shows up as
    /// bytes written past it rather than as a crash.
    #[test]
    fn get_data_default_too_narrow_for_its_fixed_target_is_refused() {
        const DECLARED: SqlLen = 4;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured_column(
            &h,
            column_of(TdsDataType::Guid),
            ColumnValues::Uuid(uuid::Uuid::from_u128(
                0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10,
            )),
        );

        let mut backing = [0xEEu8; 64];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                backing.as_mut_ptr() as SqlPointer,
                DECLARED,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert!(
            backing.iter().all(|&b| b == 0xEE),
            "nothing may be written into a buffer too narrow for the resolved target"
        );
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HYC00);
    }

    /// On `SQLGetData`, `BufferLength` 0 is also how an application asks for a
    /// length without wanting a value written, so a defaulted retrieval does
    /// not take it as permission to write the resolved C type's full width —
    /// unlike a `SQL_C_DEFAULT` *binding*, where 0 is the documented idiom for
    /// a fixed-width slot. The `SQL_C_BINARY` probe is unaffected: it is
    /// application-sized and so has no fixed width to test.
    #[test]
    fn get_data_default_with_zero_buffer_length_is_refused_for_a_fixed_target() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured_column(
            &h,
            column_of(TdsDataType::Guid),
            ColumnValues::Uuid(uuid::Uuid::from_u128(
                0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10,
            )),
        );

        let mut out = [0xEEu8; 16];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                out.as_mut_ptr() as SqlPointer,
                0,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(
            out, [0xEEu8; 16],
            "nothing may be written under a zero width"
        );
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_HYC00);
    }

    /// A NULL escapes both refusals above, because `write_captured_column`
    /// answers NULL from the indicator before it computes `deliverable_target`.
    /// The narrow-buffer guard exists to stop a *write*, and a NULL writes
    /// nothing, so reporting `SQL_NULL_DATA` is correct rather than a hole —
    /// msodbcsql answers the same way. Uses the shape the guard would otherwise
    /// refuse (a `uniqueidentifier` resolving to the 16-byte `SQL_C_GUID`,
    /// declared as 4 bytes) so a regression that moved the NULL branch below
    /// the gate turns this red.
    #[test]
    fn get_data_default_over_a_null_reports_null_even_when_unresolvable() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured_column(&h, column_of(TdsDataType::Guid), ColumnValues::Null);

        let mut out = [0xEEu8; 16];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                out.as_mut_ptr() as SqlPointer,
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, SQL_NULL_DATA);
        assert_eq!(
            out, [0xEEu8; 16],
            "a NULL leaves a fixed-width buffer untouched"
        );
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert!(
            s.diag_records.is_empty(),
            "a NULL must not raise a diagnostic: {:?}",
            s.diag_records
        );
    }

    /// `xml` and `json` arrive as their wire bytes, so `SQL_C_BINARY` hands
    /// them over untouched rather than going through the text decode. The two
    /// differ in encoding -- UTF-16LE for xml, UTF-8 for json -- which is
    /// exactly why the raw form is worth pinning.
    #[test]
    fn column_value_to_bytes_passes_xml_and_json_through_verbatim() {
        use mssql_tds::datatypes::column_values::SqlXml;
        use mssql_tds::datatypes::sql_json::SqlJson;

        let xml = ColumnValues::Xml(SqlXml {
            bytes: vec![0x3C, 0x00, 0x61, 0x00],
        });
        assert_eq!(
            column_value_to_bytes(&xml),
            Some([0x3C, 0x00, 0x61, 0x00].as_slice()),
            "xml delivers its UTF-16LE wire bytes"
        );

        let json = ColumnValues::Json(SqlJson {
            bytes: b"{\"a\":1}".to_vec(),
        });
        assert_eq!(
            column_value_to_bytes(&json),
            Some(b"{\"a\":1}".as_slice()),
            "json delivers its UTF-8 wire bytes"
        );
    }

    /// A binary delivery with no value captured for the row is `24000`, not a
    /// panic or a silent success. `SQLGetData` guards this earlier (an unfetched
    /// column is `HY000` before dispatch), so the branch is exercised directly:
    /// it is the contract for any future caller that reaches delivery without a
    /// captured value.
    #[test]
    fn deliver_captured_binary_without_a_value_reports_24000() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut s = stmt_handle.inner.lock().unwrap();
        s.last_captured = None;

        let mut out = [0u8; 8];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            deliver_captured_binary(
                &mut s,
                1,
                out.as_mut_ptr() as SqlPointer,
                out.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(s.diag_records.last().unwrap().sql_state, SQLSTATE_24000);
    }

    /// The zero-length `SQL_C_BINARY` probe and the read that follows it, both
    /// through the resolved target: a `varbinary` column resolves to an
    /// application-sized C type, so the width check has nothing to refuse.
    /// Since AB#47537 the probe reports `01004` / `SQL_SUCCESS_WITH_INFO` when
    /// bytes are available but none were written, so this pins the resolved
    /// path agreeing with that rule rather than the plain `SQL_SUCCESS` it
    /// answered before, and then pins the delivery AB#47239 added behind it.
    #[test]
    fn get_data_default_on_a_binary_column_delivers_through_the_probe() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured_column(
            &h,
            column_of(TdsDataType::BigVarBinary),
            ColumnValues::Bytes(vec![1, 2, 3, 4, 5]),
        );

        let mut out = [0u8; 8];
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                out.as_mut_ptr() as SqlPointer,
                0,
                &mut ind,
            )
        };
        assert_eq!(
            ret, SQL_SUCCESS_WITH_INFO,
            "AB#47537: a probe that reports available bytes without writing any \
             is a truncation, so it warns rather than reporting plain success"
        );
        assert_eq!(ind, 5);
        {
            let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = sh.inner.lock().unwrap();
            assert_eq!(
                s.diag_records.last().unwrap().sql_state,
                WARN_STRING_TRUNCATION.state
            );
        }

        // The probe did not consume the value: the read behind it delivers all
        // five bytes and reports the untruncated length (AB#47239).
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_DEFAULT,
                out.as_mut_ptr() as SqlPointer,
                out.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, 5);
        assert_eq!(&out[..5], &[1, 2, 3, 4, 5]);
    }

    /// AB#47507 regression: a NULL value with no indicator must be SQLSTATE
    /// 22002, not a silent SQL_SUCCESS that leaves the caller's buffer
    /// untouched.
    #[test]
    fn get_data_typed_null_without_indicator_reports_22002() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);

        let mut out: i32 = -1_066_579_696; // poisoned sentinel, must survive untouched
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(out, -1_066_579_696, "NULL must not disturb the data slot");
        {
            let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let s = sh.inner.lock().unwrap();
            assert_last_diag(&s.diag_records, ERR_INDICATOR_REQUIRED);
        }

        // The value was not consumed: a retry with a real indicator still
        // reports the NULL correctly.
        let mut ind: SqlLen = -99;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(ind, SQL_NULL_DATA);
    }

    /// The same rule applies to character targets: a NULL with no indicator is
    /// still 22002.
    #[test]
    fn get_data_char_null_without_indicator_reports_22002() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);

        let mut buf = [b'X'; 8];
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(buf, [b'X'; 8], "NULL must not disturb the data slot");
        let sh = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let s = sh.inner.lock().unwrap();
        assert_last_diag(&s.diag_records, ERR_INDICATOR_REQUIRED);
    }

    /// PR review follow-up: the 22002 early return must not disturb the
    /// forward-only row cursor, or a later column in the same row becomes
    /// unreachable. Drives `SELECT 1, NULL, 2` purely through `StmtState`
    /// bookkeeping (manually re-seeding `last_captured` between calls the way
    /// `resume_row_to_column` would), so it pins the accounting invariant
    /// without needing a live decoder: column 2's 22002 must leave
    /// `current_row_last_col` at column 1, so the forward-only gate still
    /// admits column 3 afterward, and column 3 is not mistaken for an
    /// already-consumed re-request of column 2.
    #[test]
    fn get_data_null_without_indicator_does_not_block_later_columns_in_the_row() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.set_state(STMT_STATE_CURSOR_OPEN);
            s.column_metadata = int_columns(3);
            s.row_positioned = true;
            s.last_captured = Some((1, ColumnValues::Int(1)));
        }

        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(out, 1);

        // Column 2 is NULL with no indicator: 22002, and must not advance the
        // forward-only cursor past column 1.
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.last_captured = Some((2, ColumnValues::Null));
        }
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                2,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ret, SQL_ERROR);
        {
            let s = stmt_handle.inner.lock().unwrap();
            assert_eq!(
                s.current_row_last_col, 1,
                "a failed NULL column must not advance the forward-only cursor"
            );
        }

        // Column 3 is still reachable: the forward-only gate admits it
        // (current_row_last_col is still 1), and it is not treated as an
        // already-captured re-request of column 2.
        {
            let mut s = stmt_handle.inner.lock().unwrap();
            s.last_captured = Some((3, ColumnValues::Int(2)));
        }
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                3,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(out, 2);
    }

    #[test]
    fn exported_get_data_temporal_errors_preserve_outputs() {
        use crate::api::odbc_types::SQL_C_TYPE_TIME;
        use mssql_tds::datatypes::column_values::{
            SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlSmallDateTime, SqlTime,
        };

        let midnight = SqlTime {
            time_nanoseconds: 0,
            scale: 7,
        };
        let invalid_time = SqlTime {
            time_nanoseconds: 864_000_000_000,
            scale: 7,
        };
        let invalid_scale = SqlTime {
            time_nanoseconds: 0,
            scale: 8,
        };
        let values = [
            ColumnValues::Time(invalid_scale.clone()),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: invalid_scale.clone(),
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 0,
                    time: invalid_scale,
                },
                offset: 0,
            }),
            ColumnValues::Time(invalid_time.clone()),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 3_652_059,
                time: midnight.clone(),
            }),
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 0,
                time: invalid_time,
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 0,
                    time: midnight.clone(),
                },
                offset: -1,
            }),
            ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                datetime2: SqlDateTime2 {
                    days: 3_652_058,
                    time: SqlTime {
                        time_nanoseconds: 863_999_999_999,
                        scale: 7,
                    },
                },
                offset: 1,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: i32::MAX,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: -53_691,
                time: 0,
            }),
            ColumnValues::DateTime(SqlDateTime {
                days: 0,
                time: 25_920_000,
            }),
            ColumnValues::SmallDateTime(SqlSmallDateTime {
                days: 0,
                time: 1_440,
            }),
        ];
        let values: Vec<_> = values
            .into_iter()
            .map(|value| (value, ERR_INVALID_DATETIME_FORMAT))
            .chain([u64::try_from(i64::MAX).unwrap(), u64::MAX].map(|ticks| {
                (
                    ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                        datetime2: SqlDateTime2 {
                            days: 0,
                            time: SqlTime {
                                time_nanoseconds: ticks,
                                scale: 7,
                            },
                        },
                        offset: 1,
                    }),
                    ERR_INVALID_DATETIME_FORMAT,
                )
            }))
            .chain([(
                ColumnValues::String(SqlString::from_utf8_string("not a datetime".into())),
                ERR_INVALID_CHARACTER_VALUE,
            )])
            .collect();

        for buffered in [false, true] {
            for target in [
                SQL_C_TYPE_DATE,
                SQL_C_TYPE_TIME,
                SQL_C_TYPE_TIMESTAMP,
                SQL_C_SS_TIME2,
                SQL_C_SS_TIMESTAMPOFFSET,
            ] {
                for (value, diagnostic) in &values {
                    let diagnostic =
                        if matches!(value, ColumnValues::Time(_)) && target == SQL_C_TYPE_DATE {
                            ERR_RESTRICTED_DATA_TYPE
                        } else {
                            *diagnostic
                        };
                    let h = TestHandles::with_env_dbc_stmt();
                    if buffered {
                        stmt_with_buffered_values(&h, vec![value.clone()]);
                    } else {
                        stmt_with_captured(&h, value.clone());
                    }
                    let mut output = [0xA5_u8; 32];
                    let mut indicator: SqlLen = -99;
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                h.stmt,
                                1,
                                target,
                                output.as_mut_ptr().cast(),
                                SqlLen::try_from(output.len()).unwrap(),
                                &mut indicator,
                            )
                        },
                        SQL_ERROR,
                        "{value:?}, target={target}, buffered={buffered}"
                    );
                    assert_eq!(output, [0xA5; 32]);
                    assert_eq!(indicator, -99);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let state = stmt.inner.lock().unwrap();
                    assert_eq!(state.diag_records.len(), 1);
                    assert_last_diag(&state.diag_records, diagnostic);
                }
            }
        }
    }

    #[test]
    fn exported_get_data_unrepresentable_offset_text_remains_unsupported() {
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlDateTimeOffset, SqlTime};

        for buffered in [false, true] {
            for target in [SQL_C_CHAR, SQL_C_WCHAR] {
                let h = TestHandles::with_env_dbc_stmt();
                let value = ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 0,
                        time: SqlTime {
                            time_nanoseconds: 0,
                            scale: 7,
                        },
                    },
                    offset: -1,
                });
                if buffered {
                    stmt_with_buffered_values(&h, vec![value]);
                } else {
                    stmt_with_captured(&h, value);
                }
                let mut output = [0xA5_u8; 64];
                let mut indicator: SqlLen = -99;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            h.stmt,
                            1,
                            target,
                            output.as_mut_ptr().cast(),
                            SqlLen::try_from(output.len()).unwrap(),
                            &mut indicator,
                        )
                    },
                    SQL_ERROR
                );
                assert_eq!(output, [0xA5; 64]);
                assert_eq!(indicator, -99);
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.diag_records.last().unwrap().sql_state, *b"HYC00");
            }
        }
    }

    #[test]
    fn exported_get_data_temporal_targets_preserve_success_and_restricted_errors() {
        use crate::api::odbc_types::SQL_C_TYPE_TIME;
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};

        for buffered in [false, true] {
            for target in [
                SQL_C_TYPE_DATE,
                SQL_C_TYPE_TIME,
                SQL_C_TYPE_TIMESTAMP,
                SQL_C_SS_TIME2,
                SQL_C_SS_TIMESTAMPOFFSET,
            ] {
                for supported in [true, false] {
                    let h = TestHandles::with_env_dbc_stmt();
                    let value = if supported {
                        ColumnValues::DateTime2(SqlDateTime2 {
                            days: 3_652_058,
                            time: SqlTime {
                                time_nanoseconds: 0,
                                scale: 7,
                            },
                        })
                    } else {
                        ColumnValues::Int(42)
                    };
                    if buffered {
                        stmt_with_buffered_values(&h, vec![value]);
                    } else {
                        stmt_with_captured(&h, value);
                    }
                    let mut output = [0xA5_u8; 32];
                    let mut indicator: SqlLen = -99;
                    let rc = unsafe {
                        crate::api::exports::SQLGetData(
                            h.stmt,
                            1,
                            target,
                            output.as_mut_ptr().cast(),
                            SqlLen::try_from(output.len()).unwrap(),
                            &mut indicator,
                        )
                    };
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let state = stmt.inner.lock().unwrap();
                    if supported {
                        assert_eq!(rc, SQL_SUCCESS);
                        assert_eq!(
                            indicator,
                            SqlLen::try_from(element_stride(target, 0)).unwrap()
                        );
                        assert!(state.diag_records.is_empty());
                    } else {
                        assert_eq!(rc, SQL_ERROR);
                        assert_last_diag(&state.diag_records, ERR_RESTRICTED_DATA_TYPE);
                        assert_eq!(output, [0xA5; 32]);
                        assert_eq!(indicator, -99);
                    }
                }
            }
        }
    }

    #[test]
    fn exported_get_data_native_time_to_timestampoffset() {
        use crate::conversion::datetime::current_local_date;
        use mssql_tds::datatypes::column_values::SqlTime;

        for buffered in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            let value = ColumnValues::Time(SqlTime {
                time_nanoseconds: 452_961_234_567,
                scale: 7,
            });
            if buffered {
                stmt_with_buffered_values(&h, vec![value]);
            } else {
                stmt_with_captured(&h, value);
            }
            let mut output = SqlSsTimestampoffsetStruct {
                timezone_hour: 12,
                timezone_minute: 34,
                ..Default::default()
            };
            let mut indicator = SQL_NULL_DATA;
            let length = SqlLen::try_from(std::mem::size_of_val(&output)).unwrap();
            let before = current_local_date().unwrap();
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_SS_TIMESTAMPOFFSET,
                        (&mut output as *mut SqlSsTimestampoffsetStruct).cast(),
                        length,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS,
                "buffered={buffered}"
            );
            let after = current_local_date().unwrap();
            assert!([before, after].contains(&(output.year, output.month, output.day)));
            assert_eq!((output.hour, output.minute, output.second), (12, 34, 56));
            assert_eq!(output.fraction, 123_456_700);
            assert_eq!((output.timezone_hour, output.timezone_minute), (0, 0));
            assert_eq!(indicator, length);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        }
    }

    #[test]
    fn get_data_typed_timestamp_target() {
        use crate::api::odbc_types::SqlTimestampStruct;
        use mssql_tds::datatypes::column_values::{SqlDateTime2, SqlTime};
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(
            &h,
            ColumnValues::DateTime2(SqlDateTime2 {
                days: 738_685, // 2023-06-15
                time: SqlTime {
                    time_nanoseconds: ((12 * 3600 + 34 * 60 + 56) as u64) * 10_000_000,
                    scale: 7,
                },
            }),
        );

        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                std::mem::size_of::<SqlTimestampStruct>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!((out.year, out.month, out.day), (2023, 6, 15));
        assert_eq!((out.hour, out.minute, out.second), (12, 34, 56));
    }

    #[test]
    fn get_data_typed_out_of_range_reports_22003() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::BigInt(i64::from(i32::MAX) + 1));

        let mut out: i32 = 0;
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut out as *mut i32).cast(),
                4,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }
            .inner
            .lock()
            .unwrap();
        assert_last_diag(&s.diag_records, ERR_NUMERIC_OUT_OF_RANGE);
    }

    #[test]
    fn get_data_non_temporal_into_timestamp_is_restricted() {
        use crate::api::odbc_types::SqlTimestampStruct;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Int(42));

        let mut out = SqlTimestampStruct::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_TYPE_TIMESTAMP,
                (&mut out as *mut SqlTimestampStruct).cast(),
                std::mem::size_of::<SqlTimestampStruct>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }
            .inner
            .lock()
            .unwrap();
        assert_last_diag(&s.diag_records, ERR_RESTRICTED_DATA_TYPE);
    }

    /// msodbcsql renders a uniqueidentifier in upper case and `uuid`'s Display is
    /// lower case, so this is a one-word change away from silently diverging.
    #[test]
    fn guid_renders_in_upper_case() {
        let g = uuid::Uuid::parse_str("0123abcd-4567-89ef-0123-456789abcdef").unwrap();
        assert_eq!(
            column_value_to_text(&ColumnValues::Uuid(g)).ok().unwrap(),
            "0123ABCD-4567-89EF-0123-456789ABCDEF"
        );
    }

    /// Covers the wiring as well as the helper: a sub-one value has to arrive
    /// stripped through the real decimal and money arms, not just through a
    /// hand-built string.
    #[test]
    fn sub_one_decimal_and_money_render_stripped() {
        use mssql_tds::datatypes::decoder::DecimalParts;

        let d = ColumnValues::Numeric(DecimalParts::from_string("0.4500", 5, 4).unwrap());
        assert_eq!(column_value_to_text(&d).ok().unwrap(), ".4500");

        let neg = ColumnValues::Decimal(DecimalParts::from_string("-0.0001", 5, 4).unwrap());
        assert_eq!(column_value_to_text(&neg).ok().unwrap(), "-.0001");

        // 0.5 in money's fixed 4-digit scale is 5000.
        let m = ColumnValues::Money(mssql_tds::datatypes::column_values::SqlMoney::from(5000i32));
        assert_eq!(column_value_to_text(&m).ok().unwrap(), ".5000");
    }

    /// Float is the deliberate exception: msodbcsql's `DoubleToChar` writes the
    /// leading zero, so stripping here would create a divergence.
    #[test]
    fn sub_one_float_keeps_its_leading_zero() {
        assert_eq!(
            column_value_to_text(&ColumnValues::Float(0.5))
                .ok()
                .unwrap(),
            "0.5"
        );
        assert_eq!(
            column_value_to_text(&ColumnValues::Real(0.5)).ok().unwrap(),
            "0.5"
        );
    }

    #[test]
    fn get_data_decimal_renders_as_text() {
        use mssql_tds::datatypes::decoder::DecimalParts;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(
            &h,
            ColumnValues::Numeric(DecimalParts::from_string("123.45", 5, 2).unwrap()),
        );

        let mut buf = [0u8; 16];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(&buf[..ind as usize], b"123.45");
    }

    #[test]
    fn get_data_malformed_payload_reports_22018() {
        use mssql_tds::datatypes::column_values::SqlXml;
        let h = TestHandles::with_env_dbc_stmt();
        // Odd byte count: not a whole number of UTF-16 code units.
        stmt_with_captured(
            &h,
            ColumnValues::Xml(SqlXml {
                bytes: vec![0x41, 0x00, 0x42],
            }),
        );

        let mut buf = [0u8; 32];
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }
            .inner
            .lock()
            .unwrap();
        assert_last_diag(&s.diag_records, ERR_INVALID_CHARACTER_VALUE);
    }

    /// Character into a date/time target is legal per Appendix D and is
    /// implemented as of P1a.
    #[test]
    fn get_data_character_into_date_target_converts() {
        use crate::api::odbc_types::SqlDateStruct;
        use mssql_tds::datatypes::sql_string::SqlString;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::from_utf8_string("2023-06-15".to_string())),
        );

        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                crate::api::odbc_types::SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                std::mem::size_of::<SqlDateStruct>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!((out.year, out.month, out.day), (2023, 6, 15));
        assert_eq!(ind, std::mem::size_of::<SqlDateStruct>() as SqlLen);
    }

    /// Character that is not a valid literal for the target is 22018, not a
    /// silent zero value.
    #[test]
    fn get_data_invalid_character_into_date_target_is_22018() {
        use crate::api::odbc_types::SqlDateStruct;
        use mssql_tds::datatypes::sql_string::SqlString;
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::from_utf8_string("not a date".to_string())),
        );

        let mut out = SqlDateStruct::default();
        let mut ind: SqlLen = 0;
        let ret = unsafe {
            sql_get_data(
                h.stmt,
                1,
                crate::api::odbc_types::SQL_C_TYPE_DATE,
                (&mut out as *mut SqlDateStruct).cast(),
                std::mem::size_of::<SqlDateStruct>() as SqlLen,
                &mut ind,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let s = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }
            .inner
            .lock()
            .unwrap();
        let last = s.diag_records.last().unwrap();
        assert_eq!(&last.sql_state, b"22018");
    }

    /// Delivering the sole column of a single-column result must release the
    /// connection's busy claim right away — the statement's cursor stays
    /// open, but nothing on the wire remains for a later `SQLGetData` on this
    /// row to protect, so the peek is safe. This is the point of AB#47508's
    /// fix: msodbcsql's busy gate tracks the wire, not the statement's cursor
    /// lifetime.
    #[test]
    fn get_data_releases_busy_after_delivering_the_lone_column() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null);
        {
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt_handle.inner.lock().unwrap().column_metadata = int_columns(1);
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![
            mssql_tds::test_client_support::col_metadata_empty(),
            mssql_tds::test_client_support::done_no_more(),
        ]);
        dbc.runtime
            .block_on(client.execute("SELECT 1;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };

        assert_eq!(rc, SQL_SUCCESS);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt_handle.inner.lock().unwrap().result_set_exhausted);
    }

    #[test]
    fn buffered_get_data_releases_busy_after_delivering_the_lone_column() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![
            mssql_tds::test_client_support::col_metadata_empty(),
            mssql_tds::test_client_support::done_no_more(),
        ]);
        dbc.runtime
            .block_on(client.execute("SELECT 42;".to_string(), ()))
            .unwrap();
        {
            let mut dbc_state = dbc.inner.lock().unwrap();
            dbc_state.wire.put_client_for_test(client);
            dbc_state.wire.set_owner_for_test(Some(h.stmt));
        }

        let mut value = 0_i32;
        let mut ind: SqlLen = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_SLONG,
                (&mut value as *mut i32).cast(),
                std::mem::size_of::<i32>() as SqlLen,
                &mut ind,
            )
        };

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(value, 42);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stmt_handle.inner.lock().unwrap().result_set_exhausted);
    }

    /// The mirror image: column 1 of a *two*-column result is not the last
    /// column, so a trailing `SQLGetData` call could still legitimately
    /// retrieve column 2. The busy claim must stay exactly as it was — and
    /// since no DBC client is configured at all here, a peek attempt would
    /// fail loudly rather than silently succeed, so `SQL_SUCCESS` below is
    /// itself proof the peek was correctly skipped.
    #[test]
    fn get_data_keeps_busy_when_a_trailing_column_remains() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_captured(&h, ColumnValues::Null); // int_columns(2) by default
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .set_owner_for_test(Some(h.stmt));

        let mut buf = [0u8; 8];
        let mut ind: SqlLen = 0;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                buf.as_mut_ptr() as SqlPointer,
                buf.len() as SqlLen,
                &mut ind,
            )
        };

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt)
        );
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(!stmt_handle.inner.lock().unwrap().result_set_exhausted);
    }

    /// A terminal error after draining the last column can release busy;
    /// delivery state, not the return code, controls the peek.
    #[test]
    fn finish_get_data_releases_busy_purely_on_delivery_state_even_when_rc_is_sql_error() {
        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt_handle.inner.lock().unwrap();
            s.column_metadata = int_columns(1);
            s.current_row_last_col = 1; // as if column 1 (the only column) was just fully delivered.
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![
            mssql_tds::test_client_support::col_metadata_empty(),
            mssql_tds::test_client_support::done_no_more(),
        ]);
        dbc.runtime
            .block_on(client.execute("SELECT 1;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let stmt_state = stmt_handle.inner.lock().unwrap();
        let rc = finish_get_data(stmt_handle, h.stmt, stmt_state, 1, SQL_ERROR);

        assert_eq!(rc, SQL_ERROR);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
        assert!(stmt_handle.inner.lock().unwrap().result_set_exhausted);
    }

    /// The PLP scope limit (see the doc comment above `finish_get_data`):
    /// even when the last column of the last row was just delivered, a
    /// column still mid-PLP-stream (`active_plp` set) must NOT be peeked
    /// past — the stream may not have reached the wire's end yet, so the
    /// busy claim must be retained exactly as-is until the PLP stream
    /// completes naturally on a later `SQLGetData` call.
    #[test]
    fn finish_get_data_keeps_busy_while_a_plp_stream_is_still_active() {
        let h = TestHandles::with_env_dbc_stmt();
        {
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut s = stmt_handle.inner.lock().unwrap();
            s.column_metadata = int_columns(1);
            s.current_row_last_col = 1; // the only column, otherwise fully delivered.
            s.active_plp = Some(ActivePlpStream::new(1, PlpEncoding::SingleByteText, None));
        }
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // A real, positioned client: if the PLP guard were missing, `ready`
        // would wrongly read true and the peek below would actually run
        // (and succeed, since the scripted stream is well-formed) — the
        // claim retention this test checks would then fail for real,
        // not just because there was nothing to peek with.
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(vec![
            mssql_tds::test_client_support::col_metadata_empty(),
            mssql_tds::test_client_support::done_no_more(),
        ]);
        dbc.runtime
            .block_on(client.execute("SELECT 1;".to_string(), ()))
            .unwrap();
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
            ds.wire.set_owner_for_test(Some(h.stmt));
        }

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let stmt_state = stmt_handle.inner.lock().unwrap();
        let rc = finish_get_data(stmt_handle, h.stmt, stmt_state, 1, SQL_SUCCESS);

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt),
            "an active PLP stream must retain the busy claim, not release it"
        );
        assert!(dbc.inner.lock().unwrap().wire.client().is_some());
        assert!(!stmt_handle.inner.lock().unwrap().result_set_exhausted);
    }

    fn leases_issued(h: &TestHandles) -> u64 {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().wire.leases_issued()
    }

    fn get_int(statement: SqlHandle, column: SqlUSmallInt) -> (SqlReturn, i32) {
        let mut value = 0_i32;
        let mut indicator = 0;
        let rc = unsafe {
            sql_get_data(
                statement,
                column,
                SQL_C_SLONG,
                (&mut value as *mut i32).cast(),
                0,
                &mut indicator,
            )
        };
        (rc, value)
    }

    fn stmt_with_int_rowsets(h: &TestHandles, rowsets: Vec<Vec<Vec<i32>>>) {
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.begin_result_set(int_columns(rowsets[0][0].len()));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut client =
            mssql_tds::test_client_support::tds_client_from_int_rowsets_with_trailing_tokens(
                rowsets,
                Vec::new(),
            );
        dbc.runtime
            .block_on(client.execute("SELECT int rows".to_string(), ()))
            .unwrap();
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.wire.set_owner_for_test(Some(h.stmt));
    }

    /// The fetch's release peek parked row 2, so the last `SQLGetData` of row 1
    /// has nothing to release and must not claim the wire to find that out.
    #[test]
    fn last_get_data_skips_the_wire_when_the_fetch_parked_the_next_row() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_int_rowsets(&h, vec![vec![vec![1, 2], vec![3, 4]]]);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        let after_fetch = leases_issued(&h);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 1));
        assert_eq!(get_int(h.stmt, 2), (SQL_SUCCESS, 2));
        assert_eq!(leases_issued(&h), after_fetch);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt)
        );

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 3));
        assert_eq!(get_int(h.stmt, 2), (SQL_SUCCESS, 4));
        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_NO_DATA);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
    }

    /// Row 2 reuses row 1's storage, whose successor was parked. Its own fetch
    /// found the result set's DONE instead, and the batch continues, so the
    /// last `SQLGetData` keeps the wire path msodbcsql reads that DONE on.
    #[test]
    fn last_get_data_claims_the_wire_when_the_fetch_reached_the_result_end() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_int_rowsets(&h, vec![vec![vec![1, 2], vec![3, 4]], vec![vec![5, 6]]]);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 1));
        assert_eq!(get_int(h.stmt, 2), (SQL_SUCCESS, 2));

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        let after_fetch = leases_issued(&h);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 3));
        assert_eq!(get_int(h.stmt, 2), (SQL_SUCCESS, 4));
        assert_eq!(leases_issued(&h), after_fetch + 1);
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt),
            "the second result set keeps the connection busy"
        );

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_NO_DATA);
        assert_eq!(
            unsafe { crate::api::more_results::sql_more_results(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 5));
        assert_eq!(get_int(h.stmt, 2), (SQL_SUCCESS, 6));
    }

    /// The `getdata/rowwise_*_c16_mixed_lob` shape: a trailing `nvarchar(max)`
    /// that fits the fetch's 256-byte buffer is captured and the fetch peeks
    /// past the row; one that does not stays on the wire, the fetch cannot
    /// peek, and only the last `SQLGetData` can release the connection.
    #[test]
    fn last_get_data_releases_after_a_fetch_that_left_long_data_on_the_wire() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let short: Vec<u16> = "hi".encode_utf16().collect();
        let long: Vec<u16> = "A".repeat(200).encode_utf16().collect();
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("id", SqlDataType::Int),
                ColumnDefinition::new("lob", SqlDataType::NVarCharMax),
            ],
            vec![
                Row::new(vec![
                    ColumnValue::Int(1),
                    ColumnValue::NVarCharMax(vec![short.clone()]),
                ]),
                Row::new(vec![
                    ColumnValue::Int(2),
                    ColumnValue::NVarCharMax(vec![long.clone()]),
                ]),
            ],
        );
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT c16 rows", response);
        let sql: Vec<u16> = "SELECT c16 rows\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into())
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let get_lob = |expected: &[u16]| {
            let mut buffer = [0_u16; 512];
            let mut indicator = 0;
            let rc = unsafe {
                sql_get_data(
                    h.stmt,
                    2,
                    SQL_C_WCHAR,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer) as SqlLen,
                    &mut indicator,
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
            assert_eq!(indicator, size_of_val(expected) as SqlLen);
            assert_eq!(&buffer[..expected.len()], expected);
        };

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        let after_fetch = leases_issued(&h);
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 1));
        get_lob(&short);
        assert_eq!(leases_issued(&h), after_fetch);

        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        assert!(
            stmt.inner
                .lock()
                .unwrap()
                .buffered_get_data_row
                .as_ref()
                .is_some_and(|row| row.values[1].is_none()),
            "the long value must stay on the wire for this test to reach the slow path"
        );
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt)
        );
        assert_eq!(get_int(h.stmt, 1), (SQL_SUCCESS, 2));
        get_lob(&long);
        assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
        assert!(stmt.inner.lock().unwrap().result_set_exhausted);
    }

    #[test]
    fn narrow_counting_flushes_source_held_before_an_empty_final_chunk() {
        let mut decoder =
            ResolvedEncoding::from(encoding_rs::SHIFT_JIS).new_decoder_without_bom_handling();
        let mut output = Vec::new();
        decode_narrow_into_pending(&mut decoder, &mut output, b"A\x82", false);
        assert_eq!(output, b"A");
        decode_narrow_into_pending(&mut decoder, &mut output, &[], true);
        assert_eq!(output, b"A\xef\xbf\xbd");
    }

    #[test]
    fn converted_narrow_lengths_account_for_expansion_contraction_and_unread_wire() {
        for (total, read, converted, expected) in [
            (Some(1), 1, 3, 3),
            (Some(10), 1, 3, 12),
            (Some(10), 4, 2, 8),
            (Some(1), 1, 2, 2),
            (None, 1, 3, SQL_NO_TOTAL),
            (Some(u64::MAX), 0, usize::MAX, SqlLen::MAX),
        ] {
            assert_eq!(converted_narrow_indicator(total, read, converted), expected);
        }
    }

    fn prefetched_text_stream(
        h: &TestHandles,
        encoding: PlpEncoding,
        narrow_encoding: Option<ResolvedEncoding>,
        wire: Vec<u8>,
        known_total: Option<u64>,
    ) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut stream = ActivePlpStream::new(1, encoding, narrow_encoding);
        let len = wire.len();
        stream.set_prefetched_wire(wire, len, 0, known_total, true);
        let mut state = stmt.inner.lock().unwrap();
        state.set_state(STMT_STATE_CURSOR_OPEN);
        state.column_metadata = int_columns(1);
        state.current_row_last_col = 1;
        state.row_positioned = true;
        state.active_plp = Some(stream);
    }

    #[test]
    fn client_code_page_plp_carry_warns_only_for_delivered_substitutions() {
        let text = "A😀BC";
        let encoding = ClientEncoding::for_code_page(1252).unwrap();
        let expected = encoding.encode(text).unwrap();
        for warn in [false, true] {
            for known in [false, true] {
                for (source, source_encoding, wire) in [
                    (PlpEncoding::Utf16Text, None, utf16le(text)),
                    (
                        PlpEncoding::Utf8Text,
                        Some(encoding_rs::UTF_8.into()),
                        text.as_bytes().to_vec(),
                    ),
                    (
                        PlpEncoding::SingleByteText,
                        Some(encoding_rs::UTF_8.into()),
                        text.as_bytes().to_vec(),
                    ),
                ] {
                    let h = TestHandles::with_env_dbc_stmt();
                    client_code_page(&h, 1252, warn);
                    let total = known.then_some(u64::try_from(wire.len()).unwrap());
                    prefetched_text_stream(&h, source, source_encoding, wire, total);
                    let mut received = Vec::new();
                    let loss_end = expected.bytes.len() - 2;
                    for (offset, &byte) in expected.bytes.iter().enumerate() {
                        let mut output = [0xcc; 3];
                        let mut indicator = -99;
                        let rc = unsafe {
                            sql_get_data(
                                h.stmt,
                                1,
                                SQL_C_CHAR,
                                output.as_mut_ptr().cast(),
                                2,
                                &mut indicator,
                            )
                        };
                        assert!(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO);
                        assert_eq!(output, [byte, 0, 0xcc]);
                        received.push(byte);
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        let state = stmt.inner.lock().unwrap();
                        assert_eq!(
                            state
                                .diag_records
                                .iter()
                                .any(|d| d.sql_state == WARN_CODE_PAGE_CONVERSION_LOSS.state),
                            warn && expected.had_loss
                                && (1..loss_end).contains(&offset)
                                && rc == SQL_SUCCESS_WITH_INFO,
                            "source {source:?}, delivered {received:?}"
                        );
                    }
                    assert_eq!(received, expected.bytes.as_ref());
                }
            }
        }
    }

    #[test]
    fn captured_narrow_continuations_scan_client_copy_eligibility_once() {
        for retained_plp in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, 1252, false);
            let text = "A".repeat(8192);
            if retained_plp {
                prefetched_text_stream(
                    &h,
                    PlpEncoding::Utf8Text,
                    Some(encoding_rs::UTF_8.into()),
                    text.as_bytes().to_vec(),
                    Some(8192),
                );
                let mut number = 0_i32;
                let mut indicator = 0;
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut number as *mut i32).cast(),
                            4,
                            &mut indicator,
                        )
                    },
                    SQL_ERROR
                );
            } else {
                stmt_with_captured(
                    &h,
                    ColumnValues::String(SqlString::from_utf8_string(text.clone())),
                );
            }
            let mut received = Vec::new();
            for index in 0..text.len() {
                let mut output = [0xcc; 2];
                let mut indicator = 0;
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            output.as_mut_ptr().cast(),
                            2,
                            &mut indicator,
                        )
                    },
                    if index + 1 == text.len() {
                        SQL_SUCCESS
                    } else {
                        SQL_SUCCESS_WITH_INFO
                    }
                );
                assert_eq!(output, [b'A', 0]);
                received.push(output[0]);
            }
            assert_eq!(received, text.as_bytes());
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert_eq!(stmt.inner.lock().unwrap().captured_narrow_copy_scans, 1);
        }
    }

    #[test]
    fn captured_narrow_copy_cache_refreshes_for_replacement_and_normalization() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 1252, false);
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::from_utf8_string("ABC".into())),
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            assert!(captured_can_copy_narrow(&mut state));
            assert_eq!(state.captured_narrow_copy_scans, 1);
        }
        stmt_with_captured(
            &h,
            ColumnValues::String(SqlString::from_utf8_string("éBC".into())),
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            state.captured_plp_wire = Some(CapturedPlpWire {
                column: 1,
                bytes: "éBC".as_bytes().to_vec(),
                offset: 0,
                text_target: None,
            });
            prepare_captured_plp_text(&mut state, 1, SQL_C_WCHAR).unwrap();
            prepare_captured_plp_text(&mut state, 1, SQL_C_CHAR).unwrap();
            assert_eq!(state.direct_text_target, Some((1, SQL_C_CHAR)));
            assert!(!captured_can_copy_narrow(&mut state));
            assert_eq!(state.captured_narrow_copy_scans, 2);
        }
        let mut output = [0xcc_u8; 2];
        let mut indicator = 0;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    2,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(output, [0xe9, 0]);
        {
            let mut state = stmt.inner.lock().unwrap();
            assert_eq!(state.captured_narrow_copy_scans, 2);
            prepare_captured_plp_text(&mut state, 1, SQL_C_WCHAR).unwrap();
            prepare_captured_plp_text(&mut state, 1, SQL_C_CHAR).unwrap();
            assert!(captured_can_copy_narrow(&mut state));
            assert_eq!(state.captured_narrow_copy_scans, 3);
            state.text_output.encoding = ClientEncoding::for_code_page(932).unwrap();
            assert!(captured_can_copy_narrow(&mut state));
            assert_eq!(state.captured_narrow_copy_scans, 4);
            state.reset_row_stream();
            assert_eq!(state.captured_narrow_copy, None);
        }
    }

    #[test]
    fn client_code_page_plp_conversion_is_chunk_size_invariant() {
        let cases = [
            (1252, "caf\u{e9} \u{20ac}", b"caf\xe9 \x80".as_slice()),
            (932, "A\u{3042}B\u{3044}", b"A\x82\xa0B\x82\xa2".as_slice()),
        ];
        for (code_page, text, expected) in cases {
            for capacity in [2, 3, 4, 7, 64] {
                for (source, source_encoding, wire) in [
                    (PlpEncoding::Utf16Text, None, utf16le(text)),
                    (
                        PlpEncoding::Utf8Text,
                        Some(encoding_rs::UTF_8.into()),
                        text.as_bytes().to_vec(),
                    ),
                    (
                        PlpEncoding::SingleByteText,
                        Some(encoding_rs::UTF_8.into()),
                        text.as_bytes().to_vec(),
                    ),
                ] {
                    for known in [false, true] {
                        let h = TestHandles::with_env_dbc_stmt();
                        client_code_page(&h, code_page, false);
                        prefetched_text_stream(
                            &h,
                            source,
                            source_encoding,
                            wire.clone(),
                            known.then_some(wire.len() as u64),
                        );
                        let mut received = Vec::new();
                        let mut finished = false;
                        for _ in 0..100 {
                            let mut output = [0xcc; 65];
                            let mut indicator = -99;
                            let rc = unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    SQL_C_CHAR,
                                    output.as_mut_ptr().cast(),
                                    capacity,
                                    &mut indicator,
                                )
                            };
                            assert!(
                                rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO,
                                "page {code_page}, source {source:?}, capacity {capacity}, rc {rc}, received {received:?}, diagnostics {:?}",
                                unsafe { handle_from_raw::<StmtHandle>(h.stmt) }
                                    .inner
                                    .lock()
                                    .unwrap()
                                    .diag_records
                            );
                            let length = output[..capacity as usize]
                                .iter()
                                .position(|&byte| byte == 0)
                                .unwrap();
                            received.extend_from_slice(&output[..length]);
                            assert_eq!(output[capacity as usize], 0xcc);
                            if rc == SQL_SUCCESS {
                                assert_eq!(indicator, length as SqlLen);
                                finished = true;
                                break;
                            }
                        }
                        assert!(finished, "stream failed to finish");
                        assert_eq!(
                            received, expected,
                            "page {code_page}, source {source:?}, capacity {capacity}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn client_code_page_plp_loss_reports_conversion_and_truncation() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 1252, true);
        prefetched_text_stream(
            &h,
            PlpEncoding::Utf16Text,
            None,
            utf16le("\u{4f60}ABC"),
            None,
        );
        let mut output = [0xcc; 2];
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    2,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        #[cfg(target_env = "musl")]
        assert_eq!(output, [b'*', 0]);
        #[cfg(not(target_env = "musl"))]
        assert_eq!(output, [b'?', 0]);
        assert_eq!(indicator, SQL_NO_TOTAL);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert!(
            state
                .diag_records
                .iter()
                .any(|d| d.sql_state == WARN_STRING_TRUNCATION.state)
        );
        let expected_loss = ClientEncoding::for_code_page(1252)
            .unwrap()
            .encode("你")
            .unwrap()
            .had_loss;
        assert_eq!(
            state
                .diag_records
                .iter()
                .any(|diag| diag.sql_state == WARN_CODE_PAGE_CONVERSION_LOSS.state),
            expected_loss
        );
    }

    #[test]
    fn client_code_page_typed_plp_retry_switches_from_client_byte_offsets() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 1252, false);
        prefetched_text_stream(
            &h,
            PlpEncoding::Utf16Text,
            None,
            utf16le("x\u{20ac}42"),
            None,
        );
        let mut integer = -1_i32;
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut integer as *mut i32).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        let mut narrow = [0xcc; 3];
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    narrow.as_mut_ptr().cast(),
                    3,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(narrow, [b'x', 0x80, 0]);
        assert_eq!(indicator, 4);
        let mut wide = [0xcccc_u16; 3];
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_WCHAR,
                    wide.as_mut_ptr().cast(),
                    6,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(wide, [u16::from(b'4'), u16::from(b'2'), 0]);
        assert_eq!(indicator, 4);
    }

    #[test]
    fn client_multibyte_plp_typed_switch_skips_partial_converted_character() {
        let cases = [
            (932, "あ"),
            (936, "你"),
            #[cfg(unix)]
            (54936, "Ā"),
            #[cfg(unix)]
            (12000, "Ā"),
        ];
        for (code_page, character) in cases {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            let prefix = encoding.encode("x").unwrap();
            let encoded_character = encoding.encode(character).unwrap();
            assert!(encoded_character.bytes.len() > 1);
            let text = format!("x{character}42");
            for split in 1..encoded_character.bytes.len() {
                for continued in 0..=encoded_character.bytes.len() - split {
                    for (source, narrow, wire) in [
                        (PlpEncoding::Utf16Text, None, utf16le(&text)),
                        (
                            PlpEncoding::Utf8Text,
                            Some(encoding_rs::UTF_8.into()),
                            text.as_bytes().to_vec(),
                        ),
                        (
                            PlpEncoding::SingleByteText,
                            Some(encoding_rs::UTF_8.into()),
                            text.as_bytes().to_vec(),
                        ),
                    ] {
                        let h = TestHandles::with_env_dbc_stmt();
                        client_code_page(&h, code_page, false);
                        let total = u64::try_from(wire.len()).unwrap();
                        prefetched_text_stream(&h, source, narrow, wire, Some(total));
                        let payload_length = prefix.bytes.len() + split;
                        let mut output = vec![0xcc_u8; payload_length + 1];
                        let mut indicator = -99;
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    h.stmt,
                                    1,
                                    SQL_C_CHAR,
                                    output.as_mut_ptr().cast(),
                                    SqlLen::try_from(output.len()).unwrap(),
                                    &mut indicator,
                                )
                            },
                            SQL_SUCCESS_WITH_INFO,
                            "page {code_page}, source {source:?}, split {split}"
                        );
                        let encoded = encoding.encode(&text).unwrap();
                        assert_eq!(&output[..payload_length], &encoded.bytes[..payload_length]);
                        assert_eq!(output[payload_length], 0);
                        for offset in 0..continued {
                            let mut byte = [0xcc_u8; 2];
                            assert_eq!(
                                unsafe {
                                    crate::api::exports::SQLGetData(
                                        h.stmt,
                                        1,
                                        SQL_C_CHAR,
                                        byte.as_mut_ptr().cast(),
                                        2,
                                        &mut indicator,
                                    )
                                },
                                SQL_SUCCESS_WITH_INFO
                            );
                            assert_eq!(byte, [encoded.bytes[payload_length + offset], 0]);
                        }
                        let mut value = -99_i32;
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    h.stmt,
                                    1,
                                    SQL_C_SLONG,
                                    (&mut value as *mut i32).cast(),
                                    4,
                                    &mut indicator,
                                )
                            },
                            SQL_SUCCESS,
                            "page {code_page}, source {source:?}, split {split}, continued {continued}"
                        );
                        assert_eq!((value, indicator), (42, 4));
                    }
                }
            }
        }
    }

    #[test]
    fn client_dbcs_byte_offset_switches_to_the_next_whole_character() {
        let h = TestHandles::with_env_dbc_stmt();
        client_code_page(&h, 932, false);
        prefetched_text_stream(&h, PlpEncoding::Utf16Text, None, utf16le("xあ42"), None);
        let mut integer = -1_i32;
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut integer as *mut i32).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        let mut narrow = [0xcc; 3];
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    narrow.as_mut_ptr().cast(),
                    3,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(narrow, [b'x', 0x82, 0]);
        assert_eq!(indicator, 5);

        let mut wide = [0xcccc_u16; 3];
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_WCHAR,
                    wide.as_mut_ptr().cast(),
                    6,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(wide, [u16::from(b'4'), u16::from(b'2'), 0]);
        assert_eq!(indicator, 4);
    }

    #[test]
    fn typed_plp_materialization_and_rejection_reuse_large_read_chunks() {
        for length in [
            TYPED_PLP_CHUNK_BYTES - 1,
            TYPED_PLP_CHUNK_BYTES,
            TYPED_PLP_CHUNK_BYTES + 1,
            1024 * 1024 + 1,
        ] {
            for known in [false, true] {
                let handles = TestHandles::with_env_dbc_stmt();
                prefetched_text_stream(
                    &handles,
                    PlpEncoding::SingleByteText,
                    Some(encoding_rs::WINDOWS_1252.into()),
                    vec![b'0'; length],
                    known.then_some(u64::try_from(length).unwrap()),
                );
                let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                let mut progress = PlpReadProgress::default();
                let mut scratch_ptr = None;
                let mut value = -99_i32;
                let mut indicator = -99;
                let reads = length.div_ceil(TYPED_PLP_CHUNK_BYTES);
                for chunk in 1..=reads {
                    let rc = stream_active_plp_chunk_once(
                        stmt,
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                        false,
                        None,
                        None,
                        &mut progress,
                    );
                    assert_eq!(progress.typed_scratch.len(), TYPED_PLP_CHUNK_BYTES);
                    assert_eq!(
                        *scratch_ptr.get_or_insert(progress.typed_scratch.as_ptr()),
                        progress.typed_scratch.as_ptr()
                    );
                    if chunk < reads {
                        assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
                        assert_eq!(progress.retry_bytes, TYPED_PLP_CHUNK_BYTES);
                        assert_eq!((value, indicator), (-99, -99));
                    } else {
                        assert_eq!(progress.retry_bytes, 0);
                        if length > 1024 * 1024 {
                            assert_eq!(rc, SQL_ERROR);
                            assert_eq!((value, indicator), (-99, -99));
                            assert_last_diag(
                                &stmt.inner.lock().unwrap().diag_records,
                                ERR_PLP_TYPED_LIMIT,
                            );
                        } else {
                            assert_eq!(rc, SQL_SUCCESS);
                            assert_eq!((value, indicator), (0, 4));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn typed_plp_known_and_unknown_lengths_respect_the_limit() {
        for length in [256, 1024 * 1024, 1024 * 1024 + 1] {
            for known in [false, true] {
                let handles = TestHandles::with_env_dbc_stmt();
                let mut wire = vec![b'0'; length];
                *wire.last_mut().unwrap() = b'7';
                prefetched_text_stream(
                    &handles,
                    PlpEncoding::SingleByteText,
                    Some(encoding_rs::WINDOWS_1252.into()),
                    wire,
                    known.then_some(length as u64),
                );
                let mut value = -99_i32;
                let mut indicator = -99;
                let result = unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                };
                if length <= 1024 * 1024 {
                    assert_eq!(result, SQL_SUCCESS);
                    assert_eq!(value, 7);
                    assert_eq!(indicator, 4);
                } else {
                    assert_eq!(result, SQL_ERROR);
                    assert_eq!(value, -99);
                    assert_eq!(indicator, -99);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                    assert_last_diag(
                        &stmt.inner.lock().unwrap().diag_records,
                        ERR_PLP_TYPED_LIMIT,
                    );
                }
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            handles.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_NO_DATA
                );
            }
        }
    }

    #[test]
    fn typed_plp_limit_applies_to_the_unread_suffix_after_character_reads() {
        for unicode in [false, true] {
            let unit_size = if unicode { 2 } else { 1 };
            let prefix_units = 1024 * 1024 / unit_size + 1;
            for suffix_bytes in [2 * unit_size, 1024 * 1024, 1024 * 1024 + unit_size] {
                for known in [false, true] {
                    let handles = TestHandles::with_env_dbc_stmt();
                    let text = format!(
                        "{}{}42",
                        "x".repeat(prefix_units),
                        "0".repeat(suffix_bytes / unit_size - 2)
                    );
                    let wire = if unicode {
                        utf16le(&text)
                    } else {
                        text.into_bytes()
                    };
                    let known_total = known.then_some(u64::try_from(wire.len()).unwrap());
                    prefetched_text_stream(
                        &handles,
                        if unicode {
                            PlpEncoding::Utf16Text
                        } else {
                            PlpEncoding::SingleByteText
                        },
                        (!unicode).then_some(encoding_rs::WINDOWS_1252.into()),
                        wire,
                        known_total,
                    );
                    let mut prefix = vec![0xcc_u8; (prefix_units + 1) * unit_size];
                    let mut indicator = -99;
                    assert_eq!(
                        unsafe {
                            sql_get_data(
                                handles.stmt,
                                1,
                                if unicode { SQL_C_WCHAR } else { SQL_C_CHAR },
                                prefix.as_mut_ptr().cast(),
                                SqlLen::try_from(prefix.len()).unwrap(),
                                &mut indicator,
                            )
                        },
                        SQL_SUCCESS_WITH_INFO
                    );
                    let mut value = -99_i32;
                    indicator = -99;
                    let rc = unsafe {
                        sql_get_data(
                            handles.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    };
                    if suffix_bytes <= 1024 * 1024 {
                        assert_eq!(rc, SQL_SUCCESS);
                        assert_eq!(value, 42);
                        assert_eq!(indicator, 4);
                    } else {
                        assert_eq!(rc, SQL_ERROR);
                        assert_eq!(value, -99);
                        assert_eq!(indicator, -99);
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                        assert_last_diag(
                            &stmt.inner.lock().unwrap().diag_records,
                            ERR_PLP_TYPED_LIMIT,
                        );
                    }
                    assert_eq!(
                        unsafe {
                            sql_get_data(
                                handles.stmt,
                                1,
                                SQL_C_SLONG,
                                (&mut value as *mut i32).cast(),
                                0,
                                &mut indicator,
                            )
                        },
                        SQL_NO_DATA
                    );
                }
            }
        }
    }

    #[test]
    fn typed_plp_target_switch_preserves_pending_utf8_bytes() {
        for (encoding, narrow, wire) in [
            (PlpEncoding::Utf16Text, None, utf16le("2")),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                b"2".to_vec(),
            ),
        ] {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(&handles, encoding, narrow, wire, None);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            stmt.inner
                .lock()
                .unwrap()
                .active_plp
                .as_mut()
                .unwrap()
                .pending_bytes
                .extend_from_slice(b"4");
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(value, 42);
            assert_eq!(indicator, 4);
        }
    }

    #[test]
    fn typed_plp_target_switch_decodes_remaining_wide_carry() {
        for char_bytes in [1, 2, 4, 6] {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(
                &handles,
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                b"2".to_vec(),
                Some(1),
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            stmt.inner
                .lock()
                .unwrap()
                .active_plp
                .as_mut()
                .unwrap()
                .pending_units = "014".encode_utf16().collect();
            let mut prefix = vec![0xcc; char_bytes + 1];
            assert_eq!(
                read_plp_test_chunk(&handles, SQL_C_CHAR, &mut prefix).0,
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(&prefix[..char_bytes], &utf16le("014")[..char_bytes]);
            let mut value = -99_i32;
            let mut indicator = -99;
            let rc = unsafe {
                sql_get_data(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            };
            if char_bytes % 2 == 0 {
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(
                    value,
                    match char_bytes {
                        2 => 142,
                        4 => 42,
                        _ => 2,
                    }
                );
                assert_eq!(indicator, 4);
            } else {
                assert_eq!(rc, SQL_ERROR);
                assert_eq!(value, -99);
                assert_eq!(indicator, -99);
                assert_eq!(
                    stmt.inner
                        .lock()
                        .unwrap()
                        .diag_records
                        .last()
                        .unwrap()
                        .sql_state,
                    SQLSTATE_22018
                );
            }
        }
    }

    #[test]
    fn typed_plp_after_wide_and_narrow_reads_rejects_a_partial_carried_unit() {
        for chunks in [
            vec![vec![0xc2, b'0', b'4', b'2']],
            vec![vec![0xc2], vec![b'0'], vec![b'4', b'2']],
        ] {
            let (handles, _server) = open_mock_utf8_plp(chunks);
            let mut wide = [0xcc; 4];
            assert_eq!(
                read_plp_test_chunk(&handles, SQL_C_WCHAR, &mut wide).0,
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(wide, [0xfd, 0xff, 0, 0]);
            let mut narrow = [0xcc; 2];
            assert_eq!(
                read_plp_test_chunk(&handles, SQL_C_CHAR, &mut narrow).0,
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(narrow, [b'0', 0]);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                let stream = state.active_plp.as_ref().unwrap();
                assert!(stream.pending_bytes_utf16);
                assert_eq!(stream.pending_bytes, [0]);
            }
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            assert_eq!(value, -99);
            assert_eq!(indicator, -99);
            assert_eq!(
                stmt.inner
                    .lock()
                    .unwrap()
                    .diag_records
                    .last()
                    .unwrap()
                    .sql_state,
                SQLSTATE_22018
            );
            assert_eq!(
                unsafe {
                    sql_get_data(
                        handles.stmt,
                        2,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(value, 42);
        }
    }

    #[test]
    fn typed_plp_decoder_allocations_report_hy001_and_drain() {
        for case in 0..7 {
            let handles = TestHandles::with_env_dbc_stmt();
            let narrow = case == 5;
            prefetched_text_stream(
                &handles,
                if narrow {
                    PlpEncoding::SingleByteText
                } else {
                    PlpEncoding::Utf16Text
                },
                narrow.then_some(encoding_rs::WINDOWS_1252.into()),
                if narrow {
                    vec![b'0'; 9000]
                } else {
                    utf16le(&"0".repeat(9000))
                },
                None,
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                let stream = state.active_plp.as_mut().unwrap();
                match case {
                    0 | 6 => {
                        stream.pending_bytes = vec![0, b'0', 0];
                        stream.pending_bytes_utf16 = true;
                    }
                    1 => {
                        stream.pending_bytes = utf16le("0");
                        stream.pending_bytes_utf16 = true;
                    }
                    2 => stream.pending_units = vec![u16::from(b'0')],
                    _ => {}
                }
            }
            if case == 5 {
                FAIL_TYPED_PLP_DECODER_ALLOCATION.set(true);
            } else {
                // The first reservation retains raw wire, the second decodes carry/payload.
                // Case 4 rejects a later wire chunk instead.
                FAIL_TYPED_PLP_RESERVE_AFTER.set(Some(match case {
                    4 => 3,
                    6 => 2,
                    _ => 1,
                }));
            }
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            assert_eq!((value, indicator), (-99, -99));
            assert_eq!(FAIL_TYPED_PLP_RESERVE_AFTER.replace(None), None);
            assert!(!FAIL_TYPED_PLP_DECODER_ALLOCATION.replace(false));
            let state = stmt.inner.lock().unwrap();
            assert_last_diag(&state.diag_records, ERR_MEMORY_ALLOCATION);
            assert!(state.active_plp.is_none());
            assert!(state.captured_plp_wire.is_none());
            drop(state);
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn typed_plp_after_final_character_chunk_does_not_finalize_decoder_twice() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        let handles = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let response = QueryResponse::new(
            vec![ColumnDefinition::new("value", SqlDataType::VarCharMax)],
            vec![Row::new(vec![ColumnValue::VarCharMax(vec![vec![0x80]])])],
        );
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT carry", response);
        let query: Vec<u16> = "SELECT carry\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(
                    handles.stmt,
                    query.as_ptr(),
                    SQL_NTS.into(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
            SQL_SUCCESS
        );
        let mut output = [0xcc_u8; 2];
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    2,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        assert!(
            stmt.inner
                .lock()
                .unwrap()
                .active_plp
                .as_ref()
                .unwrap()
                .narrow_decoder_finished
        );
        let mut value = -99_i32;
        indicator = -99;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        assert_eq!((value, indicator), (-99, -99));
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_INVALID_CHARACTER_VALUE,
        );
    }

    #[test]
    fn typed_plp_utf16_decoder_matches_lossy_text_at_every_split() {
        for wire in [
            utf16le("42\u{20ac}\u{1f600}"),
            vec![0, 0xd8, b'4', 0, 0, 0xdc, b'2', 0, 0xff],
            vec![0, 0xd8, 0],
            vec![],
        ] {
            let expected = utf16le_chunk_to_utf8(&wire, true, &mut None, &mut None);
            for split in 0..=wire.len() {
                let mut output = Vec::new();
                let mut pending_byte = None;
                let mut pending_high = None;
                append_typed_utf16(
                    &wire[..split],
                    false,
                    &mut pending_byte,
                    &mut pending_high,
                    &mut output,
                )
                .unwrap();
                append_typed_utf16(
                    &wire[split..],
                    true,
                    &mut pending_byte,
                    &mut pending_high,
                    &mut output,
                )
                .unwrap();
                assert_eq!(output, expected.as_bytes(), "split {split}, wire {wire:?}");
                assert_eq!(pending_byte, None);
                assert_eq!(pending_high, None);
            }
        }
    }

    #[test]
    fn typed_plp_decoders_flush_empty_final_chunks_without_allocating_temporaries() {
        for (encoding, narrow, input) in [
            (PlpEncoding::Utf16Text, None, vec![0x3d, 0xd8, 0]),
            (
                PlpEncoding::Utf8Text,
                Some(encoding_rs::UTF_8.into()),
                vec![0xe2, 0x82],
            ),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::SHIFT_JIS.into()),
                vec![0x82],
            ),
        ] {
            let mut stream = ActivePlpStream::new(1, encoding, narrow);
            let mut output = Vec::new();
            for byte in input {
                append_typed_plp_text(&mut stream, &[byte], false, &mut output).unwrap();
            }
            append_typed_plp_text(&mut stream, &[], true, &mut output).unwrap();
            let expected = if encoding == PlpEncoding::Utf16Text {
                "\u{fffd}\u{fffd}"
            } else {
                "\u{fffd}"
            };
            assert_eq!(output, expected.as_bytes());
            if narrow.is_some() {
                assert!(stream.narrow_decoder_finished);
                append_typed_plp_text(&mut stream, &[], true, &mut output).unwrap();
                assert_eq!(output, expected.as_bytes());
            }
        }
    }

    #[test]
    fn typed_plp_allocation_failure_preserves_hy001_while_draining() {
        // Both the raw retry buffer and decoded text reserve on each chunk.
        for fail_after in 0..6 {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(
                &handles,
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                vec![b'0'; 2 * TYPED_PLP_CHUNK_BYTES + 1],
                Some(u64::try_from(2 * TYPED_PLP_CHUNK_BYTES + 1).unwrap()),
            );
            let mut value = -99_i32;
            let mut indicator = -99;
            FAIL_TYPED_PLP_RESERVE_AFTER.set(Some(fail_after));
            let rc = unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            };
            assert_eq!(FAIL_TYPED_PLP_RESERVE_AFTER.replace(None), None);
            assert_eq!(rc, SQL_ERROR);
            assert_eq!(value, -99);
            assert_eq!(indicator, -99);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            let state = stmt.inner.lock().unwrap();
            assert_last_diag(&state.diag_records, ERR_MEMORY_ALLOCATION);
            assert!(state.active_plp.is_none());
            assert!(state.captured_plp_wire.is_none());
            drop(state);
            assert_eq!(
                unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn typed_plp_nonempty_guid_matches_the_existing_text_conversion_gap() {
        for plp in [false, true] {
            let handles = TestHandles::with_env_dbc_stmt();
            let wire = utf16le("00112233-4455-6677-8899-aabbccddeeff");
            if plp {
                prefetched_text_stream(&handles, PlpEncoding::Utf16Text, None, wire, None);
            } else {
                stmt_with_buffered_string(&handles, SqlString::new(wire, EncodingType::Utf16));
            }
            let mut output = [0xcc_u8; 16];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_GUID,
                        output.as_mut_ptr().cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            assert_eq!(output, [0xcc; 16]);
            assert_eq!(indicator, -99);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            assert_eq!(
                stmt.inner
                    .lock()
                    .unwrap()
                    .diag_records
                    .last()
                    .unwrap()
                    .sql_state,
                SQLSTATE_07006
            );
        }
    }

    #[test]
    fn typed_binary_plp_rejection_preserves_retry_and_following_columns() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        for (retry, prefix) in [
            None,
            Some(SQL_C_BINARY),
            Some(SQL_C_CHAR),
            Some(SQL_C_WCHAR),
        ]
        .into_iter()
        .flat_map(|retry| [(retry, false), (retry, true)])
        {
            let mut handles = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("binary", SqlDataType::VarBinaryMax),
                    ColumnDefinition::new("following", SqlDataType::Int),
                ],
                vec![
                    Row::new(vec![
                        ColumnValue::VarBinaryMax(vec![vec![0, 1], vec![0xff, 0x42]]),
                        ColumnValue::Int(99),
                    ]),
                    Row::new(vec![
                        ColumnValue::VarBinaryMax(vec![vec![0x12]]),
                        ColumnValue::Int(123),
                    ]),
                ],
            );
            let _server = crate::test_support::connect_mock_server(dbc, "SELECT binary", response);
            let query: Vec<u16> = "SELECT binary\0".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::exec_direct::sql_exec_direct_w(
                        handles.stmt,
                        query.as_ptr(),
                        SQL_NTS.into(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
                SQL_SUCCESS
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            let mut value = -99_i32;
            let mut indicator = -99;
            if prefix {
                let mut byte = 0xcc_u8;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            SQL_C_BINARY,
                            (&mut byte as *mut u8).cast(),
                            1,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS_WITH_INFO
                );
                assert_eq!(byte, 0);
                indicator = -99;
            }
            for _ in 0..2 {
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_ERROR
                );
                assert_eq!((value, indicator), (-99, -99));
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.diag_records.last().unwrap().sql_state, SQLSTATE_HYC00);
                let stream = state.active_plp.as_ref().unwrap();
                assert_eq!(stream.column, 1);
                assert_eq!(stream.encoding, PlpEncoding::Binary);
                assert_eq!(state.current_row_last_col, 1);
            }
            if let Some(target) = retry {
                let mut bytes = [0xcc_u8; 32];
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            target,
                            bytes.as_mut_ptr().cast(),
                            32,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                let hex = if prefix { "01FF42" } else { "0001FF42" };
                let expected = match target {
                    SQL_C_BINARY if prefix => vec![1, 0xff, 0x42],
                    SQL_C_BINARY => vec![0, 1, 0xff, 0x42],
                    SQL_C_WCHAR => utf16le(hex),
                    _ => hex.as_bytes().to_vec(),
                };
                assert_eq!(&bytes[..expected.len()], &expected);
                assert_eq!(indicator, expected.len() as SqlLen);
            }
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        2,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!((value, indicator), (99, 4));
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        2,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!((value, indicator), (123, 4));
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
                SQL_NO_DATA
            );
            assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
            let next_stmt = handles.alloc_extra_stmt();
            assert_eq!(
                unsafe {
                    crate::api::exec_direct::sql_exec_direct_w(
                        next_stmt,
                        query.as_ptr(),
                        SQL_NTS.into(),
                    )
                },
                SQL_SUCCESS
            );
            for expected in [99, 123] {
                assert_eq!(
                    unsafe { crate::api::fetch::sql_fetch(next_stmt) },
                    SQL_SUCCESS
                );
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            next_stmt,
                            2,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!((value, indicator), (expected, 4));
            }
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(next_stmt) },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn typed_plp_drained_errors_release_the_connection() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        for (unicode, diag) in [
            (false, ERR_PLP_TYPED_LIMIT),
            (true, ERR_PLP_TYPED_LIMIT),
            (false, ERR_MEMORY_ALLOCATION),
            (true, ERR_MEMORY_ALLOCATION),
        ] {
            let mut handles = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
            let (sql_type, value) = if unicode {
                (
                    SqlDataType::NVarCharMax,
                    ColumnValue::NVarCharMax(vec![vec![u16::from(b'0'); 513]]),
                )
            } else {
                (
                    SqlDataType::VarCharMax,
                    ColumnValue::VarCharMax(vec![vec![b'0'; 513]]),
                )
            };
            let response = QueryResponse::new(
                vec![ColumnDefinition::new("value", sql_type)],
                vec![Row::new(vec![value])],
            );
            let _server =
                crate::test_support::connect_mock_server(dbc, "SELECT oversized", response);
            let query: Vec<u16> = "SELECT oversized\0".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::exec_direct::sql_exec_direct_w(
                        handles.stmt,
                        query.as_ptr(),
                        SQL_NTS.into(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
                SQL_SUCCESS
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            assert_eq!(stmt.inner.lock().unwrap().current_row_last_col, 0);
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_CHAR,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(stmt.inner.lock().unwrap().current_row_last_col, 1);
            // Fault-inject after production stream setup, not into hand-built
            // statement state. Both terminal errors take the same drain path.
            let mut progress = PlpReadProgress {
                typed_error: Some(diag),
                ..Default::default()
            };
            indicator = -99;
            loop {
                let rc = stream_active_plp_chunk_once(
                    stmt,
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                    false,
                    None,
                    None,
                    &mut progress,
                );
                if progress.retry_bytes == 0 {
                    assert_eq!(rc, SQL_ERROR);
                    break;
                }
                assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
            }
            assert_eq!(value, -99);
            assert_eq!(indicator, -99);
            {
                let state = stmt.inner.lock().unwrap();
                assert_last_diag(&state.diag_records, diag);
                assert_eq!(state.current_row_last_col, 1);
                assert!(state.active_plp.is_none());
                assert!(state.result_set_exhausted);
            }
            assert!(dbc.inner.lock().unwrap().wire.statement_owner().is_none());
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_NO_DATA
            );
            let next_stmt = handles.alloc_extra_stmt();
            assert_eq!(
                unsafe {
                    crate::api::exec_direct::sql_exec_direct_w(
                        next_stmt,
                        query.as_ptr(),
                        SQL_NTS.into(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(next_stmt) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        next_stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!((value, indicator), (0, 4));
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(next_stmt) },
                SQL_NO_DATA
            );
            assert_eq!(
                unsafe { crate::api::fetch::sql_fetch(handles.stmt) },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn typed_plp_wchar_recovery_reuses_one_rendering() {
        let text = "\u{e9}\u{1f600}x".repeat(4096);
        let expected: Vec<u16> = text.encode_utf16().collect();
        let handles = TestHandles::with_env_dbc_stmt();
        prefetched_text_stream(
            &handles,
            PlpEncoding::Utf8Text,
            Some(encoding_rs::UTF_8.into()),
            text.into_bytes(),
            None,
        );
        let mut value = -99_i32;
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        let mut rendering = None;
        for (index, chunk) in expected.chunks(2).enumerate() {
            let offset = index * 2;
            let remaining = expected.len() - offset;
            let mut output = [0xcccc_u16; 4];
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_WCHAR,
                        output.as_mut_ptr().cast(),
                        6,
                        &mut indicator,
                    )
                },
                if remaining > 2 {
                    SQL_SUCCESS_WITH_INFO
                } else {
                    SQL_SUCCESS
                }
            );
            assert_eq!(indicator, (remaining * 2) as SqlLen);
            assert_eq!(&output[..chunk.len()], chunk);
            assert_eq!(output[chunk.len()], 0);
            assert_eq!(output[3], 0xcccc);
            let state = stmt.inner.lock().unwrap();
            if remaining > 2 {
                let (_, ColumnValues::String(value)) = state.last_captured.as_ref().unwrap() else {
                    panic!("expected retained text");
                };
                assert_eq!(value.encoding_type(), &EncodingType::Utf16);
                let storage = (
                    value.bytes.as_ptr(),
                    value.bytes.len(),
                    value.bytes.capacity(),
                );
                assert_eq!(*rendering.get_or_insert(storage), storage);
                assert_eq!(state.partial_text_offset, Some((1, offset + chunk.len())));
                assert_eq!(state.captured_plp_wire.as_ref().unwrap().offset, 0);
                if index == 0 {
                    FAIL_TYPED_PLP_RESERVE_AFTER.set(Some(0));
                }
            } else {
                assert!(state.last_captured.is_none());
                assert!(state.captured_plp_wire.is_none());
            }
        }
        assert_eq!(FAIL_TYPED_PLP_RESERVE_AFTER.replace(None), Some(0));
    }

    #[test]
    fn typed_plp_recovery_rendering_failure_preserves_a_switched_suffix() {
        for first_target in [SQL_C_CHAR, SQL_C_WCHAR] {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(
                &handles,
                PlpEncoding::Utf16Text,
                None,
                utf16le("x\u{e9}42"),
                None,
            );
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            let mut output = [0xcc_u8; 16];
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        first_target,
                        output.as_mut_ptr().cast(),
                        if first_target == SQL_C_CHAR { 2 } else { 4 },
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            let second_target = if first_target == SQL_C_CHAR {
                SQL_C_WCHAR
            } else {
                SQL_C_CHAR
            };
            output.fill(0xcc);
            indicator = -99;
            FAIL_TYPED_PLP_RESERVE_AFTER.set(Some(0));
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        second_target,
                        output.as_mut_ptr().cast(),
                        16,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            assert_eq!(FAIL_TYPED_PLP_RESERVE_AFTER.replace(None), None);
            assert_eq!(output, [0xcc; 16]);
            assert_eq!(indicator, -99);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                ERR_MEMORY_ALLOCATION,
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        second_target,
                        output.as_mut_ptr().cast(),
                        16,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            let expected = if second_target == SQL_C_WCHAR {
                utf16le("\u{e9}42")
            } else {
                "\u{e9}42".as_bytes().to_vec()
            };
            assert_eq!(indicator, expected.len() as SqlLen);
            assert_eq!(&output[..expected.len()], &expected);
        }
    }

    #[test]
    fn typed_plp_decoded_retry_preserves_partially_delivered_characters() {
        for target in [SQL_C_CHAR, SQL_C_WCHAR] {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(
                &handles,
                PlpEncoding::Utf16Text,
                None,
                utf16le("\u{1f600}42"),
                None,
            );
            let mut value = -99_i32;
            let mut indicator = -99;
            let typed = |value: &mut i32, indicator: &mut SqlLen| unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (value as *mut i32).cast(),
                    0,
                    indicator,
                )
            };
            assert_eq!(typed(&mut value, &mut indicator), SQL_ERROR);
            let mut output = [0xcc_u8; 8];
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        if target == SQL_C_CHAR { 2 } else { 4 },
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            indicator = -99;
            assert_eq!(typed(&mut value, &mut indicator), SQL_ERROR);
            assert_eq!((value, indicator), (-99, -99));
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                ERR_INVALID_CHARACTER_VALUE,
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_BINARY,
                        output.as_mut_ptr().cast(),
                        1,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        4,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            if target == SQL_C_CHAR {
                assert_eq!(&output[..4], &[0x9f, 0x98, 0x80, 0]);
            } else {
                assert_eq!(&output[..4], &[0, 0xde, 0, 0]);
            }
            assert_eq!(typed(&mut value, &mut indicator), SQL_SUCCESS);
            assert_eq!((value, indicator), (42, 4));
        }
    }

    #[test]
    fn typed_plp_rendering_allocation_failure_keeps_the_retry_position() {
        let handles = TestHandles::with_env_dbc_stmt();
        prefetched_text_stream(
            &handles,
            PlpEncoding::Utf16Text,
            None,
            utf16le("\u{e9}42"),
            None,
        );
        let mut value = -99_i32;
        let mut indicator = -99;
        let typed = |value: &mut i32, indicator: &mut SqlLen| unsafe {
            crate::api::exports::SQLGetData(
                handles.stmt,
                1,
                SQL_C_SLONG,
                (value as *mut i32).cast(),
                0,
                indicator,
            )
        };
        assert_eq!(typed(&mut value, &mut indicator), SQL_ERROR);
        let mut output = [0xcc_u8; 4];
        FAIL_TYPED_PLP_RESERVE_AFTER.set(Some(0));
        indicator = -99;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_WCHAR,
                    output.as_mut_ptr().cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        assert_eq!(FAIL_TYPED_PLP_RESERVE_AFTER.replace(None), None);
        assert_eq!((value, indicator), (-99, -99));
        assert_eq!(output, [0xcc; 4]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_MEMORY_ALLOCATION,
        );
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    handles.stmt,
                    1,
                    SQL_C_WCHAR,
                    output.as_mut_ptr().cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(typed(&mut value, &mut indicator), SQL_SUCCESS);
        assert_eq!((value, indicator), (42, 4));
    }

    #[test]
    fn typed_plp_decoded_retries_convert_only_the_unread_suffix() {
        for first_target in [SQL_C_CHAR, SQL_C_WCHAR] {
            for switch_character_target in [false, true] {
                let handles = TestHandles::with_env_dbc_stmt();
                prefetched_text_stream(
                    &handles,
                    PlpEncoding::Utf16Text,
                    None,
                    utf16le(if switch_character_target {
                        "\u{e9}x42"
                    } else {
                        "\u{e9}42"
                    }),
                    None,
                );
                let mut value = -99_i32;
                let mut indicator = -99;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_ERROR
                );
                let mut prefix = [0xcc; 8];
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            first_target,
                            prefix.as_mut_ptr().cast(),
                            if first_target == SQL_C_CHAR { 3 } else { 4 },
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS_WITH_INFO
                );
                assert_eq!(
                    &prefix[..2],
                    if first_target == SQL_C_CHAR {
                        &[0xc3, 0xa9]
                    } else {
                        &[0xe9, 0]
                    }
                );
                if switch_character_target {
                    let second_target = if first_target == SQL_C_CHAR {
                        SQL_C_WCHAR
                    } else {
                        SQL_C_CHAR
                    };
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                handles.stmt,
                                1,
                                second_target,
                                prefix.as_mut_ptr().cast(),
                                if second_target == SQL_C_CHAR { 2 } else { 4 },
                                &mut indicator,
                            )
                        },
                        SQL_SUCCESS_WITH_INFO
                    );
                    assert_eq!(prefix[0], b'x');
                    assert_eq!(prefix[1], 0);
                    assert_eq!(indicator, if second_target == SQL_C_CHAR { 3 } else { 6 });
                }
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            handles.stmt,
                            1,
                            SQL_C_SLONG,
                            (&mut value as *mut i32).cast(),
                            0,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!((value, indicator), (42, 4));
            }
        }
    }

    #[test]
    fn typed_plp_retry_target_switches_keep_independent_offsets() {
        let literal = "\u{e9}invalid";
        for (encoding, narrow, wire) in [
            (PlpEncoding::Utf16Text, None, utf16le(literal)),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                b"\xe9invalid".to_vec(),
            ),
            (
                PlpEncoding::Utf8Text,
                Some(encoding_rs::UTF_8.into()),
                literal.as_bytes().to_vec(),
            ),
        ] {
            for text_target in [SQL_C_CHAR, SQL_C_WCHAR] {
                let text = if text_target == SQL_C_WCHAR {
                    utf16le(literal)
                } else {
                    literal.as_bytes().to_vec()
                };
                let unit = if text_target == SQL_C_WCHAR { 2 } else { 1 };
                for binary_first in [false, true] {
                    for finish_binary in [false, true] {
                        let handles = TestHandles::with_env_dbc_stmt();
                        prefetched_text_stream(&handles, encoding, narrow, wire.clone(), None);
                        let mut value = -99_i32;
                        let mut indicator = -99;
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    SQL_C_SLONG,
                                    (&mut value as *mut i32).cast(),
                                    0,
                                    &mut indicator,
                                )
                            },
                            SQL_ERROR
                        );
                        let mut binary_offset = 0;
                        let mut text_offset = 0;
                        for _ in 0..2 {
                            for binary in [binary_first, !binary_first] {
                                assert_eq!(
                                    unsafe {
                                        crate::api::exports::SQLGetData(
                                            handles.stmt,
                                            1,
                                            SQL_C_BINARY,
                                            std::ptr::null_mut(),
                                            0,
                                            &mut indicator,
                                        )
                                    },
                                    SQL_SUCCESS_WITH_INFO
                                );
                                assert_eq!(indicator, (wire.len() - binary_offset) as SqlLen);
                                let mut output = [0xcc; 8];
                                let (target, capacity, take, offset, expected) = if binary {
                                    (SQL_C_BINARY, 1, 1, &mut binary_offset, &wire)
                                } else {
                                    (text_target, 2 * unit, unit, &mut text_offset, &text)
                                };
                                assert_eq!(
                                    unsafe {
                                        crate::api::exports::SQLGetData(
                                            handles.stmt,
                                            1,
                                            target,
                                            output.as_mut_ptr().cast(),
                                            capacity as SqlLen,
                                            &mut indicator,
                                        )
                                    },
                                    SQL_SUCCESS_WITH_INFO
                                );
                                assert_eq!(indicator, (expected.len() - *offset) as SqlLen);
                                assert_eq!(&output[..take], &expected[*offset..*offset + take]);
                                if !binary {
                                    assert!(output[take..capacity].iter().all(|b| *b == 0));
                                }
                                assert!(output[capacity..].iter().all(|b| *b == 0xcc));
                                *offset += take;
                            }
                        }
                        let (target, expected) = if finish_binary {
                            (SQL_C_BINARY, &wire[binary_offset..])
                        } else {
                            (text_target, &text[text_offset..])
                        };
                        let mut output = [0xcc; 64];
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    target,
                                    output.as_mut_ptr().cast(),
                                    64,
                                    &mut indicator,
                                )
                            },
                            SQL_SUCCESS
                        );
                        assert_eq!(indicator, expected.len() as SqlLen);
                        assert_eq!(&output[..expected.len()], expected);
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    SQL_C_BINARY,
                                    std::ptr::null_mut(),
                                    0,
                                    &mut indicator,
                                )
                            },
                            SQL_NO_DATA
                        );
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                        assert!(stmt.inner.lock().unwrap().captured_plp_wire.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn typed_plp_conversion_error_preserves_binary_retry_bytes() {
        let mut long_wide = utf16le(&"x".repeat(TYPED_PLP_CHUNK_BYTES / 2 - 1));
        long_wide.extend(utf16le("\u{1f600}"));
        for (encoding, narrow, wire) in [
            (
                PlpEncoding::Utf16Text,
                None,
                utf16le("invalid \u{20ac}\u{1f600}"),
            ),
            (PlpEncoding::Utf16Text, None, vec![0, 0xd8, 0xff]),
            (PlpEncoding::Utf16Text, None, long_wide),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                vec![0x80, b'x'],
            ),
            (
                PlpEncoding::Utf8Text,
                Some(encoding_rs::UTF_8.into()),
                vec![0xff, b'x'],
            ),
        ] {
            for known in [false, true] {
                for prefix_read in [false, true] {
                    let handles = TestHandles::with_env_dbc_stmt();
                    let mut source = if prefix_read {
                        vec![b'!'; 2]
                    } else {
                        Vec::new()
                    };
                    source.extend_from_slice(&wire);
                    let total = known.then_some(u64::try_from(source.len()).unwrap());
                    prefetched_text_stream(&handles, encoding, narrow, source, total);
                    let mut indicator = -99;
                    if prefix_read {
                        let mut prefix = [0xcc; 2];
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    SQL_C_BINARY,
                                    prefix.as_mut_ptr().cast(),
                                    2,
                                    &mut indicator,
                                )
                            },
                            SQL_SUCCESS_WITH_INFO
                        );
                        assert_eq!(prefix, [b'!'; 2]);
                    }
                    for _ in 0..2 {
                        let mut value = -99_i32;
                        indicator = -99;
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    SQL_C_SLONG,
                                    (&mut value as *mut i32).cast(),
                                    0,
                                    &mut indicator,
                                )
                            },
                            SQL_ERROR
                        );
                        assert_eq!((value, indicator), (-99, -99));
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                        assert_last_diag(
                            &stmt.inner.lock().unwrap().diag_records,
                            ERR_INVALID_CHARACTER_VALUE,
                        );
                    }
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                handles.stmt,
                                1,
                                SQL_C_BINARY,
                                std::ptr::null_mut(),
                                0,
                                &mut indicator,
                            )
                        },
                        SQL_SUCCESS_WITH_INFO
                    );
                    assert_eq!(indicator, SqlLen::try_from(wire.len()).unwrap());
                    let mut offset = 0;
                    while offset < wire.len() {
                        let mut output = [0xcc; 4097];
                        let remaining = wire.len() - offset;
                        let take = remaining.min(output.len());
                        assert_eq!(
                            unsafe {
                                crate::api::exports::SQLGetData(
                                    handles.stmt,
                                    1,
                                    SQL_C_BINARY,
                                    output.as_mut_ptr().cast(),
                                    SqlLen::try_from(output.len()).unwrap(),
                                    &mut indicator,
                                )
                            },
                            if take < remaining {
                                SQL_SUCCESS_WITH_INFO
                            } else {
                                SQL_SUCCESS
                            }
                        );
                        assert_eq!(indicator, SqlLen::try_from(remaining).unwrap());
                        assert_eq!(&output[..take], &wire[offset..offset + take]);
                        assert!(output[take..].iter().all(|byte| *byte == 0xcc));
                        offset += take;
                    }
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLGetData(
                                handles.stmt,
                                1,
                                SQL_C_BINARY,
                                std::ptr::null_mut(),
                                0,
                                &mut indicator,
                            )
                        },
                        SQL_NO_DATA
                    );
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
                    assert!(stmt.inner.lock().unwrap().captured_plp_wire.is_none());
                }
            }
        }
    }

    #[test]
    fn typed_plp_retry_keeps_character_carry_separate_from_wire_bytes() {
        for binary in [false, true] {
            let handles = TestHandles::with_env_dbc_stmt();
            let wire = utf16le("42");
            prefetched_text_stream(
                &handles,
                PlpEncoding::Utf16Text,
                None,
                wire.clone(),
                Some(4),
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            stmt.inner
                .lock()
                .unwrap()
                .active_plp
                .as_mut()
                .unwrap()
                .pending_units
                .push(u16::from(b'x'));
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            let mut output = [0xcc; 8];
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        if binary { SQL_C_BINARY } else { SQL_C_CHAR },
                        output.as_mut_ptr().cast(),
                        8,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            if binary {
                assert_eq!(indicator, 4);
                assert_eq!(&output[..4], wire);
            } else {
                assert_eq!(indicator, 3);
                assert_eq!(&output[..4], b"x42\0");
            }
            assert!(stmt.inner.lock().unwrap().captured_plp_wire.is_none());
        }
    }

    #[test]
    fn typed_plp_retry_wire_is_discarded_with_the_row_or_column() {
        for next_row in [false, true] {
            let handles = TestHandles::with_env_dbc_stmt();
            prefetched_text_stream(
                &handles,
                PlpEncoding::Utf16Text,
                None,
                utf16le("invalid"),
                Some(14),
            );
            let mut value = -99_i32;
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut value as *mut i32).cast(),
                        0,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                assert!(state.captured_plp_wire.is_some());
                if next_row {
                    state.begin_row();
                    assert!(state.captured_plp_wire.is_none());
                }
                state.column_metadata = int_columns(2);
                state.buffered_get_data_row = Some(BufferedGetDataRow {
                    values: vec![
                        Some(ColumnValues::Bytes(vec![7])),
                        Some(ColumnValues::Bytes(vec![9])),
                    ],
                    variant_bases: vec![None; 2],
                    consumed: 0,
                    wire_deferred: false,
                    next_row_parked: false,
                });
            }
            let mut output = [0xcc; 8];
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        handles.stmt,
                        if next_row { 1 } else { 2 },
                        SQL_C_BINARY,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(indicator, 1);
            assert_eq!(output[0], if next_row { 7 } else { 9 });
            assert!(stmt.inner.lock().unwrap().captured_plp_wire.is_none());
        }
    }

    #[test]
    fn typed_plp_conversion_error_keeps_text_available_for_retry() {
        let handles = TestHandles::with_env_dbc_stmt();
        prefetched_text_stream(
            &handles,
            PlpEncoding::Utf16Text,
            None,
            utf16le("invalid"),
            None,
        );
        let mut value = -99_i32;
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                sql_get_data(
                    handles.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_ERROR
        );
        assert_eq!(value, -99);
        assert_eq!(indicator, -99);
        let mut text = [0xcc; 8];
        assert_eq!(
            unsafe {
                sql_get_data(
                    handles.stmt,
                    1,
                    SQL_C_CHAR,
                    text.as_mut_ptr().cast(),
                    8,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(&text, b"invalid\0");
        assert_eq!(indicator, 7);
    }

    #[test]
    fn typed_plp_writes_unaligned_fixed_outputs_without_using_buffer_length() {
        let handles = TestHandles::with_env_dbc_stmt();
        prefetched_text_stream(
            &handles,
            PlpEncoding::Utf16Text,
            None,
            utf16le("42"),
            Some(4),
        );
        let mut values = [0xcccccccc_u32; 2];
        let mut indicators = [-99_isize; 2];
        let output = unsafe { values.as_mut_ptr().cast::<u8>().add(1).cast::<i32>() };
        let indicator = unsafe { indicators.as_mut_ptr().cast::<u8>().add(1).cast::<SqlLen>() };
        assert_eq!(
            unsafe { sql_get_data(handles.stmt, 1, SQL_C_SLONG, output.cast(), 0, indicator) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { output.read_unaligned() }, 42);
        assert_eq!(unsafe { indicator.read_unaligned() }, 4);
        let bytes = unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), 8) };
        assert_eq!(bytes[0], 0xcc);
        assert_eq!(&bytes[5..], &[0xcc; 3]);
    }

    #[test]
    fn typed_plp_decoder_preserves_split_wire_characters_and_pending_output() {
        for (encoding, narrow, wire, expected) in [
            (
                PlpEncoding::Utf16Text,
                None,
                utf16le("\u{1f600}42"),
                "\u{1f600}42",
            ),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::UTF_8.into()),
                "\u{20ac}42".as_bytes().to_vec(),
                "\u{20ac}42",
            ),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                vec![0x80, b'4', b'2'],
                "\u{20ac}42",
            ),
        ] {
            let mut stream = ActivePlpStream::new(1, encoding, narrow);
            stream.pending_units.push(u16::from(b'1'));
            let mut bytes = Vec::new();
            for (index, byte) in wire.iter().enumerate() {
                append_typed_plp_text(&mut stream, &[*byte], index + 1 == wire.len(), &mut bytes)
                    .unwrap();
            }
            assert_eq!(String::from_utf8(bytes).unwrap(), format!("1{expected}"));
            assert!(stream.pending_units.is_empty());
            assert!(stream.pending_bytes.is_empty());
        }
    }

    #[test]
    fn streamed_char_fills_fitting_values_in_one_call() {
        for (encoding, narrow, wire, expected) in [
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                b"ab".to_vec(),
                b"ab".to_vec(),
            ),
            (
                PlpEncoding::Utf16Text,
                None,
                utf16le("abc"),
                b"abc".to_vec(),
            ),
            (
                PlpEncoding::SingleByteText,
                Some(encoding_rs::GBK.into()),
                vec![0x81, 0x30, 0x81, 0x30],
                vec![0xc2, 0x80],
            ),
        ] {
            for known in [false, true] {
                let h = TestHandles::with_env_dbc_stmt();
                let total = known.then_some(wire.len() as u64);
                prefetched_text_stream(&h, encoding, narrow, wire.clone(), total);
                let mut buffer = [0xcc_u8; 5];
                let mut indicator = -99;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        buffer.as_mut_ptr().cast(),
                        4,
                        &mut indicator,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(indicator, expected.len() as SqlLen);
                assert_eq!(&buffer[..expected.len()], expected);
                assert_eq!(buffer[expected.len()], 0);
                assert!(buffer[expected.len() + 1..].iter().all(|&b| b == 0xcc));
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            buffer.as_mut_ptr().cast(),
                            4,
                            &mut indicator,
                        )
                    },
                    SQL_NO_DATA
                );
            }
        }
    }

    #[test]
    fn oem_plp_target_switch_preserves_carry_and_refills_text() {
        for encoding in [ResolvedEncoding::Oem437, ResolvedEncoding::Oem850] {
            for target in [SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY] {
                for total in [None, Some(3)] {
                    let h = TestHandles::with_env_dbc_stmt();
                    prefetched_text_stream(
                        &h,
                        PlpEncoding::SingleByteText,
                        Some(encoding),
                        vec![0xb3, b'A', b'B'],
                        total,
                    );
                    let mut first = [0xcc; 2];
                    assert_eq!(
                        read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
                        (SQL_SUCCESS_WITH_INFO, total.map_or(SQL_NO_TOTAL, |_| 5))
                    );
                    assert_eq!(first, [0xe2, 0]);

                    let (expected, capacity): (&[u8], _) = match target {
                        SQL_C_CHAR => (&[0x94, 0x82, b'A', b'B', 0], 5),
                        SQL_C_WCHAR => (&[0x94, 0x82, b'A', 0, b'B', 0, 0, 0], 8),
                        _ => (b"AB", 2),
                    };
                    let mut output = [0xcc; 9];
                    let payload_length = if target == SQL_C_BINARY {
                        2
                    } else if target == SQL_C_WCHAR {
                        6
                    } else {
                        4
                    };
                    assert_eq!(
                        read_plp_test_chunk(&h, target, &mut output[..capacity]),
                        (SQL_SUCCESS, payload_length)
                    );
                    assert_eq!(&output[..expected.len()], expected);
                    assert!(output[expected.len()..].iter().all(|&byte| byte == 0xcc));
                    assert_eq!(
                        read_plp_test_chunk(&h, target, &mut output),
                        (SQL_NO_DATA, -999)
                    );
                }
            }
        }
    }

    #[test]
    fn streamed_char_probes_and_carry_preserve_remaining_lengths() {
        for (encoding, wire, output) in [
            (
                encoding_rs::WINDOWS_1252,
                vec![0x80, b'a'],
                vec![0xe2, 0x82, 0xac, b'a'],
            ),
            // The GBK decoder also accepts GB18030: four input bytes become two.
            (
                encoding_rs::GBK,
                vec![0x81, 0x30, 0x81, 0x30, b'a'],
                vec![0xc2, 0x80, b'a'],
            ),
        ] {
            for known in [false, true] {
                let h = TestHandles::with_env_dbc_stmt();
                prefetched_text_stream(
                    &h,
                    PlpEncoding::SingleByteText,
                    Some(encoding.into()),
                    wire.clone(),
                    known.then_some(wire.len() as u64),
                );
                for capacity in [0, 1] {
                    let mut buffer = [0xcc_u8; 3];
                    let mut indicator = -99;
                    assert_eq!(
                        unsafe {
                            sql_get_data(
                                h.stmt,
                                1,
                                SQL_C_CHAR,
                                buffer.as_mut_ptr().cast(),
                                capacity,
                                &mut indicator,
                            )
                        },
                        SQL_SUCCESS_WITH_INFO
                    );
                    assert_eq!(
                        indicator,
                        if known {
                            wire.len() as SqlLen
                        } else {
                            SQL_NO_TOTAL
                        }
                    );
                    assert_eq!(
                        buffer,
                        if capacity == 0 {
                            [0xcc; 3]
                        } else {
                            [0, 0xcc, 0xcc]
                        }
                    );
                }
                for (index, &byte) in output.iter().enumerate() {
                    let mut buffer = [0xcc_u8; 3];
                    let mut indicator = -99;
                    let rc = unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            buffer.as_mut_ptr().cast(),
                            2,
                            &mut indicator,
                        )
                    };
                    assert_eq!(buffer, [byte, 0, 0xcc]);
                    let complete = index == output.len() - 1;
                    assert_eq!(
                        rc,
                        if complete {
                            SQL_SUCCESS
                        } else {
                            SQL_SUCCESS_WITH_INFO
                        }
                    );
                    assert_eq!(
                        indicator,
                        if complete || known {
                            (output.len() - index) as SqlLen
                        } else {
                            SQL_NO_TOTAL
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn deferred_plp_prefetch_error_surfaces_on_next_get_data_call() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        // Recreate the state left after one call returns its current chunk while
        // the read-ahead for the following chunk fails.
        let mut stream = ActivePlpStream::new(1, PlpEncoding::SingleByteText, None);
        stream.set_prefetch_error(mssql_tds::error::Error::Io(std::io::Error::other(
            "deferred PLP prefetch failure",
        )));
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_CURSOR_OPEN);
            state.column_metadata = int_columns(1);
            state.row_positioned = true;
            state.active_plp = Some(stream);
        }
        let mut output = [0_u8; 8];
        let mut indicator = 0;

        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                SqlLen::try_from(output.len()).unwrap(),
                &mut indicator,
            )
        };
        assert_eq!(rc, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
        let diagnostic = state.diag_records.last().unwrap();
        assert!(
            diagnostic.message.contains("deferred PLP prefetch failure"),
            "{diagnostic:?}"
        );
    }

    #[test]
    fn buffered_unicode_plp_null_preserves_buffer_at_all_capacities() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        for capacity in [0, 1, 2, 3, 32] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("prefix", SqlDataType::Int),
                    ColumnDefinition::new("value", SqlDataType::NVarCharMax),
                    ColumnDefinition::new("following", SqlDataType::Int),
                ],
                vec![Row::new(vec![
                    ColumnValue::Int(1),
                    ColumnValue::NVarCharMaxNull,
                    ColumnValue::Int(42),
                ])],
            );
            let _server =
                crate::test_support::connect_mock_server(dbc, "SELECT null_plp", response);
            let sql: Vec<u16> = "SELECT null_plp\0".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::exec_direct::sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into())
                },
                SQL_SUCCESS
            );
            assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                let row = state.buffered_get_data_row.as_ref().unwrap();
                assert!(matches!(row.values[0], Some(ColumnValues::Int(1))));
                assert!(row.values[1].is_none(), "NULL PLP must remain deferred");
                assert_eq!(
                    state.column_metadata[1].plp_encoding(),
                    Some(PlpEncoding::Utf16Text)
                );
            }

            let mut buffer = [0x7Eu8; 34];
            let mut indicator = -99;
            let ptr = buffer[1..].as_mut_ptr().cast();
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        2,
                        SQL_C_WCHAR,
                        ptr,
                        capacity,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS,
                "capacity {capacity}"
            );
            assert_eq!(indicator, SQL_NULL_DATA);
            assert_eq!(buffer, [0x7E; 34], "capacity {capacity}");
            {
                let state = stmt.inner.lock().unwrap();
                assert!(state.diag_records.is_empty());
                assert!(state.last_captured.is_none());
                assert!(state.active_plp.is_none());
                assert_eq!(state.current_row_last_col, 2);
            }
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        2,
                        SQL_C_WCHAR,
                        ptr,
                        capacity,
                        &mut indicator,
                    )
                },
                SQL_NO_DATA
            );
            assert_eq!(buffer, [0x7E; 34]);
            let mut next = 0i32;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        3,
                        SQL_C_SLONG,
                        (&raw mut next).cast(),
                        4,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(next, 42);
        }
    }

    fn open_mock_plp(chunks: Vec<Vec<u16>>) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        open_mock_plp_column(
            ColumnDefinition::new("value", SqlDataType::NVarCharMax),
            ColumnValue::NVarCharMax(chunks),
        )
    }

    fn open_mock_gbk_plp(chunks: Vec<Vec<u8>>) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        let mut column = ColumnDefinition::new("value", SqlDataType::VarCharMax);
        column.collation = [0x04, 0x08, 0, 0, 0]; // zh-CN, codepage 936 (GBK)
        open_mock_plp_column(column, ColumnValue::VarCharMax(chunks))
    }

    fn open_mock_utf8_plp(chunks: Vec<Vec<u8>>) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        let mut column = ColumnDefinition::new("value", SqlDataType::VarCharMax);
        column.collation = [0x09, 0x04, 0, 0x04, 0]; // en-US, fUTF8
        open_mock_plp_column(column, ColumnValue::VarCharMax(chunks))
    }

    fn open_mock_plp_column(
        column: mssql_mock_tds::ColumnDefinition,
        value: mssql_mock_tds::ColumnValue,
    ) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let response = QueryResponse::new(
            vec![column, ColumnDefinition::new("following", SqlDataType::Int)],
            vec![Row::new(vec![value, ColumnValue::Int(42)])],
        );
        let server = crate::test_support::connect_mock_server(dbc, "SELECT plp_switch", response);
        let sql: Vec<u16> = "SELECT plp_switch\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into())
            },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        (h, server)
    }

    fn read_plp_test_chunk(
        h: &TestHandles,
        target: SqlSmallInt,
        output: &mut [u8],
    ) -> (SqlReturn, SqlLen) {
        let mut indicator = -999;
        let rc = unsafe {
            sql_get_data(
                h.stmt,
                1,
                target,
                output.as_mut_ptr().cast(),
                SqlLen::try_from(output.len()).unwrap(),
                &mut indicator,
            )
        };
        (rc, indicator)
    }

    fn open_json_mock(
        value: mssql_mock_tds::ColumnValue,
    ) -> (TestHandles, crate::test_support::MockServer) {
        open_json_mock_rows(vec![value])
    }

    fn open_json_mock_rows(
        values: Vec<mssql_mock_tds::ColumnValue>,
    ) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("j", SqlDataType::Json),
                ColumnDefinition::new("following", SqlDataType::Int),
            ],
            values
                .into_iter()
                .map(|value| Row::new(vec![value, ColumnValue::Int(42)]))
                .collect(),
        );
        let server = crate::test_support::connect_mock_server_with_json_ack(
            dbc,
            "SELECT json_result",
            response,
            Some(vec![1]),
        );
        let sql: Vec<u16> = "SELECT json_result\0".encode_utf16().collect();
        assert_eq!(
            unsafe { crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_SUCCESS
        );
        (h, server)
    }

    #[test]
    fn json_wire_chunks_default_lengths_and_null_preserve_the_following_column() {
        use mssql_mock_tds::ColumnValue;
        let text = "{\"k\":\"\u{00fc}\u{20ac}\u{1f600}\"}";
        for target in [SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY, SQL_C_DEFAULT] {
            let chunks = text.as_bytes().chunks(1).map(<[u8]>::to_vec).collect();
            let (h, _server) = open_json_mock(ColumnValue::Json(chunks));
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_SUCCESS
            );
            let mut delivered = Vec::new();
            let wide = matches!(target, SQL_C_WCHAR | SQL_C_DEFAULT);
            for _ in 0..2 {
                let mut length = -99;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLGetData(
                            h.stmt,
                            1,
                            target,
                            std::ptr::null_mut(),
                            0,
                            &mut length,
                        )
                    },
                    SQL_SUCCESS_WITH_INFO
                );
                if length != SQL_NO_TOTAL {
                    let expected = if wide {
                        text.encode_utf16().count() * 2
                    } else {
                        text.len()
                    };
                    assert_eq!(usize::try_from(length).unwrap(), expected);
                }
            }
            let mut complete = false;
            for _ in 0..100 {
                let mut output = [0xcc; 12];
                let (rc, ind) = read_plp_test_chunk(&h, target, &mut output);
                assert!(matches!(rc, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{rc}");
                let capacity = if wide {
                    10
                } else if target == SQL_C_CHAR {
                    11
                } else {
                    12
                };
                let count = if rc == SQL_SUCCESS {
                    usize::try_from(ind).unwrap()
                } else if wide {
                    output
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .position(|unit| *unit == [0, 0])
                        .unwrap()
                        * 2
                } else if target == SQL_C_CHAR {
                    output.iter().position(|byte| *byte == 0).unwrap()
                } else {
                    capacity
                };
                assert!(count <= capacity);
                delivered.extend_from_slice(&output[..count]);
                if rc == SQL_SUCCESS {
                    complete = true;
                    break;
                }
            }
            assert!(complete);
            let expected = if wide {
                utf16le(text)
            } else {
                text.as_bytes().to_vec()
            };
            assert_eq!(delivered, expected);
            assert_eq!(
                read_plp_test_chunk(&h, target, &mut [0xcc; 12]),
                (SQL_NO_DATA, -999)
            );
            let mut next = 0;
            let mut ind = 0;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        2,
                        SQL_C_SLONG,
                        (&raw mut next).cast(),
                        4,
                        &mut ind,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(next, 42);

            let (h, _server) = open_json_mock(ColumnValue::JsonNull);
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_SUCCESS
            );
            let mut output = [0xcc; 12];
            assert_eq!(
                read_plp_test_chunk(&h, target, &mut output),
                (SQL_SUCCESS, SQL_NULL_DATA)
            );
            assert_eq!(output, [0xcc; 12]);
        }
    }

    #[test]
    fn json_restricted_targets_leave_the_row_available_for_retry() {
        use crate::api::odbc_types::{
            SQL_C_NUMERIC, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET, SQL_C_TYPE_DATE,
            SQL_C_TYPE_TIME, SQL_UNBIND,
        };

        for target in [
            SQL_C_SLONG,
            SQL_C_DOUBLE,
            SQL_C_NUMERIC,
            SQL_C_GUID,
            SQL_C_TYPE_DATE,
            SQL_C_TYPE_TIME,
            SQL_C_TYPE_TIMESTAMP,
            SQL_C_SS_TIME2,
            SQL_C_SS_TIMESTAMPOFFSET,
        ] {
            let (h, _server) =
                open_json_mock(mssql_mock_tds::ColumnValue::Json(vec![b"{}".to_vec()]));
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut output = [0xcc_u8; 32];
            let mut ind = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLBindCol(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        32,
                        &mut ind,
                    )
                },
                SQL_SUCCESS,
                "target {target}"
            );
            assert_eq!(unsafe { crate::api::exports::SQLFetch(h.stmt) }, SQL_ERROR);
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                crate::api::sqlstate::ERR_RESTRICTED_DATA_TYPE,
            );
            assert_eq!(output, [0xcc; 32], "target {target}");
            assert_eq!(ind, -99, "target {target}");
            assert_eq!(
                unsafe { crate::api::exports::SQLFreeStmt(h.stmt, SQL_UNBIND) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        32,
                        &mut ind,
                    )
                },
                SQL_ERROR,
                "target {target}"
            );
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                crate::api::sqlstate::ERR_RESTRICTED_DATA_TYPE,
            );
            assert_eq!(output, [0xcc; 32], "target {target}");
            assert_eq!(ind, -99, "target {target}");
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut output),
                (SQL_SUCCESS, 2)
            );
            assert_eq!(&output[..3], b"{}\0", "target {target}");
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        32,
                        &mut ind,
                    )
                },
                SQL_ERROR
            );
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                crate::api::sqlstate::ERR_RESTRICTED_DATA_TYPE,
            );
        }
    }

    #[test]
    fn json_restricted_targets_precede_row_position_checks() {
        let (h, _server) = open_json_mock(mssql_mock_tds::ColumnValue::Json(vec![b"{}".to_vec()]));
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let assert_restricted = || {
            let mut output = [0xcc_u8; 32];
            let mut indicator = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetData(
                        h.stmt,
                        1,
                        SQL_C_DOUBLE,
                        output.as_mut_ptr().cast(),
                        32,
                        &mut indicator,
                    )
                },
                SQL_ERROR
            );
            assert_last_diag(
                &stmt.inner.lock().unwrap().diag_records,
                crate::api::sqlstate::ERR_RESTRICTED_DATA_TYPE,
            );
            assert_eq!(output, [0xcc; 32]);
            assert_eq!(indicator, -99);
        };
        assert_restricted();
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 8]),
            (SQL_SUCCESS, 2)
        );
        assert_restricted();
        let mut following = 0_i32;
        let mut indicator = -99;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    2,
                    SQL_C_SLONG,
                    (&raw mut following).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(following, 42);
        assert_restricted();
    }

    #[test]
    fn json_bound_truncation_and_null_preserve_the_next_row_and_column() {
        use mssql_mock_tds::ColumnValue;
        for target in [SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY, SQL_C_DEFAULT] {
            let (h, _server) = open_json_mock_rows(vec![
                ColumnValue::Json(vec![b"{\"a\":1234567890}".to_vec()]),
                ColumnValue::JsonNull,
            ]);
            let mut output = [0xcc; 8];
            let mut indicator = -99;
            let mut following = 0_i32;
            let mut following_indicator = -99;
            for (column, target, ptr, length, indicator) in [
                (1, target, output.as_mut_ptr().cast(), 8, &mut indicator),
                (
                    2,
                    SQL_C_SLONG,
                    (&raw mut following).cast(),
                    4,
                    &mut following_indicator,
                ),
            ] {
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLBindCol(
                            h.stmt, column, target, ptr, length, indicator,
                        )
                    },
                    SQL_SUCCESS
                );
            }
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(following, 42);
            assert!(indicator > 8 || indicator == SQL_NO_TOTAL);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert_eq!(
                stmt.inner.lock().unwrap().diag_records[0].sql_state,
                *b"01004"
            );
            output.fill(0xcc);
            following = 0;
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_SUCCESS
            );
            assert_eq!((indicator, following), (SQL_NULL_DATA, 42));
            assert_eq!(output, [0xcc; 8]);
            assert_eq!(
                unsafe { crate::api::exports::SQLFetch(h.stmt) },
                SQL_NO_DATA
            );
        }
    }

    #[test]
    fn json_active_value_can_switch_character_wide_and_binary_targets() {
        let text = "[\"\u{00fc}\u{20ac}\u{1f600}\"]";
        let chunks = text.as_bytes().chunks(1).map(<[u8]>::to_vec).collect();
        let (h, _server) = open_json_mock(mssql_mock_tds::ColumnValue::Json(chunks));
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        let mut narrow = [0xcc; 5];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut narrow).0,
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(&narrow, b"[\"\xc3\xbc\0");
        let mut wide = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut wide).0,
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(&wide[..6], utf16le("\u{20ac}\u{1f600}"));
        assert_eq!(&wide[6..], [0, 0]);
        let mut binary = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS, 2)
        );
        assert_eq!(&binary[..2], b"\"]");
    }

    #[test]
    fn unnegotiated_json_result_fails_exported_execution() {
        use crate::api::odbc_types::{SQL_ATTR_CONNECTION_DEAD, SQL_CD_TRUE};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server_with_json_ack(
            dbc,
            "SELECT json_result",
            QueryResponse::new(
                vec![ColumnDefinition::new("j", SqlDataType::Json)],
                vec![Row::new(vec![ColumnValue::Json(vec![b"{}".to_vec()])])],
            ),
            None,
        );
        let sql: Vec<u16> = "SELECT json_result\0".encode_utf16().collect();
        assert_eq!(
            unsafe { crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"08S01"
        );
        let mut dead = 0_u32;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_ATTR_CONNECTION_DEAD,
                    (&raw mut dead).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(dead, SQL_CD_TRUE);
        assert_eq!(
            unsafe { crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_ERROR
        );
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"08S01"
        );
    }

    #[test]
    fn closing_a_partial_json_value_does_not_leak_into_reexecution() {
        let text = b"[123456789]";
        let (h, _server) = open_json_mock(mssql_mock_tds::ColumnValue::Json(vec![text.to_vec()]));
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut [0; 3]).0,
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(
            unsafe { crate::api::exports::SQLCloseCursor(h.stmt) },
            SQL_SUCCESS
        );
        let sql: Vec<u16> = "SELECT json_result\0".encode_utf16().collect();
        assert_eq!(
            unsafe { crate::api::exports::SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::exports::SQLFetch(h.stmt) },
            SQL_SUCCESS
        );
        let mut output = [0xcc; 32];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut output),
            (SQL_SUCCESS, SqlLen::try_from(text.len()).unwrap())
        );
        assert_eq!(&output[..text.len()], text);
    }

    #[test]
    fn sql_get_data_drains_replacement_for_dangling_gbk_lead_at_end_of_stream() {
        let (h, _server) = open_mock_gbk_plp(vec![vec![0xD0]]);
        let mut delivered = Vec::new();

        loop {
            let mut output = [0xCC; 2];
            let (rc, _) = read_plp_test_chunk(&h, SQL_C_CHAR, &mut output);
            assert!(matches!(rc, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO));
            if output[0] != 0 {
                delivered.push(output[0]);
            }
            if rc == SQL_SUCCESS {
                break;
            }
        }

        assert_eq!(delivered, "\u{FFFD}".as_bytes());
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0xCC; 2]),
            (SQL_NO_DATA, -999)
        );

        let (h, _server) = open_mock_gbk_plp(vec![vec![0xD0]]);
        let mut output = [0xCC; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut output),
            (SQL_SUCCESS, 2)
        );
        assert_eq!(output, [0xFD, 0xFF, 0, 0]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut output),
            (SQL_NO_DATA, -999)
        );
    }

    thread_local! {
        pub(super) static PLP_WIRE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Opens narrow PLP streams on the conversion path even when the
        /// column's code page is the client's, for old-versus-new comparisons.
        pub(super) static FORCE_NARROW_TRANSCODE: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    fn open_mock_cp1252_plp(
        chunks: Vec<Vec<u8>>,
    ) -> (TestHandles, crate::test_support::MockServer) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        let mut column = ColumnDefinition::new("value", SqlDataType::VarCharMax);
        column.collation = [0x09, 0x04, 0, 0, 0]; // en-US, codepage 1252
        open_mock_plp_column(column, ColumnValue::VarCharMax(chunks))
    }

    #[test]
    fn plp_cp1252_ascii_fills_char_buffer_in_one_wire_read() {
        let (h, _server) = open_mock_cp1252_plp(vec![vec![b'a'; 3000]]);
        let mut output = vec![0xcc; 2048];
        PLP_WIRE_READS.with(|reads| reads.set(0));
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut output),
            (SQL_SUCCESS_WITH_INFO, 3000)
        );
        assert_eq!(PLP_WIRE_READS.with(|reads| reads.get()), 1);
        assert!(output[..2047].iter().all(|&byte| byte == b'a'));
        assert_eq!(output[2047], 0);
    }

    #[test]
    fn plp_cp1252_mixed_text_streams_and_keeps_raw_bytes_for_binary() {
        let source: Vec<u8> = (0..700u32)
            .flat_map(|i| [b'a' + (i % 26) as u8, b'b', 0x80, 0xe9])
            .collect();
        let expected: Vec<u8> = source
            .iter()
            .flat_map(|&byte| match byte {
                0x80 => "\u{20ac}".as_bytes().to_vec(),
                0xe9 => "\u{e9}".as_bytes().to_vec(),
                ascii => vec![ascii],
            })
            .collect();
        for size in [2, 3, 4, 5, 7, 64, 101, 1024] {
            let (h, _server) = open_mock_cp1252_plp(vec![source.clone()]);
            let mut delivered = Vec::new();
            let mut finished = false;
            for _ in 0..expected.len() + 1 {
                let mut output = vec![0xcc; size];
                let (rc, _) = read_plp_test_chunk(&h, SQL_C_CHAR, &mut output);
                assert!(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO);
                let len = output.iter().position(|&byte| byte == 0).unwrap();
                delivered.extend_from_slice(&output[..len]);
                if rc == SQL_SUCCESS {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "buffer size {size}");
            assert_eq!(delivered, expected, "buffer size {size}");
        }

        let (h, _server) = open_mock_cp1252_plp(vec![source.clone()]);
        let mut text = [0xcc; 101];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut text).0,
            SQL_SUCCESS_WITH_INFO
        );
        let text_len = text.iter().position(|&byte| byte == 0).unwrap();
        let consumed = source
            .iter()
            .scan(0, |out, &byte| {
                *out += if byte < 0x80 {
                    1
                } else {
                    2 + usize::from(byte == 0x80)
                };
                Some(*out)
            })
            .position(|out| out >= text_len)
            .unwrap()
            + 1;
        let mut binary = vec![0xcc; source.len()];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS, (source.len() - consumed) as SqlLen)
        );
        assert_eq!(&binary[..source.len() - consumed], &source[consumed..]);
    }

    /// One `SQLGetData` call: return code, indicator, the full output buffer
    /// including its guard byte, and the posted SQLSTATEs.
    type PlpTraceCall = (
        SqlReturn,
        SqlLen,
        Vec<u8>,
        Vec<crate::error::diag::SqlState>,
    );

    /// Every byte value, repeated `repeats` times and split across uneven PLP
    /// chunks. The mock server sends one 4 KB packet, so its values stay below
    /// that.
    fn every_byte_plp_chunks(repeats: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(256 * repeats).collect();
        let chunks = vec![
            bytes[..1].to_vec(),
            bytes[1..256].to_vec(),
            bytes[256..1801].to_vec(),
            bytes[1801..].to_vec(),
        ];
        (bytes, chunks)
    }

    /// Reads a PLP column through `steps`, repeating the last step until
    /// `SQL_NO_DATA` or `max_calls`. `wide_carry` is placed in the stream after
    /// the first call, as a `SQL_C_WCHAR` overflow would leave it. Calls whose
    /// index is in `null_calls` pass a NULL `TargetValuePtr`. Returns the
    /// trace and whether the stream opened verbatim.
    fn trace_narrow_plp(
        h: &TestHandles,
        steps: &[(SqlSmallInt, usize)],
        wide_carry: &[u16],
        null_calls: &[usize],
        max_calls: usize,
    ) -> (Vec<PlpTraceCall>, Option<bool>) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut trace = Vec::new();
        let mut verbatim = None;
        for call in 0..max_calls {
            let (target, size) = steps[call.min(steps.len() - 1)];
            let mut output = vec![0xcc; size + 1];
            let target_value = if null_calls.contains(&call) {
                std::ptr::null_mut()
            } else {
                output.as_mut_ptr().cast()
            };
            let mut indicator = -999;
            let rc = unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    target,
                    target_value,
                    SqlLen::try_from(size).unwrap(),
                    &mut indicator,
                )
            };
            let mut state = stmt.inner.lock().unwrap();
            let states = state.diag_records.iter().map(|d| d.sql_state).collect();
            if call == 0
                && let Some(stream) = state.active_plp.as_mut()
            {
                verbatim = Some(stream.narrow_verbatim);
                stream.pending_units.extend_from_slice(wide_carry);
            }
            drop(state);
            if target_value.is_null() {
                assert!(output.iter().all(|&byte| byte == 0xcc));
            }
            trace.push((rc, indicator, output, states));
            if rc == SQL_NO_DATA || rc == SQL_ERROR {
                break;
            }
        }
        (trace, verbatim)
    }

    /// Traces a cp1252 `varchar(max)` under a cp1252 client, on the conversion
    /// path when `transcode` is set and on the default path otherwise.
    fn trace_cp1252_plp(
        chunks: Vec<Vec<u8>>,
        steps: &[(SqlSmallInt, usize)],
        wide_carry: &[u16],
        null_calls: &[usize],
        max_calls: usize,
        transcode: bool,
    ) -> (Vec<PlpTraceCall>, Option<bool>) {
        let (h, _server) = open_mock_cp1252_plp(chunks);
        client_code_page(&h, 1252, true);
        FORCE_NARROW_TRANSCODE.with(|force| force.set(transcode));
        let result = trace_narrow_plp(&h, steps, wide_carry, null_calls, max_calls);
        FORCE_NARROW_TRANSCODE.with(|force| force.set(false));
        result
    }

    #[test]
    fn plp_cp1252_verbatim_matches_conversion_for_every_byte() {
        let (bytes, chunks) = every_byte_plp_chunks(14);
        for size in [1, 2, 3, 1024, 8192] {
            // A terminator-only buffer is a length probe that never advances.
            let max_calls = if size == 1 { 3 } else { bytes.len() + 2 };
            let steps = [(SQL_C_CHAR, size)];
            let (converted, converted_path) =
                trace_cp1252_plp(chunks.clone(), &steps, &[], &[], max_calls, true);
            let (verbatim, verbatim_path) =
                trace_cp1252_plp(chunks.clone(), &steps, &[], &[], max_calls, false);
            assert_eq!(converted_path, (size <= bytes.len()).then_some(false));
            assert_eq!(
                verbatim_path,
                (size <= bytes.len()).then_some(cfg!(windows))
            );
            assert_eq!(verbatim, converted, "buffer size {size}");
            assert_eq!(verbatim[0].1, bytes.len() as SqlLen);
            if size == 1 {
                continue;
            }
            assert_eq!(verbatim.last().unwrap().0, SQL_NO_DATA);
            let mut delivered = Vec::new();
            for (rc, indicator, output, _) in &verbatim[..verbatim.len() - 1] {
                let len = if *rc == SQL_SUCCESS {
                    usize::try_from(*indicator).unwrap()
                } else {
                    assert_eq!(*rc, SQL_SUCCESS_WITH_INFO);
                    assert_eq!(output[size], 0xcc);
                    size - 1
                };
                assert_eq!(output[len], 0);
                delivered.extend_from_slice(&output[..len]);
            }
            if cfg!(windows) {
                assert_eq!(delivered, bytes, "buffer size {size}");
            }
        }
    }

    #[test]
    fn plp_cp1252_verbatim_matches_conversion_for_probes_and_null_buffers() {
        let (_, chunks) = every_byte_plp_chunks(14);
        for (steps, null_calls) in [
            (
                &[(SQL_C_CHAR, 0), (SQL_C_CHAR, 0), (SQL_C_CHAR, 8192)][..],
                &[][..],
            ),
            (
                &[(SQL_C_CHAR, 0), (SQL_C_CHAR, 5), (SQL_C_CHAR, 8192)][..],
                &[0, 1][..],
            ),
            (
                &[(SQL_C_CHAR, 3), (SQL_C_CHAR, 1024), (SQL_C_CHAR, 8192)][..],
                &[1][..],
            ),
            (&[(SQL_C_CHAR, 8192)][..], &[0][..]),
        ] {
            let case = format!("steps {steps:?}, NULL calls {null_calls:?}");
            let (converted, converted_path) =
                trace_cp1252_plp(chunks.clone(), steps, &[], null_calls, 100, true);
            let (verbatim, verbatim_path) =
                trace_cp1252_plp(chunks.clone(), steps, &[], null_calls, 100, false);
            assert!(!converted_path.unwrap_or(false), "{case}");
            assert_eq!(
                verbatim_path,
                converted_path.map(|_| cfg!(windows)),
                "{case}"
            );
            assert_eq!(verbatim.last().unwrap().0, SQL_NO_DATA, "{case}");
            assert_eq!(verbatim, converted, "{case}");
        }
    }

    #[test]
    fn plp_cp1252_verbatim_matches_conversion_across_target_switches() {
        let (_, chunks) = every_byte_plp_chunks(14);
        for steps in [
            &[
                (SQL_C_WCHAR, 6),
                (SQL_C_CHAR, 5),
                (SQL_C_WCHAR, 7),
                (SQL_C_BINARY, 3),
                (SQL_C_CHAR, 4),
                (SQL_C_WCHAR, 8192),
            ][..],
            &[(SQL_C_CHAR, 3), (SQL_C_WCHAR, 4), (SQL_C_CHAR, 8192)][..],
            &[
                (SQL_C_CHAR, 8192),
                (SQL_C_WCHAR, 10),
                (SQL_C_CHAR, 2),
                (SQL_C_CHAR, 8192),
            ][..],
        ] {
            let (converted, _) = trace_cp1252_plp(chunks.clone(), steps, &[], &[], 100, true);
            let (verbatim, _) = trace_cp1252_plp(chunks.clone(), steps, &[], &[], 100, false);
            assert_eq!(verbatim.last().unwrap().0, SQL_NO_DATA, "steps {steps:?}");
            assert_eq!(verbatim, converted, "steps {steps:?}");
        }
    }

    #[test]
    fn plp_cp1252_verbatim_counts_text_carry_in_the_indicator() {
        let (bytes, chunks) = every_byte_plp_chunks(14);
        let carry = [0x00e9, 0x20ac, 0x0041];
        for steps in [
            &[
                (SQL_C_CHAR, 4),
                (SQL_C_CHAR, 3),
                (SQL_C_CHAR, 2),
                (SQL_C_CHAR, 8192),
            ][..],
            &[(SQL_C_CHAR, 4), (SQL_C_CHAR, 8192)][..],
            &[(SQL_C_CHAR, 4), (SQL_C_WCHAR, 4), (SQL_C_CHAR, 8192)][..],
        ] {
            let (converted, _) = trace_cp1252_plp(chunks.clone(), steps, &carry, &[], 100, true);
            let (verbatim, verbatim_path) =
                trace_cp1252_plp(chunks.clone(), steps, &carry, &[], 100, false);
            assert_eq!(verbatim_path, Some(cfg!(windows)));
            assert_eq!(verbatim.last().unwrap().0, SQL_NO_DATA, "steps {steps:?}");
            assert_eq!(verbatim, converted, "steps {steps:?}");
            // Three wire bytes delivered; six carried bytes precede the rest.
            if steps[1].0 == SQL_C_CHAR {
                assert_eq!(
                    verbatim[1].1,
                    (bytes.len() - 3 + 2 * carry.len()) as SqlLen,
                    "steps {steps:?}"
                );
            }
        }
    }

    /// Covers values beyond the mock server's packet, so an 8 KB buffer
    /// truncates, with the stream's verbatim flag set directly.
    #[cfg(windows)]
    #[test]
    fn plp_cp1252_verbatim_matches_conversion_for_long_and_unknown_lengths() {
        let (bytes, _) = every_byte_plp_chunks(40);
        for known in [false, true] {
            for size in [1, 2, 3, 8192] {
                let max_calls = if size == 1 { 3 } else { bytes.len() + 2 };
                let traces: Vec<_> = [false, true]
                    .into_iter()
                    .map(|verbatim| {
                        let h = TestHandles::with_env_dbc_stmt();
                        client_code_page(&h, 1252, true);
                        prefetched_text_stream(
                            &h,
                            PlpEncoding::SingleByteText,
                            Some(encoding_rs::WINDOWS_1252.into()),
                            bytes.clone(),
                            known.then_some(bytes.len() as u64),
                        );
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                        stmt.inner
                            .lock()
                            .unwrap()
                            .active_plp
                            .as_mut()
                            .unwrap()
                            .narrow_verbatim = verbatim;
                        trace_narrow_plp(&h, &[(SQL_C_CHAR, size)], &[], &[], max_calls).0
                    })
                    .collect();
                let first_indicator = if known {
                    bytes.len() as SqlLen
                } else {
                    SQL_NO_TOTAL
                };
                assert_eq!(traces[0][0].1, first_indicator);
                if size > 1 {
                    assert_eq!(traces[0].last().unwrap().0, SQL_NO_DATA);
                }
                assert_eq!(traces[1], traces[0], "known {known}, buffer size {size}");
            }
        }
    }

    /// Output is identical on both paths by design, so this observes the branch
    /// itself: the verbatim stream never builds a decoder or converted carry.
    #[test]
    fn plp_cp1252_verbatim_bypasses_the_narrow_decoder() {
        let (_, chunks) = every_byte_plp_chunks(14);
        for transcode in [true, false] {
            let (h, _server) = open_mock_cp1252_plp(chunks.clone());
            client_code_page(&h, 1252, false);
            FORCE_NARROW_TRANSCODE.with(|force| force.set(transcode));
            let mut output = [0xcc; 5];
            let (rc, _) = read_plp_test_chunk(&h, SQL_C_CHAR, &mut output);
            FORCE_NARROW_TRANSCODE.with(|force| force.set(false));
            assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            let stream = state.active_plp.as_ref().unwrap();
            let verbatim = cfg!(windows) && !transcode;
            assert_eq!(stream.narrow_verbatim, verbatim, "transcode {transcode}");
            assert_eq!(
                stream.narrow_decoder.is_some(),
                !verbatim,
                "transcode {transcode}"
            );
        }
    }

    #[test]
    fn plp_utf8_short_read_preserves_buffer_tail() {
        let (h, _server) = open_mock_utf8_plp(vec![vec![b'A', 0xc3], vec![0xa9]]);
        client_code_page(&h, 65001, false);
        let mut first = [0xcc; 2];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
            (SQL_SUCCESS_WITH_INFO, 3)
        );
        assert_eq!(first, [b'A', 0]);
        let mut last = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut last),
            (SQL_SUCCESS, 2)
        );
        assert_eq!(last, [0xc3, 0xa9, 0, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc]);
    }

    /// msodbcsql leaves the caller's buffer past the terminator untouched; pinned
    /// by the `Issue627CharGetDataIndicatorIncludesExpansion` e2e parity test.
    #[test]
    fn plp_cp1252_verbatim_leaves_bytes_after_the_terminator() {
        for capacity in [2, 3, 4, 8192] {
            let (h, _server) = open_mock_cp1252_plp(vec![vec![0x80]]);
            client_code_page(&h, 1252, false);
            let (trace, _) = trace_narrow_plp(&h, &[(SQL_C_CHAR, capacity)], &[], &[], 1);
            let mut expected = vec![0xcc; capacity + 1];
            expected[..2].copy_from_slice(&[0x80, 0]);
            let (rc, indicator, output, _) = &trace[0];
            if cfg!(windows) {
                assert_eq!((*rc, *indicator), (SQL_SUCCESS, 1), "capacity {capacity}");
                assert_eq!(output, &expected, "capacity {capacity}");
            } else {
                assert_eq!(output[capacity], 0xcc, "capacity {capacity}");
            }
        }
    }

    #[test]
    fn plp_narrow_verbatim_requires_the_client_code_page() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        for (collation, client, expected) in [
            ([0x09, 0x04, 0, 0, 0], 1252, cfg!(windows)), // en-US
            ([0x09, 0x04, 0xd0, 0, 0x34], 1252, cfg!(windows)), // SQL_Latin1_General_CP1_CI_AS
            ([0x09, 0x04, 0, 0, 0], 65001, false),
            ([0x09, 0x04, 0, 0, 0], 932, false),
            ([0x09, 0x04, 0, 0x04, 0], 1252, false), // UTF-8 collation
            ([0x01, 0, 0, 0, 0], 1252, false),       // unmapped LCID, decoded as 1252
            ([0x04, 0x08, 0, 0, 0], 936, false),
            ([0x11, 0x04, 0, 0, 0], 932, false),
            ([0x08, 0x04, 0, 0, 0], 1253, false),
            ([0x05, 0x04, 0, 0, 0], 1250, false),
        ] {
            let mut column = ColumnDefinition::new("value", SqlDataType::VarCharMax);
            column.collation = collation;
            let (h, _server) =
                open_mock_plp_column(column, ColumnValue::VarCharMax(vec![b"ABC".to_vec()]));
            client_code_page(&h, client, false);
            let (trace, verbatim) = trace_narrow_plp(&h, &[(SQL_C_CHAR, 2)], &[], &[], 1);
            assert_eq!(trace[0].0, SQL_SUCCESS_WITH_INFO);
            assert_eq!(trace[0].2, b"A\0\xcc");
            assert_eq!(
                verbatim,
                Some(expected),
                "collation {collation:x?}, client {client}"
            );
        }
    }

    /// The verbatim gate compares code pages; this pins that every collation
    /// whose code page is 1252 is also decoded as Windows-1252 today, so
    /// copying it verbatim cannot change its output.
    #[test]
    fn cp1252_collations_are_decoded_as_windows_1252() {
        let lcids = (0..=0x000F_FFFF_u32).map(|lcid| SqlCollation {
            info: lcid,
            ..SqlCollation::default()
        });
        let sort_ids = (0..=u8::MAX).map(|sort_id| SqlCollation {
            info: 0x0411,
            sort_id,
            ..SqlCollation::default()
        });
        let mut cp1252 = 0;
        for collation in lcids
            .chain(sort_ids)
            .filter(|collation| collation.code_page() == Some(1252))
        {
            cp1252 += 1;
            assert_eq!(
                EncodingType::LcidBased(collation).resolved_encoding(),
                Some(encoding_rs::WINDOWS_1252.into()),
                "collation {:#x}/{}",
                collation.info,
                collation.sort_id
            );
        }
        assert!(cp1252 > 20);
    }

    #[test]
    fn plp_null_target_survives_utf16_completion_after_output() {
        let (h, _server) = open_mock_plp(vec![vec![0x41, 0x42, 0xd83d, 0xde00, 0x43]]);
        let mut indicator = -999;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    std::ptr::null_mut(),
                    7,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(indicator, SQL_NO_TOTAL);
        let mut rest = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
            (SQL_SUCCESS, 1)
        );
        assert_eq!(&rest[..2], b"C\0");
    }

    #[test]
    fn plp_null_target_survives_narrow_completion_after_output() {
        let (h, _server) = open_mock_gbk_plp(vec![vec![b'A', 0xc4, 0xe3, b'B', b'C']]);
        let mut indicator = -999;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    std::ptr::null_mut(),
                    5,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(indicator, 6);
        let mut rest = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut rest),
            (SQL_SUCCESS, 2)
        );
        assert_eq!(&rest[..2], b"BC");
    }

    #[test]
    fn plp_null_target_survives_widening_refill() {
        let (h, _server) = open_mock_gbk_plp(vec![[0xc4, 0xe3].repeat(6)]);
        let mut indicator = -999;
        assert_eq!(
            unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_WCHAR,
                    std::ptr::null_mut(),
                    10,
                    &mut indicator,
                )
            },
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(indicator, SQL_NO_TOTAL);
        let mut rest = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut rest),
            (SQL_SUCCESS, 4)
        );
        assert_eq!(&rest[..6], &[0x60, 0x4f, 0x60, 0x4f, 0, 0]);
    }

    #[test]
    fn plp_consecutive_high_surrogates_bound_carry_and_preserve_binary_input() {
        let (h, _server) = open_mock_plp(vec![vec![0xd801; 512]]);
        let mut first = [0xcc; 2];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        assert_eq!(first, [0xef, 0]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            let stream = state.active_plp.as_ref().unwrap();
            assert_eq!(stream.pending_bytes, [0xbf, 0xbd]);
            assert!(stream.pending_high_surrogate.is_none());
            assert!(stream.pending_byte.is_none());
        }
        let mut binary = [0xcc; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS_WITH_INFO, 1022)
        );
        assert_eq!(binary, [0x01, 0xd8, 0x01, 0xd8]);
    }

    #[test]
    fn plp_replayed_high_surrogate_can_pair_on_the_next_text_read() {
        for chunks in [
            vec![vec![0xd800, 0xd83d, 0xde00, 0x41]],
            vec![vec![0xd800], vec![0xd83d], vec![0xde00, 0x41]],
        ] {
            let (h, _server) = open_mock_plp(chunks);
            let mut delivered = Vec::new();
            let mut finished = false;
            for _ in 0..16 {
                let mut output = [0xcc; 2];
                let (rc, _) = read_plp_test_chunk(&h, SQL_C_CHAR, &mut output);
                assert!(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO);
                delivered.extend(output.into_iter().take_while(|byte| *byte != 0));
                if rc == SQL_SUCCESS {
                    finished = true;
                    break;
                }
            }
            assert!(finished);
            assert_eq!(delivered, "\u{fffd}\u{1f600}A".as_bytes());
        }
    }

    #[test]
    fn plp_consecutive_utf8_leads_bound_carry_and_preserve_binary_input() {
        let (h, _server) = open_mock_utf8_plp(vec![vec![0xf0; 512]]);
        let mut first = [0xcc; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut first),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        assert_eq!(first, [0xfd, 0xff, 0, 0]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let state = stmt.inner.lock().unwrap();
            let stream = state.active_plp.as_ref().unwrap();
            assert!(stream.pending_units.is_empty());
            assert!(stream.narrow_decoder.is_none());
        }
        let mut binary = [0xcc; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS_WITH_INFO, 511)
        );
        assert_eq!(binary[0], 0xf0);
    }

    #[test]
    fn plp_replayed_utf8_lead_can_complete_on_the_next_text_read() {
        let (h, _server) =
            open_mock_utf8_plp(vec![vec![0xf0], vec![0xf0, 0x9f], vec![0x98, 0x80, b'A']]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut [0; 4]),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        let mut output = [0xcc; 10];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut output),
            (SQL_SUCCESS, 6)
        );
        assert_eq!(&output[..8], &[0x3d, 0xd8, 0, 0xde, b'A', 0, 0, 0]);
        assert_eq!(&output[8..], &[0xcc; 2]);
    }

    #[test]
    fn plp_gbk_widening_refills_remaining_output_capacity() {
        for chunks in [
            vec![vec![0xc4, 0xe3, 0xc4, 0xe3, 0xc4, 0xe3, 0xc4, 0xe3]],
            vec![
                vec![0xc4],
                vec![0xe3, 0xc4, 0xe3],
                vec![0xc4, 0xe3, 0xc4, 0xe3],
            ],
        ] {
            let (h, _server) = open_mock_gbk_plp(chunks);
            let mut output = [0xcc; 10];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_WCHAR, &mut output),
                (SQL_SUCCESS, 8)
            );
            assert_eq!(
                output,
                [0x60, 0x4f, 0x60, 0x4f, 0x60, 0x4f, 0x60, 0x4f, 0, 0]
            );
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_BINARY, &mut output),
                (SQL_NO_DATA, -999)
            );
        }
    }

    #[test]
    fn plp_gbk_completes_source_character_before_binary_switch() {
        for target in [SQL_C_CHAR, SQL_C_WCHAR] {
            for chunks in [
                vec![vec![b'A', 0xc4, 0xe3, b'B', b'C']],
                vec![vec![b'A', 0xc4], vec![0xe3], vec![b'B', b'C']],
            ] {
                let (h, _server) = open_mock_gbk_plp(chunks);
                let mut first = [0xcc; 7];
                let (length, indicator, expected): (_, _, &[u8]) = if target == SQL_C_CHAR {
                    (5, 6, b"A\xe4\xbd\xa0\0")
                } else {
                    (6, SQL_NO_TOTAL, &[b'A', 0, 0x60, 0x4f, 0, 0])
                };
                assert_eq!(
                    read_plp_test_chunk(&h, target, &mut first[..length]),
                    (SQL_SUCCESS_WITH_INFO, indicator)
                );
                assert_eq!(&first[..expected.len()], expected);
                let mut binary = [0xcc; 8];
                assert_eq!(
                    read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
                    (SQL_SUCCESS, 2)
                );
                assert_eq!(&binary[..2], b"BC");
                assert_eq!(
                    read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
                    (SQL_NO_DATA, -999)
                );
            }
        }
    }

    #[test]
    fn plp_binary_after_intervening_text_exhaustion_leaves_buffer_untouched() {
        let (h, _server) = open_mock_plp(vec![vec![0x20ac, 0x41, 0x20ac]]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 2]),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        let mut binary = [0xcc; 2];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS_WITH_INFO, 4)
        );
        assert_eq!(binary, [b'A', 0]);
        let mut text = [0xcc; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut text),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        assert_eq!(text, [0x82, 0xac, 0xe2, 0]);
        binary.fill(0xcc);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
            (SQL_SUCCESS, 0)
        );
        assert_eq!(binary, [0xcc; 2]);
    }

    #[test]
    fn plp_target_switch_delivers_text_carry_or_bypasses_it_for_binary() {
        for tail in ["", "ABCD"] {
            for target in [SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY, SQL_C_DEFAULT] {
                let (h, _server) =
                    open_mock_plp(vec![format!("\u{20ac}{tail}").encode_utf16().collect()]);
                let mut first = [0xcc; 2];
                assert_eq!(
                    read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
                    (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
                );
                assert_eq!(first, [0xe2, 0]);
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                assert_eq!(
                    stmt.inner
                        .lock()
                        .unwrap()
                        .active_plp
                        .as_ref()
                        .unwrap()
                        .pending_bytes,
                    [0x82, 0xac]
                );

                let mut output = [0xcc; 32];
                let (rc, indicator) = read_plp_test_chunk(&h, target, &mut output);
                assert_eq!(rc, SQL_SUCCESS, "target {target}, tail {tail:?}");
                let mut expected = if target == SQL_C_BINARY {
                    Vec::new()
                } else {
                    vec![0x82, 0xac]
                };
                if target == SQL_C_CHAR {
                    expected.extend_from_slice(tail.as_bytes());
                } else {
                    expected.extend(utf16le(tail));
                }
                assert_eq!(indicator, SqlLen::try_from(expected.len()).unwrap());
                if target != SQL_C_BINARY {
                    expected.push(0);
                    if target != SQL_C_CHAR {
                        expected.push(0);
                    }
                }
                assert_eq!(&output[..expected.len()], expected);
                if target == SQL_C_BINARY && tail.is_empty() {
                    assert_eq!(output, [0xcc; 32]);
                }
                assert_eq!(
                    read_plp_test_chunk(&h, target, &mut output),
                    (SQL_NO_DATA, -999)
                );
                let mut following: i32 = 0;
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            2,
                            SQL_C_SLONG,
                            (&mut following as *mut i32).cast(),
                            0,
                            std::ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(following, 42);
                assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_NO_DATA);
            }
        }
    }

    #[test]
    fn plp_utf8_target_switch_indicator_counts_wide_carry() {
        for tail in ["", "AB"] {
            let (h, _server) = open_mock_utf8_plp(vec![format!("\u{1f600}{tail}").into_bytes()]);
            let mut wide = [0xcc; 4];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_WCHAR, &mut wide),
                (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
            );
            assert_eq!(wide, [0x3d, 0xd8, 0, 0]);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert_eq!(
                stmt.inner
                    .lock()
                    .unwrap()
                    .active_plp
                    .as_ref()
                    .unwrap()
                    .pending_units,
                [0xde00]
            );

            let mut first = [0xcc; 2];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
                (SQL_SUCCESS_WITH_INFO, (2 + tail.len()) as SqlLen)
            );
            assert_eq!(first, [0, 0]);
            let mut rest = [0xcc; 8];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
                (SQL_SUCCESS, (1 + tail.len()) as SqlLen)
            );
            let mut expected = vec![0xde];
            expected.extend_from_slice(tail.as_bytes());
            expected.push(0);
            assert_eq!(&rest[..expected.len()], expected);
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
                (SQL_NO_DATA, -999)
            );
        }
    }

    #[test]
    fn plp_gbk_target_switch_probe_indicator_counts_wide_carry() {
        for null_target in [false, true] {
            // GB18030 encodes U+1F600 in four bytes; GBK's decoder accepts it.
            let (h, _server) = open_mock_gbk_plp(vec![vec![0x94, 0x39, 0xfc, 0x36, b'A', b'B']]);
            let mut wide = [0xcc; 4];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_WCHAR, &mut wide),
                (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
            );
            assert_eq!(wide, [0x3d, 0xd8, 0, 0]);
            for capacity in [0, 1] {
                let mut probe = [0xcc; 2];
                let mut indicator = -999;
                assert_eq!(
                    unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            if null_target {
                                std::ptr::null_mut()
                            } else {
                                probe.as_mut_ptr().cast()
                            },
                            capacity,
                            &mut indicator,
                        )
                    },
                    SQL_SUCCESS_WITH_INFO
                );
                assert_eq!(indicator, 4);
                assert_eq!(
                    probe,
                    if null_target || capacity == 0 {
                        [0xcc; 2]
                    } else {
                        [0, 0xcc]
                    }
                );
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                assert_eq!(
                    stmt.inner
                        .lock()
                        .unwrap()
                        .active_plp
                        .as_ref()
                        .unwrap()
                        .pending_units,
                    [0xde00]
                );
            }
            let mut rest = [0xcc; 8];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
                (SQL_SUCCESS, 4)
            );
            assert_eq!(&rest[..5], &[0, 0xde, b'A', b'B', 0]);
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
                (SQL_NO_DATA, -999)
            );
        }
    }

    #[test]
    fn plp_target_switch_drains_wide_carry_as_bytes_across_odd_sized_reads() {
        let (h, _server) = open_mock_plp(vec![vec![0x20ac]]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 2]).0,
            SQL_SUCCESS_WITH_INFO
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            // Reproduce widening overflow after the final wire chunk.
            let mut state = stmt.inner.lock().unwrap();
            let stream = state.active_plp.as_mut().unwrap();
            stream.pending_bytes.clear();
            stream.pending_units = vec![0x1234, 0xabcd];
        }
        let mut first = [0xcc; 2];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut first).0,
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(first, [0x34, 0]);
        let mut next = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut next),
            (SQL_SUCCESS, 3)
        );
        assert_eq!(&next[..5], &[0x12, 0xcd, 0xab, 0, 0]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut next),
            (SQL_NO_DATA, -999)
        );
    }

    #[test]
    fn plp_target_switch_to_binary_finishes_despite_wide_carry() {
        for size in [0, 8] {
            let (h, _server) = open_mock_plp(vec![vec![0x20ac]]);
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 2]).0,
                SQL_SUCCESS_WITH_INFO
            );
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let mut state = stmt.inner.lock().unwrap();
                let stream = state.active_plp.as_mut().unwrap();
                stream.pending_bytes.clear();
                stream.pending_units = vec![0x1234, 0xabcd];
            }
            let mut output = [0xcc; 8];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_BINARY, &mut output[..size]),
                (SQL_SUCCESS, 0)
            );
            assert_eq!(output, [0xcc; 8]);
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_WCHAR, &mut output),
                (SQL_NO_DATA, -999)
            );
        }
    }

    #[test]
    fn plp_target_switch_probe_keeps_carry_and_exact_fit_eventually_finishes() {
        let (h, _server) = open_mock_plp(vec![vec![0x20ac]]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 2]).0,
            SQL_SUCCESS_WITH_INFO
        );
        let mut probe = [0xcc; 2];
        for size in [0, 2, 0, 2] {
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_WCHAR, &mut probe[..size]),
                (SQL_SUCCESS_WITH_INFO, 0)
            );
        }
        let mut exact = [0xcc; 4];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut exact),
            (SQL_SUCCESS_WITH_INFO, 0)
        );
        assert_eq!(exact, [0x82, 0xac, 0, 0]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut exact),
            (SQL_SUCCESS, 0)
        );
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_WCHAR, &mut exact),
            (SQL_NO_DATA, -999)
        );
    }

    #[test]
    fn plp_small_converted_read_completes_a_split_surrogate_before_returning() {
        let (h, _server) = open_mock_plp(vec![vec![0xd83d], vec![0xde00], vec![0x41]]);
        let mut first = [0xcc; 2];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        assert_eq!(first, [0xf0, 0]);
        let mut rest = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut rest),
            (SQL_SUCCESS, 4)
        );
        assert_eq!(&rest[..5], &[0x9f, 0x98, 0x80, b'A', 0]);
    }

    #[test]
    fn plp_completes_source_surrogate_after_output_before_a_binary_switch() {
        for chunks in [
            vec![vec![0x41, 0xd83d, 0xde00, 0x42, 0x43]],
            vec![vec![0x41, 0xd83d], vec![0xde00], vec![0x42, 0x43]],
        ] {
            let (h, _server) = open_mock_plp(chunks);
            let mut first = [0xcc; 6];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut first),
                (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
            );
            assert_eq!(&first[..6], b"A\xf0\x9f\x98\x80\0");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            {
                let state = stmt.inner.lock().unwrap();
                let stream = state.active_plp.as_ref().unwrap();
                assert!(stream.pending_byte.is_none());
                assert!(stream.pending_high_surrogate.is_none());
            }
            let mut binary = [0xcc; 8];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_BINARY, &mut binary),
                (SQL_SUCCESS, 4)
            );
            assert_eq!(&binary[..4], &[b'B', 0, b'C', 0]);
        }
    }

    #[test]
    fn plp_character_completion_accumulates_the_final_indicator() {
        let (h, _server) = open_mock_plp(vec![vec![0x41, 0xd83d], vec![0xde00]]);
        let mut output = [0xcc; 8];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut output),
            (SQL_SUCCESS, 5)
        );
        assert_eq!(&output[..6], b"A\xf0\x9f\x98\x80\0");
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_BINARY, &mut output),
            (SQL_NO_DATA, -999)
        );
    }

    #[test]
    fn plp_character_completion_preserves_an_already_delivered_carry_prefix() {
        let (h, _server) = open_mock_plp(vec![vec![0x20ac, 0x41, 0xd83d], vec![0xde00]]);
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut [0; 2]),
            (SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL)
        );
        let mut output = [0xcc; 10];
        assert_eq!(
            read_plp_test_chunk(&h, SQL_C_CHAR, &mut output),
            (SQL_SUCCESS, 7)
        );
        assert_eq!(&output[..8], b"\x82\xacA\xf0\x9f\x98\x80\0");
    }

    #[test]
    fn narrow_decoder_detects_partial_characters_after_prior_output() {
        for (encoding, bytes) in [
            (encoding_rs::UTF_8, b"\xf0\x9f\x98\x80".as_slice()),
            (encoding_rs::GBK, b"\xc4\xe3".as_slice()),
            (encoding_rs::GBK, b"\x90\x30\x81\x30".as_slice()),
            (encoding_rs::BIG5, b"\xa7\x41".as_slice()),
            (encoding_rs::EUC_KR, b"\xb0\xa1".as_slice()),
            (encoding_rs::SHIFT_JIS, b"\x82\xa0".as_slice()),
        ] {
            for wide in [false, true] {
                let mut decoder =
                    ResolvedEncoding::from(encoding).new_decoder_without_bom_handling();
                let mut decoder_finalized = false;
                assert!(!narrow_decoder_has_partial_character(&decoder));
                let mut utf8 = Vec::new();
                let mut utf16 = Vec::new();
                let mut first = vec![b'A'];
                first.extend_from_slice(&bytes[..bytes.len() - 1]);
                if wide {
                    assert_eq!(
                        widen_into_pending(
                            &mut decoder,
                            &mut decoder_finalized,
                            &mut utf16,
                            &first,
                            false,
                            usize::MAX,
                        ),
                        1
                    );
                } else {
                    assert_eq!(
                        transcode_narrow_into_pending(
                            &mut decoder,
                            &mut decoder_finalized,
                            &mut utf8,
                            &first,
                            false,
                            usize::MAX
                        ),
                        1
                    );
                }
                assert!(narrow_decoder_has_partial_character(&decoder));
                let last = &bytes[bytes.len() - 1..];
                if wide {
                    widen_into_pending(
                        &mut decoder,
                        &mut decoder_finalized,
                        &mut utf16,
                        last,
                        false,
                        usize::MAX,
                    );
                } else {
                    transcode_narrow_into_pending(
                        &mut decoder,
                        &mut decoder_finalized,
                        &mut utf8,
                        last,
                        false,
                        usize::MAX,
                    );
                }
                assert!(!narrow_decoder_has_partial_character(&decoder));
            }
        }
    }
}
