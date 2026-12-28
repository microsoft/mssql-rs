// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLDescribeColW.

use mssql_tds::datatypes::sqldatatypes::TdsDataType;
use tracing::{debug, error};

use crate::api::odbc_types::{
    SQL_BIGINT, SQL_BINARY, SQL_BIT, SQL_CHAR, SQL_DECIMAL, SQL_DOUBLE, SQL_ERROR, SQL_GUID,
    SQL_INTEGER, SQL_INVALID_HANDLE, SQL_LONGVARBINARY, SQL_LONGVARCHAR, SQL_NO_NULLS,
    SQL_NULLABLE, SQL_NUMERIC, SQL_REAL, SQL_SMALLINT, SQL_SS_JSON, SQL_SS_TIME2,
    SQL_SS_TIMESTAMPOFFSET, SQL_SS_UDT, SQL_SS_VARIANT, SQL_SS_VECTOR, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SQL_TINYINT, SQL_TYPE_DATE, SQL_TYPE_TIMESTAMP, SQL_UNKNOWN_TYPE,
    SQL_VARBINARY, SQL_VARCHAR, SQL_WCHAR, SQL_WLONGVARCHAR, SQL_WVARCHAR, SqlHandle, SqlReturn,
    SqlSmallInt, SqlUSmallInt, SqlWChar,
};
use crate::api::sqlstate::{
    ERR_INVALID_DESCRIPTOR_INDEX, ERR_NOT_CURSOR_SPECIFICATION, WARN_STRING_TRUNCATION, post_diag,
};
use crate::api::util::{copy_utf16_with_nul, copy_with_nul, write_if_some};
use crate::error::free_errors;
use crate::handles::{HandleType, StmtHandle, handle_from_raw};

/// Gets metadata for a result-set column.
///
/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`. `column_name`,
/// when non-null, must be writable for `buffer_length` UTF-16 code units. Every
/// other output pointer, when non-null, must be writable for one value of its
/// pointed-to type.
#[allow(clippy::too_many_arguments)]
// Hot export; see `ffi_entry!`.
#[inline(always)]
pub(crate) unsafe fn sql_describe_col_w(
    statement_handle: SqlHandle,
    column_number: SqlUSmallInt,
    column_name: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    name_length_ptr: *mut SqlSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    column_size_ptr: *mut u64,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLDescribeColW",
        statement_handle,
        debug!(
            ?statement_handle,
            column_number,
            ?column_name,
            buffer_length,
            ?name_length_ptr,
            ?data_type_ptr,
            ?column_size_ptr,
            ?decimal_digits_ptr,
            ?nullable_ptr,
            "SQLDescribeColW called",
        ),
        unsafe {
            sql_describe_col_w_impl(
                statement_handle,
                column_number,
                column_name,
                buffer_length,
                name_length_ptr,
                data_type_ptr,
                column_size_ptr,
                decimal_digits_ptr,
                nullable_ptr,
            )
        }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`. `column_name`,
/// when non-null, must be writable for `buffer_length` UTF-16 code units. Every
/// other output pointer, when non-null, must be writable for one value of its
/// pointed-to type.
#[allow(clippy::too_many_arguments)]
unsafe fn sql_describe_col_w_impl(
    statement_handle: SqlHandle,
    column_number: SqlUSmallInt,
    column_name: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    name_length_ptr: *mut SqlSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    column_size_ptr: *mut u64,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLDescribeColW: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLDescribeColW: handle is not a STMT"
    );

    sql_describe_col_w_safe(
        stmt,
        column_number,
        column_name,
        buffer_length,
        name_length_ptr,
        data_type_ptr,
        column_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    )
}

