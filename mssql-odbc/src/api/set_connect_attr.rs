// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLSetConnectAttrW and the Unix SQLSetConnectAttr shim.
//!
//! Handles the msodbcsql-specific `SQL_COPT_SS_ACCESS_TOKEN` attribute (a
//! pre-acquired Entra access token), `SQL_ATTR_LOGIN_TIMEOUT` (the login
//! deadline applied at connect time), `SQL_ATTR_CURRENT_CATALOG` (the current
//! database, which sends `USE` when connected), and `SQL_ATTR_QUERY_TIMEOUT`
//! (the statement option in its connection-wide form).
//! `SQL_ATTR_CONNECTION_TIMEOUT` bounds connection-owned network requests and
//! supplies the separate cancellation settlement budget.

use tracing::{debug, error};

use super::current_catalog::set_current_catalog;
use super::driver_connect::{MAX_PACKET_SIZE, MIN_PACKET_SIZE};
use super::set_stmt_attr::clamp_query_timeout;
use super::sqlstate::*;
use super::txn::{reset_connection, set_autocommit, set_txn_isolation};
use crate::api::attributes::{AttrOp, AttrScope, unimplemented_attr_diag};
#[cfg(not(windows))]
use crate::api::odbc_types::SYSNAMELEN;
use crate::api::odbc_types::{
    DATACLASSIFICATION_VERSION_MAX, SQL_ATTR_ACCESS_MODE, SQL_ATTR_ANSI_APP, SQL_ATTR_AUTOCOMMIT,
    SQL_ATTR_CONNECTION_TIMEOUT, SQL_ATTR_CURRENT_CATALOG, SQL_ATTR_LOGIN_TIMEOUT,
    SQL_ATTR_MAX_LENGTH, SQL_ATTR_PACKET_SIZE, SQL_ATTR_QUERY_TIMEOUT, SQL_ATTR_RESET_CONNECTION,
    SQL_ATTR_TXN_ISOLATION, SQL_COPT_SS_ACCESS_TOKEN, SQL_COPT_SS_AUTOBEGINTXN,
    SQL_COPT_SS_DATACLASSIFICATION_VERSION, SQL_COPT_SS_ENCRYPT, SQL_COPT_SS_INTEGRATED_SECURITY,
    SQL_COPT_SS_LONGASMAX, SQL_COPT_SS_MULTISUBNET_FAILOVER, SQL_COPT_SS_REGISTERED_APPLICATION,
    SQL_COPT_SS_RESET_CONNECTION, SQL_COPT_SS_TNIR, SQL_COPT_SS_TRUST_SERVER_CERTIFICATE,
    SQL_COPT_SS_TXN_ISOLATION, SQL_COPT_SS_USER_DATA, SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
    SQL_COPT_SS_WARN_ON_CP_ERROR, SQL_EN_OFF, SQL_EN_ON, SQL_EN_STRICT, SQL_ERROR,
    SQL_INVALID_HANDLE, SQL_NTS, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SQL_WARN_NO, SQL_WARN_YES,
    SqlHandle, SqlInteger, SqlPointer, SqlReturn, SqlWChar,
};
use crate::api::odbc_types::{
    MAX_ATTACH_DB_FILE_PATH, MAX_SPN, SQL_AU_AD_SPA, SQL_AU_RESET, SQL_COPT_SS_APPLICATION_INTENT,
    SQL_COPT_SS_ATTACHDBFILENAME, SQL_COPT_SS_AUTHENTICATION, SQL_COPT_SS_SERVER_SPN,
};
use crate::connection::connection_string_parser::{
    APPLICATION_INTENT_VALUES, DEFAULT_APPLICATION_INTENT_ATTR,
};
use crate::error::{free_errors, post_sql_error};
use crate::handles::dbc::{AuthenticationAttr, ConnectionState, DbcState};
use crate::handles::{DbcHandle, HandleType, StmtHandle, handle_from_raw};

/// Largest login timeout the driver accepts, in seconds.
///
/// Matches msodbcsql's `MAX_QUERY_TIMEOUT` (`0xfffe`, `tds/TdsParser.h:99`),
/// which it applies to `SQL_ATTR_LOGIN_TIMEOUT` in `sqlcmisc.cpp:1735`.
const MAX_LOGIN_TIMEOUT_SECS: u64 = 0xfffe;

/// Sets a connection attribute.
///
/// For `SQL_COPT_SS_ACCESS_TOKEN`, `string_length` is ignored: real ODBC callers
/// pass `SQL_IS_POINTER` and the token length comes from the `ACCESSTOKEN`
/// struct's own `dataSize` field (matching msodbcsql). Unrecognized attribute
/// identifiers return `HY092` rather than silently succeeding.
///
/// # Safety
/// - `connection_handle` must be a valid `DbcHandle` from `SQLAllocHandle`.
/// - For `SQL_COPT_SS_ACCESS_TOKEN`, `value_ptr` must point to an ACCESSTOKEN
///   struct: a 4-byte native-endian length prefix followed by that many bytes
///   of the UTF-16-LE-encoded access token.
/// - For character attributes, a non-null `value_ptr` must point to
///   `string_length` readable bytes of UTF-16 or to a NUL-terminated wide
///   string when `string_length` is `SQL_NTS`. `SQL_COPT_SS_SERVER_SPN`
///   ignores `string_length` and must always be NUL-terminated.
pub(crate) unsafe fn sql_set_connect_attr_w(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLSetConnectAttrW",
        connection_handle,
        debug!(
            ?connection_handle,
            attribute,
            ?value_ptr,
            string_length,
            "SQLSetConnectAttrW called",
        ),
        unsafe {
            sql_set_connect_attr_w_impl(connection_handle, attribute, value_ptr, string_length)
        }
    )
}

