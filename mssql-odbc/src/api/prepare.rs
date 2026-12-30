// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLPrepareW — prepare a SQL statement for later execution.

use tracing::{debug, error};

use mssql_tds::connection::tds_client::PreparedStatement;

use super::escape::translate_and_rewrite;
use super::sqlstate::*;
use super::util::read_utf16_long;
use crate::api::odbc_types::{
    SQL_ERROR, SQL_INVALID_HANDLE, SQL_NTS, SQL_SUCCESS, SqlHandle, SqlInteger, SqlReturn, SqlWChar,
};
use crate::error::{free_errors, post_sql_error};
use crate::handles::dbc::ConnectionState;
use crate::handles::stmt::{
    PreparedPlan, STMT_STATE_CURSOR_OPEN, STMT_STATE_EXEC_CONTEXT, STMT_STATE_EXEC_STARTED,
    STMT_STATE_PREPARED,
};
use crate::handles::{DescHandle, HandleType, StmtHandle, handle_from_raw};

/// Implementation of `SQLPrepareW`.
///
/// Stores the SQL text on the statement for later execution by `SQLExecute`.
/// The server-side prepare is **deferred** to `SQLExecute`. No network I/O happens
/// here.
///
/// # Safety
/// - `statement_handle` must be a valid `StmtHandle` allocated by `SQLAllocHandle`.
/// - `statement_text` must point to a valid UTF-16 buffer readable for `text_length`
///   characters. If `text_length` is `SQL_NTS`, the string must be NUL-terminated.
pub(crate) unsafe fn sql_prepare_w(
    statement_handle: SqlHandle,
    statement_text: *const SqlWChar,
    text_length: SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLPrepareW",
        statement_handle,
        debug!(
            ?statement_handle,
            ?statement_text,
            text_length,
            "SQLPrepareW called",
        ),
        unsafe { sql_prepare_w_impl(statement_handle, statement_text, text_length) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// `statement_text` must be readable for `text_length` UTF-16 code units, or
/// through a NUL terminator when `text_length` is `SQL_NTS`.
unsafe fn sql_prepare_w_impl(
    statement_handle: SqlHandle,
    statement_text: *const SqlWChar,
    text_length: SqlInteger,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLPrepareW: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLPrepareW: handle is not a STMT"
    );

    // The DM rejects null statement_text before calling the driver; see SQLPrepare spec.
    debug_assert!(
        !statement_text.is_null(),
        "SQLPrepareW: statement_text is null — DM should have rejected this"
    );
    debug_assert!(
        text_length == SqlInteger::from(SQL_NTS) || text_length >= 0,
        "SQLPrepareW: invalid text_length ({text_length}) — DM should have rejected this"
    );

    let sql = unsafe { read_utf16_long(statement_text, text_length) };
    sql_prepare_w_safe(stmt, sql)
}

fn sql_prepare_w_safe(stmt: &StmtHandle, sql: String) -> SqlReturn {
    debug!(sql = %sql, "SQLPrepareW: preparing");

    let dbc = stmt.parent_dbc();
    // Read before the locks below: the ARD lock may not be taken beneath STMT.
    let block_cursor = stmt.block_cursor_requested();

    // Lock parent (DBC) before child (STMT) per the crate's lock-ordering rule,
    // and hold both through the store: the state check and the store happen
    // under one continuous STMT lock, so there is no TOCTOU window between them,
    // and the connection-liveness read stays valid through the store. Both are
    // then released before the IPD work below, because the same rule forbids
    // holding a STMT lock while taking a DESC lock.
    let Ok(dbc_state) = dbc.inner.lock() else {
        error!("SQLPrepareW: dbc mutex poisoned");
        return SQL_ERROR;
    };
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLPrepareW: stmt mutex poisoned");
        return SQL_ERROR;
    };
    free_errors(&mut stmt_state);

    if stmt_state.has_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN) {
        error!("SQLPrepareW: statement has an active execute or open cursor");
        post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
        return SQL_ERROR;
    }

    // The prepare requires a live connection.
    if dbc_state.connection_state != ConnectionState::Connected {
        error!("SQLPrepareW: DBC is not connected");
        post_diag(&mut stmt_state, ERR_CONNECTION_DOES_NOT_EXIST);
        return SQL_ERROR;
    }
    let Ok(block_cursor) = block_cursor else {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error reading the row descriptor",
        );
        return SQL_ERROR;
    };

    // Store the SQL text and defer the server-side prepare to SQLExecute.
    // Re-preparing discards any prior prepared text and stale result metadata.
    // A prior prepared handle is orphaned for release at the next execute.
    // Execution adds binding-dependent OUTPUT annotations to the retained SQL.
    let (rewritten_sql, marker_count, _) =
        match translate_and_rewrite(&sql, stmt_state.inert_attrs.noscan()) {
            Ok(parts) => parts,
            Err(e) => {
                error!(error = %e, "SQLPrepareW: escape translation failed");
                post_sql_error(&mut stmt_state, e.state(), 0, e.message());
                return SQL_ERROR;
            }
        };
    stmt_state.orphan_prepared_handle();
    stmt_state.direct_marker_count = None;
    stmt_state.prepared = Some(PreparedPlan {
        stmt: PreparedStatement::new(rewritten_sql),
        marker_count,
        original_sql: sql,
        escape_translation: None,
    });
    stmt_state.parameter_metadata.clear();
    stmt_state.parameter_udt_names.clear();
    stmt_state.clear_result_metadata();
    stmt_state.ended_batch_description = None;
    stmt_state.reset_row_stream();
    stmt_state.clear_state(STMT_STATE_EXEC_CONTEXT);
    if let Some(trace) = &stmt.trace {
        trace.clear_execution();
    }
    stmt_state.call_returns_status = false;
    stmt_state.prepared_block_cursor = block_cursor;
    stmt_state.set_state(STMT_STATE_PREPARED);
    drop(stmt_state);
    drop(dbc_state);
    super::ird::clear_ird_classification(stmt);

    // These names describe the text this prepare just replaced, and a later
    // SQLBindParameter would mark the record explicitly bound - freezing the
    // stale identity in place. Application-set names survive.
    let rc = unsafe { handle_from_raw::<DescHandle>(stmt.ipd) }.clear_auto_filled_udt_names();
    if rc != SQL_SUCCESS {
        error!("SQLPrepareW: could not clear auto-filled UDT names");
        // Re-lock to post: the STMT lock was dropped above, so without this
        // the application gets SQL_ERROR and SQL_NO_DATA from SQLGetDiagRec.
        // Same shape as `sql_free_stmt_reset_params_safe`'s poisoned-APD path.
        if let Ok(mut stmt_state) = stmt.inner.lock() {
            post_sql_error(
                &mut stmt_state,
                SQLSTATE_HY000,
                0,
                "Internal error clearing UDT parameter names",
            );
        }
        return rc;
    }

    debug!("SQLPrepareW: statement prepared (deferred)");
    SQL_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_NTS, SQL_NULL_HANDLE};
    use crate::test_support::TestHandles;

    #[test]
    fn null_handle_returns_invalid_handle() {
        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_prepare_w(SQL_NULL_HANDLE, sql.as_ptr(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn prepare_stores_sql_and_sets_prepared_state() {
        for poison_ard in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            if poison_ard {
                let ard = unsafe { handle_from_raw::<DescHandle>(h.ard()) };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _guard = ard.inner.lock().unwrap();
                    panic!("poison the ard lock");
                }));
            }

            let sql: Vec<u16> = "SELECT 1"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let ret = unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };

            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            if poison_ard {
                // A prepare that cannot read the rowset size changes nothing.
                assert_eq!(ret, SQL_ERROR);
                assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
                assert!(state.prepared.is_none());
                assert!(!state.has_state(STMT_STATE_PREPARED));
                continue;
            }
            assert_eq!(ret, SQL_SUCCESS);
            assert_eq!(
                state.prepared.as_ref().map(|p| p.stmt.sql()),
                Some("SELECT 1")
            );
            assert!(state.has_state(STMT_STATE_PREPARED));
        }
    }

    #[test]
    fn reprepare_orphans_prior_handle_for_unprepare() {
        use crate::handles::stmt::ParameterDescription;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(PreparedPlan {
                escape_translation: None,
                stmt: PreparedStatement::materialized_for_test(
                    "SELECT 1",
                    mssql_tds::connection::tds_client::StatementId::from_raw_for_test(42),
                ),
                marker_count: 0,
                original_sql: String::new(),
            });
            state.set_state(STMT_STATE_PREPARED);
            state.parameter_metadata.push(ParameterDescription {
                data_type: crate::api::odbc_types::SQL_INTEGER,
                parameter_size: 10,
                decimal_digits: 0,
                nullable: crate::api::odbc_types::SQL_NULLABLE,
            });
        }

        let sql: Vec<u16> = "SELECT 2"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_SUCCESS
        );

        let state = stmt.inner.lock().unwrap();
        // The re-prepared statement holds the new SQL with no server handle yet.
        assert_eq!(
            state.prepared.as_ref().map(|p| p.stmt.sql()),
            Some("SELECT 2")
        );
        assert!(state.prepared.as_ref().and_then(|p| p.stmt.id()).is_none());
        assert!(state.parameter_metadata.is_empty());
        // The old statement is queued for release at the next execute.
        let orphaned = state
            .pending_unprepare
            .expect("prior handle queued for release");
        assert_eq!(
            orphaned,
            mssql_tds::connection::tds_client::StatementId::from_raw_for_test(42)
        );
    }

    #[test]
    fn null_statement_text_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();

        let ret = unsafe { sql_prepare_w(h.stmt, std::ptr::null(), SQL_NTS.into()) };
        assert_eq!(ret, SQL_ERROR);
    }

    #[test]
    fn disconnected_dbc_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();

        let sql: Vec<u16> = "SELECT 1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) };
        // DBC is not connected — prepare needs a live connection.
        assert_eq!(ret, SQL_ERROR);
    }

    /// `TextLength` is a `SQLINTEGER`. Read as 16 bits, 40000 and 65536 became
    /// empty text, 70000 a 4464-unit prefix, and 65533 `SQL_NTS`.
    #[test]
    fn prepare_reads_text_length_beyond_i16() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        for len in [32_767, 32_768, 40_000, 65_533, 65_536, 70_000] {
            let (text, buffer) = crate::test_support::padded_statement_text(len);
            let text_length = SqlInteger::try_from(len).unwrap();
            assert_eq!(
                unsafe { crate::api::SQLPrepareW(h.stmt, buffer.as_ptr(), text_length) },
                SQL_SUCCESS,
                "TextLength {len}"
            );
            let state = stmt.inner.lock().unwrap();
            let plan = state.prepared.as_ref().expect("statement prepared");
            assert_eq!(plan.original_sql, text, "TextLength {len}");
            assert_eq!(plan.stmt.sql(), text, "TextLength {len}");
        }
    }

    /// The DM rejects these with HY090 before the driver sees them, so the
    /// driver only asserts the contract, as msodbcsql relies on it too.
    #[cfg(debug_assertions)]
    #[test]
    fn negative_text_length_other_than_nts_violates_dm_contract() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();

        for text_length in [-1, -2, -4, -32_768, SqlInteger::MIN] {
            assert_eq!(
                unsafe { crate::api::SQLPrepareW(h.stmt, sql.as_ptr(), text_length) },
                SQL_ERROR,
                "TextLength {text_length}"
            );
            let state = stmt.inner.lock().unwrap();
            assert!(state.prepared.is_none());
            assert!(!state.has_state(STMT_STATE_PREPARED));
        }

        let terminated: Vec<u16> = "SELECT 1\0".encode_utf16().collect();
        assert_eq!(
            unsafe { crate::api::SQLPrepareW(h.stmt, terminated.as_ptr(), SQL_NTS.into()) },
            SQL_SUCCESS
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.prepared.as_ref().map(|p| p.stmt.sql()),
            Some("SELECT 1")
        );
    }
}