#[allow(clippy::too_many_arguments)]
fn sql_describe_col_w_safe(
    stmt: &StmtHandle,
    column_number: SqlUSmallInt,
    column_name: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    name_length_ptr: *mut SqlSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    column_size_ptr: *mut u64,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    // BufferLength is validated by the DM (SQLSTATE HY090). See:
    // https://learn.microsoft.com/en-us/sql/odbc/reference/syntax/sqldescribecol-function
    debug_assert!(
        buffer_length >= 0,
        "SQLDescribeColW: DM should reject negative buffer_length (HY090)"
    );

    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLDescribeColW: stmt mutex poisoned");
        return SQL_ERROR;
    };

    free_errors(&mut stmt_state);

    let Some(column_count) = stmt_state.described_columns().map(<[_]>::len) else {
        let diag = super::ird::missing_result_diag(&stmt_state, ERR_NOT_CURSOR_SPECIFICATION);
        post_diag(&mut stmt_state, diag);
        return SQL_ERROR;
    };
    // A result without columns is not a cursor specification for any column
    // number: msodbcsql's `GetIRDRec` finds no selection and `SQLDescribeColW`
    // posts 07005 (`sqlcdesc.cpp:7661-7665`, `5526-5531`; measured directly on
    // 18.6.2.1 for columns 0, 1 and 2 after an INSERT).
    if stmt_state.error_result || column_count == 0 {
        post_diag(&mut stmt_state, ERR_NOT_CURSOR_SPECIFICATION);
        return SQL_ERROR;
    }

    if column_number == 0 || column_number as usize > column_count {
        post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
        return SQL_ERROR;
    }

    let meta = &stmt_state.described_columns().unwrap_or_default()[(column_number - 1) as usize];

    let cached_name = stmt_state
        .column_names_utf16
        .get((column_number - 1) as usize);
    let name_len = SqlSmallInt::try_from(
        cached_name.map_or_else(|| meta.column_name.encode_utf16().count(), Vec::len),
    )
    .unwrap_or(SqlSmallInt::MAX);
    unsafe { write_if_some(name_length_ptr, name_len) };

    let truncated = match cached_name {
        // SAFETY: per the SQLDescribeColW contract `column_name` is null or
        // writable for `buffer_length` `SqlWChar`s, and `buffer_length` is
        // nonnegative; both helpers null-check and reserve the terminator.
        Some(name) => unsafe { copy_with_nul(column_name, buffer_length as usize, name) },
        // SAFETY: as above, writing the same buffer from the uncached name.
        None => unsafe {
            copy_utf16_with_nul(column_name, buffer_length as usize, &meta.column_name)
        },
    };

    unsafe { write_if_some(data_type_ptr, odbc_sql_type(meta)) };
    unsafe { write_if_some(column_size_ptr, column_size(meta)) };
    unsafe { write_if_some(decimal_digits_ptr, decimal_digits(meta)) };
    let nullable = if meta.is_nullable() {
        SQL_NULLABLE
    } else {
        SQL_NO_NULLS
    };
    unsafe { write_if_some(nullable_ptr, nullable) };

    if truncated {
        post_diag(&mut stmt_state, WARN_STRING_TRUNCATION);
        SQL_SUCCESS_WITH_INFO
    } else {
        SQL_SUCCESS
    }
}

pub(crate) fn odbc_sql_type(meta: &mssql_tds::query::metadata::ColumnMetadata) -> SqlSmallInt {
    match meta.data_type {
        TdsDataType::Int1 => SQL_TINYINT,
        TdsDataType::Int2 => SQL_SMALLINT,
        TdsDataType::Int4 => SQL_INTEGER,
        TdsDataType::Int8 => SQL_BIGINT,
        TdsDataType::IntN => match meta.type_info.length {
            1 => SQL_TINYINT,
            2 => SQL_SMALLINT,
            4 => SQL_INTEGER,
            8 => SQL_BIGINT,
            _ => SQL_UNKNOWN_TYPE,
        },
        TdsDataType::Bit | TdsDataType::BitN => SQL_BIT,
        TdsDataType::Flt4 => SQL_REAL,
        TdsDataType::Flt8 => SQL_DOUBLE,
        TdsDataType::FltN => match meta.type_info.length {
            4 => SQL_REAL,
            8 => SQL_DOUBLE,
            _ => SQL_UNKNOWN_TYPE,
        },
        TdsDataType::DecimalN => SQL_DECIMAL,
        // msodbcsql's rgbSRV2SQLTYPE maps the legacy fixed SQLDECIMAL token to SQL_NUMERIC.
        TdsDataType::Decimal | TdsDataType::Numeric | TdsDataType::NumericN => SQL_NUMERIC,
        TdsDataType::Money | TdsDataType::Money4 | TdsDataType::MoneyN => SQL_DECIMAL,
        TdsDataType::DateN => SQL_TYPE_DATE,
        // SQL Server's `time` supports up to 7-digit fractional seconds; SQL_TYPE_TIME
        // is limited to second precision. msodbcsql reports SQL_SS_TIME2 (-154).
        TdsDataType::TimeN => SQL_SS_TIME2,
        TdsDataType::DateTime
        | TdsDataType::DateTim4
        | TdsDataType::DateTimeN
        | TdsDataType::DateTime2N => SQL_TYPE_TIMESTAMP,
        // datetimeoffset is a SQL Server-specific type with no ODBC core equivalent;
        // msodbcsql reports SQL_SS_TIMESTAMPOFFSET (-155). See:
        // https://learn.microsoft.com/en-us/sql/relational-databases/native-client-odbc-date-time/data-type-support-for-odbc-date-and-time-improvements
        TdsDataType::DateTimeOffsetN => SQL_SS_TIMESTAMPOFFSET,
        TdsDataType::Char | TdsDataType::BigChar => SQL_CHAR,
        TdsDataType::VarChar | TdsDataType::BigVarChar => SQL_VARCHAR,
        TdsDataType::Text => SQL_LONGVARCHAR,
        TdsDataType::NChar => SQL_WCHAR,
        TdsDataType::NVarChar => SQL_WVARCHAR,
        TdsDataType::NText => SQL_WLONGVARCHAR,
        TdsDataType::Binary | TdsDataType::BigBinary => SQL_BINARY,
        TdsDataType::VarBinary | TdsDataType::BigVarBinary => SQL_VARBINARY,
        TdsDataType::Image => SQL_LONGVARBINARY,
        TdsDataType::Guid => SQL_GUID,
        TdsDataType::Xml => SQL_WLONGVARCHAR,
        TdsDataType::Json => SQL_SS_JSON,
        // mssql-python keys its sql_variant handling off this exact type, so
        // reporting the column as character data hides the variant entirely.
        TdsDataType::SsVariant => SQL_SS_VARIANT,
        TdsDataType::Udt => SQL_SS_UDT,
        TdsDataType::Vector => SQL_SS_VECTOR,
        _ => SQL_UNKNOWN_TYPE,
    }
}