/// Unix ANSI entry point used by unixODBC to replay pre-connect attributes.
///
/// unixODBC converts `SQL_NTS` strings to ANSI but can replay explicit-length
/// wide strings byte-for-byte through this entry point.
///
/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`. For
/// character attributes, `value_ptr` must be readable for `string_length`
/// bytes, or through a NUL terminator when `string_length` is `SQL_NTS`. Other
/// attributes must satisfy the corresponding `SQLSetConnectAttrW` pointer
/// contract.
#[cfg(not(windows))]
pub(crate) unsafe fn sql_set_connect_attr(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLSetConnectAttr",
        connection_handle,
        debug!(
            ?connection_handle,
            attribute,
            ?value_ptr,
            string_length,
            "SQLSetConnectAttr called",
        ),
        unsafe {
            sql_set_connect_attr_impl(connection_handle, attribute, value_ptr, string_length)
        }
    )
}

/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`. For
/// character attributes, `value_ptr` must be readable for `string_length`
/// bytes, or through a NUL terminator when `string_length` is `SQL_NTS`. Other
/// attributes must satisfy the corresponding `SQLSetConnectAttrW` pointer
/// contract.
#[cfg(not(windows))]
unsafe fn sql_set_connect_attr_impl(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    let replay = match attribute {
        SQL_COPT_SS_SERVER_SPN => Some((MAX_SPN, Some(true))),
        SQL_COPT_SS_APPLICATION_INTENT => Some((DEFAULT_APPLICATION_INTENT_ATTR.len(), Some(true))),
        SQL_COPT_SS_ATTACHDBFILENAME => Some((MAX_ATTACH_DB_FILE_PATH, Some(false))),
        SQL_ATTR_CURRENT_CATALOG | SQL_COPT_SS_VECTOR_TYPE_SUPPORT => Some((SYSNAMELEN, None)),
        _ => None,
    };
    let Some((limit, vendor_padding)) =
        replay.filter(|_| !connection_handle.is_null() && !value_ptr.is_null())
    else {
        return unsafe {
            sql_set_connect_attr_w_impl(connection_handle, attribute, value_ptr, string_length)
        };
    };

    // Like msodbcsql's Unix SQLSetConnectAttr, check the byte length before the
    // connection-state gate or any decoding.
    let byte_len = if string_length == SqlInteger::from(SQL_NTS) {
        // SAFETY: SQL_NTS requires a NUL-terminated SQLCHAR string, and the
        // scan stops at its terminator or one byte past the ceiling.
        Some(unsafe { bounded_strlen(value_ptr.cast(), MAX_REPLAY_BYTES + 1) })
    } else {
        usize::try_from(string_length).ok()
    };
    let Some(byte_len) = byte_len.filter(|&len| len <= MAX_REPLAY_BYTES) else {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
        let Ok(mut state) = dbc.inner.lock() else {
            error!("SQLSetConnectAttr: dbc mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut state);
        post_diag(&mut state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return SQL_ERROR;
    };
    // SAFETY: an explicit length requires that many readable bytes, and an
    // SQL_NTS string has `byte_len` bytes before its terminator.
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(value_ptr.cast(), byte_len) };
    let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
    let client_encoding = match dbc.inner.lock() {
        Ok(state) => state.client_encoding,
        Err(_) => {
            error!("SQLSetConnectAttr: dbc mutex poisoned");
            return SQL_ERROR;
        }
    };
    let wide = if attribute == SQL_COPT_SS_ATTACHDBFILENAME
        && !(string_length >= 0 && bytes.contains(&0))
    {
        client_encoding
            .decode_lossy(bytes)
            .map(|text| text.encode_utf16().take(limit + 1).collect())
    } else if let Some(allow_ansi_nul_padding) = vendor_padding
        && string_length >= 0
    {
        decode_vendor_string_replay(bytes, limit, allow_ansi_nul_padding, client_encoding)
    } else {
        client_encoding
            .decode_lossy(bytes)
            .map(|text| text.encode_utf16().take(limit + 1).collect())
    };
    let mut wide = match wide {
        Ok(wide) => wide,
        Err(error) => {
            let Ok(mut state) = dbc.inner.lock() else {
                error!("SQLSetConnectAttr: dbc mutex poisoned");
                return SQL_ERROR;
            };
            free_errors(&mut state);
            post_diag(&mut state, error.into());
            return SQL_ERROR;
        }
    };
    let wide_byte_len = (wide.len() * size_of::<SqlWChar>()) as SqlInteger;
    // SERVER_SPN is read up to its NUL terminator rather than by length.
    wide.push(0);

    unsafe {
        sql_set_connect_attr_w_impl(
            connection_handle,
            attribute,
            wide.as_ptr() as SqlPointer,
            wide_byte_len,
        )
    }
}

/// msodbcsql's `ATTR_VALUE_MAX_CHARS`: the largest replayed pre-connect string,
/// in bytes, that its Unix `SQLSetConnectAttr` accepts (`sqlcmisc.cpp`).
/// `_MAX_PATH` is `FILENAME_MAX` off Windows and dominates its other terms
/// except `MAX_SPN`.
#[cfg(not(windows))]
const MAX_REPLAY_BYTES: usize = {
    let path = libc::FILENAME_MAX as usize;
    if path > MAX_SPN { path } else { MAX_SPN }
};

/// Returns the length of the NUL-terminated string at `ptr`, or `limit` if no
/// terminator appears in its first `limit` bytes.
///
/// # Safety
/// `ptr` must be readable through its NUL terminator or for `limit` bytes.
#[cfg(not(windows))]
unsafe fn bounded_strlen(ptr: *const u8, limit: usize) -> usize {
    (0..limit)
        .find(|&i| unsafe { *ptr.add(i) } == 0)
        .unwrap_or(limit)
}

#[cfg(not(windows))]
fn decode_vendor_string_replay(
    bytes: &[u8],
    limit: usize,
    allow_ansi_nul_padding: bool,
    client_encoding: crate::conversion::client_encoding::ClientEncoding,
) -> Result<Vec<SqlWChar>, crate::conversion::error::ConvError> {
    let (text, padding) = bytes.split_at(bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len()));
    // For attach files, follow native's memchr rule: any NUL inside an
    // explicit byte count selects wide replay. SPN and intent keep their
    // existing ANSI padding exception, a divergence from native.
    if padding.is_empty() || (allow_ansi_nul_padding && padding.iter().all(|&b| b == 0)) {
        match client_encoding.decode(text) {
            Ok(ansi) => {
                return Ok(ansi.encode_utf16().take(limit + 1).collect());
            }
            Err(crate::conversion::error::ConvError::InvalidCharacterValue) => {}
            Err(error) => return Err(error),
        }
    }

    // An odd trailing byte cannot complete a UTF-16 unit; msodbcsql has no
    // diagnostic for it either, since its wide setter reads to the terminator.
    let (units, _) = bytes.as_chunks::<2>();
    if units.is_empty() {
        return client_encoding
            .decode_lossy(text)
            .map(|ansi| ansi.encode_utf16().take(limit + 1).collect());
    }
    Ok(units
        .iter()
        .copied()
        .map(SqlWChar::from_ne_bytes)
        .take_while(|&unit| unit != 0)
        .take(limit + 1)
        .collect())
}

/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`. For
/// `SQL_COPT_SS_ACCESS_TOKEN`, `value_ptr` must point to a four-byte
/// native-endian length followed by that many readable token bytes. For
/// character attributes, it must be readable for `string_length` bytes or
/// through a wide NUL when `string_length` is `SQL_NTS` or the attribute is
/// `SQL_COPT_SS_SERVER_SPN`.
unsafe fn sql_set_connect_attr_w_impl(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    if connection_handle.is_null() {
        error!("SQLSetConnectAttrW: connection_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
    debug_assert_eq!(
        dbc.object_type,
        HandleType::Dbc,
        "SQLSetConnectAttrW: handle is not a DBC"
    );

    // The transaction attributes talk to the server, which must not happen while
    // the DBC mutex is held, so they manage their own locking.
    match attribute {
        SQL_ATTR_ACCESS_MODE => {
            return super::database_read_only::set_access_mode(dbc, value_ptr as usize as u32);
        }
        SQL_ATTR_AUTOCOMMIT => return set_autocommit(dbc, value_ptr as usize as u64),
        // Both spellings drive the same session setting. The vendor attribute is
        // the only one that can carry SQL_TXN_SS_SNAPSHOT, because the Driver
        // Manager screens SQL_ATTR_TXN_ISOLATION down to the four standard bits.
        SQL_ATTR_TXN_ISOLATION | SQL_COPT_SS_TXN_ISOLATION => {
            return set_txn_isolation(dbc, value_ptr as usize as u64);
        }
        // Pool-reuse reset: rolls back any live local transaction and arms the
        // RESETCONNECTION bit, so it must not run under the DBC mutex either.
        SQL_ATTR_RESET_CONNECTION | SQL_COPT_SS_RESET_CONNECTION => {
            return reset_connection(dbc, value_ptr as usize as u64);
        }
        // Sends `USE` when connected — likewise not under the mutex.
        SQL_ATTR_CURRENT_CATALOG => {
            return unsafe { set_current_catalog(dbc, value_ptr, string_length) };
        }
        // Manages its own DBC-to-STMT locking; call before taking the outer DBC guard.
        SQL_ATTR_QUERY_TIMEOUT => return set_query_timeout(dbc, value_ptr as usize as u64),
        _ => {}
    }

    let Ok(mut state) = dbc.inner.lock() else {
        error!("SQLSetConnectAttrW: dbc mutex poisoned");
        return SQL_ERROR;
    };
    free_errors(&mut state);
    match attribute {
        SQL_ATTR_MAX_LENGTH => {
            let requested = value_ptr as usize;
            let effective = super::set_stmt_attr::clamp_max_length(requested);
            state.stmt_max_length = effective;
            for &raw in &state.statements {
                // SAFETY: the held DBC lock prevents child handle removal.
                let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
                stmt.max_length
                    .store(effective, std::sync::atomic::Ordering::Relaxed);
            }
            if effective != requested {
                post_diag(&mut state, WARN_OPTION_VALUE_CHANGED);
                return SQL_SUCCESS_WITH_INFO;
            }
            SQL_SUCCESS
        }
        // msodbcsql sqlcmisc.cpp: SQL_COPT_SS_REGISTERED_APPLICATION checks
        // connection state before validating the pointer-sized integer.
        SQL_COPT_SS_REGISTERED_APPLICATION => {
            if state.connection_state != ConnectionState::Disconnected {
                post_diag(&mut state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
                return SQL_ERROR;
            }

            let Ok(id) = u16::try_from(value_ptr as usize) else {
                post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            };
            state.registered_application = id;
            SQL_SUCCESS
        }
        SQL_COPT_SS_ACCESS_TOKEN => {
            // The access token is a pre-connect attribute; reject it once a
            // connection attempt has started. msodbcsql posts HY011 ("attribute
            // cannot be set now") for this case (sqlcmisc.cpp), not HY010.
            if state.connection_state != ConnectionState::Disconnected {
                error!("SQLSetConnectAttrW: SQL_COPT_SS_ACCESS_TOKEN set after connect");
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY011,
                    0,
                    "SQL_COPT_SS_ACCESS_TOKEN must be set before connecting",
                );
                return SQL_ERROR;
            }
            if value_ptr.is_null() {
                error!("SQLSetConnectAttrW: SQL_COPT_SS_ACCESS_TOKEN value is null");
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY009,
                    0,
                    "SQL_COPT_SS_ACCESS_TOKEN value pointer is null",
                );
                return SQL_ERROR;
            }
            match unsafe { decode_access_token(value_ptr) } {
                Some(token) => {
                    state.access_token = Some(token);
                    debug!("SQLSetConnectAttrW: access token stored");
                    SQL_SUCCESS
                }
                None => {
                    error!("SQLSetConnectAttrW: malformed SQL_COPT_SS_ACCESS_TOKEN structure");
                    post_sql_error(
                        &mut state,
                        SQLSTATE_HY024,
                        0,
                        "Malformed SQL_COPT_SS_ACCESS_TOKEN structure",
                    );
                    SQL_ERROR
                }
            }
        }
        SQL_COPT_SS_VECTOR_TYPE_SUPPORT => {
            // msodbcsql validates the length before the connection state
            // (`sqlcmisc.cpp:1686-1688`, then `:2316`).
            if !value_ptr.is_null()
                && string_length < 0
                && string_length != SqlInteger::from(SQL_NTS)
            {
                post_diag(&mut state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                return SQL_ERROR;
            }
            if state.connection_state != ConnectionState::Disconnected {
                post_diag(&mut state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
                return SQL_ERROR;
            }
            // SAFETY: the caller's string is readable for `string_length` bytes,
            // or through its terminator for SQL_NTS; NULL selects the default OFF.
            let version = unsafe { decode_vector_type_support(value_ptr, string_length) };
            let Some(version) = version else {
                post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            };
            state.vendor_overrides.vector_type_support = Some(version);
            SQL_SUCCESS
        }
        SQL_COPT_SS_AUTHENTICATION => set_authentication(&mut state, value_ptr as usize),
        SQL_COPT_SS_SERVER_SPN => {
            // SAFETY: the wide setter contract requires a NUL-terminated SPN.
            unsafe { set_server_spn(&mut state, value_ptr) }
        }
        SQL_COPT_SS_APPLICATION_INTENT => {
            // SAFETY: the caller supplies the wide buffer described by string_length.
            unsafe { set_application_intent(&mut state, value_ptr, string_length) }
        }
        SQL_COPT_SS_ATTACHDBFILENAME => {
            // SAFETY: the caller supplies the wide buffer described by string_length.
            unsafe { set_attach_db_file(&mut state, value_ptr, string_length) }
        }
        // The attribute forms of Encrypt / TrustServerCertificate /
        // Trusted_Connection. All three are pre-connect only (measured: HY011
        // afterwards, like the access token) and all three override the keyword
        // rather than yielding to it -- see `VendorConnOverrides`.
        SQL_COPT_SS_ENCRYPT
        | SQL_COPT_SS_TRUST_SERVER_CERTIFICATE
        | SQL_COPT_SS_INTEGRATED_SECURITY => {
            if state.connection_state != ConnectionState::Disconnected {
                error!(
                    attribute,
                    "SQLSetConnectAttrW: vendor attribute set after connect"
                );
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY011,
                    0,
                    "Attribute must be set before connecting",
                );
                return SQL_ERROR;
            }
            let value = value_ptr as usize as u64;
            let overrides = &mut state.vendor_overrides;
            match attribute {
                SQL_COPT_SS_ENCRYPT => overrides.encrypt = Some(normalize_encrypt(value)),
                SQL_COPT_SS_TRUST_SERVER_CERTIFICATE => {
                    overrides.trust_server_certificate = Some(u32::from(value != 0));
                }
                _ => overrides.integrated_security = Some(u32::from(value != 0)),
            }
            debug!(
                attribute,
                value, "SQLSetConnectAttrW: vendor override stored"
            );
            SQL_SUCCESS
        }
        // The attribute forms of MultiSubnetFailover and
        // TransparentNetworkIPResolution. msodbcsql handles both in one arm
        // (`sqlcmisc.cpp`): `HY011` once connected, `HY024` above `SQL_IS_ON`.
        // MSF overrides its keyword; TNIR off is only a compatibility no-op.
        SQL_COPT_SS_MULTISUBNET_FAILOVER | SQL_COPT_SS_TNIR => {
            if state.connection_state != ConnectionState::Disconnected {
                error!(
                    attribute,
                    "SQLSetConnectAttrW: vendor attribute set after connect"
                );
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY011,
                    0,
                    "Attribute must be set before connecting",
                );
                return SQL_ERROR;
            }
            let value = value_ptr as usize as u64;
            let Ok(value @ 0..=1) = u32::try_from(value) else {
                error!(attribute, value, "SQLSetConnectAttrW: invalid on/off value");
                post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            };
            if attribute == SQL_COPT_SS_TNIR {
                if value != 0 {
                    error!("SQLSetConnectAttrW: TNIR is not supported; use MultiSubnetFailover");
                    post_diag(&mut state, ERR_TNIR_NOT_SUPPORTED);
                    return SQL_ERROR;
                }
                return SQL_SUCCESS;
            }
            let overrides = &mut state.vendor_overrides;
            overrides.multi_subnet_failover = Some(value);
            debug!(
                attribute,
                value, "SQLSetConnectAttrW: vendor override stored"
            );
            SQL_SUCCESS
        }
        // msodbcsql (`sqlcmisc.cpp:2871`) takes the low DWORD, accepts
        // 1..=DATACLASSIFICATION_VERSION_MAX and answers HY024 otherwise, with
        // no connection-state gate: a value set while connected is stored and
        // requested at the next login.
        SQL_COPT_SS_DATACLASSIFICATION_VERSION => {
            // Deliberate truncation, as msodbcsql's static_cast<DWORD>.
            let version = value_ptr.addr() as u32;
            match u8::try_from(version) {
                Ok(version @ 1..=DATACLASSIFICATION_VERSION_MAX) => {
                    state.data_classification_version = version;
                    SQL_SUCCESS
                }
                _ => {
                    error!(
                        version,
                        "SQLSetConnectAttrW: invalid SQL_COPT_SS_DATACLASSIFICATION_VERSION"
                    );
                    post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
                    SQL_ERROR
                }
            }
        }
        SQL_COPT_SS_LONGASMAX => {
            let value = value_ptr.addr();
            state.vendor_overrides.long_as_max = Some(value);
            if let Some(settings) = state.effective_vendor_settings.as_mut() {
                settings.long_as_max = Some(value);
            }
            // Existing prepared handles retain their declarations, as in
            // msodbcsql. New executions snapshot this setting for their values.
            SQL_SUCCESS
        }
        // Unchecked, as on msodbcsql. `SQLEndTran` reads it as a `BOOL`
        // (`sqlctran.cpp:43,50`), so only the low 32 bits count.
        SQL_COPT_SS_AUTOBEGINTXN => {
            state.auto_begin_txn = value_ptr.addr() as u32 != 0;
            SQL_SUCCESS
        }
        // Unchecked and accepted in any connection state, as on msodbcsql
        // (`sqlcmisc.cpp`, "Options which have no checking"). Stored at full
        // width; only the getter narrows it.
        SQL_COPT_SS_USER_DATA => {
            state.user_data = value_ptr.addr();
            SQL_SUCCESS
        }
        // Settable at any time, before or after connect: it changes only how the
        // driver reports a substitution, never how the connection is made.
        //
        // Only SQL_WARN_NO / SQL_WARN_YES are legal, and anything else is
        // HY024 (msodbcsql `sqlcmisc.cpp:2473`). Measured on retail 18.6.2.1:
        // value 7 answers HY024 after connect, but is accepted silently
        // *before* connect -- `dbcinfotoken.cpp:171` guards a path
        // SQLSetConnectAttr does not reach. This driver validates in both
        // states: storing an out-of-range value as "off" would make a typo read
        // back as a deliberate setting. See parity-deviations entry 23.
        SQL_COPT_SS_WARN_ON_CP_ERROR => {
            let value = value_ptr as usize as u64;
            if value != SQL_WARN_NO && value != SQL_WARN_YES {
                error!(
                    value,
                    "SQLSetConnectAttrW: invalid SQL_COPT_SS_WARN_ON_CP_ERROR value"
                );
                post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
                return SQL_ERROR;
            }
            state.warn_on_cp_error = value == SQL_WARN_YES;
            for &raw in &state.statements {
                // SAFETY: the DBC owns its statements; its lock prevents
                // removal while the child setting is updated.
                let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
                let Ok(mut stmt_state) = stmt.inner.lock() else {
                    error!(
                        "SQLSetConnectAttrW: stmt mutex poisoned while setting code-page warnings"
                    );
                    post_diag(&mut state, ERR_INTERNAL_CONVERSION);
                    return SQL_ERROR;
                };
                stmt_state.text_output.warn_on_loss = state.warn_on_cp_error;
            }
            debug!(
                value,
                "SQLSetConnectAttrW: warn-on-code-page-error preference stored"
            );
            SQL_SUCCESS
        }
        SQL_ATTR_LOGIN_TIMEOUT => {
            // Integer attribute: the SQLUINTEGER value is passed by value in the
            // pointer slot (not a pointer to it). Store it so SQLDriverConnect
            // can apply it to the TDS login deadline. `0` means "wait
            // indefinitely" (mapped to no deadline at connect time).
            //
            // Accepted while connected, matching msodbcsql, which stores it
            // unconditionally (`sqlcmisc.cpp:1733-1748`) with none of the
            // `if (lpdbc->hConn)` guards its connect-time-only attributes carry.
            // The handle is reusable, so the value applies to the next connect.
            //
            // Read at pointer width and clamp before narrowing: a direct `as
            // u32` would wrap, turning a value like 2^32 into `0` and silently
            // granting an infinite deadline instead of a long one.
            let requested = value_ptr as usize as u64;
            let secs = requested.min(MAX_LOGIN_TIMEOUT_SECS);
            state.login_timeout = Some(secs as u32);
            debug!(secs, "SQLSetConnectAttrW: login timeout stored");
            if requested > MAX_LOGIN_TIMEOUT_SECS {
                post_diag(&mut state, WARN_LOGIN_TIMEOUT_CHANGED);
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_SUCCESS
            }
        }
        SQL_ATTR_CONNECTION_TIMEOUT => {
            // Connection-owned requests use this for request I/O; statement
            // execution keeps its query timeout. Zero leaves requests unbounded
            // and selects the 120-second cancellation settlement default.
            // Publish to execution children here, not on every fetch/GetData call.
            // Shares msodbcsql's clamp with SQL_ATTR_LOGIN_TIMEOUT
            // (`sqlcmisc.cpp:1733-1741`), but names this attribute in the
            // warning rather than reusing msodbcsql's "Login timeout changed".
            let requested = value_ptr as usize as u64;
            dbc.set_connection_timeout(requested.min(MAX_LOGIN_TIMEOUT_SECS) as u32);
            let mut poisoned = false;
            for &raw in &state.statements {
                // SAFETY: the DBC lock keeps each child alive during publication.
                let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
                poisoned |= stmt.refresh_cancel_timeout().is_err();
            }
            if poisoned {
                post_diag(&mut state, ERR_STATEMENT_UNUSABLE);
                return SQL_ERROR;
            }
            if requested > MAX_LOGIN_TIMEOUT_SECS {
                post_diag(&mut state, WARN_CONNECTION_TIMEOUT_CHANGED);
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_SUCCESS
            }
        }
        SQL_ATTR_PACKET_SIZE => {
            // Packet size is negotiated in the LOGIN7 handshake, so it can only
            // be chosen before connecting. msodbcsql rejects a late set with
            // HY011 (`sqlcmisc.cpp:1901-1906`).
            if state.connection_state != ConnectionState::Disconnected {
                error!("SQLSetConnectAttrW: SQL_ATTR_PACKET_SIZE set after connect");
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY011,
                    0,
                    "SQL_ATTR_PACKET_SIZE must be set before connecting",
                );
                return SQL_ERROR;
            }
            let requested = value_ptr as usize as u32;
            if requested == 0 {
                // msodbcsql's clamp explicitly exempts zero (`sqlcmisc.cpp:1909-1917`):
                // it is the sentinel for "let the connection pick its own
                // default", not a size to force into range. Store it as-is,
                // with no `01S02` — `seed_and_apply_connection_params` resolves
                // it to the TDS context default at connect time.
                state.packet_size = 0;
                return SQL_SUCCESS;
            }
            let clamped = requested.clamp(MIN_PACKET_SIZE, MAX_PACKET_SIZE);
            state.packet_size = clamped;
            if clamped != requested {
                post_diag(&mut state, WARN_PACKET_SIZE_CHANGED);
                SQL_SUCCESS_WITH_INFO
            } else {
                SQL_SUCCESS
            }
        }
        // Set by the Driver Manager only, and not retrievable, so nothing to
        // store.
        SQL_ATTR_ANSI_APP => SQL_SUCCESS,
        // Any other identifier is one this driver does not act on. Which
        // diagnostic that earns depends on whether msodbcsql recognizes it:
        // `HYC00` when it does, so a caller can tell "unavailable here" from
        // "not an attribute", and `HY092` when it does not. See `attributes.rs`.
        _ => {
            post_diag(
                &mut state,
                unimplemented_attr_diag(AttrScope::Dbc, AttrOp::Set, attribute),
            );
            SQL_ERROR
        }
    }
}

