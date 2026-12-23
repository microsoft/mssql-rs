// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Writing procedure output values back into the application's bound buffers.
//!
//! ODBC makes output parameters and the `{? = call ...}` return status
//! available only once every result set the procedure produced has been
//! consumed, so this runs at batch exhaustion rather than at execute time.
//! Values arrive as TDS `RETURNVALUE` (0xAC) tokens plus the `RETURNSTATUS`
//! (0x79) token, both already collected by `mssql-tds`.

use tracing::{debug, error};

use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::query::result::ReturnValue;
use mssql_tds::token::tokenitems::ReturnValueStatus;

use crate::api::exec_common::{ParamArrayHeader, snapshot_bound_params};
use crate::api::fetch_scroll::{RowOutcome, deliver_bound_value};
use crate::api::odbc_types::{
    SQL_ERROR, SQL_PARAM_INPUT_OUTPUT, SQL_PARAM_OUTPUT, SQL_RETURN_VALUE, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SqlReturn,
};
use crate::api::sqlstate::{ERR_INVALID_STRING_OR_BUFFER_LENGTH, SQLSTATE_HY000, post_diag};
use crate::api::util::write_if_some;
use crate::conversion::fetch_convert::TextOutput;
use crate::error::post_sql_error;
use crate::handles::StmtHandle;
use crate::handles::stmt::{ColumnBinding, StmtState};
use crate::params::{BoundParam, ParamSnapshot};

/// Copies every output value the server returned into the buffers the
/// application currently bound, preserving conversion diagnostics and the
/// aggregate return code.
///
/// Matching follows msodbcsql's `GetReturnValue` (`sqlctokn.cpp`): a returned
/// value is matched to a binding **by name when the server supplied one, and by
/// ordinal otherwise**. A value with no matching binding is dropped rather than
/// written somewhere arbitrary.
///
/// # Safety
/// Every bound output parameter's value and indicator buffers must still be
/// writable at the current parameter binding offset. `bound_params` and
/// `header` must be a fresh effective APD/IPD snapshot, taken before acquiring
/// the STMT lock, not the execution-time input snapshot.
pub(crate) unsafe fn write_back_output_params(
    stmt_state: &mut StmtState,
    bound_params: &[Option<ParamSnapshot>],
    header: &ParamArrayHeader,
    return_values: &[ReturnValue],
    return_status: Option<i32>,
) -> SqlReturn {
    let returns_status = stmt_state.call_returns_status;
    let bound = bound_params
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.as_ref().map(|p| (i, &p.param)))
        .filter(|(_, p)| {
            matches!(
                p.input_output_type,
                SQL_PARAM_OUTPUT | SQL_PARAM_INPUT_OUTPUT | SQL_RETURN_VALUE
            )
        });
    // The application can change the offset after execution.
    let bind_offset = unsafe { header.bind_offset() };
    let bind_type = header.bind_type;

    // Output parameters only; a UDF return value is not one of them.
    let outputs: Vec<&ReturnValue> = return_values
        .iter()
        .filter(|v| v.status == ReturnValueStatus::OutputParam)
        .collect();

    let mut result = SQL_SUCCESS;
    for (index, param) in bound {
        let Ok(param) = param.for_row(0, bind_offset, bind_type) else {
            post_diag(stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
            result = SQL_ERROR;
            continue;
        };
        // Only a direct RPC uses RETURNSTATUS. Text/prepared calls return
        // their status variable as @P1, like every other output binding.
        let value = if returns_status && index == 0 {
            let Some(status) = return_status else {
                debug!(
                    parameter = index + 1,
                    "no return status was sent for this call"
                );
                continue;
            };
            &ColumnValues::Int(status)
        } else {
            let name = format!("@P{}", index + 1);
            let matched = outputs.iter().find(|v| {
                if v.param_name.is_empty() {
                    usize::from(v.param_ordinal) == index - usize::from(returns_status)
                } else {
                    v.param_name.eq_ignore_ascii_case(&name)
                }
            });
            let Some(value) = matched else {
                debug!(
                    parameter = index + 1,
                    "no output value was returned for this parameter"
                );
                continue;
            };
            &value.value
        };
        match unsafe { write_value(&param, value, stmt_state.text_output) } {
            RowOutcome::Success => {}
            RowOutcome::Info(issue) => {
                issue.post(stmt_state);
                if result == SQL_SUCCESS {
                    result = SQL_SUCCESS_WITH_INFO;
                }
            }
            RowOutcome::Error(issue) => {
                issue.post(stmt_state);
                result = SQL_ERROR;
            }
        }
    }
    result
}