pub(crate) fn column_size(meta: &mssql_tds::query::metadata::ColumnMetadata) -> u64 {
    // CLR UDT metadata is PLP even when MAX_BYTE_SIZE is bounded. Only 0xFFFF
    // carries the unbounded convention used by geography and geometry.
    if meta.data_type == TdsDataType::Udt && meta.type_info.length != usize::from(u16::MAX) {
        return meta.type_info.length as u64;
    }
    // PLP / `*(max)` / xml / json: ColumnSize is "unbounded". Report 0 per ODBC spec
    if meta.is_plp() {
        return 0;
    }
    match meta.data_type {
        TdsDataType::Vector => crate::conversion::vector::metadata_dimensions(meta)
            .map(crate::conversion::vector::buffer_size)
            .map_or(0, |size| size as u64),
        TdsDataType::Int1 => 3,
        TdsDataType::Int2 => 5,
        TdsDataType::Int4 => 10,
        TdsDataType::Int8 => 19,
        // IntN: dispatch on wire length.
        TdsDataType::IntN => match meta.type_info.length {
            1 => 3,
            2 => 5,
            4 => 10,
            8 => 19,
            _ => 0,
        },
        TdsDataType::Bit | TdsDataType::BitN => 1,
        TdsDataType::Flt4 => 7,
        TdsDataType::Flt8 => 15,
        // FltN: 4=real (precision 7), 8=float (precision 15).
        TdsDataType::FltN => match meta.type_info.length {
            4 => 7,
            8 => 15,
            _ => 0,
        },
        TdsDataType::DateN => 10,
        TdsDataType::TimeN => {
            let scale = meta.get_scale().unwrap_or(0) as u64;
            if scale > 0 { 9 + scale } else { 8 }
        }
        // datetime: fixed scale 3, display "yyyy-mm-dd hh:mm:ss.fff" = 23 chars.
        TdsDataType::DateTime => 23,
        // smalldatetime: minute-resolution, fixed scale 0, display "yyyy-mm-dd hh:mm" = 16.
        TdsDataType::DateTim4 => 16,
        TdsDataType::DateTimeN => match meta.type_info.length {
            8 => 23,
            4 => 16,
            _ => 0,
        },
        // datetime2: "yyyy-mm-dd hh:mm:ss[.fffffff]". scale=0 → 19; scale>0 → 20 + scale.
        TdsDataType::DateTime2N => {
            let scale = meta.get_scale().unwrap_or(0) as u64;
            if scale > 0 { 20 + scale } else { 19 }
        }
        // datetimeoffset display: "yyyy-mm-dd hh:mm:ss[.fffffff] ±hh:mm".
        // scale=0 → 26; scale>0 → 27 + scale (extra '.' separator).
        TdsDataType::DateTimeOffsetN => {
            let scale = meta.get_scale().unwrap_or(0) as u64;
            if scale > 0 { 27 + scale } else { 26 }
        }
        // Decimal/Numeric/Money: ColumnSize is precision (max decimal digits).
        TdsDataType::Decimal
        | TdsDataType::DecimalN
        | TdsDataType::Numeric
        | TdsDataType::NumericN
        | TdsDataType::Money
        | TdsDataType::Money4
        | TdsDataType::MoneyN => meta.get_precision().unwrap_or(0) as u64,
        TdsDataType::NChar | TdsDataType::NVarChar | TdsDataType::NText => {
            (meta.type_info.length / 2) as u64
        }
        _ => meta.type_info.length as u64,
    }
}