/// Normalizes a `SQL_COPT_SS_ENCRYPT` value.
///
/// Measured against msodbcsql 18 by reading `encrypt_option` back from
/// `sys.dm_exec_connections`: `0` connects unencrypted, `1` encrypted, and `2`
/// selects TDS 8.0 strict mode -- which is distinguishable because strict stops
/// honoring `TrustServerCertificate`, so it fails a self-signed handshake that
/// `1` accepts.
///
/// Out-of-range values are **not** rejected. `3`, `7` and `-1` all connected
/// encrypted, and setting `7` then reading the attribute back returns `1`, so
/// they normalize to "on" rather than earning an `HY024`.
fn normalize_encrypt(value: u64) -> u32 {
    match value {
        SQL_EN_OFF => SQL_EN_OFF as u32,
        SQL_EN_STRICT => SQL_EN_STRICT as u32,
        _ => SQL_EN_ON as u32,
    }
}

/// # Safety
/// `value_ptr` must be null or a readable NUL-terminated wide string.
unsafe fn set_server_spn(state: &mut DbcState, value_ptr: SqlPointer) -> SqlReturn {
    if state.connection_state != ConnectionState::Disconnected {
        post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
        return SQL_ERROR;
    }

    if !unsafe {
        replace_bounded_conn_path(
            &mut state.vendor_overrides.server_spn,
            value_ptr,
            SqlInteger::from(SQL_NTS),
            MAX_SPN,
        )
    } {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return SQL_ERROR;
    }
    SQL_SUCCESS
}

/// Stores `SQL_COPT_SS_ATTACHDBFILENAME`, matching msodbcsql
/// (`sqlcmisc.cpp:1652-1695`, then `:2626-2710`).
///
/// # Safety
/// For non-null input and a valid length, the pointer must be readable through
/// the supplied byte length or the NUL terminator for a length sentinel.
unsafe fn set_attach_db_file(
    state: &mut DbcState,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    if invalid_vendor_wide_length(value_ptr, string_length) {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return SQL_ERROR;
    }
    if state.connection_state != ConnectionState::Disconnected {
        post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
        return SQL_ERROR;
    }

    // msodbcsql copies an explicit-length value into a `FILENAME_MAX + 1`
    // buffer first, silently truncating it; only an over-long NUL-terminated
    // value earns HY090.
    let max_bytes = (MAX_ATTACH_DB_FILE_PATH * size_of::<SqlWChar>()) as SqlInteger;
    let string_length = if string_length >= 0 {
        string_length.min(max_bytes)
    } else {
        string_length
    };
    if !unsafe {
        replace_bounded_conn_path(
            &mut state.vendor_overrides.attach_db_file,
            value_ptr,
            string_length,
            MAX_ATTACH_DB_FILE_PATH,
        )
    } {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return SQL_ERROR;
    }
    SQL_SUCCESS
}

fn set_authentication(state: &mut DbcState, value: usize) -> SqlReturn {
    if state.connection_state != ConnectionState::Disconnected {
        post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
        return SQL_ERROR;
    }

    let auth = &mut state.vendor_overrides.authentication;
    match value {
        value if value == SQL_AU_RESET as usize => auth.explicit = false,
        value if value <= SQL_AU_AD_SPA as usize => {
            *auth = AuthenticationAttr {
                value: value as u32,
                explicit: true,
            };
        }
        _ => {
            post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
            return SQL_ERROR;
        }
    }
    SQL_SUCCESS
}