/// Writes back the outputs a read past the batch's final DONE parked on the
/// statement, from the call that msodbcsql reports them on: it reads them when
/// it reads that DONE (measured on 18.07.0001), which is the fetch that read
/// every bound column of the last row, the `SQL_NO_DATA` fetch after a row
/// left for `SQLGetData`, or the execute or `SQLMoreResults` that reaches an
/// empty final row set. Under a block cursor the outputs stay parked for the
/// terminal `SQLMoreResults` (`outputs_await_more_results`). Returns
/// `Ok(SQL_SUCCESS)` when nothing is delivered, and `Err(())` for an internal
/// failure that callers must not downgrade to a conversion warning.
pub(crate) fn deliver_pending_output_params(stmt: &StmtHandle) -> Result<SqlReturn, ()> {
    match stmt.inner.lock() {
        Ok(stmt_state)
            if stmt_state.pending_output_params.is_none()
                || stmt_state.outputs_await_more_results =>
        {
            return Ok(SQL_SUCCESS);
        }
        // A batch without return values or status, such as a plain SELECT,
        // has nothing to write, so it needs no binding snapshot.
        Ok(mut stmt_state)
            if matches!(
                &stmt_state.pending_output_params,
                Some((values, None)) if values.is_empty()
            ) =>
        {
            stmt_state.pending_output_params = None;
            return Ok(SQL_SUCCESS);
        }
        Ok(_) => {}
        Err(_) => {
            error!("deliver pending outputs: stmt mutex poisoned");
            return Err(());
        }
    }
    // DESC locks must not nest beneath STMT.
    let snapshot = snapshot_bound_params(stmt);
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("deliver pending outputs: stmt mutex poisoned after snapshot");
        return Err(());
    };
    let Some((values, status)) = stmt_state.pending_output_params.take() else {
        return Ok(SQL_SUCCESS);
    };
    let Ok(bound_params) = snapshot else {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error snapshotting output parameter bindings",
        );
        return Err(());
    };
    Ok(unsafe {
        write_back_output_params(
            &mut stmt_state,
            &bound_params.params,
            &bound_params.header,
            &values,
            status,
        )
    })
}