pub(crate) fn decimal_digits(meta: &mssql_tds::query::metadata::ColumnMetadata) -> SqlSmallInt {
    match meta.data_type {
        // T-SQL `money` and `smallmoney` both have a fixed scale of 4. They are stored
        // as FixedLen/VarLen variants without a scale field, so `get_scale()` returns
        // None - hard-code the spec-mandated value here, mirroring `get_precision()`.
        TdsDataType::Money | TdsDataType::Money4 | TdsDataType::MoneyN => 4,
        TdsDataType::DateTime => 3,
        TdsDataType::DateTim4 => 0,
        TdsDataType::DateTimeN => match meta.type_info.length {
            8 => 3,
            4 => 0,
            _ => 0,
        },
        _ => meta.get_scale().unwrap_or(0) as SqlSmallInt,
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::handles::stmt::STMT_STATE_EXEC_CONTEXT;
    use crate::test_support::TestHandles;
    use mssql_tds::test_client_support::{int_columns, udt_column};

    #[test]
    fn vector_metadata_reports_client_layout_for_both_base_types() {
        use crate::api::odbc_types::{SQL_CA_SS_VECTOR_DIMENSION, SQL_DESC_SCALE, SqlLen};
        use crate::conversion::vector::{buffer_size, vector_column};
        use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
        for (base, subtype) in [(VectorBaseType::Float32, 0), (VectorBaseType::Float16, 1)] {
            for dimensions in [3, usize::from(base.max_dimensions())] {
                let h = TestHandles::with_env_dbc_stmt();
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let column = vector_column(dimensions, base);
                {
                    let mut state = stmt.inner.lock().unwrap();
                    state.set_state(STMT_STATE_EXEC_CONTEXT);
                    state.column_metadata = vec![column.clone()];
                }
                super::super::ird::populate_ird(stmt, &[column], None).unwrap();
                let mut sql_type = 0;
                let mut size = 0;
                let mut scale = -1;
                assert_eq!(
                    unsafe {
                        crate::api::exports::SQLDescribeColW(
                            h.stmt,
                            1,
                            ptr::null_mut(),
                            0,
                            ptr::null_mut(),
                            &mut sql_type,
                            &mut size,
                            &mut scale,
                            ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(sql_type, SQL_SS_VECTOR);
                assert_eq!(size, buffer_size(dimensions) as u64);
                assert_eq!(scale, subtype);
                for (field, expected) in [
                    (SQL_DESC_SCALE, SqlLen::from(subtype)),
                    (SQL_CA_SS_VECTOR_DIMENSION, dimensions as SqlLen),
                    (
                        crate::api::odbc_types::SQL_DESC_DISPLAY_SIZE,
                        dimensions as SqlLen * 18,
                    ),
                ] {
                    let mut value = -1;
                    assert_eq!(
                        unsafe {
                            crate::api::exports::SQLColAttributeW(
                                h.stmt,
                                1,
                                field,
                                ptr::null_mut(),
                                0,
                                ptr::null_mut(),
                                &mut value,
                            )
                        },
                        SQL_SUCCESS
                    );
                    assert_eq!(value, expected);
                }
            }
        }
    }

    /// Calls `sql_describe_col_w` with default-ish out pointers. Intended for
    /// error-path tests where the values of the out params are irrelevant.
    ///
    /// # Safety
    /// `stmt` must be null or point to a live `StmtHandle`.
    unsafe fn describe(stmt: SqlHandle, column_number: SqlUSmallInt) -> SqlReturn {
        let mut data_type: SqlSmallInt = 0;
        let mut col_size: u64 = 0;
        let mut dec_digits: SqlSmallInt = 0;
        let mut nullable: SqlSmallInt = 0;
        unsafe {
            sql_describe_col_w(
                stmt,
                column_number,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut data_type,
                &mut col_size,
                &mut dec_digits,
                &mut nullable,
            )
        }
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let rc = unsafe { describe(ptr::null_mut(), 1) };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    #[test]
    fn udt_column_reports_sql_ss_udt_metadata() {
        for (max_byte_size, expected_column_size) in [(u16::MAX, 0), (892, 892)] {
            let meta = udt_column(max_byte_size);

            assert!(meta.is_plp());
            assert_eq!(odbc_sql_type(&meta), SQL_SS_UDT);
            assert_eq!(column_size(&meta), expected_column_size);
            assert_eq!(decimal_digits(&meta), 0);
        }
    }

    #[test]
    fn decimal_numeric_and_money_types_match_msodbcsql() {
        let mut columns = int_columns(1);
        let meta = &mut columns[0];

        for (tds_type, length, sql_type) in [
            (TdsDataType::Decimal, 17, SQL_NUMERIC),
            (TdsDataType::DecimalN, 17, SQL_DECIMAL),
            (TdsDataType::Numeric, 17, SQL_NUMERIC),
            (TdsDataType::NumericN, 17, SQL_NUMERIC),
            (TdsDataType::Money, 8, SQL_DECIMAL),
            (TdsDataType::Money4, 4, SQL_DECIMAL),
            (TdsDataType::MoneyN, 8, SQL_DECIMAL),
        ] {
            meta.data_type = tds_type;
            meta.type_info.tds_type = tds_type;
            meta.type_info.length = length;

            assert_eq!(odbc_sql_type(meta), sql_type, "{tds_type:?}");
        }
    }

    #[test]
    fn stmt_without_result_reports_not_cursor_specification_unless_prepared_or_executing() {
        use crate::api::sqlstate::ERR_FUNCTION_SEQUENCE;
        use crate::handles::stmt::{STMT_STATE_EXEC_STARTED, STMT_STATE_PREPARED};
        for (flags, expected) in [
            (0, ERR_NOT_CURSOR_SPECIFICATION),
            (STMT_STATE_PREPARED, ERR_FUNCTION_SEQUENCE),
            (STMT_STATE_EXEC_STARTED, ERR_FUNCTION_SEQUENCE),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt_handle.inner.lock().unwrap().set_state(flags);

            for column_number in [0, 1] {
                let rc = unsafe { describe(h.stmt, column_number) };
                assert_eq!(rc, SQL_ERROR, "flags {flags:#x} column {column_number}");

                let stmt_state = stmt_handle.inner.lock().unwrap();
                let [record] = stmt_state.diag_records.as_slice() else {
                    panic!("flags {flags:#x}: expected one record");
                };
                assert_eq!(record.sql_state, expected.state, "flags {flags:#x}");
            }
        }
    }

    #[test]
    fn result_without_columns_is_not_a_cursor_specification() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt_handle
            .inner
            .lock()
            .unwrap()
            .set_state(STMT_STATE_EXEC_CONTEXT);

        for column_number in [0, 1, 2] {
            let rc = unsafe { describe(h.stmt, column_number) };
            assert_eq!(rc, SQL_ERROR, "column {column_number}");
            let stmt_state = stmt_handle.inner.lock().unwrap();
            let [record] = stmt_state.diag_records.as_slice() else {
                panic!("column {column_number}: expected one record");
            };
            assert_eq!(
                record.sql_state, ERR_NOT_CURSOR_SPECIFICATION.state,
                "column {column_number}"
            );
        }
    }

    #[test]
    fn column_out_of_range_is_invalid_descriptor_index() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt_handle.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_CONTEXT);
            state.column_metadata = int_columns(1);
        }

        for column_number in [0, 2] {
            let rc = unsafe { describe(h.stmt, column_number) };
            assert_eq!(rc, SQL_ERROR, "column {column_number}");
            let stmt_state = stmt_handle.inner.lock().unwrap();
            let [record] = stmt_state.diag_records.as_slice() else {
                panic!("column {column_number}: expected one record");
            };
            assert_eq!(
                record.sql_state, ERR_INVALID_DESCRIPTOR_INDEX.state,
                "column {column_number}"
            );
        }
    }

    #[test]
    fn uncached_column_name_is_encoded_on_demand() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_CONTEXT);
            state.column_metadata = int_columns(1);
            assert!(state.column_names_utf16.is_empty());
        }

        let mut name = [0_u16; 3];
        let mut name_len = 0;
        let rc = unsafe {
            sql_describe_col_w(
                h.stmt,
                1,
                name.as_mut_ptr(),
                SqlSmallInt::try_from(name.len()).unwrap(),
                &mut name_len,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };

        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(name, [u16::from(b'c'), u16::from(b'1'), 0]);
        assert_eq!(name_len, 2);
    }
}