/// # Safety
/// For non-null input and a valid length, the pointer must be readable through
/// the supplied byte length or the NUL terminator for a length sentinel.
unsafe fn set_application_intent(
    state: &mut DbcState,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> SqlReturn {
    // msodbcsql normalizes the length before rejecting connected sets
    // (`sqlcmisc.cpp:1657-1688`, then `:2637-2641`).
    if invalid_vendor_wide_length(value_ptr, string_length) {
        post_diag(state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
        return SQL_ERROR;
    }
    if state.connection_state != ConnectionState::Disconnected {
        post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
        return SQL_ERROR;
    }

    let intent = &mut state.vendor_overrides.application_intent;
    if value_ptr.is_null() {
        *intent = Some(DEFAULT_APPLICATION_INTENT_ATTR.to_owned());
    } else {
        *intent = unsafe {
            read_bounded_conn_attr(
                value_ptr,
                string_length,
                DEFAULT_APPLICATION_INTENT_ATTR.len(),
            )
        }
        .filter(|value| {
            APPLICATION_INTENT_VALUES
                .iter()
                .any(|valid| value.eq_ignore_ascii_case(valid))
        });
        if intent.is_none() {
            post_diag(state, ERR_INVALID_ATTRIBUTE_VALUE);
            return SQL_ERROR;
        }
    }
    SQL_SUCCESS
}

fn invalid_vendor_wide_length(value_ptr: SqlPointer, string_length: SqlInteger) -> bool {
    let nts = SqlInteger::from(SQL_NTS);
    // unixODBC 2.3.1 doubles SQL_NTS for wide string attributes, and native
    // accepts that compatibility sentinel for vendor strings.
    !value_ptr.is_null()
        && string_length < 0
        && string_length != nts
        && !(cfg!(not(windows)) && string_length == nts * 2)
}

/// # Safety
/// A non-null pointer must meet `read_bounded_conn_attr`'s contract.
unsafe fn replace_bounded_conn_path(
    slot: &mut Option<String>,
    value_ptr: SqlPointer,
    string_length: SqlInteger,
    max_units: usize,
) -> bool {
    let next = if value_ptr.is_null() {
        Some(String::new())
    } else {
        unsafe { read_bounded_conn_attr(value_ptr, string_length, max_units) }
    };
    if next.is_some() {
        *slot = next;
        true
    } else {
        // A failed first set does not establish an explicit override.
        if let Some(previous) = slot {
            previous.clear();
        }
        false
    }
}

/// # Safety
/// The pointer must be readable through the supplied byte length or NUL
/// terminator (for a length sentinel).
unsafe fn read_bounded_conn_attr(
    value_ptr: SqlPointer,
    string_length: SqlInteger,
    max_units: usize,
) -> Option<String> {
    let limit = if string_length < 0 {
        max_units + 1
    } else {
        (string_length as usize / size_of::<SqlWChar>()).min(max_units + 1)
    };
    let units: Vec<_> = (0..limit)
        .map(|index| unsafe { value_ptr.cast::<SqlWChar>().add(index).read_unaligned() })
        .take_while(|&unit| unit != 0)
        .collect();
    (units.len() <= max_units).then(|| String::from_utf16_lossy(&units))
}

/// Applies `SQL_ATTR_QUERY_TIMEOUT` on a connection handle.
///
/// ODBC lets the statement options be set on the connection, where they mean
/// "this is the default, and also apply it to what is already open". msodbcsql
/// implements exactly that (`sqlcmisc.cpp:2879-2935`): it records the connection
/// default and walks the statement list, and `SQLAllocHandle(SQL_HANDLE_STMT)`
/// then seeds new statements from the stored default (`sqlcfunc.cpp:173`).
///
/// Unlike the statement-level set, this is write-only: msodbcsql answers
/// `SQLGetConnectAttr(SQL_ATTR_QUERY_TIMEOUT)` with `HY092`, so there is
/// deliberately no matching arm in `SQLGetConnectAttrW`.
///
/// The fan-out is worst-wins, matching [`close_all_cursors`](super::txn): an
/// unusable statement does not stop the walk, so the healthy ones still get the
/// value, but the call reports `SQL_ERROR` because the attribute did not reach
/// every statement.
fn set_query_timeout(dbc: &DbcHandle, requested: u64) -> SqlReturn {
    let (seconds, clamped) = clamp_query_timeout(requested as usize);

    let Ok(mut state) = dbc.inner.lock() else {
        error!("SQLSetConnectAttrW: dbc mutex poisoned");
        return SQL_ERROR;
    };
    free_errors(&mut state);
    state.stmt_query_timeout = seconds;

    let mut poisoned = false;
    for &stmt_ptr in &state.statements {
        // SAFETY: the DBC lock prevents child unregistration and deallocation.
        // This non-I/O fan-out takes locks in parent-before-child order.
        let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_ptr) };
        match stmt.inner.lock() {
            Ok(mut stmt_state) => stmt_state.query_timeout = seconds,
            // One unusable statement must not abort the fan-out — the others
            // still need the value — but it does mean the attribute was not
            // applied everywhere, so the call cannot report plain success.
            Err(_) => {
                error!(?stmt_ptr, "SQLSetConnectAttrW: stmt mutex poisoned");
                poisoned = true;
            }
        }
    }
    debug!(seconds, "SQLSetConnectAttrW: query timeout applied");

    // Worst-wins: a statement that never received the value outranks clamping.
    let outcome = if poisoned {
        (ERR_STATEMENT_UNUSABLE, SQL_ERROR)
    } else if clamped {
        (WARN_OPTION_VALUE_CHANGED, SQL_SUCCESS_WITH_INFO)
    } else {
        return SQL_SUCCESS;
    };

    post_diag(&mut state, outcome.0);
    outcome.1
}

/// Decodes the msodbcsql `SQL_COPT_SS_ACCESS_TOKEN` structure into the raw JWT.
///
/// Layout: a 4-byte native-endian length `n` (an `unsigned int`), followed by
/// `n` bytes of the access token encoded as UTF-16-LE. Returns `None` if the
/// length is zero, odd, exceeds the size cap, or the bytes are not valid
/// UTF-16. The raw JWT is re-encoded to UTF-16-LE by mssql-tds for the wire.
///
/// # Safety
/// `value_ptr` must point to a valid ACCESSTOKEN struct whose declared length
/// does not exceed the allocation.
unsafe fn decode_access_token(value_ptr: SqlPointer) -> Option<String> {
    // Entra JWTs are only a few KB; reject an implausibly large declared length
    // so a malformed struct fails closed instead of a huge read/allocation.
    const MAX_ACCESS_TOKEN_BYTES: usize = 64 * 1024;
    let base = value_ptr as *const u8;
    // SAFETY: the caller guarantees `value_ptr` points to a readable ACCESSTOKEN
    // whose first 4 bytes are the `dataSize` field. Copying avoids assuming the
    // pointer is aligned for a `*const u32` read.
    let mut len_bytes = [0u8; 4];
    unsafe { std::ptr::copy_nonoverlapping(base, len_bytes.as_mut_ptr(), 4) };
    // `dataSize` is a native `unsigned int` written by the caller in host byte
    // order; the UTF-16 payload below is explicitly little-endian.
    let data_size = u32::from_ne_bytes(len_bytes) as usize;
    if data_size == 0 || !data_size.is_multiple_of(2) || data_size > MAX_ACCESS_TOKEN_BYTES {
        return None;
    }
    // SAFETY: `data_size` is bounded to <= MAX_ACCESS_TOKEN_BYTES and the caller
    // guarantees the payload is `dataSize` bytes after the 4-byte length prefix.
    let data = unsafe { std::slice::from_raw_parts(base.add(4), data_size) };
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16(&units).ok()
}

