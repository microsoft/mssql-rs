// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! In-process setup for the MARS fuzz targets; execution uses the exported ODBC API.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mssql_tds::connection::tds_client::TdsClient;

use crate::api::odbc_types::{
    SQL_ATTR_CONNECTION_TIMEOUT, SQL_ATTR_ODBC_VERSION, SQL_ATTR_QUERY_TIMEOUT, SQL_HANDLE_DBC,
    SQL_HANDLE_ENV, SQL_HANDLE_STMT, SQL_NULL_HANDLE, SQL_OV_ODBC3_80, SqlPointer, SqlSmallInt,
};
pub use crate::api::odbc_types::{
    SQL_C_SLONG, SQL_CLOSE, SQL_NO_DATA, SQL_SUCCESS, SqlHandle, SqlLen,
};
use crate::api::{
    SQLAllocHandle, SQLDisconnect, SQLFreeHandle, SQLSetConnectAttrW, SQLSetEnvAttr,
    SQLSetStmtAttrW,
};
use crate::connection::connection_string_parser::parse_connection_string;
use crate::handles::dbc::ConnectionState;
use crate::handles::{DbcHandle, handle_from_raw};

/// Returns the parsed option, warning flag and canonical string, or the rejected key/value.
pub fn parse_mars_keyword(input: &str) -> Result<(Option<bool>, bool, String), (String, String)> {
    parse_connection_string(input)
        .map(|(p, warn)| (p.mars_connection, warn, p.fmt_as_odbc_conn_str()))
        .map_err(|e| (e.key, e.value))
}

/// Installs the already activated client at the same seam as `fuzz_ffi_execute`.
/// The synchronous consumer runs outside Tokio; its two statements share one DBC.
pub fn with_mars_statements<P: Future>(
    start_peer: impl FnOnce() -> (TdsClient, P),
    run: impl FnOnce([SqlHandle; 2], &dyn Fn() -> usize),
) -> P::Output {
    let alloc = |kind: SqlSmallInt, parent| {
        let mut handle = SQL_NULL_HANDLE;
        // SAFETY: parent is null for ENV or the matching live parent; output is writable.
        assert_eq!(
            unsafe { SQLAllocHandle(kind, parent, &mut handle) },
            SQL_SUCCESS
        );
        assert!(!handle.is_null());
        handle
    };
    let env = alloc(SQL_HANDLE_ENV, SQL_NULL_HANDLE);
    // SAFETY: env is live; integer attributes are passed by value.
    assert_eq!(
        unsafe {
            SQLSetEnvAttr(
                env,
                SQL_ATTR_ODBC_VERSION,
                SQL_OV_ODBC3_80 as usize as SqlPointer,
                0,
            )
        },
        SQL_SUCCESS
    );
    let dbc = alloc(SQL_HANDLE_DBC, env);
    // SAFETY: dbc remains allocated through all uses of dbc_ref.
    let dbc_ref = unsafe { handle_from_raw::<DbcHandle>(dbc) };
    let runtime = Arc::clone(&dbc_ref.runtime);
    let (client, peer) = {
        let _entered = runtime.enter();
        start_peer()
    };
    assert!(client.is_mars_enabled());
    {
        let mut state = dbc_ref.inner.lock().unwrap();
        state.wire.install(client);
        state.connection_state = ConnectionState::Connected;
    }

    // SAFETY: dbc and stmts are live; neither integer attribute refers to a buffer.
    unsafe {
        assert_eq!(
            SQLSetConnectAttrW(dbc, SQL_ATTR_CONNECTION_TIMEOUT, 3 as SqlPointer, 0),
            SQL_SUCCESS
        );
    }
    let stmts = [alloc(SQL_HANDLE_STMT, dbc), alloc(SQL_HANDLE_STMT, dbc)];
    for stmt in stmts {
        assert_eq!(
            unsafe { SQLSetStmtAttrW(stmt, SQL_ATTR_QUERY_TIMEOUT, 3 as SqlPointer, 0) },
            SQL_SUCCESS
        );
    }
    let reserved_statements = || {
        let state = dbc_ref.inner.lock().unwrap();
        stmts
            .iter()
            .filter(|&&stmt| state.wire.owns_statement(stmt))
            .count()
    };
    run(stmts, &reserved_statements);
    {
        let state = dbc_ref.inner.lock().unwrap();
        assert!(state.wire.statement_owner().is_none());
        assert_eq!(state.wire.client().unwrap().active_mars_request_count(), 0);
    }
    // SAFETY: no calls are in flight; free both children before disconnect/parent frees.
    unsafe {
        for stmt in stmts {
            assert_eq!(SQLFreeHandle(SQL_HANDLE_STMT, stmt), SQL_SUCCESS);
        }
        assert_eq!(SQLDisconnect(dbc), SQL_SUCCESS);
        assert_eq!(SQLFreeHandle(SQL_HANDLE_DBC, dbc), SQL_SUCCESS);
        assert_eq!(SQLFreeHandle(SQL_HANDLE_ENV, env), SQL_SUCCESS);
    }
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), peer)
            .await
            .expect("ODBC disconnect did not release its SMP peer")
    })
}