/// Writes one value into a bound parameter buffer.
///
/// The parameter binding is adapted to a [`ColumnBinding`] so the delivery goes
/// through exactly the same conversion, indicator and truncation handling that
/// bound columns use on the fetch path; an output parameter is the same problem
/// as a fetched column, only reached from a different token.
///
/// # Safety
/// The parameter's value, indicator, and octet-length buffers must be writable
/// for one element according to its bound C type and buffer length.
unsafe fn write_value(param: &BoundParam, value: &ColumnValues, output: TextOutput) -> RowOutcome {
    let binding = ColumnBinding {
        column_number: 1,
        target_type: param.c_type,
        target_value_ptr: param.parameter_value_ptr,
        buffer_length: if param.parameter_value_ptr.is_null() {
            0
        } else {
            param.buffer_length
        },
        strlen_or_ind_ptr: param.strlen_or_ind_ptr,
        octet_length_ptr: param.octet_length_ptr,
    };
    let outcome = unsafe { deliver_bound_value(&binding, value, output) };
    // msodbcsql's `InternalGetColData` zeroes the indicator of a non-NULL value
    // before converting it (`odbc/sqlcdata.h:532`), so a failed conversion
    // leaves 0: measured on 18.07.0001 for `22018` and `22003`.
    if matches!(outcome, RowOutcome::Error(_)) && !matches!(value, ColumnValues::Null) {
        unsafe { write_if_some(param.strlen_or_ind_ptr, 0) };
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::bind_param::{sql_bind_parameter, sql_free_stmt_reset_params};
    use crate::api::exec_common::snapshot_bound_params;
    use crate::api::more_results::sql_more_results;
    use crate::api::odbc_types::{
        SQL_C_CHAR, SQL_C_SLONG, SQL_INTEGER, SQL_NO_DATA, SQL_NULL_DATA, SQL_VARCHAR,
    };
    use crate::handles::{DbcHandle, StmtHandle, handle_from_raw};
    use crate::test_support::TestHandles;
    use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
    use mssql_tds::test_client_support::{int_columns, tds_client_from_tokens};
    use std::ffi::c_void;

    fn output_param(
        c_type: crate::api::odbc_types::SqlSmallInt,
        sql_type: crate::api::odbc_types::SqlSmallInt,
        value: *mut c_void,
        buffer_length: crate::api::odbc_types::SqlLen,
        indicator: *mut crate::api::odbc_types::SqlLen,
    ) -> BoundParam {
        BoundParam {
            input_output_type: SQL_PARAM_OUTPUT,
            c_type,
            sql_type,
            column_size: 0,
            decimal_digits: 0,
            app_datetime_interval_code: None,
            sql_datetime_interval_code: None,
            app_precision: 0,
            app_scale: 0,
            parameter_value_ptr: value,
            buffer_length,
            strlen_or_ind_ptr: indicator,
            octet_length_ptr: indicator,
        }
    }

    /// `write_back_output_params` takes the per-ordinal snapshot; these tests
    /// only ever describe the binding half of it.
    fn snap(param: BoundParam) -> Option<ParamSnapshot> {
        Some(param.into())
    }

    fn returned(name: &str, ordinal: u16, value: ColumnValues) -> ReturnValue {
        ReturnValue {
            param_ordinal: ordinal,
            param_name: name.to_owned(),
            value,
            column_metadata: Box::new(int_columns(1).remove(0)),
            status: ReturnValueStatus::OutputParam,
        }
    }

    #[test]
    fn output_parameter_uses_client_code_page_and_reports_client_byte_length() {
        use crate::conversion::client_encoding::ClientEncoding;
        use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};

        let mut buffer = [0xcc_u8; 8];
        let mut length = -99;
        let binding = output_param(
            SQL_C_CHAR,
            SQL_VARCHAR,
            buffer.as_mut_ptr().cast(),
            8,
            &mut length,
        );
        let value = ColumnValues::String(SqlString::new(
            "caf\u{e9}".as_bytes().to_vec(),
            EncodingType::Utf8,
        ));
        let output = TextOutput {
            encoding: ClientEncoding::for_code_page(1252).unwrap(),
            warn_on_loss: true,
        };
        assert!(matches!(
            unsafe { write_value(&binding, &value, output) },
            RowOutcome::Success
        ));
        assert_eq!(length, 4);
        assert_eq!(&buffer[..5], b"caf\xe9\0");
        assert_eq!(buffer[5], 0xcc);
    }

    #[test]
    fn indicator_only_output_never_writes_a_null_destination() {
        let mut length = -2;
        let integer = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            std::ptr::null_mut(),
            128,
            &raw mut length,
        );
        assert!(matches!(
            unsafe { write_value(&integer, &ColumnValues::Int(73), TextOutput::UTF8) },
            RowOutcome::Success
        ));
        assert_eq!(length, 4);
        assert!(matches!(
            unsafe { write_value(&integer, &ColumnValues::Null, TextOutput::UTF8) },
            RowOutcome::Success
        ));
        assert_eq!(length, crate::api::odbc_types::SQL_NULL_DATA);
        let text = output_param(
            SQL_C_CHAR,
            SQL_VARCHAR,
            std::ptr::null_mut(),
            128,
            &raw mut length,
        );
        assert!(matches!(
            unsafe { write_value(&text, &ColumnValues::Int(73), TextOutput::UTF8) },
            RowOutcome::Info(crate::api::fetch_scroll::RowIssue::StringTruncated)
        ));
        assert_eq!(length, 2);
        assert!(matches!(
            unsafe { write_value(&text, &ColumnValues::Null, TextOutput::UTF8) },
            RowOutcome::Success
        ));
        assert_eq!(length, crate::api::odbc_types::SQL_NULL_DATA);
    }

    fn bind(h: &TestHandles, param: BoundParam) {
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    param.input_output_type,
                    param.c_type,
                    param.sql_type,
                    8,
                    0,
                    param.parameter_value_ptr,
                    param.buffer_length,
                    param.strlen_or_ind_ptr,
                )
            },
            SQL_SUCCESS
        );
    }

    #[test]
    fn pending_outputs_use_current_bindings_and_survive_another_busy_statement() {
        for reset in [false, true] {
            let mut h = TestHandles::with_env_dbc_stmt();
            let other = h.alloc_extra_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut old = -1i32;
            let mut new = -2i32;
            let old_param = output_param(
                SQL_C_SLONG,
                SQL_INTEGER,
                (&raw mut old).cast(),
                0,
                std::ptr::null_mut(),
            );
            bind(&h, old_param);
            let stale = snapshot_bound_params(stmt).unwrap().params;
            {
                let mut state = stmt.inner.lock().unwrap();
                state.bound_params = stale;
                state.batch_exhausted = true;
                state.pending_output_params =
                    Some((vec![returned("@P1", 0, ColumnValues::Int(73))], None));
            }
            {
                let mut state = dbc.inner.lock().unwrap();
                state.wire.set_owner_for_test(Some(other));
                state
                    .wire
                    .put_client_for_test(tds_client_from_tokens(Vec::new()));
            }
            if reset {
                assert_eq!(unsafe { sql_free_stmt_reset_params(h.stmt) }, SQL_SUCCESS);
            } else {
                bind(
                    &h,
                    BoundParam {
                        parameter_value_ptr: (&raw mut new).cast(),
                        ..old_param
                    },
                );
            }
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert_eq!(old, -1);
            assert_eq!(new, if reset { -2 } else { 73 });
            assert_eq!(
                dbc.inner.lock().unwrap().wire.statement_owner(),
                Some(other)
            );
            new = -3;
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert_eq!(new, -3);
            assert!(stmt.inner.lock().unwrap().pending_output_params.is_none());
        }
    }

    #[test]
    fn pending_output_snapshot_failure_reports_internal_error_without_writing() {
        // A batch that returned nothing to write (a plain SELECT) does not read
        // the bindings, so an unreadable binding cannot fail it.
        for returned_values in [true, false] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let mut output = -1_i32;
            let mut indicator = -1;
            bind(
                &h,
                output_param(
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    (&raw mut output).cast(),
                    4,
                    &raw mut indicator,
                ),
            );
            let values = if returned_values {
                vec![returned("@P1", 0, ColumnValues::Int(73))]
            } else {
                Vec::new()
            };
            stmt.inner.lock().unwrap().pending_output_params = Some((values, None));

            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _guard = dbc.inner.lock().unwrap();
                    panic!("poison the dbc lock");
                }))
                .is_err()
            );
            let rc = deliver_pending_output_params(stmt);
            dbc.inner.clear_poison();

            assert_eq!(output, -1);
            assert_eq!(indicator, -1);
            let state = stmt.inner.lock().unwrap();
            assert!(state.pending_output_params.is_none());
            if !returned_values {
                assert_eq!(rc, Ok(SQL_SUCCESS));
                assert!(state.diag_records.is_empty());
                continue;
            }
            assert_eq!(rc, Err(()));
            assert_eq!(state.diag_records.len(), 1);
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
            assert!(
                state.diag_records[0]
                    .message
                    .ends_with("Internal error snapshotting output parameter bindings")
            );
        }
    }

    #[test]
    fn pending_output_diagnostics_preserve_severity_and_fractional_sqlstate() {
        for (value, c_type, expected_rc, expected_state) in [
            (
                ColumnValues::String(SqlString::new(b"abcdefgh".to_vec(), EncodingType::Utf8)),
                SQL_C_CHAR,
                SQL_NO_DATA,
                *b"01004",
            ),
            (
                ColumnValues::Float(12.75),
                SQL_C_SLONG,
                SQL_NO_DATA,
                *b"01S07",
            ),
            (
                ColumnValues::String(SqlString::new(b"invalid".to_vec(), EncodingType::Utf8)),
                SQL_C_SLONG,
                SQL_ERROR,
                *b"22018",
            ),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut value_buffer = [0u8; 4];
            bind(
                &h,
                output_param(
                    c_type,
                    SQL_VARCHAR,
                    value_buffer.as_mut_ptr().cast(),
                    4,
                    std::ptr::null_mut(),
                ),
            );
            {
                let mut state = stmt.inner.lock().unwrap();
                state.batch_exhausted = true;
                state.pending_output_params = Some((vec![returned("@P1", 0, value)], None));
            }
            assert_eq!(unsafe { sql_more_results(h.stmt) }, expected_rc);
            assert_eq!(
                stmt.inner.lock().unwrap().diag_records[0].sql_state,
                expected_state
            );
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
        }
    }

    #[test]
    fn return_status_requires_the_direct_rpc_route_even_for_return_value_direction() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut value = -1i32;
        let mut param = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&raw mut value).cast(),
            0,
            std::ptr::null_mut(),
        );
        param.input_output_type = SQL_RETURN_VALUE;
        let values = [returned("@P1", 0, ColumnValues::Int(37))];
        let mut state = stmt.inner.lock().unwrap();
        for direct_rpc in [false, true] {
            state.call_returns_status = direct_rpc;
            assert_eq!(
                unsafe {
                    write_back_output_params(
                        &mut state,
                        &[snap(param)],
                        &ParamArrayHeader::default(),
                        &values,
                        Some(19),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(value, if direct_rpc { 19 } else { 37 });
        }
    }

    #[test]
    fn unmatched_named_output_never_falls_back_to_another_binding() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut value = -1i32;
        let param = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&raw mut value).cast(),
            0,
            std::ptr::null_mut(),
        );
        let mut state = stmt.inner.lock().unwrap();
        assert_eq!(
            unsafe {
                write_back_output_params(
                    &mut state,
                    &[None, snap(param)],
                    &ParamArrayHeader::default(),
                    &[returned("@P1", 0, ColumnValues::Int(7))],
                    None,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, -1);
        assert_eq!(
            unsafe {
                write_back_output_params(
                    &mut state,
                    &[None, snap(param)],
                    &ParamArrayHeader::default(),
                    &[returned("", 1, ColumnValues::Int(9))],
                    None,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, 9);
    }

    #[test]
    fn output_error_dominates_warnings_without_losing_diagnostics() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let mut invalid = -1i32;
        let mut truncated = [0u8; 4];
        let mut fractional = -1i32;
        let bindings = [
            snap(output_param(
                SQL_C_SLONG,
                SQL_INTEGER,
                (&raw mut invalid).cast(),
                0,
                std::ptr::null_mut(),
            )),
            snap(output_param(
                SQL_C_CHAR,
                SQL_VARCHAR,
                truncated.as_mut_ptr().cast(),
                4,
                std::ptr::null_mut(),
            )),
            snap(output_param(
                SQL_C_SLONG,
                SQL_INTEGER,
                (&raw mut fractional).cast(),
                0,
                std::ptr::null_mut(),
            )),
        ];
        let values = [
            returned("@P1", 0, ColumnValues::Null),
            returned(
                "@P2",
                1,
                ColumnValues::String(SqlString::new(b"abcdefgh".to_vec(), EncodingType::Utf8)),
            ),
            returned("@P3", 2, ColumnValues::Float(12.75)),
        ];
        let mut state = stmt.inner.lock().unwrap();
        assert_eq!(
            unsafe {
                write_back_output_params(
                    &mut state,
                    &bindings,
                    &ParamArrayHeader::default(),
                    &values,
                    None,
                )
            },
            SQL_ERROR
        );
        let states: Vec<_> = state.diag_records.iter().map(|r| r.sql_state).collect();
        assert_eq!(states, [*b"22002", *b"01004", *b"01S07"]);
        assert_eq!(fractional, 12);
        assert_eq!(&truncated, b"abc\0");
    }

    #[test]
    fn an_integer_output_lands_in_the_bound_buffer() {
        let mut buf = 0i32;
        let mut ind: crate::api::odbc_types::SqlLen = -999;
        let param = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&raw mut buf).cast(),
            size_of::<i32>() as crate::api::odbc_types::SqlLen,
            &raw mut ind,
        );
        let outcome = unsafe { write_value(&param, &ColumnValues::Int(4711), TextOutput::UTF8) };
        assert_eq!(outcome, RowOutcome::Success);
        assert_eq!(buf, 4711);
        assert_eq!(ind, size_of::<i32>() as crate::api::odbc_types::SqlLen);
    }

    /// A returned UDT decodes to `ColumnValues::Bytes` (`decoder.rs`, the
    /// `TdsDataType::Udt` arm), so the write-back leg is the binary one. This
    /// PR made `SQL_PARAM_OUTPUT` + `SQL_SS_UDT` reachable for the first time -
    /// before it, the bind failed `HYC00` for want of a conversion-matrix row -
    /// so pin the leg rather than inferring it from the scalar cases.
    #[test]
    fn a_returned_udt_lands_in_the_bound_binary_buffer() {
        let mut buf = [0u8; 8];
        let mut ind: crate::api::odbc_types::SqlLen = -999;
        let param = output_param(
            crate::api::odbc_types::SQL_C_BINARY,
            crate::api::odbc_types::SQL_SS_UDT,
            buf.as_mut_ptr().cast(),
            buf.len() as crate::api::odbc_types::SqlLen,
            &raw mut ind,
        );
        let payload = vec![0x58u8, 0x59, 0x5A];
        let outcome = unsafe {
            write_value(
                &param,
                &ColumnValues::Bytes(payload.clone()),
                TextOutput::UTF8,
            )
        };
        assert_eq!(outcome, RowOutcome::Success);
        assert_eq!(&buf[..payload.len()], payload.as_slice());
        assert_eq!(ind, payload.len() as crate::api::odbc_types::SqlLen);
    }

    /// A NULL output must be reported through the indicator, not left as
    /// whatever the buffer happened to hold.
    #[test]
    fn a_null_output_sets_the_indicator() {
        let mut buf = 1234i32;
        let mut ind: crate::api::odbc_types::SqlLen = 0;
        let param = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&raw mut buf).cast(),
            size_of::<i32>() as crate::api::odbc_types::SqlLen,
            &raw mut ind,
        );
        assert_eq!(
            unsafe { write_value(&param, &ColumnValues::Null, TextOutput::UTF8) },
            RowOutcome::Success
        );
        assert_eq!(ind, SQL_NULL_DATA as crate::api::odbc_types::SqlLen);
    }

    #[test]
    fn null_outputs_preserve_character_buffers() {
        for target in [SQL_C_CHAR, crate::api::odbc_types::SQL_C_WCHAR] {
            let mut buffer = [0x7Eu8; 32];
            let mut indicator = -99;
            let param = output_param(
                target,
                SQL_VARCHAR,
                buffer.as_mut_ptr().cast(),
                32,
                &raw mut indicator,
            );
            assert_eq!(
                unsafe { write_value(&param, &ColumnValues::Null, TextOutput::UTF8) },
                RowOutcome::Success
            );
            assert_eq!(indicator, SQL_NULL_DATA);
            assert_eq!(buffer, [0x7E; 32]);
        }
    }

    /// A NULL with nowhere to report it is an error, not a silent stale value.
    #[test]
    fn a_null_output_without_an_indicator_is_an_error() {
        let mut buf = 0i32;
        let param = output_param(
            SQL_C_SLONG,
            SQL_INTEGER,
            (&raw mut buf).cast(),
            size_of::<i32>() as crate::api::odbc_types::SqlLen,
            std::ptr::null_mut(),
        );
        assert!(matches!(
            unsafe { write_value(&param, &ColumnValues::Null, TextOutput::UTF8) },
            RowOutcome::Error(_)
        ));
    }

    /// An output value too long for the bound buffer truncates and says so, so
    /// the caller can raise 01004.
    #[test]
    fn an_oversized_output_reports_truncation() {
        let mut buf = [0u8; 4];
        let mut ind: crate::api::odbc_types::SqlLen = 0;
        let param = output_param(
            SQL_C_CHAR,
            SQL_VARCHAR,
            buf.as_mut_ptr().cast(),
            buf.len() as crate::api::odbc_types::SqlLen,
            &raw mut ind,
        );
        let value = ColumnValues::String(SqlString::new(b"abcdefgh".to_vec(), EncodingType::Utf8));
        assert_eq!(
            unsafe { write_value(&param, &value, TextOutput::UTF8) },
            RowOutcome::Info(crate::api::fetch_scroll::RowIssue::StringTruncated)
        );
    }

    #[test]
    fn json_outputs_use_current_bindings_and_deliver_once_with_lengths() {
        use crate::api::odbc_types::{SQL_C_BINARY, SQL_C_DEFAULT, SQL_C_WCHAR, SQL_SS_JSON};
        use mssql_tds::datatypes::sql_json::SqlJson;

        let text = "[\"\u{e9}\u{1f600}\"]";
        for c_type in [SQL_C_CHAR, SQL_C_BINARY, SQL_C_WCHAR, SQL_C_DEFAULT] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut buffer = [0xcc; 64];
            let mut indicator = -99;
            bind(
                &h,
                output_param(
                    c_type,
                    SQL_SS_JSON,
                    buffer.as_mut_ptr().cast(),
                    64,
                    &mut indicator,
                ),
            );
            {
                let mut state = stmt.inner.lock().unwrap();
                state.batch_exhausted = true;
                state.pending_output_params = Some((
                    vec![returned(
                        "@P1",
                        0,
                        ColumnValues::Json(SqlJson::new(text.as_bytes().to_vec())),
                    )],
                    None,
                ));
            }
            assert_eq!(buffer[0], 0xcc);
            assert_eq!(indicator, -99);
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            let expected: Vec<u8> = if matches!(c_type, SQL_C_WCHAR | SQL_C_DEFAULT) {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else {
                text.as_bytes().to_vec()
            };
            assert_eq!(
                indicator,
                crate::api::odbc_types::SqlLen::try_from(expected.len()).unwrap()
            );
            assert_eq!(&buffer[..expected.len()], &expected);
            buffer.fill(0xab);
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
            assert_eq!(buffer, [0xab; 64]);
        }
    }

    #[test]
    fn json_output_truncation_keeps_surrogate_pairs_and_reports_full_length() {
        use crate::api::odbc_types::{SQL_C_WCHAR, SQL_SS_JSON};
        use mssql_tds::datatypes::sql_json::SqlJson;

        let mut buffer = [0xcc; 8];
        let mut indicator = -99;
        let binding = output_param(
            SQL_C_WCHAR,
            SQL_SS_JSON,
            buffer.as_mut_ptr().cast(),
            8,
            &mut indicator,
        );
        let value = ColumnValues::Json(SqlJson::new("[\"\u{1f600}\"]".as_bytes().to_vec()));
        assert_eq!(
            unsafe { write_value(&binding, &value, TextOutput::UTF8) },
            RowOutcome::Info(crate::api::fetch_scroll::RowIssue::StringTruncated)
        );
        assert_eq!(&buffer[..6], &[b'[', 0, b'"', 0, 0, 0]);
        assert_eq!(indicator, 12);
    }

    #[test]
    fn json_utf8_output_truncation_preserves_native_byte_prefixes() {
        use crate::api::odbc_types::SQL_SS_JSON;
        use mssql_tds::datatypes::sql_json::SqlJson;

        let text = "[\"\u{e9}\u{20ac}\u{1f600}\"]";
        let value = ColumnValues::Json(SqlJson::new(text.as_bytes().to_vec()));
        // msodbcsql's matching-code-page SQL_C_CHAR path copies bytes, not characters.
        for capacity in [4, 6, 9] {
            let mut buffer = [0xcc; 16];
            let mut indicator = -99;
            let binding = output_param(
                SQL_C_CHAR,
                SQL_SS_JSON,
                buffer.as_mut_ptr().cast(),
                capacity as crate::api::odbc_types::SqlLen,
                &mut indicator,
            );
            assert_eq!(
                unsafe { write_value(&binding, &value, TextOutput::UTF8) },
                RowOutcome::Info(crate::api::fetch_scroll::RowIssue::StringTruncated)
            );
            assert_eq!(&buffer[..capacity - 1], &text.as_bytes()[..capacity - 1]);
            assert_eq!(buffer[capacity - 1], 0);
            assert_eq!(buffer[capacity], 0xcc);
            assert_eq!(indicator, text.len() as crate::api::odbc_types::SqlLen);
        }
    }
}
