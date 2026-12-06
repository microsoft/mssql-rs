// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SQLGetData implementation with incremental row materialization.

use tracing::{debug, error, trace};

use std::sync::MutexGuard;

use super::odbc_types::{
    SQL_C_BINARY, SQL_C_BIT, SQL_C_CHAR, SQL_C_DEFAULT, SQL_C_DOUBLE, SQL_C_FLOAT, SQL_C_GUID,
    SQL_C_SBIGINT, SQL_C_SLONG, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET, SQL_C_SSHORT,
    SQL_C_TYPE_DATE, SQL_C_TYPE_TIMESTAMP, SQL_C_UTINYINT, SQL_C_WCHAR, SQL_ERROR,
    SQL_INVALID_HANDLE, SQL_NO_DATA, SQL_NO_TOTAL, SQL_NULL_DATA, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SqlDateStruct, SqlGuid, SqlHandle, SqlLen, SqlPointer, SqlReturn,
    SqlSmallInt, SqlSsTime2Struct, SqlSsTimestampoffsetStruct, SqlTimestampStruct, SqlUSmallInt,
};
use super::sqlstate::*;
use crate::api::describe_col::odbc_sql_type;
use crate::api::exec_common::post_claim_error;
use crate::api::exec_common::{finish_cancelled_cursor, release_busy_if_row_exhausted};
use crate::api::fetch_scroll::{SlotWriter, element_stride, typed_plp_chunk_fits};
use crate::api::odbc_types::SqlWChar;
use crate::api::type_rules::{canonical_c_type, is_valid_c_type, resolve_default_c_type};
use crate::api::util::{
    DecodedUnit, StackDecoder, StackText, copy_cp1252_with_nul, copy_narrowed_utf16le_with_nul,
    copy_utf16_from_with_nul, copy_utf16le_with_nul, copy_with_nul, decode_with_nul, is_cp1252,
    is_high_surrogate, utf16_len, write_if_some,
};
use crate::error::{free_errors, post_sql_error};
use crate::handles::stmt::{ActivePlpStream, CapturedPlpWire, STMT_STATE_CURSOR_OPEN, StmtState};
use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};
use crate::handles::{HandleType, OdbcVersion, StmtHandle, handle_from_raw};
use mssql_tds::connection::tds_client::{ColumnRead, CursorPoll, PlpChunk};
use mssql_tds::core::TdsResult;
use mssql_tds::encoding_rs;

