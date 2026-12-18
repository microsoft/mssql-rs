// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLNumResultCols.

use tracing::{debug, error};

use crate::api::odbc_types::{
    SQL_ERROR, SQL_INVALID_HANDLE, SQL_SUCCESS, SqlHandle, SqlReturn, SqlSmallInt,
};
use crate::api::sqlstate::{ERR_STATEMENT_NOT_PREPARED, post_diag};
use crate::api::util::write_if_some;
use crate::error::free_errors;
use crate::handles::stmt::STMT_STATE_EXEC_CONTEXT;
use crate::handles::{HandleType, StmtHandle, handle_from_raw};

/// Returns the number of columns in the current result set metadata.
///
/// # Safety
/// `statement_handle` must be a valid STMT handle or null.
/// `column_count_ptr`, when non-null, must be writable for one `SqlSmallInt`.
pub(crate) unsafe fn sql_num_result_cols(
    statement_handle: SqlHandle,
    column_count_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLNumResultCols",
        statement_handle,
        debug!(
            ?statement_handle,
            ?column_count_ptr,
            "SQLNumResultCols called",
        ),
        unsafe { sql_num_result_cols_impl(statement_handle, column_count_ptr) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `column_count_ptr`, when non-null, must be writable for one `SqlSmallInt`.
unsafe fn sql_num_result_cols_impl(
    statement_handle: SqlHandle,
    column_count_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLNumResultCols: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLNumResultCols: handle is not a STMT"
    );
    sql_num_result_cols_safe(stmt, column_count_ptr)
}

fn sql_num_result_cols_safe(stmt: &StmtHandle, column_count_ptr: *mut SqlSmallInt) -> SqlReturn {
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLNumResultCols: stmt mutex poisoned");
        return SQL_ERROR;
    };

    free_errors(&mut stmt_state);

    if !stmt_state.has_state(STMT_STATE_EXEC_CONTEXT) {
        if let Some(columns) = stmt_state.described_columns() {
            let column_count = SqlSmallInt::try_from(columns.len()).unwrap_or(SqlSmallInt::MAX);
            unsafe { write_if_some(column_count_ptr, column_count) };
            return SQL_SUCCESS;
        }
        let diag = super::ird::missing_result_diag(&stmt_state, ERR_STATEMENT_NOT_PREPARED);
        post_diag(&mut stmt_state, diag);
        return SQL_ERROR;
    }

    let column_count =
        SqlSmallInt::try_from(stmt_state.column_metadata.len()).unwrap_or(SqlSmallInt::MAX);
    unsafe { write_if_some(column_count_ptr, column_count) };

    SQL_SUCCESS
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::handles::handle_from_raw;
    use crate::handles::stmt::STMT_STATE_EXEC_CONTEXT;
    use crate::test_support::TestHandles;

    #[test]
    fn null_handle_returns_invalid_handle() {
        let mut count = -1;
        let rc = unsafe { sql_num_result_cols(ptr::null_mut(), &mut count) };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    #[test]
    fn null_out_ptr_is_tolerated() {
        let h = TestHandles::with_env_dbc_stmt();

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt_handle
            .inner
            .lock()
            .unwrap()
            .set_state(STMT_STATE_EXEC_CONTEXT);

        let rc: i16 = unsafe { sql_num_result_cols(h.stmt, ptr::null_mut()) };
        assert_eq!(rc, SQL_SUCCESS);
    }

    #[test]
    fn dml_or_ddl_returns_zero_columns() {
        let h = TestHandles::with_env_dbc_stmt();

        let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt_handle
            .inner
            .lock()
            .unwrap()
            .set_state(STMT_STATE_EXEC_CONTEXT);

        let mut count: SqlSmallInt = -1;
        let rc = unsafe { sql_num_result_cols(h.stmt, &mut count) };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(count, 0);
    }

    #[test]
    fn stmt_without_result_reports_not_prepared_unless_prepared_or_executing() {
        use crate::api::sqlstate::ERR_FUNCTION_SEQUENCE;
        use crate::handles::stmt::{STMT_STATE_EXEC_STARTED, STMT_STATE_PREPARED};
        for (flags, expected) in [
            (0, ERR_STATEMENT_NOT_PREPARED),
            (STMT_STATE_PREPARED, ERR_FUNCTION_SEQUENCE),
            (STMT_STATE_EXEC_STARTED, ERR_FUNCTION_SEQUENCE),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt_handle = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt_handle.inner.lock().unwrap().set_state(flags);

            let mut count: SqlSmallInt = -1;
            let rc = unsafe { sql_num_result_cols(h.stmt, &mut count) };
            assert_eq!(rc, SQL_ERROR, "flags {flags:#x}");
            assert_eq!(count, -1, "flags {flags:#x}");

            let stmt_state = stmt_handle.inner.lock().unwrap();
            let [record] = stmt_state.diag_records.as_slice() else {
                panic!("flags {flags:#x}: expected one record");
            };
            assert_eq!(record.sql_state, expected.state, "flags {flags:#x}");
            assert!(record.message.ends_with(expected.text), "flags {flags:#x}");
        }
    }
}