/// Decodes `SQL_COPT_SS_VECTOR_TYPE_SUPPORT`. msodbcsql copies a nonnegative
/// `StringLength` worth of bytes into a terminated buffer before comparing
/// (`sqlcmisc.cpp:1657-1683`), so an explicit length bounds the value even
/// without a terminator, and an odd count rounds down. `SQL_NTS` reads to the
/// terminator. Either way the value ends at the first NUL, as `_wcsicmp` does.
///
/// # Safety
/// A non-null pointer must be readable for `string_length` bytes, or through a
/// NUL terminator when `string_length` is `SQL_NTS`.
unsafe fn decode_vector_type_support(
    value_ptr: SqlPointer,
    string_length: SqlInteger,
) -> Option<mssql_tds::connection::client_context::VectorVersion> {
    use mssql_tds::connection::client_context::VectorVersion;
    if value_ptr.is_null() {
        return Some(VectorVersion::Off);
    }
    // Every accepted spelling fits in three WCHARs, so one more unit decides.
    let mut value = [0_u8; 3];
    let limit = if string_length == SqlInteger::from(SQL_NTS) {
        value.len() + 1
    } else {
        usize::try_from(string_length).ok()? / size_of::<SqlWChar>()
    };
    let mut length = 0;
    while length < limit {
        // SAFETY: `length` stays inside the caller's explicit length, or before
        // its terminator; unaligned reads accept packed application buffers.
        let unit = unsafe { value_ptr.cast::<u16>().add(length).read_unaligned() };
        if unit == 0 {
            break;
        }
        *value.get_mut(length)? = u8::try_from(unit).ok()?;
        length += 1;
    }
    let text = std::str::from_utf8(value.get(..length)?).ok()?;
    crate::connection::connection_string_parser::vector_type_support(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{
        DEFAULT_PACKET_SIZE, SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_IS_POINTER,
        SQL_TXN_READ_COMMITTED, SQL_TXN_READ_UNCOMMITTED, SQL_TXN_REPEATABLE_READ,
        SQL_TXN_SERIALIZABLE, SQL_TXN_SS_SNAPSHOT,
    };
    use crate::error::HasDiagnostics;
    use crate::handles::dbc::VendorConnOverrides;
    use crate::test_support::TestHandles;

    #[test]
    fn code_page_warning_setting_updates_existing_and_new_statements() {
        let mut h = TestHandles::with_env_dbc_stmt();
        for value in [SQL_WARN_YES, SQL_WARN_NO] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr_w(
                        h.dbc,
                        SQL_COPT_SS_WARN_ON_CP_ERROR,
                        value as usize as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
            let extra = h.alloc_extra_stmt();
            for raw in [h.stmt, extra] {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
                assert_eq!(
                    stmt.inner.lock().unwrap().text_output.warn_on_loss,
                    value == SQL_WARN_YES
                );
            }
        }
    }

    /// Build a `SQL_COPT_SS_ACCESS_TOKEN` struct the way msodbcsql apps do:
    /// a 4-byte native-endian length followed by UTF-16-LE token bytes.
    fn make_token_struct(jwt: &str) -> Vec<u8> {
        let token_bytes: Vec<u8> = jwt.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut buf = (token_bytes.len() as u32).to_ne_bytes().to_vec();
        buf.extend_from_slice(&token_bytes);
        buf
    }

    #[test]
    fn decode_round_trips_jwt() {
        let jwt = "eyJhbGciOiJ.header.sig";
        let buf = make_token_struct(jwt);
        let decoded = unsafe { decode_access_token(buf.as_ptr() as SqlPointer) };
        assert_eq!(decoded.as_deref(), Some(jwt));
    }

    #[test]
    fn decode_rejects_odd_length() {
        // Declared length 3 is odd -> not valid UTF-16-LE.
        let buf: Vec<u8> = vec![3, 0, 0, 0, b'a', 0, b'b'];
        let decoded = unsafe { decode_access_token(buf.as_ptr() as SqlPointer) };
        assert_eq!(decoded, None);
    }

    #[test]
    fn decode_rejects_oversized_length() {
        // A declared length far above the cap is rejected before any read.
        let buf: Vec<u8> = 200_000u32.to_le_bytes().to_vec();
        let decoded = unsafe { decode_access_token(buf.as_ptr() as SqlPointer) };
        assert_eq!(decoded, None);
    }

    #[cfg(not(windows))]
    #[test]
    fn ansi_setter_transcodes_preconnect_current_catalog() {
        use crate::conversion::client_encoding::ClientEncoding;

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().client_encoding = ClientEncoding::for_code_page(1252).unwrap();
        let catalog = b"caf\xe9\0";
        let ret = unsafe {
            sql_set_connect_attr(
                h.dbc,
                SQL_ATTR_CURRENT_CATALOG,
                catalog.as_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        assert_eq!(
            dbc.inner.lock().unwrap().current_catalog.as_deref(),
            Some("caf\u{e9}")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn ansi_setter_transcodes_preconnect_vector_type_support() {
        use mssql_tds::connection::client_context::VectorVersion;
        for (value, length, expected) in [
            (
                &b"v2\0"[..],
                SqlInteger::from(SQL_NTS),
                Some(VectorVersion::V2),
            ),
            (&b"V1-ignored"[..], 2, Some(VectorVersion::V1)),
            (
                &b"off\0"[..],
                SqlInteger::from(SQL_NTS),
                Some(VectorVersion::Off),
            ),
        ] {
            let h = TestHandles::with_env_dbc();
            let ret = unsafe {
                sql_set_connect_attr(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    value.as_ptr() as SqlPointer,
                    length,
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "{value:?}");
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert_eq!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .vendor_overrides
                    .vector_type_support,
                expected
            );
        }
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr(
                h.dbc,
                SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                c"bad".as_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_ERROR);
    }

    #[cfg(not(windows))]
    #[test]
    fn ansi_setter_respects_explicit_byte_length() {
        let h = TestHandles::with_env_dbc();
        let catalog = b"tempdb-not-part-of-value";
        let ret = unsafe {
            sql_set_connect_attr(
                h.dbc,
                SQL_ATTR_CURRENT_CATALOG,
                catalog.as_ptr() as SqlPointer,
                6,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().current_catalog.as_deref(),
            Some("tempdb")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn ansi_setter_null_handle_is_invalid() {
        let catalog = b"tempdb\0";
        let ret = unsafe {
            sql_set_connect_attr(
                std::ptr::null_mut(),
                SQL_ATTR_CURRENT_CATALOG,
                catalog.as_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn set_before_connect_stores_token() {
        let h = TestHandles::with_env_dbc();
        let jwt = "abc.def.ghi";
        let buf = make_token_struct(jwt);
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_COPT_SS_ACCESS_TOKEN,
                buf.as_ptr() as SqlPointer,
                SQL_IS_POINTER,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.access_token.as_deref(), Some(jwt));
    }

    #[test]
    fn vector_attribute_wide_string_roundtrip_and_invalid_value_preserves_option() {
        use crate::api::exports::{SQLGetConnectAttrW, SQLSetConnectAttrW};
        use crate::api::odbc_types::SQL_NTS;
        let h = TestHandles::with_env_dbc();
        for (text, expected) in [("V1", 1_u32), ("v2", 2), ("oFf", 0)] {
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            assert_eq!(
                unsafe {
                    SQLSetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                        wide.as_ptr() as SqlPointer,
                        SqlInteger::from(SQL_NTS),
                    )
                },
                SQL_SUCCESS
            );
            let invalid = [u16::from(b'b'), u16::from(b'a'), u16::from(b'd'), 0];
            assert_eq!(
                unsafe {
                    SQLSetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                        invalid.as_ptr() as SqlPointer,
                        SqlInteger::from(SQL_NTS),
                    )
                },
                SQL_ERROR
            );
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records[0].sql_state,
                SQLSTATE_HY024
            );
            let mut value = u32::MAX;
            let mut length = 0;
            assert_eq!(
                unsafe {
                    SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                        (&mut value as *mut u32).cast(),
                        0,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!((value, length), (expected, 4));
        }
        assert_eq!(
            unsafe {
                SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    std::ptr::null_mut(),
                    0,
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner
                .lock()
                .unwrap()
                .vendor_overrides
                .vector_type_support,
            Some(mssql_tds::connection::client_context::VectorVersion::Off)
        );
    }

    /// msodbcsql copies a nonnegative `StringLength` worth of bytes before
    /// comparing (`sqlcmisc.cpp:1657-1688`), so the value need not be
    /// terminated and anything past the length is ignored.
    #[test]
    fn vector_attribute_honours_an_explicit_string_length() {
        use crate::api::exports::SQLSetConnectAttrW;
        use mssql_tds::connection::client_context::VectorVersion;
        let units = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
        let cases: [(&str, SqlInteger, Option<VectorVersion>); 7] = [
            ("v2x", 4, Some(VectorVersion::V2)),
            ("offx", 6, Some(VectorVersion::Off)),
            ("v1", 4, Some(VectorVersion::V1)),
            ("v2x", 5, Some(VectorVersion::V2)),
            ("v1\0x", 8, Some(VectorVersion::V1)),
            ("v2", 2, None),
            ("v2", 0, None),
        ];
        for (text, length, expected) in cases {
            let h = TestHandles::with_env_dbc();
            // Exactly the given units on the heap, unterminated, so Miri
            // reports any read past them.
            let value = units(text).into_boxed_slice();
            let rc = unsafe {
                SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    value.as_ptr() as SqlPointer,
                    length,
                )
            };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            match expected {
                Some(version) => {
                    assert_eq!(rc, SQL_SUCCESS, "{text:?} / {length}");
                    assert_eq!(state.vendor_overrides.vector_type_support, Some(version));
                }
                None => {
                    assert_eq!(rc, SQL_ERROR, "{text:?} / {length}");
                    assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY024);
                }
            }
        }

        // Any other negative length is HY090, before the connection state.
        for connected in [false, true] {
            let h = TestHandles::with_env_dbc();
            if connected {
                h.mark_dbc_connected();
            }
            let value = units("v2");
            let rc = unsafe {
                SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    value.as_ptr() as SqlPointer,
                    -7,
                )
            };
            assert_eq!(rc, SQL_ERROR);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records[0].sql_state,
                SQLSTATE_HY090,
                "connected={connected}"
            );
        }
    }

    #[test]
    fn vector_attribute_postconnect_is_hy011_without_reading_pointer() {
        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        assert_eq!(
            unsafe {
                crate::api::exports::SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    std::ptr::null_mut(),
                    0,
                )
            },
            SQL_ERROR
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY011);
        assert_eq!(state.vendor_overrides.vector_type_support, None);
    }

    #[test]
    fn access_token_after_connect_is_rejected() {
        // B6: an access token is a pre-connect credential. A reset is the same
        // physical login and never re-authenticates, so a rotated token cannot be
        // applied to a live session — it must drive a fresh SQLDriverConnect (new
        // physical login). Setting it after connect is rejected with HY011,
        // locking in that there is no live-session token-refresh path.
        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let buf = make_token_struct("rotated.jwt.value");
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_COPT_SS_ACCESS_TOKEN,
                buf.as_ptr() as SqlPointer,
                SQL_IS_POINTER,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY011);
        assert!(
            state.access_token.is_none(),
            "a post-connect token must not overwrite live-session credentials"
        );
    }

    #[test]
    fn null_token_pointer_is_rejected() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_COPT_SS_ACCESS_TOKEN, std::ptr::null_mut(), 0)
        };
        assert_eq!(ret, SQL_ERROR);
    }

    #[test]
    fn unsupported_attribute_returns_error() {
        let h = TestHandles::with_env_dbc();
        // 99999 is not an attribute identifier in any namespace, so it must fail
        // rather than succeed silently. msodbcsql answers HY092 ("invalid
        // attribute/option identifier") here, not HYC00. (1234 would be a poor
        // choice: it is a real undocumented SQL_COPT_SS_* id msodbcsql accepts.)
        let ret = unsafe { sql_set_connect_attr_w(h.dbc, 99999, std::ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY092);
    }

    /// `SQL_COPT_SS_MARS_ENABLED` (1224) is a real msodbcsql connection
    /// attribute this driver does not implement, so it must report `HYC00`.
    /// `attrs_before` forwards identifiers unfiltered, and a caller probing for
    /// MARS has to be able to tell "not available" from "not an attribute".
    #[test]
    fn attribute_known_to_msodbcsql_reports_not_implemented() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe { sql_set_connect_attr_w(h.dbc, 1224, std::ptr::null_mut(), 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HYC00);
    }

    /// A statement attribute aimed at a connection is `HYC00`, not `HY092`:
    /// msodbcsql accepts the ODBC 2.x statement options here and fans them out
    /// to every statement (`SQL_ATTR_MAX_ROWS` = 1). This driver implements the
    /// fan-out for `SQL_ATTR_QUERY_TIMEOUT` and `SQL_ATTR_MAX_LENGTH`.
    #[test]
    fn statement_option_on_a_connection_reports_not_implemented() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe { sql_set_connect_attr_w(h.dbc, 1, 10 as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HYC00);
    }

    /// A statement-only identifier msodbcsql rejects on a connection stays
    /// `HY092`. `SQL_ATTR_ROW_ARRAY_SIZE` (27) is outside the fan-out band.
    #[test]
    fn statement_only_attribute_on_a_connection_stays_invalid() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe { sql_set_connect_attr_w(h.dbc, 27, 10 as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY092);
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` set on a connection is a bulk statement-option
    /// set: it applies to statements that already exist and becomes the default
    /// for ones allocated later.
    #[test]
    fn query_timeout_on_a_connection_fans_out_and_is_inherited() {
        let mut h = TestHandles::with_env_dbc();
        let existing = h.alloc_extra_stmt();

        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 17usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);

        // Already open when the attribute was set.
        let stmt = unsafe { handle_from_raw::<StmtHandle>(existing) };
        assert_eq!(stmt.inner.lock().unwrap().query_timeout, 17);

        // Allocated afterwards: seeded from the connection default.
        let later = h.alloc_extra_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(later) };
        assert_eq!(stmt.inner.lock().unwrap().query_timeout, 17);
    }

    #[test]
    fn query_timeout_fan_out_excludes_statement_allocation_and_free() {
        use std::sync::{TryLockError, mpsc};
        use std::time::{Duration, Instant};

        struct WaitForRelease(mpsc::Receiver<()>);
        impl Drop for WaitForRelease {
            fn drop(&mut self) {
                let _ = self.0.recv();
            }
        }

        for freeing in [false, true] {
            std::thread::scope(|scope| {
                let (handles_tx, handles_rx) = mpsc::channel();
                let (start_tx, start_rx) = mpsc::channel();
                let (started_tx, started_rx) = mpsc::channel();
                let (done_tx, done_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let churn = scope.spawn(move || {
                    let mut h = TestHandles::with_env_dbc();
                    // On panic too, wait until the nested setter scope has joined
                    // before TestHandles can release any statement or its DBC.
                    let _release = WaitForRelease(release_rx);
                    h.mark_dbc_connected();
                    let first = h.alloc_extra_stmt();
                    let blocked = h.alloc_extra_stmt();
                    handles_tx
                        .send((h.dbc as usize, first as usize, blocked as usize))
                        .unwrap();
                    if start_rx.recv().is_err() {
                        return;
                    }
                    started_tx.send(()).unwrap();
                    let result = if freeing {
                        (h.free_extra_stmt(first), None)
                    } else {
                        let new = h.alloc_extra_stmt();
                        let stmt = unsafe { handle_from_raw::<StmtHandle>(new) };
                        (SQL_SUCCESS, Some(stmt.inner.lock().unwrap().query_timeout))
                    };
                    done_tx.send(result).unwrap();
                });
                let (dbc_raw, first_raw, blocked_raw) =
                    handles_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc_raw as SqlHandle) };
                let blocked = unsafe { handle_from_raw::<StmtHandle>(blocked_raw as SqlHandle) };
                let (protected, early, setter_result, propagated) = std::thread::scope(|scope| {
                    // This guard drops before the nested scope joins on unwind.
                    let guard = blocked.inner.lock().unwrap();
                    let setter = scope.spawn(move || unsafe {
                        sql_set_connect_attr_w(
                            dbc_raw as SqlHandle,
                            SQL_ATTR_QUERY_TIMEOUT,
                            17usize as SqlPointer,
                            0,
                        )
                    });

                    // The first update proves fan-out entered; the second lock keeps
                    // it parked. Free only the already-visited child, safe on baseline too.
                    {
                        let first =
                            unsafe { handle_from_raw::<StmtHandle>(first_raw as SqlHandle) };
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while first.inner.lock().unwrap().query_timeout != 17 {
                            assert!(
                                Instant::now() < deadline,
                                "setter did not enter fan-out before the setup deadline"
                            );
                            std::thread::yield_now();
                        }
                    }
                    let protected = matches!(dbc.inner.try_lock(), Err(TryLockError::WouldBlock));
                    start_tx.send(()).unwrap();
                    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    let early = done_rx.recv_timeout(Duration::from_millis(50));
                    drop(guard);
                    let setter_result = setter.join().unwrap();
                    let propagated = blocked.inner.lock().unwrap().query_timeout;
                    (protected, early, setter_result, propagated)
                });
                let churn_result = early
                    .as_ref()
                    .copied()
                    .unwrap_or_else(|_| done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
                release_tx.send(()).unwrap();
                churn.join().unwrap();

                assert!(protected, "fan-out released its child-lifetime guard");
                assert!(early.is_err(), "child allocation/free escaped fan-out");
                assert_eq!(setter_result, SQL_SUCCESS);
                assert_eq!(propagated, 17);
                assert_eq!(churn_result.0, SQL_SUCCESS);
                assert_eq!(churn_result.1, if freeing { None } else { Some(17) });
            });
        }
    }

    #[test]
    fn query_timeout_on_a_connection_clamps_with_a_warning() {
        let mut h = TestHandles::with_env_dbc();
        let stmt_handle = h.alloc_extra_stmt();
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 0x10000usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            *b"01S02"
        );

        // The clamped value, not the requested one, is what statements receive.
        let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_handle) };
        assert_eq!(stmt.inner.lock().unwrap().query_timeout, 0xfffe);
    }

    #[test]
    fn query_timeout_on_a_connection_with_no_statements_is_still_stored() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 42usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.inner.lock().unwrap().stmt_query_timeout, 42);
    }

    #[test]
    fn query_timeout_fan_out_reports_a_poisoned_statement() {
        // Worst-wins, matching `close_all_cursors`: an unusable statement must
        // not abort the fan-out — the connection default still lands and the
        // healthy statements still get the value — but the attribute did not
        // reach every statement, so the call cannot claim success.
        let mut h = TestHandles::with_env_dbc();
        let bad = h.alloc_extra_stmt();
        let good = h.alloc_extra_stmt();

        let bad_stmt = unsafe { handle_from_raw::<StmtHandle>(bad) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = bad_stmt.inner.lock().unwrap();
            panic!("poison the stmt lock");
        }));

        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 19usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
        }
        assert_eq!(dbc.inner.lock().unwrap().stmt_query_timeout, 19);
        let good_stmt = unsafe { handle_from_raw::<StmtHandle>(good) };
        assert_eq!(good_stmt.inner.lock().unwrap().query_timeout, 19);
    }

    #[test]
    fn code_page_warning_fan_out_reports_a_poisoned_statement() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| {
                        let _guard = stmt.inner.lock().unwrap();
                        panic!("poison the statement lock");
                    })
                    .join()
                    .is_err()
            );
        });
        assert_eq!(
            unsafe {
                sql_set_connect_attr_w(
                    h.dbc,
                    SQL_COPT_SS_WARN_ON_CP_ERROR,
                    SQL_WARN_YES as SqlPointer,
                    0,
                )
            },
            SQL_ERROR
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert!(state.warn_on_cp_error);
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INTERNAL_CONVERSION.state
        );
        stmt.inner.clear_poison();
        drop(state);
        assert_eq!(
            unsafe {
                sql_set_connect_attr_w(
                    h.dbc,
                    SQL_COPT_SS_WARN_ON_CP_ERROR,
                    SQL_WARN_YES as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert!(stmt.inner.lock().unwrap().text_output.warn_on_loss);
        assert!(dbc.inner.lock().unwrap().diag_records.is_empty());
    }

    #[test]
    fn query_timeout_fails_cleanly_on_a_poisoned_connection() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = dbc.inner.lock().unwrap();
            panic!("poison the dbc lock");
        }));
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 7usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
    }

    #[test]
    fn connection_timeout_null_value_is_accepted_as_zero() {
        let h = TestHandles::with_env_dbc();
        // A standard connection attribute the DM sets pre-connect is accepted;
        // a null pointer slot carries the integer value 0.
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_CONNECTION_TIMEOUT, std::ptr::null_mut(), 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.connection_timeout(), 0);
    }

    #[test]
    fn login_timeout_is_stored() {
        let h = TestHandles::with_env_dbc();
        // Integer attributes carry the value by value in the pointer slot.
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_LOGIN_TIMEOUT, 45usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.login_timeout, Some(45));
    }

    #[test]
    fn login_timeout_zero_is_stored_as_infinite() {
        let h = TestHandles::with_env_dbc();
        // 0 is a valid value meaning "wait indefinitely"; it must be stored as
        // Some(0), not treated as unset.
        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_LOGIN_TIMEOUT, std::ptr::null_mut(), 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.login_timeout, Some(0));
    }

    #[test]
    fn login_timeout_at_maximum_is_not_clamped() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_LOGIN_TIMEOUT,
                MAX_LOGIN_TIMEOUT_SECS as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.login_timeout, Some(MAX_LOGIN_TIMEOUT_SECS as u32));
    }

    #[test]
    fn login_timeout_above_maximum_is_clamped_with_warning() {
        let h = TestHandles::with_env_dbc();
        // msodbcsql clamps to MAX_QUERY_TIMEOUT and reports 01S02 rather than
        // failing or honoring the oversized value (`sqlcmisc.cpp:1735-1741`).
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_LOGIN_TIMEOUT,
                (MAX_LOGIN_TIMEOUT_SECS + 1) as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.login_timeout, Some(MAX_LOGIN_TIMEOUT_SECS as u32));
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_01S02);
    }

    #[test]
    fn connection_timeout_above_maximum_warns_about_the_connection_timeout() {
        // Same clamp and same SQLSTATE as the login timeout, but the message
        // names the attribute the application actually set. msodbcsql reuses
        // "Login timeout changed" here (`sqlcmisc.cpp:1739`); this is a
        // deliberate divergence, so pin it.
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_CONNECTION_TIMEOUT,
                (MAX_LOGIN_TIMEOUT_SECS + 1) as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(dbc.connection_timeout(), MAX_LOGIN_TIMEOUT_SECS as u32);

        let record = &state.diag_records()[0];
        assert_eq!(record.sql_state, SQLSTATE_01S02);
        assert!(
            record
                .message
                .ends_with(WARN_CONNECTION_TIMEOUT_CHANGED.text),
            "got: {}",
            record.message
        );
        assert!(
            !record.message.contains(WARN_LOGIN_TIMEOUT_CHANGED.text),
            "must not reuse msodbcsql's login-timeout wording: {}",
            record.message
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn login_timeout_beyond_u32_does_not_wrap_to_infinite() {
        let h = TestHandles::with_env_dbc();
        // A raw `as u32` would turn 2^32 into 0, which this driver reads as
        // "wait indefinitely" - the opposite of what the caller asked for.
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_LOGIN_TIMEOUT,
                0x1_0000_0000usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.login_timeout, Some(MAX_LOGIN_TIMEOUT_SECS as u32));
    }

    #[test]
    fn login_timeout_after_connect_is_accepted() {
        // msodbcsql stores it unconditionally (`sqlcmisc.cpp:1733-1748`) with
        // none of the `if (lpdbc->hConn)` guards its connect-time-only
        // attributes carry. The value is not dead: SQLDisconnect leaves it in
        // place, so it applies to the next connect on this reusable handle.
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;

        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_LOGIN_TIMEOUT, 45usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(dbc.inner.lock().unwrap().login_timeout, Some(45));
    }

    #[test]
    fn packet_size_after_connect_is_rejected() {
        // Packet size is fixed by the LOGIN7 handshake, so a late set could
        // never apply. msodbcsql posts HY011 for it (`sqlcmisc.cpp:1901-1906`).
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;

        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 16384usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY011);
        assert_eq!(
            state.packet_size, DEFAULT_PACKET_SIZE,
            "a rejected set must not change the stored value"
        );
    }

    #[test]
    fn packet_size_above_maximum_is_clamped() {
        // Matches msodbcsql's own clamp for an out-of-range packet size
        // (`sqlcmisc.cpp:1909-1917`, `IDS_01_S02_02` "Packet size changed").
        // Also guards `get_info::max_statement_len`'s `128 * packet_size`:
        // an unclamped caller-supplied value here could overflow that
        // multiplication before the driver ever connects.
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_PACKET_SIZE,
                u32::MAX as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.packet_size, MAX_PACKET_SIZE);
        let record = &state.diag_records()[0];
        assert_eq!(record.sql_state, SQLSTATE_01S02);
        assert!(
            record.message.ends_with(WARN_PACKET_SIZE_CHANGED.text),
            "got: {}",
            record.message
        );
    }

    #[test]
    fn packet_size_below_minimum_is_clamped() {
        let h = TestHandles::with_env_dbc();
        let ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 1usize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.packet_size, MIN_PACKET_SIZE);
    }

    #[test]
    fn packet_size_zero_on_a_fresh_handle_is_stored_without_a_warning() {
        // msodbcsql exempts zero from its packet-size clamp
        // (`sqlcmisc.cpp:1909-1917`): it is the "let the connection pick its
        // own default" sentinel, not a size to force into range, so this must
        // succeed cleanly rather than clamp up to MIN_PACKET_SIZE with 01S02.
        let h = TestHandles::with_env_dbc();
        let ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 0usize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.packet_size, 0);
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn packet_size_nonzero_to_zero_is_stored_without_a_warning() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 16384usize as SqlPointer, 0) };
        assert_eq!(dbc.inner.lock().unwrap().packet_size, 16384);
        free_errors(&mut dbc.inner.lock().unwrap());

        let ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 0usize as SqlPointer, 0) };
        assert_eq!(ret, SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.packet_size, 0);
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn packet_size_repeated_zero_never_warns() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for _ in 0..3 {
            let ret = unsafe {
                sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 0usize as SqlPointer, 0)
            };
            assert_eq!(ret, SQL_SUCCESS);
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.packet_size, 0);
            assert!(state.diag_records().is_empty());
        }
    }

    #[test]
    fn accepted_standard_attributes_are_stored() {
        let h = TestHandles::with_env_dbc();
        for (attribute, value) in [
            (SQL_ATTR_ACCESS_MODE, 1usize),
            (SQL_ATTR_CONNECTION_TIMEOUT, 30),
            (SQL_ATTR_PACKET_SIZE, 16384),
        ] {
            let ret = unsafe { sql_set_connect_attr_w(h.dbc, attribute, value as SqlPointer, 0) };
            assert_eq!(ret, SQL_SUCCESS, "setting {attribute}");
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.access_mode, 1);
        assert_eq!(dbc.connection_timeout(), 30);
        assert_eq!(state.packet_size, 16384);
    }

    #[test]
    fn autocommit_off_is_stored_before_connect() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_AUTOCOMMIT,
                SQL_AUTOCOMMIT_OFF as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(!dbc.inner.lock().unwrap().autocommit);
    }

    #[test]
    fn autocommit_default_is_on_and_resetting_it_is_a_no_op() {
        // ODBC's default is SQL_AUTOCOMMIT_ON; msodbcsql short-circuits a set to
        // the current mode (`sqlcmisc.cpp:1720`) instead of touching the server.
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(dbc.inner.lock().unwrap().autocommit);
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_AUTOCOMMIT,
                SQL_AUTOCOMMIT_ON as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert!(dbc.inner.lock().unwrap().autocommit);
    }

    #[test]
    fn autocommit_rejects_values_outside_the_two_modes() {
        let h = TestHandles::with_env_dbc();
        let ret = unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_AUTOCOMMIT, 7 as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY024);
        assert!(state.autocommit, "a rejected set must not change the mode");
    }

    #[test]
    fn isolation_levels_are_stored_before_connect() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for level in [
            SQL_TXN_READ_UNCOMMITTED,
            SQL_TXN_READ_COMMITTED,
            SQL_TXN_REPEATABLE_READ,
            SQL_TXN_SERIALIZABLE,
            SQL_TXN_SS_SNAPSHOT,
        ] {
            let ret = unsafe {
                sql_set_connect_attr_w(
                    h.dbc,
                    SQL_ATTR_TXN_ISOLATION,
                    level as usize as SqlPointer,
                    0,
                )
            };
            assert_eq!(ret, SQL_SUCCESS, "level {level:#x}");
            assert_eq!(dbc.inner.lock().unwrap().txn_isolation, level);
        }
    }

    #[test]
    fn vendor_isolation_attribute_is_accepted_and_reads_back() {
        // SQL_COPT_SS_TXN_ISOLATION is the only route to SNAPSHOT: the Driver
        // Manager screens SQL_ATTR_TXN_ISOLATION down to the four standard bits
        // before the driver is called.
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_COPT_SS_TXN_ISOLATION,
                SQL_TXN_SS_SNAPSHOT as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert_eq!(dbc.inner.lock().unwrap().txn_isolation, SQL_TXN_SS_SNAPSHOT);
    }

    #[test]
    fn setting_the_current_isolation_level_again_is_a_no_op() {
        // Matches the same-value short-circuit autocommit uses
        // (`sqlcmisc.cpp:1720`): no round trip.
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        h.mark_dbc_connected();
        assert_eq!(
            dbc.inner.lock().unwrap().txn_isolation,
            SQL_TXN_READ_COMMITTED
        );
        // Connected with no TDS client: reaching the server would fail, so
        // SQL_SUCCESS proves the short-circuit fired.
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_TXN_ISOLATION,
                SQL_TXN_READ_COMMITTED as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
    }

    #[test]
    fn isolation_rejects_unsupported_level_with_hyc00() {
        // msodbcsql answers HYC00 rather than HY024 here (`sqlcmisc.cpp:1817`):
        // the value is a valid ODBC isolation bit the driver does not implement.
        let h = TestHandles::with_env_dbc();
        let ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_TXN_ISOLATION, 0x10 as SqlPointer, 0) };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HYC00);
        assert_eq!(
            state.txn_isolation, SQL_TXN_READ_COMMITTED,
            "a rejected set must not change the stored level"
        );
    }

    #[test]
    fn isolation_is_rejected_while_a_transaction_is_open() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().local_tran_started = true;

        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_TXN_ISOLATION,
                SQL_TXN_SERIALIZABLE as usize as SqlPointer,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let mut state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY011);
        assert_eq!(state.txn_isolation, SQL_TXN_READ_COMMITTED);
        state.local_tran_started = false;
    }

    #[test]
    fn vendor_attributes_store_normalized_values() {
        let h = TestHandles::with_env_dbc();
        for (attribute, raw, expected) in [
            (SQL_COPT_SS_ENCRYPT, 0usize, 0u32),
            (SQL_COPT_SS_ENCRYPT, 1, 1),
            (SQL_COPT_SS_ENCRYPT, 2, 2),
            // Out of range folds to "on" rather than erroring: msodbcsql
            // connects encrypted for 3, 7 and -1, and a get after setting 7
            // reads back 1.
            (SQL_COPT_SS_ENCRYPT, 7, 1),
            (SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, 0, 0),
            (SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, 7, 1),
            (SQL_COPT_SS_INTEGRATED_SECURITY, 0, 0),
            (SQL_COPT_SS_INTEGRATED_SECURITY, 1, 1),
        ] {
            let ret = unsafe { sql_set_connect_attr_w(h.dbc, attribute, raw as SqlPointer, 0) };
            assert_eq!(ret, SQL_SUCCESS, "attribute {attribute} value {raw}");

            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let overrides = dbc.inner.lock().unwrap().vendor_overrides.clone();
            let stored = match attribute {
                SQL_COPT_SS_ENCRYPT => overrides.encrypt,
                SQL_COPT_SS_TRUST_SERVER_CERTIFICATE => overrides.trust_server_certificate,
                _ => overrides.integrated_security,
            };
            assert_eq!(stored, Some(expected), "attribute {attribute} value {raw}");
        }
    }

    /// msodbcsql rejects anything above `SQL_IS_ON` for MSF with `HY024`
    /// (`sqlcmisc.cpp`), unlike the folding attributes above.
    #[test]
    fn multi_subnet_failover_accepts_only_on_and_off() {
        let attribute = SQL_COPT_SS_MULTISUBNET_FAILOVER;
        for (raw, expected) in [(0usize, Some(0u32)), (1, Some(1)), (2, None), (7, None)] {
            let h = TestHandles::with_env_dbc();
            let ret = unsafe { sql_set_connect_attr_w(h.dbc, attribute, raw as SqlPointer, 0) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            let stored = state.vendor_overrides.multi_subnet_failover;
            assert_eq!(stored, expected, "attribute {attribute} value {raw}");
            if expected.is_some() {
                assert_eq!(ret, SQL_SUCCESS, "attribute {attribute} value {raw}");
            } else {
                assert_eq!(ret, SQL_ERROR, "attribute {attribute} value {raw}");
                assert_eq!(
                    state.diag_records()[0].sql_state,
                    ERR_INVALID_ATTRIBUTE_VALUE.state,
                    "attribute {attribute} value {raw}"
                );
            }
        }
    }

    #[test]
    fn tnir_only_accepts_off_without_changing_msf() {
        use crate::api::exports::SQLSetConnectAttrW;

        let h = TestHandles::with_env_dbc();
        assert_eq!(
            unsafe {
                SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_MULTISUBNET_FAILOVER,
                    1usize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        for (raw, expected) in [
            (0usize, None),
            (1, Some(SQLSTATE_HYC00)),
            (2, Some(SQLSTATE_HY024)),
        ] {
            let rc = unsafe { SQLSetConnectAttrW(h.dbc, SQL_COPT_SS_TNIR, raw as SqlPointer, 0) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.vendor_overrides.multi_subnet_failover, Some(1));
            if let Some(state_code) = expected {
                assert_eq!(rc, SQL_ERROR);
                assert_eq!(state.diag_records()[0].sql_state, state_code);
            } else {
                assert_eq!(rc, SQL_SUCCESS);
            }
        }
    }

    /// `SQL_COPT_SS_WARN_ON_CP_ERROR` is a reporting preference, not a
    /// connection property, so it is settable in either state; only
    /// `SQL_WARN_YES` turns it on and anything outside the pair is `HY024`,
    /// matching msodbcsql (measured on retail 18.6.2.1 post-connect). See
    /// parity-deviations entry 23 (AB#47598).
    #[test]
    fn warn_on_cp_error_accepts_only_the_two_legal_values() {
        for (raw, expected) in [(0usize, Some(false)), (1, Some(true)), (2, None), (7, None)] {
            let h = TestHandles::with_env_dbc();
            let ret = unsafe {
                sql_set_connect_attr_w(h.dbc, SQL_COPT_SS_WARN_ON_CP_ERROR, raw as SqlPointer, 0)
            };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            match expected {
                Some(stored) => {
                    assert_eq!(ret, SQL_SUCCESS, "value {raw}");
                    assert_eq!(state.warn_on_cp_error, stored, "value {raw}");
                }
                None => {
                    assert_eq!(ret, SQL_ERROR, "value {raw}");
                    assert_eq!(
                        state.diag_records()[0].sql_state,
                        ERR_INVALID_ATTRIBUTE_VALUE.state,
                        "value {raw}"
                    );
                    assert!(
                        !state.warn_on_cp_error,
                        "a rejected value must not change the setting"
                    );
                }
            }
        }
    }

    /// Unlike the vendor attributes above, this one is accepted after connect:
    /// it changes nothing about the session, only what the driver reports.
    #[test]
    fn warn_on_cp_error_is_settable_after_connect() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;

        let ret = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_COPT_SS_WARN_ON_CP_ERROR, 1usize as SqlPointer, 0)
        };
        assert_eq!(ret, SQL_SUCCESS);
        assert!(dbc.inner.lock().unwrap().warn_on_cp_error);
    }

    #[test]
    fn vendor_attributes_after_connect_are_rejected() {
        // These select the transport and the credential, both fixed by the
        // handshake, so a late set could never apply. Measured against
        // msodbcsql: post-connect sets in the vendor band return HY011.
        // MultiSubnetFailover and TNIR share msodbcsql's `HY011` arm
        // (`sqlcmisc.cpp`).
        for attribute in [
            SQL_COPT_SS_ENCRYPT,
            SQL_COPT_SS_TRUST_SERVER_CERTIFICATE,
            SQL_COPT_SS_INTEGRATED_SECURITY,
            SQL_COPT_SS_MULTISUBNET_FAILOVER,
            SQL_COPT_SS_TNIR,
            SQL_COPT_SS_SERVER_SPN,
            SQL_COPT_SS_APPLICATION_INTENT,
            SQL_COPT_SS_AUTHENTICATION,
            SQL_COPT_SS_ATTACHDBFILENAME,
        ] {
            let h = TestHandles::with_env_dbc();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;

            let ret = unsafe { sql_set_connect_attr_w(h.dbc, attribute, 1usize as SqlPointer, 0) };
            assert_eq!(ret, SQL_ERROR, "attribute {attribute}");
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY011);
            assert_eq!(
                state.vendor_overrides,
                VendorConnOverrides::default(),
                "a rejected set must not change the stored value"
            );
        }
    }

    #[test]
    fn vendor_character_attribute_errors_clear_previous_value_as_native_does() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for (attribute, valid, invalid, sqlstate) in [
            (
                SQL_COPT_SS_SERVER_SPN,
                "x".repeat(260),
                "x".repeat(261),
                SQLSTATE_HY090,
            ),
            (
                SQL_COPT_SS_APPLICATION_INTENT,
                "ReadOnly".to_owned(),
                "ReadOnly ".to_owned(),
                SQLSTATE_HY024,
            ),
        ] {
            for (input, expected) in [(valid, SQL_SUCCESS), (invalid, SQL_ERROR)] {
                let mut wide: Vec<u16> = input.encode_utf16().chain([0]).collect();
                assert_eq!(
                    unsafe {
                        sql_set_connect_attr_w(
                            h.dbc,
                            attribute,
                            wide.as_mut_ptr().cast(),
                            i32::from(SQL_NTS),
                        )
                    },
                    expected
                );
            }
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, sqlstate);
            if attribute == SQL_COPT_SS_SERVER_SPN {
                assert_eq!(state.vendor_overrides.server_spn.as_deref(), Some(""));
            } else {
                assert_eq!(state.vendor_overrides.application_intent, None);
            }
        }
    }

    #[test]
    fn server_spn_ignores_string_length_like_native() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut wide: Vec<u16> = "MSSQLSvc/hostXYZ".encode_utf16().chain([0]).collect();
        for length in [8, 0, -5] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr_w(
                        h.dbc,
                        SQL_COPT_SS_SERVER_SPN,
                        wide.as_mut_ptr().cast(),
                        length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .vendor_overrides
                    .server_spn
                    .as_deref(),
                Some("MSSQLSvc/hostXYZ")
            );
        }
    }

    #[test]
    fn attach_db_file_length_rules_match_native() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let attr = SQL_COPT_SS_ATTACHDBFILENAME;
        let stored = || {
            dbc.inner
                .lock()
                .unwrap()
                .vendor_overrides
                .attach_db_file
                .clone()
        };
        let set = |units: &mut [u16], length: SqlInteger| unsafe {
            sql_set_connect_attr_w(h.dbc, attr, units.as_mut_ptr().cast(), length)
        };
        let max = MAX_ATTACH_DB_FILE_PATH;

        let mut at_max: Vec<u16> = "x".repeat(max).encode_utf16().chain([0]).collect();
        assert_eq!(set(&mut at_max, i32::from(SQL_NTS)), SQL_SUCCESS);
        assert_eq!(stored().map(|s| s.len()), Some(max));

        // An over-long NUL-terminated value fails and clears the previous value.
        let mut over: Vec<u16> = "x".repeat(max + 1).encode_utf16().chain([0]).collect();
        assert_eq!(set(&mut over, i32::from(SQL_NTS)), SQL_ERROR);
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records()[0].sql_state,
            SQLSTATE_HY090
        );
        assert_eq!(stored().as_deref(), Some(""));

        // The same value with an explicit length is truncated, not rejected.
        let bytes = ((max + 1) * size_of::<SqlWChar>()) as SqlInteger;
        assert_eq!(set(&mut over, bytes), SQL_SUCCESS);
        assert_eq!(stored().map(|s| s.len()), Some(max));

        // An explicit length stops at an embedded NUL and drops an odd byte.
        let mut text: Vec<u16> = "a.mdf\0b".encode_utf16().collect();
        assert_eq!(set(&mut text, 14), SQL_SUCCESS);
        assert_eq!(stored().as_deref(), Some("a.mdf"));
        assert_eq!(set(&mut text, 7), SQL_SUCCESS);
        assert_eq!(stored().as_deref(), Some("a.m"));

        // A negative non-NTS length is HY090 even when connected, and keeps the value.
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;
        assert_eq!(set(&mut text, -5), SQL_ERROR);
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records()[0].sql_state,
            SQLSTATE_HY090
        );
        assert_eq!(stored().as_deref(), Some("a.m"));
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;

        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, attr, std::ptr::null_mut(), -5) },
            SQL_SUCCESS
        );
        assert_eq!(stored().as_deref(), Some(""));
    }

    #[test]
    fn application_intent_invalid_length_precedes_connection_state() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut intent: Vec<u16> = "ReadOnly".encode_utf16().chain([0]).collect();
        let input = intent.as_mut_ptr().cast();
        let attribute = SQL_COPT_SS_APPLICATION_INTENT;
        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, attribute, input, i32::from(SQL_NTS)) },
            SQL_SUCCESS
        );
        for connection_state in [ConnectionState::Disconnected, ConnectionState::Connected] {
            dbc.inner.lock().unwrap().connection_state = connection_state;
            for length in [-5, SQL_IS_POINTER] {
                assert_eq!(
                    unsafe { sql_set_connect_attr_w(h.dbc, attribute, input, length) },
                    SQL_ERROR
                );
                let state = dbc.inner.lock().unwrap();
                assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY090);
                assert_eq!(
                    state.vendor_overrides.application_intent.as_deref(),
                    Some("ReadOnly")
                );
            }
        }
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;
        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, attribute, input, 14) },
            SQL_ERROR
        );
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY024);
        assert_eq!(state.vendor_overrides.application_intent, None);
    }

    #[test]
    fn null_vendor_string_sets_explicit_default_regardless_of_length() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for (attr, text, expected) in [
            (SQL_COPT_SS_SERVER_SPN, "MSSQLSvc/host", ""),
            (
                SQL_COPT_SS_APPLICATION_INTENT,
                "ReadOnly",
                DEFAULT_APPLICATION_INTENT_ATTR,
            ),
        ] {
            let mut input: Vec<u16> = text.encode_utf16().chain([0]).collect();
            assert_eq!(
                unsafe {
                    sql_set_connect_attr_w(
                        h.dbc,
                        attr,
                        input.as_mut_ptr().cast(),
                        i32::from(SQL_NTS),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { sql_set_connect_attr_w(h.dbc, attr, std::ptr::null_mut(), -5) },
                SQL_SUCCESS
            );
            let state = dbc.inner.lock().unwrap();
            let value = if attr == SQL_COPT_SS_SERVER_SPN {
                state.vendor_overrides.server_spn.as_deref()
            } else {
                state.vendor_overrides.application_intent.as_deref()
            };
            assert_eq!(value, Some(expected));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn doubled_nts_is_recognized_only_by_wide_vendor_setters() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let length = i32::from(SQL_NTS) * 2;
        for (attribute, value) in [
            (SQL_COPT_SS_APPLICATION_INTENT, "ReadOnly"),
            (SQL_COPT_SS_ATTACHDBFILENAME, "/data/a.mdf"),
        ] {
            let mut input: Vec<u16> = value.encode_utf16().chain([0]).collect();
            let ptr = input.as_mut_ptr().cast();
            assert_eq!(
                unsafe { sql_set_connect_attr_w(h.dbc, attribute, ptr, length) },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { sql_set_connect_attr(h.dbc, attribute, ptr, length) },
                SQL_ERROR
            );
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY090);
            let stored = if attribute == SQL_COPT_SS_APPLICATION_INTENT {
                state.vendor_overrides.application_intent.as_deref()
            } else {
                state.vendor_overrides.attach_db_file.as_deref()
            };
            assert_eq!(stored, Some(value));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn vendor_character_attributes_accept_unixodbc_ansi_and_wide_replay() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let wide_bytes = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_ne_bytes)
                .collect::<Vec<_>>()
        };
        for (attribute, mut bytes, expected) in [
            (
                SQL_COPT_SS_APPLICATION_INTENT,
                b"ReadOnly\0\0".to_vec(),
                "ReadOnly",
            ),
            (
                SQL_COPT_SS_APPLICATION_INTENT,
                wide_bytes("rEaDwRiTe"),
                "rEaDwRiTe",
            ),
            (
                SQL_COPT_SS_SERVER_SPN,
                b"MSSQLSvc/caf\xc3\xa9\0\0".to_vec(),
                "MSSQLSvc/caf\u{e9}",
            ),
            (
                SQL_COPT_SS_SERVER_SPN,
                wide_bytes("MSSQLSvc/caf\u{e9}"),
                "MSSQLSvc/caf\u{e9}",
            ),
            (SQL_COPT_SS_SERVER_SPN, wide_bytes("\u{e9}"), "\u{e9}"),
            (
                SQL_COPT_SS_APPLICATION_INTENT,
                [wide_bytes("ReadOnly"), vec![b'x']].concat(),
                "ReadOnly",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                b"/data/caf\xc3\xa9.mdf".to_vec(),
                "/data/caf\u{e9}.mdf",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                wide_bytes("/data/caf\u{e9}.mdf"),
                "/data/caf\u{e9}.mdf",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                wide_bytes("\u{4e2d}ab"),
                "\u{4e2d}ab",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                wide_bytes("\u{4e2d}/\u{4f60}\u{597d}"),
                "\u{4e2d}/\u{4f60}\u{597d}",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                wide_bytes("\u{4e2d}/\0"),
                "\u{4e2d}/",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                wide_bytes("/\u{4e2d}\u{6587}\u{6570}\u{636e}\u{5e93}.mdf"),
                "/\u{4e2d}\u{6587}\u{6570}\u{636e}\u{5e93}.mdf",
            ),
            (
                SQL_COPT_SS_ATTACHDBFILENAME,
                [wide_bytes("/\u{4f60}\u{597d}"), vec![0, 0]].concat(),
                "/\u{4f60}\u{597d}",
            ),
            (
                SQL_COPT_SS_SERVER_SPN,
                wide_bytes("s\u{4e2d}\u{6587}\u{6570}\u{636e}\u{5e93}"),
                "s\u{4e2d}\u{6587}\u{6570}\u{636e}\u{5e93}",
            ),
        ] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr(
                        h.dbc,
                        attribute,
                        bytes.as_mut_ptr().cast(),
                        bytes.len() as SqlInteger,
                    )
                },
                SQL_SUCCESS
            );
            let state = dbc.inner.lock().unwrap();
            let actual = match attribute {
                SQL_COPT_SS_SERVER_SPN => &state.vendor_overrides.server_spn,
                SQL_COPT_SS_ATTACHDBFILENAME => &state.vendor_overrides.attach_db_file,
                _ => &state.vendor_overrides.application_intent,
            };
            assert_eq!(actual.as_deref(), Some(expected));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn attach_file_ansi_replay_uses_the_connection_client_encoding() {
        use crate::api::odbc_types::{SQL_COPT_SS_ATTACHDBFILENAME, SQL_NTS};
        use crate::conversion::client_encoding::{
            ClientEncoding,
            test_support::{Call, with_failure},
        };

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().client_encoding = ClientEncoding::for_code_page(1252).unwrap();

        let ansi_nts = b"/data/caf\xe9.mdf\0".to_vec();
        let ansi_explicit = b"/data/caf\xe9.mdf".to_vec();
        for (bytes, length) in [
            (ansi_nts.as_slice(), SqlInteger::from(SQL_NTS)),
            (ansi_explicit.as_slice(), ansi_explicit.len() as SqlInteger),
        ] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr(
                        h.dbc,
                        SQL_COPT_SS_ATTACHDBFILENAME,
                        bytes.as_ptr().cast_mut().cast(),
                        length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .vendor_overrides
                    .attach_db_file
                    .as_deref(),
                Some("/data/caf\u{e9}.mdf")
            );
        }

        let result = with_failure(Call::Decode, 0, || unsafe {
            sql_set_connect_attr(
                h.dbc,
                SQL_COPT_SS_ATTACHDBFILENAME,
                ansi_explicit.as_ptr().cast_mut().cast(),
                ansi_explicit.len() as SqlInteger,
            )
        });
        assert_eq!(result, SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(
            state.diag_records()[0].sql_state,
            ERR_INTERNAL_CONVERSION.state
        );
        assert!(
            state.diag_records()[0]
                .message
                .ends_with(ERR_INTERNAL_CONVERSION.text)
        );
        assert_eq!(
            state.vendor_overrides.attach_db_file.as_deref(),
            Some("/data/caf\u{e9}.mdf")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn ansi_vendor_spn_replay_uses_the_connection_client_encoding() {
        use crate::conversion::client_encoding::ClientEncoding;

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().client_encoding = ClientEncoding::for_code_page(1252).unwrap();
        let spn = b"MSSQLSvc/caf\xe9";
        assert_eq!(
            unsafe {
                sql_set_connect_attr(
                    h.dbc,
                    SQL_COPT_SS_SERVER_SPN,
                    spn.as_ptr().cast_mut().cast(),
                    spn.len() as SqlInteger,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            dbc.inner
                .lock()
                .unwrap()
                .vendor_overrides
                .server_spn
                .as_deref(),
            Some("MSSQLSvc/caf\u{e9}")
        );
    }

    #[cfg(all(not(windows), target_endian = "little"))]
    #[test]
    fn attach_file_replay_uses_native_nul_rule() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for (input, ansi, wide) in [
            (
                b"a.mdf\0tail".as_slice(),
                "a.mdf",
                "\u{2e61}\u{646d}f\u{6174}\u{6c69}",
            ),
            (
                b"C:\\data\\a.mdf\0tail\0".as_slice(),
                "C:\\data\\a.mdf",
                "\u{3a43}\u{645c}\u{7461}\u{5c61}\u{2e61}\u{646d}f\u{6174}\u{6c69}",
            ),
        ] {
            let mut bytes = input.to_vec();
            for (length, expected) in [
                (ansi.len() as SqlInteger, ansi),
                (SqlInteger::from(SQL_NTS), ansi),
                (input.len() as SqlInteger, wide),
            ] {
                assert_eq!(
                    unsafe {
                        sql_set_connect_attr(
                            h.dbc,
                            SQL_COPT_SS_ATTACHDBFILENAME,
                            bytes.as_mut_ptr().cast(),
                            length,
                        )
                    },
                    SQL_SUCCESS
                );
                let state = dbc.inner.lock().unwrap();
                assert_eq!(
                    state.vendor_overrides.attach_db_file.as_deref(),
                    Some(expected),
                    "input {input:?}, length {length}"
                );
            }
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn replay_length_is_checked_before_state_and_decoding() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut oversized = vec![b'x'; MAX_REPLAY_BYTES + 1];
        let mut nts = [oversized.as_slice(), &[0]].concat();
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Connected;
        for attribute in [
            SQL_COPT_SS_SERVER_SPN,
            SQL_COPT_SS_APPLICATION_INTENT,
            SQL_ATTR_CURRENT_CATALOG,
            SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
        ] {
            for (value, length) in [
                (oversized.as_mut_ptr(), -5),
                (oversized.as_mut_ptr(), oversized.len() as SqlInteger),
                (nts.as_mut_ptr(), SqlInteger::from(SQL_NTS)),
            ] {
                assert_eq!(
                    unsafe { sql_set_connect_attr(h.dbc, attribute, value.cast(), length) },
                    SQL_ERROR
                );
                assert_eq!(
                    dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                    SQLSTATE_HY090
                );
            }
        }
        // Exactly the byte ceiling (both forms) reaches the state check,
        // unlike a string one byte longer.
        nts[MAX_REPLAY_BYTES] = 0;
        for (value, length) in [
            (oversized.as_mut_ptr(), MAX_REPLAY_BYTES as SqlInteger),
            (nts.as_mut_ptr(), SqlInteger::from(SQL_NTS)),
        ] {
            assert_eq!(
                unsafe {
                    sql_set_connect_attr(h.dbc, SQL_COPT_SS_SERVER_SPN, value.cast(), length)
                },
                SQL_ERROR
            );
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                SQLSTATE_HY011
            );
        }
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;
    }

    #[cfg(not(windows))]
    #[test]
    fn unterminated_wide_spn_replay_enforces_limit() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for (len, expected) in [(MAX_SPN, SQL_SUCCESS), (MAX_SPN + 1, SQL_ERROR)] {
            let mut wide = vec![u16::from(b'x'); len].into_boxed_slice();
            assert_eq!(
                unsafe {
                    sql_set_connect_attr(
                        h.dbc,
                        SQL_COPT_SS_SERVER_SPN,
                        wide.as_mut_ptr().cast(),
                        (len * size_of::<SqlWChar>()) as SqlInteger,
                    )
                },
                expected
            );
            let state = dbc.inner.lock().unwrap();
            if expected == SQL_SUCCESS {
                assert_eq!(
                    state.vendor_overrides.server_spn.as_deref(),
                    Some("x".repeat(len).as_str())
                );
            } else {
                assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY090);
            }
        }
    }

    #[test]
    fn vendor_authentication_invalid_values_preserve_previous_mode() {
        let h = TestHandles::with_env_dbc();
        let attribute = SQL_COPT_SS_AUTHENTICATION;
        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, attribute, 7usize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        for invalid in [8, usize::MAX] {
            assert_eq!(
                unsafe { sql_set_connect_attr_w(h.dbc, attribute, invalid as SqlPointer, 0) },
                SQL_ERROR
            );
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY024);
            assert_eq!(
                state.vendor_overrides.authentication,
                AuthenticationAttr {
                    value: 7,
                    explicit: true
                }
            );
        }
    }

    #[test]
    fn encrypt_normalization_covers_the_whole_range() {
        assert_eq!(normalize_encrypt(0), 0);
        assert_eq!(normalize_encrypt(1), 1);
        assert_eq!(normalize_encrypt(2), 2);
        for out_of_range in [3u64, 7, u64::MAX] {
            assert_eq!(
                normalize_encrypt(out_of_range),
                1,
                "out-of-range {out_of_range} must fold to on, not error"
            );
        }
    }
}