use crate::conversion::client_encoding::ClientEncoding;
#[cfg(windows)]
use crate::conversion::client_encoding::{ClientText, ENCODE_CHUNK_BYTES};
use crate::conversion::error::{ConvError, ConvOk};
use crate::conversion::fetch_convert::{
    TextOutput, convert_datetime_c, convert_float_c, convert_guid_c, convert_integer_c, date_parts,
    datetime2_parts, datetimeoffset_parts, extract_datetime_parts, format_datetime_parts,
    is_float_c_target, is_integer_c_target, is_typed_c_target, money_scaled, time_parts,
    write_datetime_parts,
};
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
#[inline]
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
    let target_type = match default_odbc_version {
        Some(version) => resolve_default_target(&stmt_state, col_index, version, buffer_length),
        None => target_type,
    };

    if stmt_state.has_json_columns
        && stmt_state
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
    stmt_state.retire_active_plp();

    // Enforce forward-only column access within a row.
    let last_col = stmt_state.current_row_last_col;
    if last_col > 0 {
        if col_index < last_col {
            post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            return SQL_ERROR;
        }
        if col_index == last_col {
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
    if stmt_state.captured_plp_wire.is_some() {
        stmt_state.captured_plp_wire = None;
    }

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
            row.unread(col_index - 1)
                .filter(|value| !matches!(value, ColumnValues::Null))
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
            && row.unread(col_index - 1).is_some_and(|value| unsafe {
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
        let direct_decimal = direct_buffered
            && target_type == SQL_C_CHAR
            && text_output.encoding.is_ascii_compatible()
            && row.unread(col_index - 1).is_some_and(|value| unsafe {
                // SAFETY: same SQLGetData buffer contract as the string path
                // above, with `value` borrowed from the non-aliasing row.
                try_write_complete_buffered_decimal(
                    value,
                    target_value_ptr,
                    buffer_length,
                    strlen_or_ind_ptr,
                )
            });
        if direct_decimal {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            row.consumed = row.consumed.max(col_index);
            stmt_state.last_variant_base = variant_base.map(|base| (col_index, base));
            stmt_state.current_row_last_col = col_index;
            stmt_state.partial_text_offset = None;
            return finish_get_data(stmt, statement_handle, stmt_state, col_index, SQL_SUCCESS);
        }
        let direct_scalar = row.unread(col_index - 1).is_some_and(|value| unsafe {
            // SAFETY: the fixed-size arms only write when `target_type`
            // names a C type the DM sized `target_value_ptr` for, and
            // `strlen_or_ind_ptr` is null or writable for one `SqlLen`.
            // `value` is borrowed from the non-aliasing buffered row.
            try_write_exact_buffered_scalar(value, target_type, target_value_ptr, strlen_or_ind_ptr)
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
                .unread(col_index - 1)
                .is_some_and(|value| !matches!(value, ColumnValues::Null));
        if typed_buffered {
            let variant_base = row.variant_bases.get(col_index - 1).copied().flatten();
            let converted = row.unread(col_index - 1).map(|value| unsafe {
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

        let captured = row.take_unread(col_index - 1);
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
        // is already paused at that boundary, so the prefix is inaccessible
        // from here on; its slots keep their storage for the next row.
        if let Some(row) = stmt_state.buffered_get_data_row.as_mut() {
            row.wire_deferred = true;
            row.next_row_parked = false;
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

pub(crate) fn is_utf16_ascii(bytes: &[u8]) -> bool {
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

/// Renders a buffered decimal or numeric into the application buffer through a
/// stack scratch array, avoiding the `String` the general path would allocate.
///
/// Returns `false` when the value is not decimal or does not fit, leaving the
/// application buffer untouched so the caller can fall back.
///
/// # Safety
/// - `target_value_ptr`, if non-null, must be writable for `buffer_length` bytes.
/// - `strlen_or_ind_ptr`, if non-null, must be writable for one `SqlLen`.
/// - Neither pointer may alias `value`.
#[inline(never)]
unsafe fn try_write_complete_buffered_decimal(
    value: &ColumnValues,
    target_value_ptr: SqlPointer,
    buffer_length: SqlLen,
    strlen_or_ind_ptr: *mut SqlLen,
) -> bool {
    let parts = match value {
        ColumnValues::Decimal(parts) | ColumnValues::Numeric(parts) => parts,
        _ => return false,
    };
    let mut formatted = [0_u8; DECIMAL_STR_LEN];
    let (prefix, rest) = split_sub_one_leading_zero(parts.format_into(&mut formatted).as_bytes());
    let Some(rendered_len) = prefix.len().checked_add(rest.len()) else {
        return false;
    };
    if (buffer_length as usize) <= rendered_len {
        return false;
    }
    // SAFETY: the caller guarantees `target_value_ptr` is null or writable for
    // `buffer_length` bytes and `strlen_or_ind_ptr` null or writable for one
    // `SqlLen`. `buffer_length > rendered_len` leaves room for the rendered
    // digits plus the terminator.
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(rendered_len).unwrap_or(SqlLen::MAX),
        );
        if !target_value_ptr.is_null() {
            let target = target_value_ptr.cast::<u8>();
            std::ptr::copy_nonoverlapping(prefix.as_ptr(), target, prefix.len());
            std::ptr::copy_nonoverlapping(rest.as_ptr(), target.add(prefix.len()), rest.len());
            target.add(rendered_len).write_unaligned(0);
        }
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
    stmt_state.retire_active_plp();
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
#[inline]
fn finish_get_data(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut stmt_state: MutexGuard<'_, StmtState>,
    col_index: usize,
    rc: SqlReturn,
) -> SqlReturn {
    if stmt_state.captured_plp_wire.is_some()
        && (stmt_state.current_row_last_col >= col_index
            || stmt_state
                .last_captured
                .as_ref()
                .is_none_or(|(column, _)| *column != col_index))
    {
        stmt_state.captured_plp_wire = None;
    }
    let ready = stmt_state.current_row_last_col == col_index
        && col_index == stmt_state.column_metadata.len()
        && stmt_state.active_plp.is_none();
    if !ready {
        drop(stmt_state);
        return rc;
    }
    let row = stmt_state.buffered_get_data_row.take();
    // When `SQLFetch` already peeked past this complete row and parked the
    // next row (`Ok(true)`), another peek here would be a no-op; keep the
    // full path whenever a parameter-array completion is pending or the row
    // was deferred/unpeeked.
    let skip_wire_peek = row
        .as_ref()
        .is_some_and(|r| r.next_row_parked && !r.wire_deferred)
        && stmt_state.deferred_array_update.is_none()
        && stmt_state.parameter_array.is_none();
    stmt_state.spare_get_data_row = row;
    if skip_wire_peek {
        drop(stmt_state);
        return rc;
    }
    finish_get_data_wire_peek(stmt, statement_handle, stmt_state, rc)
}

#[cold]
#[inline(never)]
fn finish_get_data_wire_peek(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut stmt_state: MutexGuard<'_, StmtState>,
    rc: SqlReturn,
) -> SqlReturn {
    // A buffered fetch deferred the set's completion; msodbcsql reads its DONE
    // once SQLGetData reaches the last column, unless an ERROR token follows
    // the row, which it leaves for the next fetch (measured on 18.6.2.1).
    let deferred_array_update = if stmt_state
        .deferred_array_update
        .as_ref()
        .is_some_and(|update| !update.has_failed_set())
    {
        stmt_state.deferred_array_update.take()
    } else {
        None
    };
    drop(stmt_state);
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

    let dbc = stmt.parent_dbc();
    let Ok(mut dbc_state) = dbc.inner.lock() else {
        return rc;
    };
    if !dbc_state.wire.owns_statement(statement_handle) {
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
    let Ok(outcome) = release_busy_if_row_exhausted(
        dbc,
        stmt,
        statement_handle,
        client,
        super::exec_common::RowDelivery::Read,
        |_| false,
    ) else {
        return SQL_ERROR;
    };
    if outcome.cancelled {
        SQL_ERROR
    } else if rc == SQL_SUCCESS && outcome.has_server_info {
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

    // Zero for a character or binary target, which the application sizes.
    let fixed_width = element_stride(target_type, 0);
    if fixed_width > 0 && (buffer_length.max(0) as usize) < fixed_width {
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

    // A zero-length SQL_C_BINARY read is a length probe rather than a data read;
    // mssql-python issues one per sql_variant column to expose the underlying
    // type to SQLColAttribute, and one per binary column on its Arrow fetch
    // path. It is kept separate from delivery because a zero-length read must
    // report the length without consuming the value.
    let binary_probe = target_type == SQL_C_BINARY && buffer_length == 0;
    let typed_target = is_typed_c_target(target_type);
    let deliverable_target = typed_target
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

    // SAFETY: as for the direct chunk above.
    if let Some(chunk) = unsafe {
        try_write_converted_captured_chunk(
            value,
            target_type,
            target_value_ptr,
            buf_elements,
            strlen_or_ind_ptr,
            offset,
            stmt_state.text_output,
        )
    } {
        let ConvertedChunk {
            truncated,
            consumed,
            remaining,
            loss,
        } = match chunk {
            Ok(chunk) => chunk,
            Err(diag) => return post_conversion_failure(stmt_state, diag),
        };
        let rc = if truncated {
            post_diag(stmt_state, WARN_STRING_TRUNCATION);
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_SUCCESS
        };
        if !matches!(loss, Ok(false)) && post_conversion_loss(stmt_state, loss) == SQL_ERROR {
            return SQL_ERROR;
        }
        if truncated && consumed < remaining {
            stmt_state.partial_text_offset = Some((col_index, offset + consumed));
            if let Some(wire) = stmt_state.captured_plp_wire.as_mut() {
                wire.text_target = Some(target_type);
            }
        } else {
            stmt_state.current_row_last_col = col_index;
            retain_completed_buffered_value(stmt_state, col_index);
            stmt_state.partial_text_offset = None;
        }
        return rc;
    }

    let hex_rendered = matches!(value, ColumnValues::Bytes(_));
    let mut short_text = StackText::new();
    let rendered;
    let as_text = match render_short_text(value, &mut short_text) {
        Some(text) => text,
        None => {
            rendered = match column_value_to_text(value) {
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
            rendered.as_str()
        }
    };
    // `value` borrow ends here — `as_text` lives in `short_text` or `rendered`.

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
        let remaining = utf16_len(as_text).saturating_sub(offset);
        let consumed = buf_elements.saturating_sub(1).min(remaining);
        let rc = write_utf16_text_result(
            stmt_state,
            as_text,
            offset,
            target_value_ptr as *mut SqlWChar,
            buf_elements,
            strlen_or_ind_ptr,
        );
        (rc, consumed, remaining)
    } else {
        let encoded = match stmt_state.text_output.encoding.encode(as_text) {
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
                .range_has_loss(as_text, offset, consumed)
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
        retain_completed_buffered_value(stmt_state, col_index);
        stmt_state.partial_text_offset = None;
    }
    rc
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

/// What one converted read delivered from its offset: whether it was
/// truncated, how many target units it delivered and how many followed the
/// offset, and whether code-page loss fell in what it delivered -- checked,
/// as the rendering path checks it, only for a truncated read that warns on
/// loss, and `Err` when that check failed after the data was delivered.
struct ConvertedChunk {
    truncated: bool,
    consumed: usize,
    remaining: usize,
    loss: Result<bool, ConvError>,
}

impl ConvertedChunk {
    fn lossless(truncated: bool, remaining: usize, buf_elements: usize) -> Self {
        Self {
            truncated,
            consumed: buf_elements.saturating_sub(1).min(remaining),
            remaining,
            loss: Ok(false),
        }
    }
}

#[cold]
#[inline(never)]
fn post_conversion_failure(
    stmt_state: &mut crate::handles::stmt::StmtState,
    diag: ConvError,
) -> SqlReturn {
    post_diag(stmt_state, diag.into());
    SQL_ERROR
}

/// Posts, after a truncated read's 01004, what its loss check found: the
/// loss warning, or the check's own failure, which fails the read.
#[cold]
#[inline(never)]
fn post_conversion_loss(
    stmt_state: &mut crate::handles::stmt::StmtState,
    loss: Result<bool, ConvError>,
) -> SqlReturn {
    match loss {
        Ok(true) => {
            post_diag(stmt_state, WARN_CODE_PAGE_CONVERSION_LOSS);
            SQL_SUCCESS_WITH_INFO
        }
        Ok(false) => SQL_SUCCESS_WITH_INFO,
        Err(diag) => post_conversion_failure(stmt_state, diag),
    }
}

/// Delivers one chunk of a captured string, binary or vector value that the
/// direct path declines -- ASCII UTF-16 narrowed to `SQL_C_CHAR`, code-page
/// text the client's code page already holds, text decoded or encoded into the
/// target's encoding, binary as hex, and a vector's text -- straight from the
/// captured value. Each leaves what the general path leaves by rendering the
/// whole value to a `String` and copying it from `offset`; `None` sends the
/// value down that path, and `Err` means a conversion failed before anything
/// was written.
///
/// Eligibility is checked on every chunk, because `direct_text_target` only
/// records that the direct path's own copy precondition held.
///
/// # Safety
/// Same contract as [`try_write_direct_captured_string_chunk`].
unsafe fn try_write_converted_captured_chunk(
    value: &ColumnValues,
    target_type: SqlSmallInt,
    target_value_ptr: SqlPointer,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
    offset: usize,
    text_output: TextOutput,
) -> Option<Result<ConvertedChunk, ConvError>> {
    let wide = match target_type {
        SQL_C_WCHAR => true,
        SQL_C_CHAR => false,
        _ => return None,
    };
    let chunk = match value {
        ColumnValues::Bytes(bytes) => {
            // Whole pairs per chunk keep every offset even.
            if (!wide && !text_output.encoding.is_ascii_compatible()) || !offset.is_multiple_of(2) {
                return None;
            }
            let buf_elements = hex_buffer_elements(buf_elements);
            let rest = &bytes[(offset / 2).min(bytes.len())..];
            // SAFETY: forwards the caller's contract; the rounded capacity is
            // no larger than the caller's.
            let truncated = unsafe {
                if wide {
                    copy_hex_with_nul(target_value_ptr.cast::<SqlWChar>(), buf_elements, rest)
                } else {
                    copy_hex_with_nul(target_value_ptr.cast::<u8>(), buf_elements, rest)
                }
            };
            ConvertedChunk::lossless(truncated, rest.len() * 2, buf_elements)
        }
        ColumnValues::Vector(vector) => {
            // ASCII text, which only an ASCII-compatible code page keeps as is.
            if !wide && !text_output.encoding.is_ascii_compatible() {
                return None;
            }
            // SAFETY: forwards the caller's contract.
            let (truncated, remaining) = unsafe {
                if wide {
                    copy_vector_text_with_nul(
                        target_value_ptr.cast::<SqlWChar>(),
                        buf_elements,
                        vector,
                        offset,
                    )
                } else {
                    copy_vector_text_with_nul(
                        target_value_ptr.cast::<u8>(),
                        buf_elements,
                        vector,
                        offset,
                    )
                }
            };
            ConvertedChunk::lossless(truncated, remaining, buf_elements)
        }
        ColumnValues::String(value) => {
            // SAFETY: forwards the caller's contract.
            let chunk = unsafe {
                write_converted_string(
                    value,
                    wide,
                    target_value_ptr,
                    buf_elements,
                    offset,
                    text_output,
                )
            }?;
            match chunk {
                Ok(chunk) => chunk,
                Err(error) => return Some(Err(error)),
            }
        }
        _ => return None,
    };
    let unit_bytes = if wide { size_of::<SqlWChar>() } else { 1 };
    // SAFETY: the caller guarantees `strlen_or_ind_ptr` is null or writable
    // for one `SqlLen`.
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(chunk.remaining.saturating_mul(unit_bytes)).unwrap_or(SqlLen::MAX),
        );
    }
    Some(Ok(chunk))
}

/// The string half of [`try_write_converted_captured_chunk`].
///
/// # Safety
/// Same contract as [`try_write_direct_captured_string_chunk`].
unsafe fn write_converted_string(
    value: &SqlString,
    wide: bool,
    target_value_ptr: SqlPointer,
    buf_elements: usize,
    offset: usize,
    text_output: TextOutput,
) -> Option<Result<ConvertedChunk, ConvError>> {
    let bytes = &value.bytes;
    let encoding = *value.encoding_type();
    let client = text_output.encoding;
    if wide {
        let dst = target_value_ptr.cast::<SqlWChar>();
        let (truncated, remaining) = match encoding {
            EncodingType::Utf8 => {
                let text = std::str::from_utf8(bytes).ok()?;
                let remaining = utf16_len(text).saturating_sub(offset);
                // SAFETY: forwards the caller's contract.
                let truncated =
                    unsafe { copy_utf16_from_with_nul(dst, buf_elements, text, offset) };
                (truncated, remaining)
            }
            EncodingType::Utf16 | EncodingType::LcidBased(_) => {
                // SAFETY: forwards the caller's contract.
                unsafe { decode_captured_window(dst, buf_elements, bytes, encoding, offset) }?
            }
            EncodingType::DelayedSet => return None,
        };
        return Some(Ok(ConvertedChunk::lossless(
            truncated,
            remaining,
            buf_elements,
        )));
    }
    let dst = target_value_ptr.cast::<u8>();
    if client.is_ascii_compatible()
        && matches!(encoding, EncodingType::Utf16)
        && is_utf16_ascii(bytes)
    {
        let rest = &bytes[offset.min(bytes.len() / 2) * 2..];
        // SAFETY: forwards the caller's contract; `rest` holds whole units.
        let truncated = unsafe { copy_narrowed_utf16le_with_nul(dst, buf_elements, rest) };
        return Some(Ok(ConvertedChunk::lossless(
            truncated,
            rest.len() / 2,
            buf_elements,
        )));
    }
    if matches!(encoding, EncodingType::LcidBased(_))
        && encoding
            .resolved_encoding()
            .is_some_and(|column| client.passes_through(column, bytes))
    {
        let rest = &bytes[offset.min(bytes.len())..];
        // SAFETY: forwards the caller's contract.
        let truncated = unsafe { copy_with_nul(dst, buf_elements, rest) };
        return Some(Ok(ConvertedChunk::lossless(
            truncated,
            rest.len(),
            buf_elements,
        )));
    }
    if client.is_utf8() && matches!(encoding, EncodingType::Utf16 | EncodingType::LcidBased(_)) {
        // SAFETY: forwards the caller's contract.
        let (truncated, remaining) =
            unsafe { decode_captured_window(dst, buf_elements, bytes, encoding, offset) }?;
        return Some(Ok(ConvertedChunk::lossless(
            truncated,
            remaining,
            buf_elements,
        )));
    }
    #[cfg(windows)]
    if !client.is_utf8() {
        let text = match encoding {
            EncodingType::Utf8 => ClientText::Str(std::str::from_utf8(bytes).ok()?),
            EncodingType::Utf16 | EncodingType::LcidBased(_) => {
                ClientText::Encoded(bytes, encoding.resolved_encoding()?)
            }
            EncodingType::DelayedSet => return None,
        };
        // SAFETY: forwards the caller's contract.
        return Some(unsafe {
            encode_captured_window(dst, buf_elements, text, text_output, offset)
        });
    }
    None
}

/// The client-code-page bytes of `text` from byte `offset` on, copied into a
/// buffer of `buf_elements` bytes as copying them out of the whole encoded
/// text would. A first pass through stack chunks measures the text; the
/// window then comes from the first chunk when the text is one chunk long,
/// and from encoding it again otherwise.
///
/// # Safety
/// `dst` is null or writable for `buf_elements` bytes, and does not overlap
/// the source.
#[cfg(windows)]
unsafe fn encode_captured_window(
    dst: *mut u8,
    buf_elements: usize,
    text: ClientText<'_>,
    text_output: TextOutput,
    offset: usize,
) -> Result<ConvertedChunk, ConvError> {
    let encoding = text_output.encoding;
    let mut first = [0_u8; ENCODE_CHUNK_BYTES];
    let (mut chunks, mut total) = (0_usize, 0_usize);
    let had_loss = encoding.encode_chunks(text, |bytes| {
        if chunks == 0 {
            first[..bytes.len()].copy_from_slice(bytes);
        }
        chunks += 1;
        total = total.saturating_add(bytes.len());
        Ok(())
    })?;
    let remaining = total.saturating_sub(offset);
    let payload = buf_elements.saturating_sub(1);
    let consumed = remaining.min(payload);
    let truncated = !dst.is_null()
        && if buf_elements == 0 {
            remaining != 0
        } else {
            remaining > payload
        };
    if !dst.is_null() && buf_elements > 0 {
        if chunks == 1 && consumed > 0 {
            // SAFETY: the window lies within the one chunk `first` holds, and
            // `consumed <= payload < buf_elements`.
            unsafe { std::ptr::copy_nonoverlapping(first.as_ptr().add(offset), dst, consumed) };
        } else if consumed > 0 {
            let end = offset + consumed;
            let mut position = 0_usize;
            encoding.reencode_chunks(text, |bytes| {
                let from = position.max(offset);
                let to = (position + bytes.len()).min(end);
                if from < to {
                    // SAFETY: `offset <= from < to <= offset + consumed`, inside
                    // the caller's buffer.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            bytes.as_ptr().add(from - position),
                            dst.add(from - offset),
                            to - from,
                        )
                    };
                }
                position += bytes.len();
                Ok(())
            })?;
        }
        // SAFETY: `consumed < buf_elements`.
        unsafe { dst.add(consumed).write(0) };
    }
    let loss = if had_loss && text_output.warn_on_loss && truncated {
        text_output.text_range_has_loss(text, offset, consumed)
    } else {
        Ok(false)
    };
    Ok(ConvertedChunk {
        truncated,
        consumed,
        remaining,
        loss,
    })
}

/// Decodes `bytes` and copies the units from `offset` on, as
/// [`decode_with_nul`] does; `None` when the encoding has no decoder.
///
/// # Safety
/// Same contract as [`decode_with_nul`].
unsafe fn decode_captured_window<T: DecodedUnit>(
    dst: *mut T,
    buf_elements: usize,
    bytes: &[u8],
    encoding: EncodingType,
    offset: usize,
) -> Option<(bool, usize)> {
    let mut decoder = StackDecoder::new(encoding.resolved_encoding()?)?;
    // SAFETY: forwards the caller's contract.
    let (remaining, truncated, malformed) =
        unsafe { decode_with_nul(dst, buf_elements, bytes, &mut decoder, offset) };
    if malformed && matches!(encoding, EncodingType::LcidBased(_)) {
        trace!("SQLGetData: malformed code-page data replaced with U+FFFD");
    }
    Some((truncated, remaining))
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
    stmt_state.keep_captured_storage(col_index, value);
}

fn resume_row_to_column(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    column_number: usize,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();
    let target = column_number - 1; // 0-based

    let seed = {
        // validate row is positioned before resuming
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLGetData: stmt mutex poisoned while preparing row resume");
            return SQL_ERROR;
        };
        if !stmt_state.row_positioned {
            // Unreachable today — the `!row_positioned` check in the caller
            // fires first — but return a diagnostic rather than a bare
            // SQL_ERROR so a future guard reorder can't yield an empty
            // SQLGetDiagRec.
            post_sql_error(
                &mut stmt_state,
                SQLSTATE_24000,
                0,
                "Statement is not positioned on a row",
            );
            return SQL_ERROR;
        }
        stmt_state
            .column_seeds
            .get_mut(target)
            .and_then(Option::take)
    };
    let mut writer = SlotWriter::new(seed);

    let Ok(mut dbc_state) = dbc.inner.lock() else {
        error!("SQLGetData: dbc mutex poisoned while resuming row");
        return SQL_ERROR;
    };

    let owner = WireOwner::Statement(statement_handle);
    let cursor_poll = match dbc_state
        .wire
        .parked_client_mut(owner, ClaimPolicy::IdleOrOwn)
    {
        Ok(client) => client.try_read_row_column_into(target, &mut writer),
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

            let result = dbc
                .runtime
                .block_on(client.read_row_column_into(target, &mut writer));

            if !dbc.return_lease(client, LeaseReturn::KeepReservation) {
                return SQL_ERROR;
            }
            result
        }
    };

    apply_cursor_result(stmt, statement_handle, column_number, cursor_result, writer)
}

/// Applies one TDS cursor result to the statement's `SQLGetData` state.
///
/// Materialized values are captured for conversion, PLP values leave the
/// transport stream active, and terminal/error states update diagnostics and
/// row-exhaustion bookkeeping. A seed the read did not use goes back for the
/// column's next read.
fn apply_cursor_result(
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    column_number: usize,
    cursor_result: TdsResult<ColumnRead>,
    mut writer: SlotWriter,
) -> SqlReturn {
    match cursor_result {
        Ok(ColumnRead::Written) => {
            let Some((value, variant_base)) = writer.take_written() else {
                let error = mssql_tds::error::Error::ProtocolError(format!(
                    "Decoder produced no value for non-null column {}",
                    column_number - 1
                ));
                return apply_cursor_result(
                    stmt,
                    statement_handle,
                    column_number,
                    Err(error),
                    writer,
                );
            };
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
        Ok(ColumnRead::PlpStreaming { .. }) => {
            // Target is a PLP column: leave last_captured empty so the caller
            // switches to chunked streaming via stream_active_plp_chunk.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = None;
                stmt_state.row_exhausted = false;
                if let Some(seed) = writer.into_seed() {
                    stmt_state.keep_column_seed(column_number - 1, seed);
                }
                return SQL_SUCCESS;
            }
            SQL_ERROR
        }
        Ok(ColumnRead::AlreadyConsumed) => {
            // Forward-only violation. The caller's own last-column guard should
            // catch this first; treat any residual case as no-data.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.last_captured = None;
                post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            }
            SQL_ERROR
        }
        Ok(ColumnRead::RowEnded) => {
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
                stmt_state
                    .open_plp_stream(col_index, encoding, narrow_encoding)
                    .narrow_verbatim = narrow_verbatim;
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

    // The first binary read, or a switch from a text conversion with carry,
    // may find no wire bytes. Stage those reads so an empty result leaves the
    // caller's buffer untouched.
    let staged_binary_read =
        target_type == SQL_C_BINARY && (starting_new_stream || carried_bytes > 0);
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
    let read_ahead =
        max_read > 0 && !target_value_ptr.is_null() && !staged_binary_read && wire_shaped_output;
    // A direct read zeroes its whole window first, so a final short read would
    // leave zeros after the terminator. msodbcsql's same-code-page copy leaves
    // those bytes untouched, so verbatim narrow text is staged and copied with
    // its terminator only. It keeps read-ahead: its bytes are still the output.
    let direct_wire_output = read_ahead && !(narrow_verbatim && target_type == SQL_C_CHAR);
    let mut inline_payload = [0_u8; 256];
    // A read too large for the stack borrows the statement's scratch, handed
    // back once the read has been converted.
    let leased_read = !typed_target && !direct_wire_output && max_read > inline_payload.len();
    let mut locked_state = None;
    let stmt_state = match retained_stmt_state.as_mut() {
        Some(state) => state,
        None => match stmt.inner.lock() {
            Ok(state) => locked_state.insert(state),
            Err(_) => {
                error!("SQLGetData: stmt mutex poisoned while reading prefetched PLP bytes");
                return SQL_ERROR;
            }
        },
    };
    let mut heap_payload = if typed_target {
        std::mem::take(&mut progress.typed_scratch)
    } else if leased_read {
        std::mem::take(&mut stmt_state.plp_read_scratch)
    } else {
        Vec::new()
    };
    let payload = if typed_target {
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
            inline_payload.as_mut_slice()
        } else {
            heap_payload.as_mut_slice()
        }
    } else if direct_wire_output {
        // The application owns this writable buffer for the duration of the ODBC
        // call. Initialize it before forming a byte slice because ODBC output
        // buffers may contain uninitialized storage; `max_read` reserves the
        // required terminator bytes.
        //
        // SAFETY: `direct_wire_output` required a non-null `target_value_ptr`,
        // which the DM guarantees is writable for `buffer_length` bytes, and
        // `max_read <= buffer_length - terminator_bytes`. The zeroing above
        // initializes every byte the slice exposes, and the slice is the only
        // live reference to that range for its lifetime.
        unsafe {
            std::ptr::write_bytes(target_value_ptr.cast::<u8>(), 0, max_read);
            std::slice::from_raw_parts_mut(target_value_ptr.cast::<u8>(), max_read)
        }
    } else if max_read <= inline_payload.len() {
        &mut inline_payload[..max_read]
    } else {
        heap_payload.resize(max_read, 0);
        heap_payload.as_mut_slice()
    };
    let (prefetch_error, prefetched_read) = match stmt_state.active_plp.as_mut() {
        Some(stream) => (
            stream.take_prefetch_error(),
            stream.read_prefetched_wire(payload),
        ),
        None => (None, None),
    };
    drop(locked_state);

    let read_result = if let Some(error) = prefetch_error {
        Err(error)
    } else if let Some((read, reached_end, known_total, total_read)) = prefetched_read
        && (reached_end || read == payload.len())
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
        let buffered = prefetched_read.map_or(0, |(read, ..)| read);
        match read_plp_wire(stmt, statement_handle, &mut payload[buffered..], read_ahead) {
            Ok(Ok(chunk)) => Ok(PlpChunk {
                read: buffered + chunk.read,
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
        state.retire_active_plp();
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
                encode_scratch,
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
                    encode_scratch,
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
        let bytes = &payload[..read];
        unsafe {
            if target_type == SQL_C_WCHAR {
                copy_hex_with_nul(
                    target_value_ptr as *mut SqlWChar,
                    buffer_length as usize / std::mem::size_of::<SqlWChar>(),
                    bytes,
                );
            } else if text_output.encoding.is_ascii_compatible() {
                // Such a client encodes the ASCII hex digits as themselves.
                copy_hex_with_nul(target_value_ptr as *mut u8, buffer_length as usize, bytes);
            } else {
                let hex = bytes_to_hex(bytes);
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
        // Binary delivery is a straight byte copy with no terminator, whatever
        // the column's encoding. The first chunk uses temporary storage so an
        // empty value leaves the caller's buffer untouched; subsequent chunks
        // are read directly into that buffer.
        debug_assert!(
            direct_wire_output || (staged_binary_read && !target_value_ptr.is_null()) || read == 0,
            "binary chunk read {read} bytes without a caller buffer to put them in"
        );
        unsafe {
            if !direct_wire_output && !target_value_ptr.is_null() {
                std::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    target_value_ptr.cast::<u8>(),
                    read,
                );
            }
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
                encode_scratch,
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
                    encode_scratch,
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

    let first_read_byte = payload.first().copied();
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
    if leased_read {
        stmt_state.return_plp_read_scratch(heap_payload);
    }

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
            let Some(byte) = first_read_byte else {
                error!("SQLGetData: narrow character completion has no source byte");
                return SQL_ERROR;
            };
            source_prefix[0] = byte;
            source_prefix_len = 1;
            stream.discard_narrow_decoder();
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
        stmt_state.retire_active_plp();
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
    payload: &mut [u8],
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
        Ok(client) => client.try_read_active_plp_chunk(payload),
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
                let chunk = client.read_active_plp_chunk(payload).await?;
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
                        stmt_state.plp_prefetch_scratch = stream.set_prefetched_wire(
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
    scratch: &mut Vec<u8>,
    start: usize,
    encoding: ClientEncoding,
    payload_capacity: usize,
) -> Result<(), DiagMsg> {
    let text = std::str::from_utf8(&pending[start..]).map_err(|_| ERR_INVALID_CHARACTER_VALUE)?;
    if encoding.is_utf8() || (encoding.is_ascii_compatible() && text.is_ascii()) {
        return Ok(());
    }
    if encode_client_text(encoding, text, scratch)? {
        let mut offset = start;
        for ch in text.chars() {
            let (length, lossy) = encoding.measure_char(ch)?;
            let end = offset.saturating_add(length);
            if lossy {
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
    if start == 0 {
        // The text's own buffer becomes the scratch, or the retained source.
        std::mem::swap(pending, scratch);
        *source = (pending.len() > payload_capacity).then(|| (std::mem::take(scratch), 0));
    } else {
        pending.truncate(start);
        pending.extend_from_slice(scratch);
    }
    Ok(())
}

/// Replaces `out` with what [`ClientEncoding::encode`] makes of `text`, and
/// returns whether a character took the code page's default.
fn encode_client_text(
    encoding: ClientEncoding,
    text: &str,
    out: &mut Vec<u8>,
) -> Result<bool, ConvError> {
    #[cfg(windows)]
    {
        out.clear();
        // Enough unless a character takes more bytes here than in UTF-8.
        out.try_reserve(text.len())
            .map_err(|_| ConvError::Internal)?;
        encoding.encode_chunks(ClientText::Str(text), |bytes| {
            out.extend_from_slice(bytes);
            Ok(())
        })
    }
    #[cfg(not(windows))]
    {
        let encoded = encoding.encode(text)?;
        *out = encoded.bytes.into_owned();
        Ok(encoded.had_loss)
    }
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
    stream.release_narrow_source();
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
    decode_utf16le_chunk(
        new_bytes,
        reached_end,
        pending_byte,
        pending_high_surrogate,
        |ch| pending_utf8.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
    );
    out_bytes.min(pending_utf8.len())
}

/// Transcodes a chunk of UTF-16LE PLP wire bytes to UTF-8, carrying split
/// input as [`decode_utf16le_chunk`] does.
#[cfg(test)]
pub(crate) fn utf16le_chunk_to_utf8(
    new_bytes: &[u8],
    reached_end: bool,
    pending_byte: &mut Option<u8>,
    pending_high_surrogate: &mut Option<u16>,
) -> String {
    let mut out = String::with_capacity(new_bytes.len() / 2 + 1);
    decode_utf16le_chunk(
        new_bytes,
        reached_end,
        pending_byte,
        pending_high_surrogate,
        |ch| out.push(ch),
    );
    out
}

/// Decodes a chunk of UTF-16LE PLP wire bytes, handing each character to
/// `emit`. A trailing odd byte (half a code unit) and an unpaired high
/// surrogate are carried in `pending_byte` / `pending_high_surrogate` so that
/// neither a split code unit nor a split surrogate pair corrupts the output.
/// Any other unpaired surrogate is U+FFFD, and at end-of-stream so is a
/// carried half: a trailing high surrogate, then a trailing odd byte.
pub(crate) fn decode_utf16le_chunk(
    new_bytes: &[u8],
    reached_end: bool,
    pending_byte: &mut Option<u8>,
    pending_high_surrogate: &mut Option<u16>,
    mut emit: impl FnMut(char),
) {
    let mut high = pending_high_surrogate.take();
    let mut decode = |unit: u16| {
        if let Some(lead) = high.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar =
                    0x10000 + ((u32::from(lead) - 0xd800) << 10) + u32::from(unit) - 0xdc00;
                emit(char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER));
                return;
            }
            emit(char::REPLACEMENT_CHARACTER);
        }
        if is_high_surrogate(unit) {
            high = Some(unit);
        } else {
            emit(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    };
    let mut bytes = new_bytes;
    if let Some(low) = pending_byte.take() {
        match bytes.split_first() {
            Some((&byte, rest)) => {
                decode(u16::from_le_bytes([low, byte]));
                bytes = rest;
            }
            None => *pending_byte = Some(low),
        }
    }
    let (pairs, odd) = bytes.as_chunks::<2>();
    for pair in pairs {
        decode(u16::from_le_bytes(*pair));
    }
    if let [byte] = odd {
        *pending_byte = Some(*byte);
    }
    if let Some(lead) = high {
        if reached_end {
            emit(char::REPLACEMENT_CHARACTER);
        } else {
            *pending_high_surrogate = Some(lead);
        }
    }
    if reached_end && pending_byte.take().is_some() {
        emit(char::REPLACEMENT_CHARACTER);
    }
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

/// [`write_string_result`] for `text` as UTF-16 from its `skip`-th code unit,
/// encoded straight into the application buffer.
fn write_utf16_text_result(
    stmt_state: &mut crate::handles::stmt::StmtState,
    text: &str,
    skip: usize,
    target_value_ptr: *mut SqlWChar,
    buf_elements: usize,
    strlen_or_ind_ptr: *mut SqlLen,
) -> SqlReturn {
    let byte_len = utf16_len(text).saturating_sub(skip).saturating_mul(2);
    unsafe {
        write_if_some(
            strlen_or_ind_ptr,
            SqlLen::try_from(byte_len).unwrap_or(SqlLen::MAX),
        )
    };
    let truncated = unsafe { copy_utf16_from_with_nul(target_value_ptr, buf_elements, text, skip) };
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
    retain_completed_buffered_value(stmt_state, col_index);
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

/// Formats a SQL Server `money` / `smallmoney` value (an integer scaled by
/// 10^4) as a fixed 4-decimal string, without the precision loss of an
/// intermediate `f64`.
fn money_scaled_to_string(scaled: i64) -> String {
    let mut text = String::new();
    // Writing into a `String` cannot fail.
    let _ = write_money_scaled(&mut text, scaled);
    text
}

/// The text [`money_scaled_to_string`] produces, written into `out`.
fn write_money_scaled(out: &mut impl std::fmt::Write, scaled: i64) -> std::fmt::Result {
    let abs = scaled.unsigned_abs();
    write!(
        out,
        "{}{}.{:04}",
        if scaled < 0 { "-" } else { "" },
        abs / 10_000,
        abs % 10_000
    )
}

/// Formats a SQL Server `vector` as a JSON-style array of its float elements.
fn format_vector(v: &mssql_tds::datatypes::sql_vector::SqlVector) -> String {
    let mut text = String::new();
    // Writing into a `String` cannot fail.
    let _ = write_vector_text(&mut text, v);
    text
}

/// The text [`format_vector`] produces, written into `out`.
fn write_vector_text(
    out: &mut impl std::fmt::Write,
    v: &mssql_tds::datatypes::sql_vector::SqlVector,
) -> std::fmt::Result {
    use mssql_tds::datatypes::sql_vector::VectorData;
    let floats = match &v.data {
        VectorData::Float32(xs) | VectorData::Float16(xs) => xs,
    };
    out.write_char('[')?;
    for (i, f) in floats.iter().enumerate() {
        if i > 0 {
            out.write_char(',')?;
        }
        write!(out, "{f}")?;
    }
    out.write_char(']')
}

/// A [`std::fmt::Write`] sink for ASCII text that counts the characters
/// written to it and stores those from `skip` up to `end` in `dst`, when
/// `dst` is not null.
struct TextWindow<T> {
    dst: *mut T,
    skip: usize,
    end: usize,
    len: usize,
}

impl<T: From<u8>> std::fmt::Write for TextWindow<T> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        debug_assert!(s.is_ascii());
        let start = self.len;
        self.len = start.saturating_add(s.len());
        let (from, to) = (start.max(self.skip), self.len.min(self.end));
        if from < to && !self.dst.is_null() {
            for (index, &byte) in s.as_bytes()[from - start..to - start].iter().enumerate() {
                // SAFETY: `skip <= from + index < to <= end`, and whoever built
                // the window made `dst` writable for `end - skip` elements.
                unsafe {
                    self.dst
                        .add(from - self.skip + index)
                        .write_unaligned(T::from(byte));
                }
            }
        }
        Ok(())
    }
}

/// [`copy_with_nul`] over the [`format_vector`] text of `vector` from its
/// `skip`-th character, rendered straight into `dst` as `u8` or UTF-16 units
/// instead of through a `String`. Returns whether the window was truncated
/// and how many characters followed `skip`.
///
/// `f32`'s `Display` writes only ASCII, so each character of the text is one
/// UTF-16 unit, and one byte in UTF-8 and in every ASCII-compatible client
/// code page.
///
/// # Safety
/// `dst`, if non-null, must be writable for `buf_len` `T`s.
pub(crate) unsafe fn copy_vector_text_with_nul<T: Copy + Default + From<u8>>(
    dst: *mut T,
    buf_len: usize,
    vector: &mssql_tds::datatypes::sql_vector::SqlVector,
    skip: usize,
) -> (bool, usize) {
    let payload = buf_len.saturating_sub(1);
    let mut window = TextWindow {
        dst,
        skip,
        end: skip.saturating_add(payload),
        len: 0,
    };
    // Writing into a `TextWindow` cannot fail.
    let _ = write_vector_text(&mut window, vector);
    let remaining = window.len.saturating_sub(skip);
    if dst.is_null() {
        return (false, remaining);
    }
    if buf_len == 0 {
        return (remaining != 0, remaining);
    }
    let copied = remaining.min(payload);
    // SAFETY: `copied <= payload < buf_len`; application buffers need not be
    // aligned.
    unsafe { dst.add(copied).write_unaligned(T::default()) };
    (copied < remaining, remaining)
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

/// Drops the leading zero from a value whose magnitude is below one.
///
/// msodbcsql renders these as `.5000` / `-.0001`, not `0.5000` / `-0.0001`, and
/// applications that compare the rendered text see the difference. It strips
/// unconditionally, so an exact zero renders `.0000` too.
///
/// Decimal and money reach that result through separate code, which is why both
/// were verified rather than one assumed to follow the other:
/// - `sqlccnvt.cpp` `numerictostring` — the digit loop breaks on
///   `number.data[0] == 0 && i <= 0`, so it stops once the scale is satisfied
///   and never emits an integer-part digit for a sub-one value.
/// - `sqlccnvt.cpp` `BigintToChar`, called with `scale = 4` for money — loops
///   while `value != 0 || cch <= scale` and emits the separator at
///   `cch == scale`, arriving at the same shape.
///
/// `Real` and `Float` are deliberately **not** stripped. Float rendering goes
/// through `DoubleToChar`, which has an explicit "put in leading zero before
/// decimal point" branch, so msodbcsql really does render `0.5` for `FLOAT` and
/// `.5000` for `DECIMAL`. The asymmetry is the parity-correct answer, not an
/// oversight — removing it to make the two consistent would create a divergence.
///
/// Applied here rather than in `mssql-tds`'s formatters because this is the ODBC
/// parity contract, not a general property of number formatting.
fn strip_sub_one_leading_zero(s: String) -> String {
    if let Some(rest) = s.strip_prefix("0.") {
        format!(".{rest}")
    } else if let Some(rest) = s.strip_prefix("-0.") {
        format!("-.{rest}")
    } else {
        s
    }
}

/// [`strip_sub_one_leading_zero`] over rendered bytes, as the prefix to write
/// before the rest, so a caller rendering into a stack buffer stays
/// allocation-free.
pub(crate) fn split_sub_one_leading_zero(rendered: &[u8]) -> (&'static [u8], &[u8]) {
    if let Some(rest) = rendered.strip_prefix(b"0.") {
        (b".", rest)
    } else if let Some(rest) = rendered.strip_prefix(b"-0.") {
        (b"-.", rest)
    } else {
        (b"", rendered)
    }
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
pub(crate) fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let pair = hex_pair(*b);
        // ASCII hex digits are valid UTF-8.
        out.push(char::from(pair[0]));
        out.push(char::from(pair[1]));
    }
    out
}

/// [`copy_with_nul`] over the [`bytes_to_hex`] text of `bytes`, written
/// straight into `dst` as `u8` or UTF-16 units instead of through a `String`.
///
/// # Safety
/// - `dst`, if non-null, must be writable for `buf_len` `T`s.
/// - `dst` and `bytes` must not overlap.
pub(crate) unsafe fn copy_hex_with_nul<T: Copy + Default + From<u8>>(
    dst: *mut T,
    buf_len: usize,
    bytes: &[u8],
) -> bool {
    if dst.is_null() {
        return false;
    }
    let chars = bytes.len().saturating_mul(2);
    if buf_len == 0 {
        return chars != 0;
    }
    let copy_len = chars.min(buf_len - 1);
    for (index, digit) in bytes
        .iter()
        .flat_map(|&byte| hex_pair(byte))
        .take(copy_len)
        .enumerate()
    {
        // SAFETY: `index < copy_len <= buf_len - 1` and `dst` is writable for
        // `buf_len` units; application buffers need not be aligned.
        unsafe { dst.add(index).write_unaligned(T::from(digit)) };
    }
    // SAFETY: as above; the terminator lands within the buffer even when the
    // text was truncated.
    unsafe { dst.add(copy_len).write_unaligned(T::default()) };
    copy_len < chars
}

/// [`column_value_to_text`] for the column types whose text is short ASCII,
/// written into `out` instead of a new `String`. A bound or `SQLGetData`
/// character read of such a column then converts every row without touching
/// the heap.
///
/// `None` for every other type, for a temporal value with no text rendering,
/// and for text longer than `out` holds; [`column_value_to_text`] then renders
/// the same text or reports the error.
pub(crate) fn render_short_text<'a>(v: &ColumnValues, out: &'a mut StackText) -> Option<&'a str> {
    use std::fmt::Write as _;
    let written = match v {
        ColumnValues::TinyInt(x) => write!(out, "{x}"),
        ColumnValues::SmallInt(x) => write!(out, "{x}"),
        ColumnValues::Int(x) => write!(out, "{x}"),
        ColumnValues::BigInt(x) => write!(out, "{x}"),
        ColumnValues::Real(x) => write!(out, "{x}"),
        ColumnValues::Float(x) => write!(out, "{x}"),
        ColumnValues::Bit(x) => out.write_str(if *x { "1" } else { "0" }),
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => out
            .write_str(d.format_into(&mut [0; DECIMAL_STR_LEN]))
            .map(|()| out.strip_sub_one_leading_zero()),
        ColumnValues::Money(m) => write_money_scaled(out, money_scaled(m.lsb_part, m.msb_part))
            .map(|()| out.strip_sub_one_leading_zero()),
        ColumnValues::SmallMoney(m) => {
            write_money_scaled(out, i64::from(m.int_val)).map(|()| out.strip_sub_one_leading_zero())
        }
        ColumnValues::Uuid(u) => out.write_str(
            u.hyphenated()
                .encode_upper(&mut uuid::Uuid::encode_buffer()),
        ),
        ColumnValues::Date(_)
        | ColumnValues::Time(_)
        | ColumnValues::DateTime(_)
        | ColumnValues::DateTime2(_)
        | ColumnValues::DateTimeOffset(_)
        | ColumnValues::SmallDateTime(_) => {
            write_datetime_parts(out, &extract_datetime_parts(v).ok()?)
        }
        _ => return None,
    };
    written.ok()?;
    Some(out.as_str())
}

pub(crate) fn column_value_to_text(v: &ColumnValues) -> Result<String, TextError> {
    match v {
        ColumnValues::TinyInt(x) => Ok(x.to_string()),
        ColumnValues::SmallInt(x) => Ok(x.to_string()),
        ColumnValues::Int(x) => Ok(x.to_string()),
        ColumnValues::BigInt(x) => Ok(x.to_string()),
        ColumnValues::Real(x) => Ok(x.to_string()),
        ColumnValues::Float(x) => Ok(x.to_string()),
        ColumnValues::Bit(x) => Ok(if *x { "1".into() } else { "0".into() }),
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => {
            Ok(strip_sub_one_leading_zero(d.to_decimal_string()))
        }
        ColumnValues::Money(m) => Ok(strip_sub_one_leading_zero(money_scaled_to_string(
            money_scaled(m.lsb_part, m.msb_part),
        ))),
        ColumnValues::SmallMoney(m) => Ok(strip_sub_one_leading_zero(money_scaled_to_string(
            i64::from(m.int_val),
        ))),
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
    use crate::api::odbc_types::{SQL_C_SLONG, SQL_C_TYPE_TIMESTAMP, SqlSsTime2Struct};
    use crate::api::odbc_types::{SQL_NO_DATA, SQL_NTS, SQL_NULL_HANDLE};
    use crate::handles::DbcHandle;
    use crate::handles::stmt::BufferedGetDataRow;
    use crate::test_support::TestHandles;
    use crate::test_support::assert_last_diag;
    use mssql_tds::connection::tds_client::CursorColumn;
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
        let read = |output: &mut [u8; 8], length: &mut SqlLen| unsafe {
            crate::api::exports::SQLGetData(
                h.stmt,
                1,
                SQL_C_CHAR,
                output.as_mut_ptr().cast(),
                8,
                length,
            )
        };
        let mut output = [0xcc; 8];
        let mut length = -99;
        assert_eq!(
            with_failure(Call::Encode, 0, || read(&mut output, &mut length)),
            SQL_ERROR
        );
        assert_eq!(output, [0xcc; 8]);
        assert_eq!(length, -99);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_last_diag(
            &stmt.inner.lock().unwrap().diag_records,
            ERR_INTERNAL_CONVERSION,
        );
        assert_eq!(read(&mut output, &mut length), SQL_SUCCESS);
        assert_eq!(&output[..3], b"\x82\xa0\0");
        assert_eq!(length, 2);
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    /// The loss check runs after a truncated read has delivered its window,
    /// as the whole-value conversion runs it: a failure there reports the
    /// truncation and then the failure, and leaves the read to be repeated.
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
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let read = || {
            let mut output = [0xcc; 4];
            let mut length = -99;
            let rc = unsafe {
                crate::api::exports::SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_CHAR,
                    output.as_mut_ptr().cast(),
                    2,
                    &mut length,
                )
            };
            let states: Vec<_> = stmt
                .inner
                .lock()
                .unwrap()
                .diag_records
                .iter()
                .map(|record| record.sql_state)
                .collect();
            (rc, states, length, output)
        };
        assert_eq!(
            with_failure(Call::Encode, 1, read),
            (
                SQL_ERROR,
                vec![WARN_STRING_TRUNCATION.state, ERR_INTERNAL_CONVERSION.state],
                2,
                [b'?', 0, 0xcc, 0xcc]
            )
        );
        assert_eq!(
            read(),
            (
                SQL_SUCCESS_WITH_INFO,
                vec![
                    WARN_STRING_TRUNCATION.state,
                    WARN_CODE_PAGE_CONVERSION_LOSS.state
                ],
                2,
                [b'?', 0, 0xcc, 0xcc]
            )
        );
        assert_eq!(read(), (SQL_SUCCESS, vec![], 1, [b'?', 0, 0xcc, 0xcc]));
        assert_eq!(read().0, SQL_NO_DATA);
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

    /// Chunk boundaries anywhere in UTF-16LE input -- inside a code unit or
    /// between surrogates -- transcode as decoding the whole input at once
    /// does, with a dangling final byte as one more U+FFFD.
    #[test]
    fn utf16_transcode_matches_lossy_decoding_at_every_split() {
        let cases: [&[u16]; 6] = [
            &[0x41, 0xd83d, 0xde00, 0x42],
            &[0xd83d, 0xd83d, 0xde00],
            &[0xde00, 0x41, 0xd83d],
            &[0xd83d, 0x41, 0xdbff, 0xdfff],
            &[0x3042, 0xdc00, 0xd800, 0xd800],
            &[0xd800],
        ];
        for units in cases {
            let mut wire: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
            let mut expected = String::from_utf16_lossy(units);
            for odd in [false, true] {
                if odd {
                    wire.push(0x41);
                    expected.push(char::REPLACEMENT_CHARACTER);
                }
                for first in 0..=wire.len() {
                    for second in first..=wire.len() {
                        let (mut byte, mut high, mut pending) = (None, None, Vec::new());
                        for (chunk, last) in [
                            (&wire[..first], false),
                            (&wire[first..second], false),
                            (&wire[second..], true),
                        ] {
                            transcode_utf16le_into_pending(
                                chunk,
                                last,
                                &mut byte,
                                &mut high,
                                &mut pending,
                                usize::MAX,
                            );
                        }
                        assert_eq!(
                            String::from_utf8(pending).unwrap(),
                            expected,
                            "{units:x?}, odd {odd}, split {first}/{second}"
                        );
                        assert!(byte.is_none() && high.is_none());
                    }
                }
            }
        }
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

    /// `render_short_text` is the allocation-free form of `column_value_to_text`
    /// for the types it serves: it must produce the same text, and decline only
    /// text with no rendering or too long for its buffer.
    #[test]
    fn short_text_renders_what_column_value_to_text_renders() {
        use crate::api::util::STACK_TEXT_CAPACITY;
        use crate::test_support::short_text_sample_values;
        use mssql_tds::datatypes::sql_string::SqlString;

        let values = short_text_sample_values();
        let mut declined = Vec::new();
        for value in &values {
            let expected = column_value_to_text(value).ok();
            match render_short_text(value, &mut StackText::new()) {
                Some(text) => assert_eq!(Some(text), expected.as_deref(), "{value:?}"),
                None => {
                    assert!(
                        expected
                            .as_ref()
                            .is_none_or(|text| text.len() > STACK_TEXT_CAPACITY),
                        "{value:?} declined {expected:?}"
                    );
                    declined.push(value);
                }
            }
        }
        // f64::MAX, f64::MIN_POSITIVE, 5e-324, and the time past midnight.
        assert_eq!(declined.len(), 4, "{declined:?}");

        for value in [
            ColumnValues::Null,
            ColumnValues::Bytes(vec![1]),
            ColumnValues::String(SqlString::from_utf8_string("1".into())),
        ] {
            assert_eq!(render_short_text(&value, &mut StackText::new()), None);
        }
    }

    /// Seeds a statement as positioned on a row with `value` already captured
    /// for column 1, which is the state `SQLGetData` sees after the row decoder
    /// has resumed to that column.
    fn stmt_with_captured(h: &TestHandles, value: ColumnValues) {
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut s = stmt_handle.inner.lock().unwrap();
        s.set_state(STMT_STATE_CURSOR_OPEN);
        s.column_metadata = int_columns(2);
        s.row_positioned = true;
        s.last_captured = Some((1, value));
        s.captured_narrow_copy = None;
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
        let mut scratch = Vec::new();
        for start in [0, 2] {
            let mut pending = b"OK".to_vec();
            pending.extend_from_slice("あ".as_bytes());
            encode_plp_pending_with_loss(
                &mut pending,
                &mut loss_ranges,
                &mut source,
                &mut scratch,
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
                &mut scratch,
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
            &mut scratch,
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

    /// A non-string value read as text is rendered into a stack buffer again on
    /// every call, so a chunked read must resume at the right unit of the same
    /// text, narrow or wide, from a captured or a buffered row.
    #[test]
    fn get_data_resumes_rendered_text_in_narrow_and_wide_chunks() {
        use mssql_tds::datatypes::column_values::{
            SqlDateTime2, SqlDateTimeOffset, SqlMoney, SqlTime,
        };
        // SELECT CAST('2023-01-01 12:34:56.1234567 +05:30' AS datetimeoffset(7))
        let utc_ticks = (7 * 3600 + 4 * 60 + 56) * 10_000_000 + 1_234_567;
        let cases = [
            (
                ColumnValues::DateTimeOffset(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 738_520,
                        time: SqlTime {
                            time_nanoseconds: utc_ticks,
                            scale: 7,
                        },
                    },
                    offset: 330,
                }),
                "2023-01-01 12:34:56.1234567 +05:30",
            ),
            (
                ColumnValues::Money(SqlMoney {
                    lsb_part: -1,
                    msb_part: -1,
                }),
                "-.0001",
            ),
            (ColumnValues::Float(1e-7), "0.0000001"),
        ];
        for (value, text) in &cases {
            for (target, unit) in [(SQL_C_CHAR, 1), (SQL_C_WCHAR, 2)] {
                for columns in [0, 2] {
                    for capacity in [2, 5, text.len() + 1, text.len() + 2] {
                        let h = TestHandles::with_env_dbc_stmt();
                        if columns > 0 {
                            let mut values = vec![ColumnValues::Null; columns];
                            values[0] = value.clone();
                            stmt_with_buffered_values(&h, values);
                        } else {
                            stmt_with_captured(&h, value.clone());
                        }
                        let mut delivered = String::new();
                        loop {
                            let mut output = vec![0xAA_u8; (capacity + 1) * unit];
                            let mut indicator = -99;
                            let rc = unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    target,
                                    output.as_mut_ptr().cast(),
                                    (capacity * unit) as SqlLen,
                                    &mut indicator,
                                )
                            };
                            let remaining = text.len() - delivered.len();
                            let consumed = remaining.min(capacity - 1);
                            assert_eq!(indicator, (remaining * unit) as SqlLen, "{text} {target}");
                            let (chunk, rest) = output.split_at(consumed * unit);
                            let chunk = if unit == 2 {
                                let units: Vec<u16> = chunk
                                    .as_chunks::<2>()
                                    .0
                                    .iter()
                                    .map(|pair| u16::from_le_bytes(*pair))
                                    .collect();
                                String::from_utf16(&units).unwrap()
                            } else {
                                String::from_utf8(chunk.to_vec()).unwrap()
                            };
                            delivered.push_str(&chunk);
                            assert!(rest[..unit].iter().all(|byte| *byte == 0));
                            assert!(rest[unit..].iter().all(|byte| *byte == 0xAA));
                            if consumed == remaining {
                                assert_eq!(rc, SQL_SUCCESS);
                                break;
                            }
                            assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
                        }
                        assert_eq!(delivered, *text, "{target} into {capacity}");
                        let mut output = [0xAA_u8; 4];
                        assert_eq!(
                            unsafe {
                                sql_get_data(
                                    h.stmt,
                                    1,
                                    target,
                                    output.as_mut_ptr().cast(),
                                    4,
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

    /// What one `SQLGetData` call left: its return code, the SQLSTATEs it
    /// posted in order, the indicator, and the whole buffer, sentinel tail
    /// included.
    type GetDataCall = (SqlReturn, Vec<[u8; 5]>, SqlLen, Vec<u8>);

    /// The `SQLGetData` calls that read `output` -- the value's full text in the
    /// target encoding, `unit` bytes per element -- in chunks of
    /// `buffer_elements`, written from the ODBC contract: each call reports
    /// what remains, delivers what fits before a NUL, and a delivered column
    /// answers `SQL_NO_DATA`. Hex keeps whole pairs per chunk. A truncated
    /// call that delivers bytes of a `lossy` range -- a character the client
    /// code page took its default character for -- also warns of the loss.
    fn expected_get_data_calls(
        output: &[u8],
        unit: usize,
        buffer_elements: usize,
        whole_pairs: bool,
        lossy: &[std::ops::Range<usize>],
    ) -> Vec<GetDataCall> {
        let len = output.len() / unit;
        let elements = if whole_pairs && buffer_elements > 0 {
            (buffer_elements - 1) / 2 * 2 + 1
        } else {
            buffer_elements
        };
        let payload = elements.saturating_sub(1);
        let untouched = vec![0xAA_u8; buffer_elements * unit + 4];
        let mut calls = Vec::new();
        let mut offset = 0;
        loop {
            let remaining = len - offset;
            let consumed = payload.min(remaining);
            let truncated = if elements == 0 {
                remaining != 0
            } else {
                remaining > payload
            };
            let mut buffer = untouched.clone();
            if elements > 0 {
                buffer[..consumed * unit]
                    .copy_from_slice(&output[offset * unit..(offset + consumed) * unit]);
                buffer[consumed * unit..(consumed + 1) * unit].fill(0);
            }
            let indicator = (remaining * unit) as SqlLen;
            if !truncated {
                calls.push((SQL_SUCCESS, vec![], indicator, buffer));
                calls.push((SQL_NO_DATA, vec![], -99, untouched));
                return calls;
            }
            let (start, end) = (offset * unit, (offset + consumed) * unit);
            let mut states = vec![WARN_STRING_TRUNCATION.state];
            if consumed > 0
                && lossy
                    .iter()
                    .any(|range| range.start < end && range.end > start)
            {
                states.push(WARN_CODE_PAGE_CONVERSION_LOSS.state);
            }
            calls.push((SQL_SUCCESS_WITH_INFO, states, indicator, buffer));
            if consumed == 0 {
                return calls;
            }
            offset += consumed;
        }
    }

    /// Makes `count` calls reading column 1 as `target` into a sentinel-filled
    /// buffer of `buffer_elements` elements.
    fn get_data_calls(
        h: &TestHandles,
        target: SqlSmallInt,
        buffer_elements: usize,
        count: usize,
    ) -> Vec<GetDataCall> {
        let unit = if target == SQL_C_WCHAR { 2 } else { 1 };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        (0..count)
            .map(|_| {
                let mut buffer = vec![0xAA_u8; buffer_elements * unit + 4];
                let mut indicator: SqlLen = -99;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        target,
                        buffer.as_mut_ptr().cast(),
                        (buffer_elements * unit) as SqlLen,
                        &mut indicator,
                    )
                };
                let states = stmt
                    .inner
                    .lock()
                    .unwrap()
                    .diag_records
                    .iter()
                    .map(|record| record.sql_state)
                    .collect();
                (rc, states, indicator, buffer)
            })
            .collect()
    }

    /// The byte ranges, in `client`'s encoding of `text`, of the characters
    /// that take the code page's default character when encoded on their own.
    fn lossy_ranges(
        client: ClientEncoding,
        text: &str,
        output: &[u8],
    ) -> Vec<std::ops::Range<usize>> {
        let mut ranges = Vec::new();
        let mut start = 0;
        let mut scalar = [0; 4];
        for ch in text.chars() {
            let encoded = client.encode(ch.encode_utf8(&mut scalar)).unwrap();
            assert_eq!(
                output.get(start..start + encoded.bytes.len()),
                Some(encoded.bytes.as_ref()),
                "{ch:?} encodes on its own as within {text:?}"
            );
            if encoded.had_loss {
                ranges.push(start..start + encoded.bytes.len());
            }
            start += encoded.bytes.len();
        }
        assert_eq!(start, output.len());
        ranges
    }

    /// Strings and binary read as characters, from a captured value or a
    /// buffered row, chunk by chunk at every buffer size: each call must leave
    /// what the ODBC contract leaves for the whole value's text -- decoded the
    /// way `SqlString::decode` decodes it, then encoded for the client as a
    /// whole -- however the driver converts it.
    #[test]
    fn get_data_reads_strings_and_binary_in_chunks_as_whole_value_text() {
        use crate::test_support::collation_encoding;

        let cyrillic = b"\xCF\xF0\xE8\xE2\xE5\xF2 ".repeat(100);
        let mut odd_utf16 = utf16le("AB");
        odd_utf16.push(0x43);
        let values = [
            ColumnValues::String(SqlString::new(
                utf16le("Plain ASCII text"),
                EncodingType::Utf16,
            )),
            ColumnValues::String(SqlString::new(
                utf16le(&"Gr\u{fc}\u{df}e \u{2713} \u{1F600} ".repeat(40)),
                EncodingType::Utf16,
            )),
            ColumnValues::String(SqlString::new(odd_utf16, EncodingType::Utf16)),
            ColumnValues::String(SqlString::new(
                b"Caf\xE9 \xD1and\xFA \x80".to_vec(),
                collation_encoding(0x0409, 0),
            )),
            ColumnValues::String(SqlString::new(cyrillic, collation_encoding(0x0419, 0))),
            // Two DBCS pairs, a half-width katakana and a dangling lead byte.
            ColumnValues::String(SqlString::new(
                b"\x82\xA0\x82\xA2\xB1 \x82".to_vec(),
                collation_encoding(0x0411, 0),
            )),
            // SQL sort ID 30 selects OEM code page 437.
            ColumnValues::String(SqlString::new(
                b"\x80\x81\xE1 \xFE".to_vec(),
                collation_encoding(0x0409, 30),
            )),
            ColumnValues::String(SqlString::new(
                "Gr\u{fc}\u{df}e \u{2713} \u{1F600}".as_bytes().to_vec(),
                EncodingType::Utf8,
            )),
            ColumnValues::Bytes(vec![0x00, 0x1F, 0xA0, 0xFF, 0x7E, 0x80, 0x09]),
            // A surrogate pair across the first chunk boundary of the encoder
            // for an ANSI client code page, from text in hand and decoded.
            ColumnValues::String(SqlString::new(
                format!("{}\u{1F600}b", "a".repeat(255)).into_bytes(),
                EncodingType::Utf8,
            )),
            ColumnValues::String(SqlString::new(
                utf16le(&format!("{}\u{1F600}b", "a".repeat(255))),
                EncodingType::Utf16,
            )),
            ColumnValues::String(SqlString::new(
                utf16le(&"\u{3042}\u{3044}\u{3046}\u{3048}\u{304a}".repeat(60)),
                EncodingType::Utf16,
            )),
        ];
        for value in &values {
            for code_page in [65001, 1252, 1251, 932] {
                let client = ClientEncoding::for_code_page(code_page).unwrap();
                let text = match value {
                    ColumnValues::String(s) => SqlString::decode(&s.bytes, *s.encoding_type()),
                    ColumnValues::Bytes(b) => b.iter().map(|byte| format!("{byte:02X}")).collect(),
                    _ => unreachable!(),
                };
                for (target, unit, warn) in [
                    (SQL_C_CHAR, 1, false),
                    (SQL_C_CHAR, 1, true),
                    (SQL_C_WCHAR, 2, false),
                ] {
                    if warn && code_page == 65001 {
                        continue;
                    }
                    let output: Vec<u8> = if target == SQL_C_WCHAR {
                        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
                    } else {
                        client.encode(&text).unwrap().bytes.into_owned()
                    };
                    let lossy = if warn && matches!(value, ColumnValues::String(_)) {
                        lossy_ranges(client, &text, &output)
                    } else {
                        Vec::new()
                    };
                    for buffer_elements in [0, 1, 2, 3, 4, 5, 8, 13, 64, 300, 4096] {
                        let expected = expected_get_data_calls(
                            &output,
                            unit,
                            buffer_elements,
                            matches!(value, ColumnValues::Bytes(_)),
                            &lossy,
                        );
                        for columns in [0, 2, 8] {
                            let h = TestHandles::with_env_dbc_stmt();
                            client_code_page(&h, code_page, warn);
                            if columns > 0 {
                                let mut row = vec![ColumnValues::Int(0); columns];
                                row[0] = value.clone();
                                stmt_with_buffered_values(&h, row);
                            } else {
                                stmt_with_captured(&h, value.clone());
                            }
                            let actual =
                                get_data_calls(&h, target, buffer_elements, expected.len());
                            assert_eq!(
                                actual, expected,
                                "{value:?} as {target} into {buffer_elements} on {code_page}, warn {warn}, {columns} columns"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The character reads that once rendered a `String` per value must now
    /// stay off the heap, captured or buffered.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn get_data_text_reads_do_not_allocate() {
        use crate::test_support::{collation_encoding, count_allocations};

        let cases = [
            (
                65001,
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(
                    utf16le("Gr\u{fc}\u{df}e"),
                    EncodingType::Utf16,
                )),
            ),
            (
                1252,
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(utf16le("Plain"), EncodingType::Utf16)),
            ),
            (
                1252,
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(
                    b"Caf\xE9".to_vec(),
                    collation_encoding(0x0409, 0),
                )),
            ),
            (
                65001,
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(
                    b"\xCF\xF0\xE8".to_vec(),
                    collation_encoding(0x0419, 0),
                )),
            ),
            (
                1252,
                SQL_C_WCHAR,
                ColumnValues::String(SqlString::new(
                    b"\x82\xA0\x82\xA2".to_vec(),
                    collation_encoding(0x0411, 0),
                )),
            ),
            (
                1252,
                SQL_C_WCHAR,
                ColumnValues::String(SqlString::new(
                    "Gr\u{fc}\u{df}e".as_bytes().to_vec(),
                    EncodingType::Utf8,
                )),
            ),
            (1252, SQL_C_CHAR, ColumnValues::Bytes(vec![0xAB; 32])),
            (1252, SQL_C_WCHAR, ColumnValues::Bytes(vec![0xAB; 32])),
        ];
        // Builds the code page's round-trip set, a one-time cost, before counting.
        assert!(ClientEncoding::for_code_page(1252).unwrap().passes_through(
            collation_encoding(0x0409, 0).resolved_encoding().unwrap(),
            b"\xE9"
        ));
        for (code_page, target, value) in &cases {
            for columns in [0, 2] {
                let h = TestHandles::with_env_dbc_stmt();
                client_code_page(&h, *code_page, false);
                if columns > 0 {
                    let mut row = vec![ColumnValues::Int(0); columns];
                    row[0] = value.clone();
                    stmt_with_buffered_values(&h, row);
                } else {
                    stmt_with_captured(&h, value.clone());
                }
                let mut buffer = [0_u8; 256];
                let mut indicator: SqlLen = 0;
                let (rc, allocations) = count_allocations(|| unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        *target,
                        buffer.as_mut_ptr().cast(),
                        256,
                        &mut indicator,
                    )
                });
                assert_eq!(rc, SQL_SUCCESS, "{value:?} as {target}");
                assert_eq!(allocations, 0, "{value:?} as {target}, {columns} columns");
            }
        }
    }

    /// Text read as `SQL_C_CHAR` for an ANSI client code page it is not
    /// already in is encoded through stack chunks, so it stays off the heap
    /// too, however many chunks the value takes.
    #[cfg(windows)]
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn get_data_cross_code_page_reads_do_not_allocate() {
        use crate::test_support::{collation_encoding, count_allocations};

        let mixed = "Gr\u{fc}\u{df}e \u{2713} \u{1F600} ".repeat(40);
        let cases = [
            (
                1252,
                ColumnValues::String(SqlString::new(utf16le(&mixed), EncodingType::Utf16)),
            ),
            (
                1252,
                ColumnValues::String(SqlString::new(
                    mixed.as_bytes().to_vec(),
                    EncodingType::Utf8,
                )),
            ),
            (
                1251,
                ColumnValues::String(SqlString::new(
                    b"Caf\xE9".to_vec(),
                    collation_encoding(0x0409, 0),
                )),
            ),
            (
                932,
                ColumnValues::String(SqlString::new(
                    b"\xCF\xF0\xE8\xE2\xE5\xF2 ".repeat(100),
                    collation_encoding(0x0419, 0),
                )),
            ),
        ];
        for (code_page, value) in &cases {
            let ColumnValues::String(string) = value else {
                unreachable!()
            };
            let text = SqlString::decode(&string.bytes, *string.encoding_type());
            let whole = ClientEncoding::for_code_page(*code_page)
                .unwrap()
                .encode(&text)
                .unwrap();
            for warn in [false, true] {
                for columns in [0, 2] {
                    let h = TestHandles::with_env_dbc_stmt();
                    client_code_page(&h, *code_page, warn);
                    if columns > 0 {
                        let mut row = vec![ColumnValues::Int(0); columns];
                        row[0] = value.clone();
                        stmt_with_buffered_values(&h, row);
                    } else {
                        stmt_with_captured(&h, value.clone());
                    }
                    let mut buffer = vec![0xAA_u8; 4096];
                    let mut indicator: SqlLen = 0;
                    let (rc, allocations) = count_allocations(|| unsafe {
                        sql_get_data(
                            h.stmt,
                            1,
                            SQL_C_CHAR,
                            buffer.as_mut_ptr().cast(),
                            4096,
                            &mut indicator,
                        )
                    });
                    let context = format!("{value:?} on {code_page}, {columns} columns");
                    assert_eq!(rc, SQL_SUCCESS, "{context}");
                    assert_eq!(allocations, 0, "{context}");
                    assert_eq!(indicator, whole.bytes.len() as SqlLen, "{context}");
                    assert_eq!(
                        &buffer[..whole.bytes.len()],
                        whole.bytes.as_ref(),
                        "{context}"
                    );
                    assert_eq!(buffer[whole.bytes.len()], 0, "{context}");
                }
            }
        }
    }

    /// The text of a vector with these elements, independently of the
    /// driver: each element's `f32` `Display` form, comma-separated inside
    /// brackets.
    fn vector_text(elements: &[f32]) -> String {
        let elements: Vec<String> = elements.iter().map(f32::to_string).collect();
        format!("[{}]", elements.join(","))
    }

    /// Vectors read as characters, from a captured value or a buffered row,
    /// chunk by chunk at every buffer size: each call must leave what the ODBC
    /// contract leaves for the whole value's text, in every client code page,
    /// and a read into no buffer must still report its length. The text is
    /// rendered straight into the buffer, except as `SQL_C_CHAR` for the one
    /// client code page that is not ASCII-compatible.
    #[test]
    fn get_data_reads_vectors_in_chunks_as_whole_value_text() {
        use mssql_tds::datatypes::sql_vector::SqlVector;

        let sizes = [0, 1, 2, 3, 4, 5, 8, 13, 64, 300, 4096].as_slice();
        let vectors = [
            (
                SqlVector::try_from_f32(vec![1.0, -2.5, 3.25]).unwrap(),
                sizes,
            ),
            (
                SqlVector::try_from_f32(vec![
                    f32::NAN,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    -0.0,
                    f32::MAX,
                    f32::MIN,
                    f32::MIN_POSITIVE,
                    f32::from_bits(1),
                    0.1,
                ])
                .unwrap(),
                sizes,
            ),
            (
                SqlVector::try_from_f16(vec![0.5, -65504.0, 0.25]).unwrap(),
                sizes,
            ),
            (
                SqlVector::try_from_f32((0..150).map(|i| (i - 75) as f32 * 1.37).collect())
                    .unwrap(),
                sizes,
            ),
            // The most dimensions, over 16,000 characters: several reads of
            // the largest buffer.
            (
                SqlVector::try_from_f32((0..1998).map(|i| i as f32 / 3.0 - 333.0).collect())
                    .unwrap(),
                [300, 4096].as_slice(),
            ),
        ];
        assert_eq!(vector_text(&[1.0, -2.5, 3.25]), "[1,-2.5,3.25]");
        assert_eq!(
            vector_text(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.0]),
            "[NaN,inf,-inf,-0]"
        );
        let mut code_pages = vec![65001, 1252, 1251, 932];
        if cfg!(unix) {
            code_pages.push(12000);
        }
        for (vector, buffer_sizes) in &vectors {
            let text = vector_text(vector.as_f32().unwrap());
            let value = ColumnValues::Vector(vector.clone());
            assert_eq!(column_value_to_text(&value).ok(), Some(text.clone()));
            for &code_page in &code_pages {
                let client = ClientEncoding::for_code_page(code_page).unwrap();
                for (target, unit) in [(SQL_C_CHAR, 1), (SQL_C_WCHAR, 2)] {
                    let output: Vec<u8> = if target == SQL_C_WCHAR {
                        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
                    } else {
                        client.encode(&text).unwrap().bytes.into_owned()
                    };
                    for &buffer_elements in *buffer_sizes {
                        let expected =
                            expected_get_data_calls(&output, unit, buffer_elements, false, &[]);
                        for columns in [0, 2, 8] {
                            let h = TestHandles::with_env_dbc_stmt();
                            client_code_page(&h, code_page, false);
                            if columns > 0 {
                                let mut row = vec![ColumnValues::Int(0); columns];
                                row[0] = value.clone();
                                stmt_with_buffered_values(&h, row);
                            } else {
                                stmt_with_captured(&h, value.clone());
                            }
                            let actual =
                                get_data_calls(&h, target, buffer_elements, expected.len());
                            assert_eq!(
                                actual, expected,
                                "{text:.40} as {target} into {buffer_elements} on {code_page}, {columns} columns"
                            );
                        }
                    }
                    // Without a buffer, the read reports the length and
                    // delivers the column.
                    let h = TestHandles::with_env_dbc_stmt();
                    client_code_page(&h, code_page, false);
                    stmt_with_captured(&h, value.clone());
                    let mut indicator: SqlLen = -99;
                    let mut read = || unsafe {
                        sql_get_data(h.stmt, 1, target, std::ptr::null_mut(), 64, &mut indicator)
                    };
                    assert_eq!(read(), SQL_SUCCESS, "{text:.40} as {target} on {code_page}");
                    assert_eq!(read(), SQL_NO_DATA, "{text:.40} as {target} on {code_page}");
                    assert_eq!(indicator, output.len() as SqlLen);
                }
            }
        }
    }

    /// A vector read as characters, captured or buffered, renders its text
    /// into the application buffer without a `String` in between.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn get_data_vector_reads_do_not_allocate() {
        use crate::test_support::count_allocations;
        use mssql_tds::datatypes::sql_vector::SqlVector;

        let elements: Vec<f32> = (0..64).map(|i| i as f32 * -0.75).collect();
        let text = vector_text(&elements);
        let value = ColumnValues::Vector(SqlVector::try_from_f32(elements).unwrap());
        for (code_page, target, unit) in [
            (65001, SQL_C_CHAR, 1),
            (1252, SQL_C_CHAR, 1),
            (932, SQL_C_CHAR, 1),
            (1252, SQL_C_WCHAR, 2),
        ] {
            for columns in [0, 2] {
                let h = TestHandles::with_env_dbc_stmt();
                client_code_page(&h, code_page, false);
                if columns > 0 {
                    let mut row = vec![ColumnValues::Int(0); columns];
                    row[0] = value.clone();
                    stmt_with_buffered_values(&h, row);
                } else {
                    stmt_with_captured(&h, value.clone());
                }
                let mut buffer = vec![0xAA_u8; 4096];
                let mut indicator: SqlLen = 0;
                let (rc, allocations) = count_allocations(|| unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        target,
                        buffer.as_mut_ptr().cast(),
                        4096,
                        &mut indicator,
                    )
                });
                let context = format!("{target} on {code_page}, {columns} columns");
                assert_eq!(rc, SQL_SUCCESS, "{context}");
                assert_eq!(allocations, 0, "{context}");
                assert_eq!(indicator, (text.len() * unit) as SqlLen, "{context}");
            }
        }
    }

    mod memory_safety {
        use super::*;
        use crate::test_support::AlignedBuffer;
        use mssql_tds::datatypes::sql_vector::SqlVector;

        /// A vector's text window lands inside the declared capacity of an
        /// unaligned buffer, wide or narrow, from any offset, and nothing is
        /// written past its terminator.
        #[test]
        fn vector_text_window_stays_inside_an_unaligned_buffer() {
            let vector = SqlVector::try_from_f32(vec![1.5, -2.0]).unwrap();
            let text = "[1.5,-2]";
            for skip in 0..=text.len() + 1 {
                let rest = text.get(skip..).unwrap_or_default();
                for capacity in 0..=text.len() + 1 {
                    let copied = rest.len().min(capacity.saturating_sub(1));
                    let mut wide = AlignedBuffer([0xA5_u8; 21]);
                    let mut narrow = AlignedBuffer([0xA5_u8; 11]);
                    let (wide_dst, narrow_dst) = (
                        wide.0.as_mut_ptr().wrapping_add(1).cast::<u16>(),
                        narrow.0.as_mut_ptr().wrapping_add(1),
                    );
                    assert!(!wide_dst.is_aligned());
                    // Both destinations have room for `capacity` elements.
                    let delivered = unsafe {
                        [
                            copy_vector_text_with_nul(wide_dst, capacity, &vector, skip),
                            copy_vector_text_with_nul(narrow_dst, capacity, &vector, skip),
                        ]
                    };
                    assert_eq!(delivered, [(copied < rest.len(), rest.len()); 2]);
                    let mut expected_wide = [0xA5_u8; 21];
                    let mut expected_narrow = [0xA5_u8; 11];
                    if capacity > 0 {
                        for (i, byte) in rest.bytes().take(copied).chain([0]).enumerate() {
                            expected_wide[1 + i * 2..3 + i * 2]
                                .copy_from_slice(&u16::from(byte).to_ne_bytes());
                            expected_narrow[1 + i] = byte;
                        }
                    }
                    assert_eq!(wide.0, expected_wide, "from {skip} into {capacity}");
                    assert_eq!(narrow.0, expected_narrow, "from {skip} into {capacity}");
                }
            }
        }
    }

    /// A value read to the end goes back to its buffered-row slot whichever
    /// path converted it, so the next fetch refills the same allocation.
    #[test]
    fn completed_get_data_values_return_to_the_row() {
        use crate::test_support::collation_encoding;

        for (target, value) in [
            (
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(utf16le("narrowed"), EncodingType::Utf16)),
            ),
            (
                SQL_C_WCHAR,
                ColumnValues::String(SqlString::new(
                    b"\xCF\xF0".to_vec(),
                    collation_encoding(0x0419, 0),
                )),
            ),
            (SQL_C_CHAR, ColumnValues::Bytes(vec![1, 2, 3])),
            (SQL_C_BINARY, ColumnValues::Bytes(vec![1, 2, 3])),
            // Code page 1251 text for a 1252 client still renders a `String`.
            (
                SQL_C_CHAR,
                ColumnValues::String(SqlString::new(
                    b"\xCF\xF0".to_vec(),
                    collation_encoding(0x0419, 0),
                )),
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, 1252, false);
            stmt_with_buffered_values(&h, vec![value.clone(), ColumnValues::Int(7)]);
            let mut buffer = [0_u8; 64];
            let mut indicator: SqlLen = 0;
            let rc = unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    target,
                    buffer.as_mut_ptr().cast(),
                    64,
                    &mut indicator,
                )
            };
            assert_eq!(rc, SQL_SUCCESS, "{value:?} as {target}");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            let slot = &state.buffered_get_data_row.as_ref().unwrap().values[0];
            assert_eq!(*slot, Some(value.clone()), "{value:?} as {target}");
        }
    }

    /// A row read through `SQLGetData` hands its value storage to the next
    /// fetch: the next row's strings land in the same allocations, and neither
    /// that fetch nor its character reads touch the heap, whichever conversion
    /// delivers them.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn get_data_rows_reuse_the_previous_rows_storage() {
        use crate::test_support::count_allocations;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        let handles =
            TestHandles::with_env_dbc_stmt_encoding(ClientEncoding::for_code_page(1252).unwrap());
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        let row = |ascii: &str, text: &str, number: i32| {
            Row::new(vec![
                ColumnValue::NVarChar(ascii.into()),
                ColumnValue::NVarChar(text.into()),
                ColumnValue::Int(number),
            ])
        };
        let response = QueryResponse::new(
            vec![
                ColumnDefinition::new("ascii", SqlDataType::NVarChar),
                ColumnDefinition::new("text", SqlDataType::NVarChar),
                ColumnDefinition::new("number", SqlDataType::Int),
            ],
            vec![
                row("first row", "Gr\u{fc}\u{df}e eins", 1),
                row("row two", "Gr\u{fc}\u{df}e 2", 22),
                row("row 3", "Gr\u{fc}\u{df}e", 333),
                row("last", "Gr\u{fc}\u{df}e x", 4),
            ],
        );
        let _server = crate::test_support::connect_mock_server(dbc, "SELECT reuse", response);
        let query: Vec<u16> = "SELECT reuse\0".encode_utf16().collect();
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
        let mut ascii = [0_u8; 32];
        let mut text = [0_u16; 32];
        let mut number = [0_u8; 32];
        let mut indicators = [0 as SqlLen; 3];
        let mut read_row = || unsafe {
            [
                sql_get_data(
                    handles.stmt,
                    1,
                    SQL_C_CHAR,
                    ascii.as_mut_ptr().cast(),
                    32,
                    &mut indicators[0],
                ),
                sql_get_data(
                    handles.stmt,
                    2,
                    SQL_C_WCHAR,
                    text.as_mut_ptr().cast(),
                    64,
                    &mut indicators[1],
                ),
                sql_get_data(
                    handles.stmt,
                    3,
                    SQL_C_CHAR,
                    number.as_mut_ptr().cast(),
                    32,
                    &mut indicators[2],
                ),
            ]
        };
        let fetch = || unsafe { crate::api::fetch::sql_fetch(handles.stmt) };
        let string_storage = |row: Option<&BufferedGetDataRow>| -> Vec<*const u8> {
            row.unwrap().values[..2]
                .iter()
                .map(|value| match value {
                    Some(ColumnValues::String(value)) => value.bytes.as_ptr(),
                    other => panic!("unexpected value: {other:?}"),
                })
                .collect()
        };
        for _ in 0..2 {
            assert_eq!(fetch(), SQL_SUCCESS);
            assert_eq!(read_row(), [SQL_SUCCESS; 3]);
        }
        let previous = string_storage(stmt.inner.lock().unwrap().spare_get_data_row.as_ref());
        let (rc, allocations) = count_allocations(fetch);
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(allocations, 0);
        assert_eq!(
            string_storage(stmt.inner.lock().unwrap().buffered_get_data_row.as_ref()),
            previous
        );
        let (rcs, allocations) = count_allocations(&mut read_row);
        assert_eq!(rcs, [SQL_SUCCESS; 3]);
        assert_eq!(allocations, 0);
        assert_eq!(&ascii[..6], b"row 3\0");
        assert_eq!(String::from_utf16(&text[..5]).unwrap(), "Gr\u{fc}\u{df}e");
        assert_eq!(&number[..4], b"333\0");
        assert_eq!(indicators, [5, 10, 3]);
    }

    /// The characters below are Latin-1, which code page 1252 maps one to one.
    fn latin1(text: &str) -> Vec<u8> {
        text.chars()
            .map(|c| u8::try_from(u32::from(c)).unwrap())
            .collect()
    }

    fn exec_mock(
        handles: &TestHandles,
        query: &str,
        response: mssql_mock_tds::QueryResponse,
    ) -> crate::test_support::MockServer {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let server = crate::test_support::connect_mock_server(dbc, query, response);
        let sql: Vec<u16> = format!("{query}\0").encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(
                    handles.stmt,
                    sql.as_ptr(),
                    SQL_NTS.into(),
                )
            },
            SQL_SUCCESS
        );
        server
    }

    /// A row read only in part still hands its storage to a later fetch, and
    /// a column skipped on the way to a later one keeps its storage too.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn partially_read_rows_reuse_their_storage() {
        use crate::test_support::count_allocations;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        // The two rows the fetches alternate between are primed with each
        // column's longest value; later values only reuse that storage.
        let rows = [
            (
                "the longest first value",
                "Gr\u{fc}\u{df}e, the longest second value",
            ),
            (
                "a second long first value",
                "Gr\u{fc}\u{df}e, a long second value too",
            ),
            ("2", "two"),
            ("third", "Gr\u{fc}\u{df}e"),
            ("row 4", "Gr\u{fc}\u{df}e, four"),
            ("five", ""),
            ("", "six"),
            ("last", "Gr\u{fc}\u{df}e last"),
        ];
        // Non-Windows targets keep the allocating `iconv` path for single-byte
        // client code pages, so pin UTF-8 everywhere and add CP1252 on Windows.
        let mut encodings = vec![(ClientEncoding::UTF8, false)];
        if cfg!(windows) {
            encodings.push((ClientEncoding::for_code_page(1252).unwrap(), true));
        }
        for (encoding, is_latin1) in encodings {
            for read_column in [1_u16, 2] {
                let handles = TestHandles::with_env_dbc_stmt_encoding(encoding);
                let response = QueryResponse::new(
                    vec![
                        ColumnDefinition::new("first", SqlDataType::NVarChar),
                        ColumnDefinition::new("second", SqlDataType::NVarChar),
                        ColumnDefinition::new("number", SqlDataType::Int),
                    ],
                    rows.iter()
                        .enumerate()
                        .map(|(index, (first, second))| {
                            Row::new(vec![
                                ColumnValue::NVarChar((*first).into()),
                                ColumnValue::NVarChar((*second).into()),
                                ColumnValue::Int(index as i32),
                            ])
                        })
                        .collect(),
                );
                let _server = exec_mock(&handles, "SELECT partial", response);
                let mut output = [0xCC_u8; 64];
                let mut indicator: SqlLen = 0;
                for (index, (first, second)) in rows.iter().enumerate() {
                    let ((fetched, read), allocations) = count_allocations(|| unsafe {
                        (
                            crate::api::fetch::sql_fetch(handles.stmt),
                            sql_get_data(
                                handles.stmt,
                                read_column,
                                SQL_C_CHAR,
                                output.as_mut_ptr().cast(),
                                64,
                                &mut indicator,
                            ),
                        )
                    });
                    let context =
                        format!("encoding {encoding:?}, column {read_column}, row {index}");
                    assert_eq!((fetched, read), (SQL_SUCCESS, SQL_SUCCESS), "{context}");
                    let source = if read_column == 1 { first } else { second };
                    let expected = if is_latin1 {
                        latin1(source)
                    } else {
                        source.as_bytes().to_vec()
                    };
                    assert_eq!(indicator, expected.len() as SqlLen, "{context}");
                    assert_eq!(&output[..expected.len()], expected, "{context}");
                    assert_eq!(output[expected.len()], 0, "{context}");
                    // Two rows prime the storage the fetches then alternate between;
                    // the last fetch also reads the set's end.
                    if (2..rows.len() - 1).contains(&index) {
                        assert_eq!(allocations, 0, "{context}");
                    }
                }
            }
        }
    }

    /// Columns after a `MAX` column stay on the wire at fetch time; reading
    /// them decodes into the storage the previous row's values used, so a
    /// row-wise read of such rows stays off the heap however the values
    /// change from row to row.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn columns_after_a_max_column_reuse_their_storage() {
        use crate::test_support::count_allocations;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        struct Source {
            name: &'static str,
            doc: &'static str,
            note: &'static str,
            number: Option<i32>,
            tail: &'static str,
        }
        // Prefix columns alternate between two rows' storage and columns after
        // the `MAX` column reuse one seed each, so the first two rows carry
        // each column's longest value.
        let rows = [
            (
                "the longest name",
                "first document",
                "Gr\u{fc}\u{df}e, the longest note of all",
                Some(1),
                "the longest tail",
            ),
            ("a long name too", "doc", "a second note", None, "tail two"),
            ("gamma", "a much longer third document", "x", Some(-3), "3"),
            ("d", "four", "Gr\u{fc}\u{df}e", Some(4), "the fourth tail"),
            ("echo", "5", "", None, "t5"),
            ("", "six six", "six", Some(6), "six"),
            ("golf", "seven", "Gr\u{fc}\u{df}e 7", Some(7), "t7"),
            ("hotel", "the last document", "end", None, "last tail"),
        ]
        .map(|(name, doc, note, number, tail)| Source {
            name,
            doc,
            note,
            number,
            tail,
        });
        let mut encodings = vec![(ClientEncoding::UTF8, false)];
        if cfg!(windows) {
            encodings.push((ClientEncoding::for_code_page(1252).unwrap(), true));
        }
        let units = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
        for (encoding, is_latin1) in encodings {
            let handles = TestHandles::with_env_dbc_stmt_encoding(encoding);
            let response = QueryResponse::new(
                vec![
                    ColumnDefinition::new("id", SqlDataType::Int),
                    ColumnDefinition::new("name", SqlDataType::NVarChar),
                    ColumnDefinition::new("doc", SqlDataType::NVarCharMax),
                    ColumnDefinition::new("note", SqlDataType::NVarChar),
                    ColumnDefinition::new("number", SqlDataType::Int),
                    ColumnDefinition::new("tail", SqlDataType::NVarCharMax),
                ],
                rows.iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let doc = units(row.doc);
                        let (head, rest) = doc.split_at(doc.len().div_ceil(2));
                        Row::new(vec![
                            ColumnValue::Int(index as i32),
                            ColumnValue::NVarChar(row.name.into()),
                            ColumnValue::NVarCharMax(
                                [head, rest]
                                    .into_iter()
                                    .filter(|chunk| !chunk.is_empty())
                                    .map(<[u16]>::to_vec)
                                    .collect(),
                            ),
                            ColumnValue::NVarChar(row.note.into()),
                            row.number.map_or(ColumnValue::Null, ColumnValue::Int),
                            ColumnValue::NVarCharMax(vec![units(row.tail)]),
                        ])
                    })
                    .collect(),
            );
            let _server = exec_mock(&handles, "SELECT after_max", response);

            let mut id = 0_i32;
            let mut name = [0xCC_u8; 64];
            let mut doc = Vec::with_capacity(64);
            let mut piece = [0_u16; 4];
            let mut note = [0xCC_u8; 64];
            let mut number = 0_i32;
            let mut tail = [0_u16; 64];
            let mut indicators = [0 as SqlLen; 5];
            for (index, row) in rows.iter().enumerate() {
                doc.clear();
                let (codes, allocations) = count_allocations(|| unsafe {
                    let mut codes = [SQL_ERROR; 7];
                    codes[0] = crate::api::fetch::sql_fetch(handles.stmt);
                    codes[1] = sql_get_data(
                        handles.stmt,
                        1,
                        SQL_C_SLONG,
                        (&mut id as *mut i32).cast(),
                        0,
                        &mut indicators[0],
                    );
                    codes[2] = sql_get_data(
                        handles.stmt,
                        2,
                        SQL_C_CHAR,
                        name.as_mut_ptr().cast(),
                        64,
                        &mut indicators[1],
                    );
                    loop {
                        let mut length: SqlLen = 0;
                        let rc = sql_get_data(
                            handles.stmt,
                            3,
                            SQL_C_WCHAR,
                            piece.as_mut_ptr().cast(),
                            8,
                            &mut length,
                        );
                        let units = usize::try_from(length).unwrap().min(6) / 2;
                        doc.extend_from_slice(&piece[..units]);
                        if rc != SQL_SUCCESS_WITH_INFO {
                            codes[3] = rc;
                            break;
                        }
                    }
                    codes[4] = sql_get_data(
                        handles.stmt,
                        4,
                        SQL_C_CHAR,
                        note.as_mut_ptr().cast(),
                        64,
                        &mut indicators[2],
                    );
                    codes[5] = sql_get_data(
                        handles.stmt,
                        5,
                        SQL_C_SLONG,
                        (&mut number as *mut i32).cast(),
                        0,
                        &mut indicators[3],
                    );
                    codes[6] = sql_get_data(
                        handles.stmt,
                        6,
                        SQL_C_WCHAR,
                        tail.as_mut_ptr().cast(),
                        128,
                        &mut indicators[4],
                    );
                    codes
                });
                let context = format!("encoding {encoding:?}, row {index}");
                assert_eq!(codes, [SQL_SUCCESS; 7], "{context}");
                assert_eq!(id, index as i32, "{context}");
                let expected_name = if is_latin1 {
                    latin1(row.name)
                } else {
                    row.name.as_bytes().to_vec()
                };
                assert_eq!(indicators[1], expected_name.len() as SqlLen, "{context}");
                assert_eq!(&name[..expected_name.len()], expected_name, "{context}");
                assert_eq!(name[expected_name.len()], 0, "{context}");
                assert_eq!(String::from_utf16(&doc).unwrap(), row.doc, "{context}");
                let expected_note = if is_latin1 {
                    latin1(row.note)
                } else {
                    row.note.as_bytes().to_vec()
                };
                assert_eq!(indicators[2], expected_note.len() as SqlLen, "{context}");
                assert_eq!(&note[..expected_note.len()], expected_note, "{context}");
                assert_eq!(note[expected_note.len()], 0, "{context}");
                match row.number {
                    Some(value) => assert_eq!((indicators[3], number), (4, value), "{context}"),
                    None => assert_eq!(indicators[3], SQL_NULL_DATA, "{context}"),
                }
                let expected_tail = units(row.tail);
                assert_eq!(
                    indicators[4],
                    2 * expected_tail.len() as SqlLen,
                    "{context}"
                );
                assert_eq!(&tail[..expected_tail.len()], expected_tail, "{context}");
                assert_eq!(tail[expected_tail.len()], 0, "{context}");
                if (2..rows.len() - 1).contains(&index) {
                    assert_eq!(allocations, 0, "{context}");
                }
            }
        }
    }

    /// A partial `SQL_C_BINARY` read leaves a byte offset that a following
    /// character read applies to the converted text, as the rendering path
    /// always has: past the end of the shorter text it delivers nothing.
    #[test]
    fn character_read_after_partial_binary_read_resumes_at_the_byte_offset() {
        use crate::test_support::collation_encoding;

        let e_acute = SqlString::new(utf16le("\u{e9}\u{e9}\u{e9}\u{e9}"), EncodingType::Utf16);
        // "あい" in code page 932: 4 bytes, 2 UTF-16 units.
        let shift_jis = SqlString::new(b"\x82\xA0\x82\xA2".to_vec(), collation_encoding(0x0411, 0));
        for (value, binary_read, target, expected, indicator) in [
            // Decoded to UTF-8 (8 bytes): bytes 6.. are the last "é".
            (&e_acute, 6, SQL_C_CHAR, &b"\xC3\xA9\0"[..], 2),
            // UTF-16 (4 units): nothing remains past unit 6.
            (&e_acute, 6, SQL_C_WCHAR, &b"\0\0"[..], 0),
            // Decoded to UTF-16 (2 units): nothing remains past unit 3.
            (&shift_jis, 3, SQL_C_WCHAR, &b"\0\0"[..], 0),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, 65001, false);
            stmt_with_buffered_values(
                &h,
                vec![ColumnValues::String(value.clone()), ColumnValues::Int(1)],
            );
            let mut binary = [0_u8; 8];
            let mut length: SqlLen = -99;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_BINARY,
                        binary.as_mut_ptr().cast(),
                        binary_read,
                        &mut length,
                    )
                },
                SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(length, value.bytes.len() as SqlLen);
            let mut output = [0xAA_u8; 8];
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut length,
                    )
                },
                SQL_SUCCESS,
                "{value:?} as {target}"
            );
            assert_eq!(&output[..expected.len()], expected, "{value:?} as {target}");
            assert!(output[expected.len()..].iter().all(|&byte| byte == 0xAA));
            assert_eq!(length, indicator);
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        target,
                        output.as_mut_ptr().cast(),
                        8,
                        &mut length,
                    )
                },
                SQL_NO_DATA
            );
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
        assert_eq!(row.consumed, 1);
        assert_eq!(row.unread(0), None);
        assert_eq!(row.unread(1), None);
    }

    /// A skipped column keeps its storage for the next row, but reading it
    /// after a later column was partly read is still refused, not served.
    #[test]
    fn skipped_buffered_column_is_not_served_after_a_later_partial_read() {
        // Eight columns take the direct paths, two the captured one.
        for columns in [2, 8] {
            let h = TestHandles::with_env_dbc_stmt();
            let mut row = vec![ColumnValues::Int(0); columns];
            row[0] = ColumnValues::String(SqlString::new(b"first".to_vec(), EncodingType::Utf8));
            row[1] =
                ColumnValues::String(SqlString::new(b"second value".to_vec(), EncodingType::Utf8));
            stmt_with_buffered_values(&h, row);
            let mut partial = [0xCC_u8; 4];
            let mut indicator = 0;
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        2,
                        SQL_C_CHAR,
                        partial.as_mut_ptr().cast(),
                        4,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS_WITH_INFO,
                "{columns} columns"
            );
            assert_eq!(&partial, b"sec\0", "{columns} columns");

            let mut skipped = [0xCC_u8; 16];
            assert_eq!(
                unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        skipped.as_mut_ptr().cast(),
                        16,
                        &mut indicator,
                    )
                },
                SQL_ERROR,
                "{columns} columns"
            );
            assert_eq!(skipped, [0xCC; 16], "{columns} columns");
        }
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
        assert_eq!(row.unread(0), None);
        assert_eq!(row.unread(1), None);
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
    fn complete_buffered_decimal_uses_odbc_text_without_allocating() {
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
                try_write_complete_buffered_decimal(
                    &decimal,
                    output.as_mut_ptr().cast(),
                    output.len() as SqlLen,
                    &mut indicator,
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

    /// The strip rule is only otherwise verified by the e2e parity suite, which
    /// needs a live SQL Server and msodbcsql installed. Pinned here so a refactor
    /// of `column_value_to_text` cannot drop it and still look green.
    #[test]
    fn sub_one_values_render_without_the_leading_zero() {
        assert_eq!(strip_sub_one_leading_zero("0.5000".into()), ".5000");
        assert_eq!(strip_sub_one_leading_zero("-0.0001".into()), "-.0001");
        // msodbcsql strips unconditionally, so an exact zero loses its digit too.
        assert_eq!(strip_sub_one_leading_zero("0.0000".into()), ".0000");

        // At or above one, scale 0, and a bare integer are untouched.
        assert_eq!(strip_sub_one_leading_zero("123.4500".into()), "123.4500");
        assert_eq!(strip_sub_one_leading_zero("-1.5000".into()), "-1.5000");
        assert_eq!(strip_sub_one_leading_zero("0".into()), "0");
        assert_eq!(strip_sub_one_leading_zero("-0".into()), "-0");
    }

    /// Same reasoning as the strip rule: msodbcsql renders a uniqueidentifier
    /// in upper case and `uuid`'s Display is lower case, so this is a one-word
    /// change away from silently diverging again.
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

    #[test]
    fn buffered_get_data_skips_wire_peek_when_next_row_already_parked() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .buffered_get_data_row
            .as_mut()
            .unwrap()
            .next_row_parked = true;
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
        assert_eq!(
            dbc.inner.lock().unwrap().wire.statement_owner(),
            Some(h.stmt)
        );
        assert!(!stmt.inner.lock().unwrap().result_set_exhausted);
    }

    #[test]
    fn buffered_get_data_still_peeks_when_parameter_array_is_active() {
        let h = TestHandles::with_env_dbc_stmt();
        stmt_with_buffered_get_data_row(&h, vec![42]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state
                .buffered_get_data_row
                .as_mut()
                .unwrap()
                .next_row_parked = true;
            state.parameter_array = Some(crate::api::execute::BatchClientResults::empty_for_test());
        }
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
        assert!(stmt.inner.lock().unwrap().result_set_exhausted);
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

    /// One `SQLGetData` call: return code, indicator, the output buffer (only
    /// through the terminator for the final chunk), and the posted SQLSTATEs.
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
            if rc == SQL_SUCCESS && target != SQL_C_CHAR {
                // Direct wide and binary reads zero their window, so bytes past
                // the final terminator differ by path there. Narrow text keeps
                // them untouched, as msodbcsql does.
                let terminator = match target {
                    SQL_C_WCHAR => 2,
                    _ => 0,
                };
                output.truncate(usize::try_from(indicator).unwrap() + terminator);
            }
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

    /// Runs `SELECT plp_rows` against a mock answering `rows` of `columns`,
    /// for a client in `code_page`.
    fn open_mock_rows(
        columns: &[mssql_mock_tds::ColumnDefinition],
        rows: &[mssql_mock_tds::Row],
        code_page: u32,
        warn: bool,
    ) -> (TestHandles, crate::test_support::MockServer) {
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let server = crate::test_support::connect_mock_server_with_json_ack(
            dbc,
            "SELECT plp_rows",
            mssql_mock_tds::QueryResponse::new(columns.to_vec(), rows.to_vec()),
            Some(vec![1]),
        );
        client_code_page(&h, code_page, warn);
        execute_plp_rows(&h);
        (h, server)
    }

    fn execute_plp_rows(h: &TestHandles) {
        let sql: Vec<u16> = "SELECT plp_rows\0".encode_utf16().collect();
        assert_eq!(
            unsafe {
                crate::api::exec_direct::sql_exec_direct_w(h.stmt, sql.as_ptr(), SQL_NTS.into())
            },
            SQL_SUCCESS
        );
    }

    /// Reads `column` to its end as `target` through `size` bytes, tracing
    /// every call with two sentinel bytes past the buffer. Also counts what
    /// the calls after the first allocate; the first resumes the row through
    /// the TDS cursor, whose allocations are not this path's.
    fn read_plp_value(
        h: &TestHandles,
        column: u16,
        target: SqlSmallInt,
        size: usize,
    ) -> (Vec<PlpTraceCall>, usize) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let length = SqlLen::try_from(size).unwrap();
        let mut output = vec![0xcc_u8; size + 2];
        let (mut trace, mut allocations) = (Vec::new(), 0);
        loop {
            output.fill(0xcc);
            let mut indicator: SqlLen = -999;
            let mut read = || unsafe {
                sql_get_data(
                    h.stmt,
                    column,
                    target,
                    output.as_mut_ptr().cast(),
                    length,
                    &mut indicator,
                )
            };
            let rc = if trace.is_empty() {
                read()
            } else {
                let (rc, count) = crate::test_support::count_allocations(read);
                allocations += count;
                rc
            };
            let states = stmt
                .inner
                .lock()
                .unwrap()
                .diag_records
                .iter()
                .map(|record| record.sql_state)
                .collect();
            trace.push((rc, indicator, output.clone(), states));
            if rc != SQL_SUCCESS_WITH_INFO || trace.len() > 4096 {
                return (trace, allocations);
            }
        }
    }

    /// What a traced read delivered: each call's bytes before its terminator,
    /// or for binary the bytes it filled.
    fn plp_delivered(trace: &[PlpTraceCall], target: SqlSmallInt, size: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for (rc, indicator, output, _) in trace {
            let len = match target {
                SQL_C_BINARY if *rc == SQL_SUCCESS => usize::try_from(*indicator).unwrap(),
                SQL_C_BINARY => size,
                SQL_C_WCHAR => 2 * output.chunks(2).position(|unit| unit == [0, 0]).unwrap(),
                _ => output.iter().position(|&byte| byte == 0).unwrap(),
            };
            data.extend_from_slice(&output[..len]);
        }
        data
    }

    const PLP_ROWS: usize = 5;
    const PLP_BLOB: u16 = 5;

    /// Row `row`'s text for the nvarchar(max), cp1251 varchar(max), cp1252
    /// varchar(max), and json columns, in that order. cp1252 lacks the check
    /// mark, emoji, hiragana, and Cyrillic, so a cp1252 client substitutes.
    fn plp_row_texts(row: usize) -> [String; 4] {
        [
            format!("\u{1f600}{row} Gr\u{fc}\u{df}e \u{2713} \u{3042} ").repeat(150),
            format!("{row} \u{41f}\u{440}\u{438}\u{432}\u{435}\u{442} \u{2116} ").repeat(120),
            format!("{row} Caf\u{e9} \u{20ac} na\u{ef}ve ").repeat(80),
            format!("\u{1f600}{{\"k\":\"{row} Gr\u{fc}\u{df}e \u{2713} \u{3042}\"}}").repeat(30),
        ]
    }

    fn plp_row_blob(row: usize) -> Vec<u8> {
        (0..=u8::MAX).cycle().skip(row).take(1100).collect()
    }

    /// The four text columns of [`plp_row_texts`], a varbinary(max), and an
    /// int, each MAX value split across several PLP chunks.
    fn plp_conversion_rows() -> (
        Vec<mssql_mock_tds::ColumnDefinition>,
        Vec<mssql_mock_tds::Row>,
    ) {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, Row, SqlDataType};

        let mut cyrillic = ColumnDefinition::new("cyrillic", SqlDataType::VarCharMax);
        cyrillic.collation = [0x19, 0x04, 0, 0, 0];
        let mut latin = ColumnDefinition::new("latin", SqlDataType::VarCharMax);
        latin.collation = [0x09, 0x04, 0, 0, 0];
        let columns = vec![
            ColumnDefinition::new("doc", SqlDataType::NVarCharMax),
            cyrillic,
            latin,
            ColumnDefinition::new("json", SqlDataType::Json),
            ColumnDefinition::new("blob", SqlDataType::VarBinaryMax),
            ColumnDefinition::new("n", SqlDataType::Int),
        ];
        let chunks = |bytes: &[u8], size: usize| bytes.chunks(size).map(<[u8]>::to_vec).collect();
        let rows = (0..PLP_ROWS)
            .map(|row| {
                let [doc, cyrillic, latin, json] = plp_row_texts(row);
                let doc: Vec<u16> = doc.encode_utf16().collect();
                Row::new(vec![
                    ColumnValue::NVarCharMax(doc.chunks(397).map(<[u16]>::to_vec).collect()),
                    ColumnValue::VarCharMax(chunks(
                        &encoding_rs::WINDOWS_1251.encode(&cyrillic).0,
                        61,
                    )),
                    ColumnValue::VarCharMax(chunks(
                        &encoding_rs::WINDOWS_1252.encode(&latin).0,
                        300,
                    )),
                    ColumnValue::Json(chunks(json.as_bytes(), 250)),
                    ColumnValue::VarBinaryMax(chunks(&plp_row_blob(row), 301)),
                    ColumnValue::Int(i32::try_from(row).unwrap()),
                ])
            })
            .collect();
        (columns, rows)
    }

    /// The whole-value conversion of `row`'s `column` as `target` for a
    /// client in `code_page`.
    fn plp_expected(row: usize, column: u16, target: SqlSmallInt, code_page: u32) -> Vec<u8> {
        let text = if column == PLP_BLOB {
            let blob = plp_row_blob(row);
            if target == SQL_C_BINARY {
                return blob;
            }
            blob.iter().map(|byte| format!("{byte:02X}")).collect()
        } else {
            plp_row_texts(row)[usize::from(column) - 1].clone()
        };
        if target == SQL_C_WCHAR {
            utf16le(&text)
        } else {
            let encoding = ClientEncoding::for_code_page(code_page).unwrap();
            encoding.encode(&text).unwrap().bytes.into_owned()
        }
    }

    /// Once a statement has streamed a few rows, reading a MAX value a chunk
    /// at a time reuses its stream storage, decoder, and read buffer: no call
    /// after the one that opens a value allocates, whatever the conversion.
    /// Native code-page conversion stays off the heap only on Windows.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn plp_chunked_reads_of_warm_rows_do_not_allocate() {
        let (columns, rows) = plp_conversion_rows();
        let mut plans = vec![
            (
                1252,
                false,
                [
                    (1, SQL_C_WCHAR, 62),
                    (2, SQL_C_WCHAR, 30),
                    (3, SQL_C_WCHAR, 600),
                    (4, SQL_C_WCHAR, 62),
                    (PLP_BLOB, SQL_C_BINARY, 61),
                ],
            ),
            (
                65001,
                false,
                [
                    (1, SQL_C_CHAR, 7),
                    (2, SQL_C_CHAR, 600),
                    (3, SQL_C_CHAR, 61),
                    (4, SQL_C_CHAR, 61),
                    (PLP_BLOB, SQL_C_CHAR, 9),
                ],
            ),
        ];
        if cfg!(windows) {
            plans.extend([
                (
                    1252,
                    true,
                    [
                        (1, SQL_C_CHAR, 1024),
                        (2, SQL_C_CHAR, 61),
                        (3, SQL_C_CHAR, 300),
                        (4, SQL_C_CHAR, 61),
                        (PLP_BLOB, SQL_C_WCHAR, 62),
                    ],
                ),
                (
                    1252,
                    false,
                    [
                        (1, SQL_C_CHAR, 7),
                        (2, SQL_C_CHAR, 7),
                        (3, SQL_C_CHAR, 7),
                        (4, SQL_C_CHAR, 7),
                        (PLP_BLOB, SQL_C_CHAR, 1030),
                    ],
                ),
                (
                    932,
                    true,
                    [
                        (1, SQL_C_CHAR, 3),
                        (2, SQL_C_CHAR, 5),
                        (3, SQL_C_CHAR, 2),
                        (4, SQL_C_CHAR, 2),
                        (PLP_BLOB, SQL_C_WCHAR, 6),
                    ],
                ),
            ]);
        }
        for (code_page, warn, reads) in plans {
            let (h, _server) = open_mock_rows(&columns, &rows, code_page, warn);
            for row in 0..PLP_ROWS {
                assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
                for (column, target, size) in reads {
                    let context =
                        format!("row {row} column {column} as {target} by {size} on {code_page}");
                    let (trace, allocations) = read_plp_value(&h, column, target, size);
                    assert_eq!(trace.last().unwrap().0, SQL_SUCCESS, "{context}");
                    assert!(trace.len() >= 3, "{context}");
                    assert_eq!(
                        plp_delivered(&trace, target, size),
                        plp_expected(row, column, target, code_page),
                        "{context}"
                    );
                    if row >= 2 {
                        assert_eq!(allocations, 0, "{context}");
                    }
                }
            }
        }
    }

    /// A statement passes a retired stream's storage to the next stream, never
    /// its state. Abandoned streams hold converted and wide carry, client
    /// substitutions, a retained narrow source, restored source bytes,
    /// read-ahead, and decoders mid-value; each value read after one -- in
    /// another column, another row, or after the cursor is closed and the
    /// query run again -- reads call for call as on a fresh statement.
    #[test]
    fn plp_values_after_abandoned_streams_read_as_on_a_fresh_statement() {
        let (columns, rows) = plp_conversion_rows();
        let open = || open_mock_rows(&columns, &rows, 1252, true);
        let fetch = |h: &TestHandles| {
            assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
        };
        let fresh = |row: usize, (column, target, size): (u16, SqlSmallInt, usize)| {
            let (h, _server) = open();
            for _ in 0..=row {
                fetch(&h);
            }
            read_plp_value(&h, column, target, size).0
        };
        let abandon = |h: &TestHandles, reads: &[(u16, SqlSmallInt, usize)]| {
            for &(column, target, size) in reads {
                let mut output = vec![0xcc_u8; size];
                let mut indicator = 0;
                let rc = unsafe {
                    sql_get_data(
                        h.stmt,
                        column,
                        target,
                        output.as_mut_ptr().cast(),
                        SqlLen::try_from(size).unwrap(),
                        &mut indicator,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS_WITH_INFO, "column {column} as {target}");
            }
        };
        // The emoji that opens the nvarchar(max) and json values leaves a
        // retained source and a substitution in narrow carry, and a low
        // surrogate in wide carry that a narrow read then splits. The
        // Cyrillic read returns unconverted source to the stream; the second
        // binary read reads ahead.
        let doc = (1, SQL_C_CHAR, 2);
        let cyrillic = (2, SQL_C_CHAR, 5);
        let json_wide = (4, SQL_C_WCHAR, 4);
        let json_narrow = (4, SQL_C_CHAR, 2);
        let blob = (PLP_BLOB, SQL_C_BINARY, 16);
        let rows_read = [
            (vec![doc, json_wide, json_narrow, blob, blob], None),
            (vec![], Some((1, SQL_C_CHAR, 7))),
            (vec![doc], Some((2, SQL_C_WCHAR, 6))),
            (vec![doc, cyrillic], Some((3, SQL_C_CHAR, 5))),
            (
                vec![doc, json_wide, json_narrow],
                Some((PLP_BLOB, SQL_C_CHAR, 9)),
            ),
        ];
        let (h, _server) = open();
        for (row, (dirty, clean)) in rows_read.into_iter().enumerate() {
            fetch(&h);
            abandon(&h, &dirty);
            if let Some(read) = clean {
                assert_eq!(
                    read_plp_value(&h, read.0, read.1, read.2).0,
                    fresh(row, read),
                    "row {row}"
                );
            }
        }
        execute_plp_rows_again(&h);
        fetch(&h);
        abandon(&h, &[doc, cyrillic, json_wide, json_narrow, blob, blob]);
        execute_plp_rows_again(&h);
        fetch(&h);
        let read = (4, SQL_C_WCHAR, 6);
        assert_eq!(read_plp_value(&h, read.0, read.1, read.2).0, fresh(0, read));
    }

    fn execute_plp_rows_again(h: &TestHandles) {
        assert_eq!(
            unsafe { crate::api::exports::SQLFreeStmt(h.stmt, crate::api::odbc_types::SQL_CLOSE) },
            SQL_SUCCESS
        );
        execute_plp_rows(h);
    }

    /// A narrow read that stops inside a character the client encodes in two
    /// bytes leaves the second byte as carry. A typed read then skips that
    /// byte instead of decoding it, which the stream can only do by keeping
    /// the character's source.
    #[test]
    fn typed_plp_after_a_split_client_character_skips_its_remainder() {
        for (code_page, text) in [(932, "\u{3042}42"), (1252, "\u{1f600}42")] {
            let (h, _server) = open_mock_plp(vec![text.encode_utf16().collect()]);
            client_code_page(&h, code_page, false);
            let mut first = [0xcc_u8; 2];
            assert_eq!(
                read_plp_test_chunk(&h, SQL_C_CHAR, &mut first).0,
                SQL_SUCCESS_WITH_INFO,
                "{code_page}"
            );
            let mut value = 0_i32;
            let mut indicator = 0;
            let rc = unsafe {
                sql_get_data(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&raw mut value).cast(),
                    4,
                    &mut indicator,
                )
            };
            assert_eq!((rc, value), (SQL_SUCCESS, 42), "{code_page}");
        }
    }

    /// A binary value streamed as characters is the upper-case hex of its
    /// bytes in whole pairs, however the buffer splits it: each call reports
    /// the hex still to come in the target's units and writes nothing past
    /// its terminator.
    #[test]
    fn plp_binary_streams_as_hex_in_whole_pairs() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, SqlDataType};

        let bytes: Vec<u8> = (0..=u8::MAX).chain((0..=u8::MAX).rev()).collect();
        let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
        for (target, unit, sizes) in [
            (SQL_C_CHAR, 1, [3, 4, 5, 8, 65, 1025]),
            (SQL_C_WCHAR, 2, [6, 7, 9, 10, 130, 2051]),
        ] {
            for size in sizes {
                let (h, _server) = open_mock_plp_column(
                    ColumnDefinition::new("value", SqlDataType::VarBinaryMax),
                    ColumnValue::VarBinaryMax(vec![bytes[..100].to_vec(), bytes[100..].to_vec()]),
                );
                let mut delivered = 0;
                loop {
                    let context = format!("{target} by {size} after {delivered}");
                    let mut output = vec![0xcc_u8; size + 2];
                    let (rc, indicator) = read_plp_test_chunk(&h, target, &mut output[..size]);
                    assert_eq!(
                        indicator,
                        SqlLen::try_from((hex.len() - delivered) * unit).unwrap(),
                        "{context}"
                    );
                    let chunk = if target == SQL_C_WCHAR {
                        let units: Vec<u16> = output
                            .chunks(2)
                            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                            .take_while(|&unit| unit != 0)
                            .collect();
                        String::from_utf16(&units).unwrap()
                    } else {
                        let text = output.iter().copied().take_while(|&byte| byte != 0);
                        String::from_utf8(text.collect()).unwrap()
                    };
                    let written = (chunk.len() + 1) * unit;
                    assert!(
                        output[written..].iter().all(|&byte| byte == 0xcc),
                        "{context}"
                    );
                    assert!(chunk.len() % 2 == 0, "{context}");
                    assert_eq!(chunk, hex[delivered..delivered + chunk.len()], "{context}");
                    delivered += chunk.len();
                    if rc == SQL_SUCCESS {
                        break;
                    }
                    assert_eq!(rc, SQL_SUCCESS_WITH_INFO, "{context}");
                    assert!(!chunk.is_empty(), "{context}");
                }
                assert_eq!(delivered, hex.len(), "{target} by {size}");
            }
        }
    }

    /// A truncated `SQL_C_CHAR` read of text the client code page lacks warns
    /// of loss only for a window holding a substitution, and checks that
    /// window through stack buffers: reads of warm rows stay off the heap.
    #[cfg(windows)]
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn truncated_lossy_reads_warn_per_window_without_allocating() {
        use crate::test_support::count_allocations;
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, Row, SqlDataType};

        let rows: Vec<Row> = (0..PLP_ROWS)
            .map(|row| {
                Row::new(vec![
                    ColumnValue::NVarChar(format!("ABC\u{3042}\u{3044}Z{row}Y")),
                    ColumnValue::Int(0),
                ])
            })
            .collect();
        let columns = [
            ColumnDefinition::new("text", SqlDataType::NVarChar),
            ColumnDefinition::new("n", SqlDataType::Int),
        ];
        let (h, _server) = open_mock_rows(&columns, &rows, 1252, true);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut output = [0xcc_u8; 4];
        for row in 0..PLP_ROWS {
            assert_eq!(unsafe { crate::api::fetch::sql_fetch(h.stmt) }, SQL_SUCCESS);
            let mut allocations = 0;
            for (expected_rc, expected_indicator, expected, loss) in [
                (SQL_SUCCESS_WITH_INFO, 8, "ABC".to_string(), false),
                (SQL_SUCCESS_WITH_INFO, 5, "??Z".to_string(), true),
                (SQL_SUCCESS, 2, format!("{row}Y"), false),
            ] {
                let mut indicator: SqlLen = 0;
                let (rc, count) = count_allocations(|| unsafe {
                    sql_get_data(
                        h.stmt,
                        1,
                        SQL_C_CHAR,
                        output.as_mut_ptr().cast(),
                        4,
                        &mut indicator,
                    )
                });
                allocations += count;
                let context = format!("row {row}, {expected:?}");
                assert_eq!(
                    (rc, indicator),
                    (expected_rc, expected_indicator),
                    "{context}"
                );
                assert_eq!(&output[..expected.len()], expected.as_bytes(), "{context}");
                assert_eq!(output[expected.len()], 0, "{context}");
                let states: Vec<_> = stmt
                    .inner
                    .lock()
                    .unwrap()
                    .diag_records
                    .iter()
                    .map(|record| record.sql_state)
                    .collect();
                assert_eq!(
                    states.contains(&WARN_STRING_TRUNCATION.state),
                    rc == SQL_SUCCESS_WITH_INFO,
                    "{context}"
                );
                assert_eq!(
                    states.contains(&WARN_CODE_PAGE_CONVERSION_LOSS.state),
                    loss,
                    "{context}"
                );
            }
            if row >= 2 {
                assert_eq!(allocations, 0, "row {row}");
            }
        }
    }

    /// [`prefetched_text_stream`] opened over the statement's retired stream
    /// storage, as `SQLGetData` opens a MAX value, in a row's first column.
    fn reopened_text_stream(
        h: &TestHandles,
        encoding: PlpEncoding,
        narrow_encoding: Option<ResolvedEncoding>,
        wire: &[u8],
    ) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        state.set_state(STMT_STATE_CURSOR_OPEN);
        state.column_metadata = int_columns(2);
        state.current_row_last_col = 1;
        state.row_positioned = true;
        let total = u64::try_from(wire.len()).unwrap();
        state
            .open_plp_stream(1, encoding, narrow_encoding)
            .set_prefetched_wire(wire.to_vec(), wire.len(), 0, Some(total), true);
    }

    /// The whole of a value, including the call that opens its stream, reads
    /// without allocating once the statement holds a retired stream's storage.
    #[test]
    #[cfg_attr(miri, ignore = "the counting allocator is not installed under Miri")]
    fn plp_values_opened_over_retired_storage_do_not_allocate() {
        use crate::test_support::count_allocations;

        let [text, cyrillic, latin, _] = plp_row_texts(0);
        let wide = utf16le(&text);
        let utf8 = Some(encoding_rs::UTF_8.into());
        let mut cases = vec![
            (
                65001,
                PlpEncoding::Utf16Text,
                None,
                wide.clone(),
                SQL_C_CHAR,
                61,
            ),
            (
                1252,
                PlpEncoding::Utf8Text,
                utf8,
                text.clone().into_bytes(),
                SQL_C_WCHAR,
                62,
            ),
            (
                1252,
                PlpEncoding::SingleByteText,
                Some(encoding_rs::WINDOWS_1252.into()),
                encoding_rs::WINDOWS_1252.encode(&latin).0.into_owned(),
                SQL_C_WCHAR,
                600,
            ),
            (
                1252,
                PlpEncoding::Binary,
                None,
                wide.clone(),
                SQL_C_CHAR,
                1030,
            ),
        ];
        if cfg!(windows) {
            cases.extend([
                (1252, PlpEncoding::Utf16Text, None, wide, SQL_C_CHAR, 1024),
                (
                    1252,
                    PlpEncoding::Utf8Text,
                    utf8,
                    text.into_bytes(),
                    SQL_C_CHAR,
                    7,
                ),
                (
                    932,
                    PlpEncoding::SingleByteText,
                    Some(encoding_rs::WINDOWS_1251.into()),
                    encoding_rs::WINDOWS_1251.encode(&cyrillic).0.into_owned(),
                    SQL_C_CHAR,
                    2,
                ),
            ]);
        }
        for (code_page, encoding, narrow, wire, target, size) in cases {
            let h = TestHandles::with_env_dbc_stmt();
            client_code_page(&h, code_page, true);
            let mut output = vec![0_u8; size];
            let length = SqlLen::try_from(size).unwrap();
            for value in 0..4 {
                reopened_text_stream(&h, encoding, narrow, &wire);
                let (calls, allocations) = count_allocations(|| {
                    let mut calls = 0;
                    loop {
                        let mut indicator = 0;
                        let rc = unsafe {
                            sql_get_data(
                                h.stmt,
                                1,
                                target,
                                output.as_mut_ptr().cast(),
                                length,
                                &mut indicator,
                            )
                        };
                        calls += 1;
                        if rc != SQL_SUCCESS_WITH_INFO {
                            assert_eq!(rc, SQL_SUCCESS);
                            return calls;
                        }
                    }
                });
                let context = format!("{encoding:?} as {target} by {size} on {code_page}");
                assert!(calls >= 3, "{context}");
                if value >= 2 {
                    assert_eq!(allocations, 0, "{context}");
                }
            }
        }
    }
}
