// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLGetConnectAttrW.
//!
//! Reports the attributes `SQLSetConnectAttrW` accepts, so a set/get round-trip
//! returns the configured value (matching msodbcsql, which answers
//! `SQL_ATTR_ACCESS_MODE`, `SQL_ATTR_PACKET_SIZE` and the two timeouts at
//! `sqlcmisc.cpp:3038-3391`). Current catalog and client connection ID are
//! character attributes. Unsupported identifiers return a diagnostic rather
//! than claiming success without writing.

use mssql_tds::connection::client_context::DEFAULT_CONNECT_TIMEOUT_SECS;
use tracing::{debug, error};

use super::current_catalog::get_current_catalog;
use super::sqlstate::*;
use crate::api::attributes::{AttrOp, AttrScope, unimplemented_attr_diag};
use crate::api::odbc_types::SQL_COPT_SS_SPID;
use crate::api::odbc_types::{
    SQL_ATTR_ACCESS_MODE, SQL_ATTR_AUTOCOMMIT, SQL_ATTR_CONNECTION_DEAD,
    SQL_ATTR_CONNECTION_TIMEOUT, SQL_ATTR_CURRENT_CATALOG, SQL_ATTR_LOGIN_TIMEOUT,
    SQL_ATTR_PACKET_SIZE, SQL_ATTR_TXN_ISOLATION, SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON,
    SQL_CD_FALSE, SQL_CD_TRUE, SQL_COPT_SS_CLIENT_CONNECTION_ID, SQL_COPT_SS_CONNECT_RETRY_COUNT,
    SQL_COPT_SS_CONNECT_RETRY_INTERVAL, SQL_COPT_SS_CONNECTION_DEAD,
    SQL_COPT_SS_DATACLASSIFICATION_VERSION, SQL_COPT_SS_ENCRYPT, SQL_COPT_SS_INTEGRATED_SECURITY,
    SQL_COPT_SS_LONGASMAX, SQL_COPT_SS_MULTISUBNET_FAILOVER, SQL_COPT_SS_REGISTERED_APPLICATION,
    SQL_COPT_SS_TNIR, SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, SQL_COPT_SS_TXN_ISOLATION,
    SQL_COPT_SS_USER_DATA, SQL_COPT_SS_VECTOR_TYPE_SUPPORT, SQL_COPT_SS_WARN_ON_CP_ERROR,
    SQL_EN_ON, SQL_ERROR, SQL_INVALID_HANDLE, SQL_SUCCESS, SQL_WARN_NO, SQL_WARN_YES, SqlHandle,
    SqlInteger, SqlPointer, SqlReturn, SqlSmallInt,
};
use crate::api::odbc_types::{
    SQL_COPT_SS_APPLICATION_INTENT, SQL_COPT_SS_ATTACHDBFILENAME, SQL_COPT_SS_AUTHENTICATION,
    SQL_COPT_SS_SERVER_SPN, SQL_NO_TOTAL, SqlWChar,
};
use crate::api::util::{write_if_some, write_wide_attr};
use crate::connection::connection_string_parser::DEFAULT_APPLICATION_INTENT_ATTR;
use crate::error::{free_errors, post_sql_error};
use crate::handles::dbc::ConnectionState;
use crate::handles::{DbcHandle, HandleType, handle_from_raw};

/// Login timeout reported when the application has not set
/// `SQL_ATTR_LOGIN_TIMEOUT`, which is what the connect path falls back to.
const DEFAULT_LOGIN_TIMEOUT_SECS: u32 = DEFAULT_CONNECT_TIMEOUT_SECS;

/// Writes a four-byte integer attribute and its width (`GetParamValue` and the shared tail of
/// `SQLGetConnectAttrW`, `sqlcmisc.cpp`).
///
/// # Safety
/// `value_ptr` must be writable for one `u32`, and `string_length_ptr` null or
/// writable for one `SqlInteger`.
unsafe fn write_u32_attr(value_ptr: SqlPointer, string_length_ptr: *mut SqlInteger, value: u32) {
    unsafe {
        write_if_some(value_ptr as *mut u32, value);
        write_if_some(string_length_ptr, size_of::<u32>() as SqlInteger);
    }
}

/// Retrieves a connection attribute.
///
/// # Safety
/// - `connection_handle` must be a valid `DbcHandle` from `SQLAllocHandle`.
/// - `value_ptr`, when non-null, must be writable for `buffer_length` bytes for
///   string attributes, or for one value of the requested fixed-width attribute.
///   Where supported, `SQL_NO_TOTAL` requires room for the entire string and NUL.
/// - `string_length_ptr`, when non-null, must be writable for one `SqlInteger`.
pub(crate) unsafe fn sql_get_connect_attr_w(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
    string_length_ptr: *mut SqlInteger,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLGetConnectAttrW",
        connection_handle,
        debug!(
            ?connection_handle,
            attribute,
            ?value_ptr,
            buffer_length,
            ?string_length_ptr,
            "SQLGetConnectAttrW called",
        ),
        unsafe {
            sql_get_connect_attr_w_impl(
                connection_handle,
                attribute,
                value_ptr,
                buffer_length,
                string_length_ptr,
            )
        }
    )
}

/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`.
/// `value_ptr` and `string_length_ptr` must satisfy the same requirements as
/// [`sql_get_connect_attr_w`].
unsafe fn sql_get_connect_attr_w_impl(
    connection_handle: SqlHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
    string_length_ptr: *mut SqlInteger,
) -> SqlReturn {
    if connection_handle.is_null() {
        error!("SQLGetConnectAttrW: connection_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
    debug_assert_eq!(
        dbc.object_type,
        HandleType::Dbc,
        "SQLGetConnectAttrW: handle is not a DBC"
    );

    sql_get_connect_attr_w_safe(dbc, attribute, value_ptr, buffer_length, string_length_ptr)
}

fn sql_get_connect_attr_w_safe(
    dbc: &DbcHandle,
    attribute: SqlInteger,
    value_ptr: SqlPointer,
    buffer_length: SqlInteger,
    string_length_ptr: *mut SqlInteger,
) -> SqlReturn {
    // CURRENT_CATALOG does its own locking and can consult the server.
    //
    // SAFETY: the caller guarantees `value_ptr` is null or writable for
    // `buffer_length` bytes, and `string_length_ptr` is null or writable for one
    // `SQLINTEGER`.
    if attribute == SQL_ATTR_CURRENT_CATALOG {
        return unsafe { get_current_catalog(dbc, value_ptr, buffer_length, string_length_ptr) };
    }
    if attribute == SQL_ATTR_ACCESS_MODE {
        return super::database_read_only::get_access_mode(dbc, value_ptr, string_length_ptr);
    }

    let Ok(mut state) = dbc.inner.lock() else {
        error!("SQLGetConnectAttrW: dbc mutex poisoned");
        return SQL_ERROR;
    };
    free_errors(&mut state);

    let settings = (state.connection_state == ConnectionState::Connected)
        .then_some(state.effective_vendor_settings.as_ref())
        .flatten()
        .unwrap_or(&state.vendor_overrides);
    let vendor_text = match attribute {
        SQL_COPT_SS_SERVER_SPN => Some(settings.server_spn.as_deref().unwrap_or_default()),
        SQL_COPT_SS_ATTACHDBFILENAME => {
            Some(settings.attach_db_file.as_deref().unwrap_or_default())
        }
        SQL_COPT_SS_APPLICATION_INTENT => Some(
            settings
                .application_intent
                .as_deref()
                .unwrap_or(DEFAULT_APPLICATION_INTENT_ATTR),
        ),
        _ => None,
    };
    if let Some(value) = vendor_text.map(str::to_owned) {
        let buffer_length = if buffer_length == SQL_NO_TOTAL as SqlInteger {
            ((value.encode_utf16().count() + 1) * size_of::<SqlWChar>()) as SqlInteger
        } else {
            buffer_length
        };
        return unsafe {
            write_wide_attr(
                &mut *state,
                value_ptr.cast(),
                buffer_length,
                string_length_ptr,
                &value,
            )
        };
    }

    match attribute {
        SQL_COPT_SS_REGISTERED_APPLICATION => {
            // msodbcsql sqlcmisc.cpp uses GetParamValue<SQLUSMALLINT> here.
            // SAFETY: the caller supplies optional outputs for one u16 and one SQLINTEGER.
            unsafe {
                write_if_some(value_ptr.cast(), state.registered_application);
                write_if_some(string_length_ptr, size_of::<u16>() as SqlInteger);
            }
            SQL_SUCCESS
        }
        SQL_COPT_SS_AUTHENTICATION => {
            unsafe {
                write_u32_attr(
                    value_ptr,
                    string_length_ptr,
                    state.vendor_overrides.authentication.value,
                );
            }
            SQL_SUCCESS
        }
        SQL_COPT_SS_VECTOR_TYPE_SUPPORT => {
            use mssql_tds::connection::client_context::VectorVersion;
            let version = (state.connection_state == ConnectionState::Connected)
                .then_some(state.effective_vendor_settings.as_ref())
                .flatten()
                .and_then(|settings| settings.vector_type_support)
                .or(state.vendor_overrides.vector_type_support)
                .unwrap_or(VectorVersion::Off);
            let value = match version {
                VectorVersion::Off => 0,
                VectorVersion::V1 => 1,
                VectorVersion::V2 => 2,
            };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, value) };
            SQL_SUCCESS
        }
        SQL_COPT_SS_SPID => {
            if state.connection_state != ConnectionState::Connected {
                post_diag(&mut state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
                return SQL_ERROR;
            }
            // A live DBC installs the snapshot before entering Connected under this lock.
            let Some(spid) = state.wire.server_spid() else {
                error!("SQLGetConnectAttrW: connected session has no SPID snapshot");
                post_sql_error(
                    &mut *state,
                    SQLSTATE_HY000,
                    0,
                    "Connected session has no SPID snapshot",
                );
                return SQL_ERROR;
            };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, u32::from(spid)) };
            SQL_SUCCESS
        }
        SQL_COPT_SS_CLIENT_CONNECTION_ID => {
            if state.connection_state != ConnectionState::Connected {
                post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
                return SQL_ERROR;
            }
            let Some(id) = state
                .identity
                .client_connection_id
                .as_ref()
                .and_then(|identity| identity.client_connection_id())
            else {
                error!("SQLGetConnectAttrW: connected session has no client connection ID");
                post_sql_error(
                    &mut *state,
                    SQLSTATE_HY000,
                    0,
                    "Connected session has no client connection ID",
                );
                return SQL_ERROR;
            };
            // msodbcsql's getter uses PrintGUID and fCopyStrToBuffer, not a
            // binary SQLGUID (sqlcmisc.cpp, SQL_COPT_SS_CLIENT_CONNECTION_ID).
            let mut buffer = uuid::Uuid::encode_buffer();
            let value = id.hyphenated().encode_upper(&mut buffer);
            let buffer_length = if buffer_length == -4 {
                // The reference accepts SQL_NO_TOTAL for a full string buffer.
                74
            } else {
                // Other negative lengths follow the shared zero-capacity
                // truncation path, matching native ODBC's -2 result (01004).
                buffer_length
            };
            unsafe {
                super::util::write_wide_attr(
                    &mut *state,
                    value_ptr.cast(),
                    buffer_length,
                    string_length_ptr,
                    value,
                )
            }
        }
        SQL_ATTR_LOGIN_TIMEOUT => {
            // SQLUINTEGER attribute: write the current value into the caller's
            // buffer. `Some(0)` reflects an app-set "wait indefinitely"; an
            // unset attribute reports the driver default.
            let secs = state.login_timeout.unwrap_or(DEFAULT_LOGIN_TIMEOUT_SECS);
            unsafe { write_u32_attr(value_ptr, string_length_ptr, secs) };
            debug!(secs, "SQLGetConnectAttrW: login timeout returned");
            SQL_SUCCESS
        }
        SQL_COPT_SS_LONGASMAX => {
            // msodbcsql's shared numeric tail accepts either output as NULL
            // (sqlcmisc.cpp, ExportImp::SQLGetConnectAttrW).
            let [b0, b1, b2, b3, ..] = state.long_as_max().to_le_bytes();
            unsafe {
                write_if_some(
                    value_ptr.cast::<u32>(),
                    u32::from_le_bytes([b0, b1, b2, b3]),
                );
                write_if_some(string_length_ptr, 4);
            }
            SQL_SUCCESS
        }
        SQL_COPT_SS_DATACLASSIFICATION_VERSION => {
            // The requested version, not the negotiated one: msodbcsql reads it
            // from `dwOptions` through the same numeric tail as LongAsMax.
            unsafe {
                write_if_some(
                    value_ptr.cast::<u32>(),
                    u32::from(state.data_classification_version),
                );
                write_if_some(string_length_ptr, 4);
            }
            SQL_SUCCESS
        }
        // msodbcsql answers through its shared numeric tail,
        // `*(UDWORD*)pvParam = (UDWORD)dwOptions[...]` (`sqlcmisc.cpp`): only
        // the low 32 bits of the stored pointer, StringLength 4, in any
        // connection state. A wider write could overrun a caller that sized
        // its buffer for msodbcsql, so the truncation is kept.
        SQL_COPT_SS_USER_DATA => {
            // Deliberate truncation, as msodbcsql's (UDWORD) cast.
            let value = state.user_data as u32;
            unsafe {
                write_if_some(value_ptr.cast::<u32>(), value);
                write_if_some(string_length_ptr, 4);
            }
            SQL_SUCCESS
        }
        // The remaining attributes the set-side accepts. Returning HYC00 here
        // would make a set/get round-trip fail for a value the driver had just
        // reported as accepted.
        SQL_ATTR_CONNECTION_TIMEOUT
        | SQL_ATTR_PACKET_SIZE
        | SQL_ATTR_AUTOCOMMIT
        | SQL_ATTR_TXN_ISOLATION
        | SQL_COPT_SS_TXN_ISOLATION => {
            let value = match attribute {
                SQL_ATTR_CONNECTION_TIMEOUT => dbc.connection_timeout(),
                // msodbcsql reads autocommit and isolation from `dwOptions`
                // in `sqlcmisc.cpp` (`SQLGetConnectAttrW`), without a round trip.
                SQL_ATTR_AUTOCOMMIT => {
                    if state.autocommit {
                        SQL_AUTOCOMMIT_ON
                    } else {
                        SQL_AUTOCOMMIT_OFF
                    }
                }
                SQL_ATTR_TXN_ISOLATION | SQL_COPT_SS_TXN_ISOLATION => state.txn_isolation,
                // SQL_ATTR_PACKET_SIZE: the resolved value for the live
                // connection when connected, else the app-set attribute/default.
                _ => state.effective_packet_size.unwrap_or(state.packet_size),
            };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, value) };
            debug!(attribute, value, "SQLGetConnectAttrW: attribute returned");
            SQL_SUCCESS
        }
        SQL_COPT_SS_WARN_ON_CP_ERROR => {
            let value = if state.warn_on_cp_error {
                SQL_WARN_YES as u32
            } else {
                SQL_WARN_NO as u32
            };
            // msodbcsql's GetParamValue(..., true) writes the length only
            // when the value pointer is present.
            unsafe {
                write_if_some(value_ptr.cast::<u32>(), value);
                if !value_ptr.is_null() {
                    write_if_some(string_length_ptr, 4);
                }
            }
            SQL_SUCCESS
        }
        // The `SQL_COPT_SS_*` forms of Encrypt / TrustServerCertificate /
        // Trusted_Connection / MultiSubnetFailover / TransparentNetworkIPResolution.
        // While connected this reports the resolved setting, whether it came
        // from the attribute or the keyword -- measured for Encrypt: with no
        // attribute set, `Encrypt=no` reads back 0.
        //
        // MSF reports the captured connection policy when connected and the
        // explicit override or frozen startup default otherwise. TNIR is absent:
        // its getter always reports off, and its setter accepts only off.
        SQL_COPT_SS_ENCRYPT
        | SQL_COPT_SS_TRUST_SERVER_CERTIFICATE
        | SQL_COPT_SS_INTEGRATED_SECURITY
        | SQL_COPT_SS_MULTISUBNET_FAILOVER
        | SQL_COPT_SS_TNIR => {
            let settings = if state.connection_state == ConnectionState::Connected {
                state.effective_vendor_settings.as_ref()
            } else {
                None
            }
            .unwrap_or(&state.vendor_overrides);
            let value = match attribute {
                SQL_COPT_SS_ENCRYPT => settings.encrypt.unwrap_or(SQL_EN_ON as u32),
                SQL_COPT_SS_TRUST_SERVER_CERTIFICATE => {
                    settings.trust_server_certificate.unwrap_or(0)
                }
                SQL_COPT_SS_MULTISUBNET_FAILOVER => match settings.multi_subnet_failover {
                    Some(value) => value,
                    None => match mssql_tds::connection::multi_subnet_failover::default_multi_subnet_failover() {
                        Ok(policy) => u32::from(policy.enabled),
                        Err(error) => {
                            post_tds_error(&mut state, &error, SQLSTATE_HY000);
                            return SQL_ERROR;
                        }
                    },
                },
                SQL_COPT_SS_TNIR => 0,
                _ => settings.integrated_security.unwrap_or(0),
            };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, value) };
            debug!(
                attribute,
                value, "SQLGetConnectAttrW: vendor attribute returned"
            );
            SQL_SUCCESS
        }
        SQL_ATTR_CONNECTION_DEAD => {
            // Cached, never-probe liveness (D1/D2): report DEAD unless the DBC is
            // connected and its client has not been observed dead. Peek the
            // client under the DBC mutex — never `take` it (D8) and never touch
            // the socket. `SQL_CD_FALSE` means "not known dead", not "proven
            // healthy"; a connection that failed silently while idle is
            // recovered on the next operation. Disconnected/never-connected
            // reads DEAD so a pool discards it.
            //
            // A connected DBC whose client is momentarily absent is mid-claim:
            // another thread owns it for I/O (`claim_dbc_client` /
            // `claim_connection`). That is an in-flight healthy connection, not
            // a dead one, so it reads "not known dead" — reporting DEAD here
            // would let a concurrent pool liveness check discard a connection
            // that is merely busy.
            let known_dead = match state.connection_state {
                ConnectionState::Connected => state
                    .wire
                    .client()
                    .is_some_and(|client| client.is_connection_dead()),
                _ => true,
            };
            let value = if known_dead {
                SQL_CD_TRUE
            } else {
                SQL_CD_FALSE
            };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, value) };
            debug!(value, "SQLGetConnectAttrW: connection-dead returned");
            SQL_SUCCESS
        }
        SQL_COPT_SS_CONNECTION_DEAD => {
            // Forced probe, msodbcsql's `CheckConnection(true)`
            // (`sqlcmisc.cpp`, `TdsParser.h`): the cached verdict, else a
            // non-blocking socket peek that ignores the liveness-check window.
            // The peek consumes nothing, so it runs even while a statement
            // has unread results reserved on the wire, as msodbcsql's does.
            //
            // A client leased to another thread for I/O, or mid-recovery
            // (which happens under a lease), reads alive, as msodbcsql reports
            // `SQL_CD_FALSE` during recovery. Disconnected/never-connected
            // reads dead, as for `SQL_ATTR_CONNECTION_DEAD`.
            //
            // msodbcsql writes `*pvParam` without a NULL check; a NULL
            // `ValuePtr` here still probes, reports only the length, and
            // succeeds.
            let dead = match state.connection_state {
                ConnectionState::Connected => state.wire.probe_parked_client().unwrap_or(false),
                _ => true,
            };
            let value = if dead { SQL_CD_TRUE } else { SQL_CD_FALSE };
            unsafe { write_u32_attr(value_ptr, string_length_ptr, value) };
            debug!(
                value,
                "SQLGetConnectAttrW: forced connection-dead probe returned"
            );
            SQL_SUCCESS
        }
        SQL_COPT_SS_CONNECT_RETRY_COUNT | SQL_COPT_SS_CONNECT_RETRY_INTERVAL => {
            // The retry cases in msodbcsql's `sqlcmisc.cpp` (`SQLGetConnectAttrW`)
            // return 08003 without a live connection. Otherwise
            // `GetParamValue<SQLSMALLINT>` writes 16 bits when `ValuePtr` is
            // non-null and sets `*StringLength = 2` either way.
            let Some(settings) = state
                .connect_retry
                .filter(|_| state.connection_state == ConnectionState::Connected)
            else {
                error!(attribute, "SQLGetConnectAttrW: connection does not exist");
                post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
                return SQL_ERROR;
            };
            let value = SqlSmallInt::from(if attribute == SQL_COPT_SS_CONNECT_RETRY_COUNT {
                settings.count
            } else {
                settings.interval
            });
            unsafe {
                write_if_some(value_ptr as *mut SqlSmallInt, value);
                write_if_some(
                    string_length_ptr,
                    std::mem::size_of::<SqlSmallInt>() as SqlInteger,
                );
            }
            debug!(
                attribute,
                value, "SQLGetConnectAttrW: connect retry returned"
            );
            SQL_SUCCESS
        }
        // Any other identifier is not one this driver reports: surface a
        // diagnostic rather than claiming success while leaving the caller's
        // buffer untouched. Which diagnostic depends on whether msodbcsql
        // recognizes the identifier *on the get path* — recognition is not
        // symmetric. `SQL_ATTR_ANSI_APP` lands here deliberately (the Driver
        // Manager sets it and ODBC defines no way to read it back), and so does
        // `SQL_ATTR_QUERY_TIMEOUT`, which msodbcsql accepts on a connection but
        // refuses to report back; both stay `HY092`. See `attributes.rs`.
        _ => {
            post_diag(
                &mut state,
                unimplemented_attr_diag(AttrScope::Dbc, AttrOp::Get, attribute),
            );
            SQL_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{
        DEFAULT_PACKET_SIZE, SQL_ATTR_ANSI_APP, SQL_ATTR_CONNECTION_DEAD, SQL_ATTR_QUERY_TIMEOUT,
        SQL_CD_FALSE, SQL_CD_TRUE, SQL_MODE_READ_WRITE, SQL_SUCCESS_WITH_INFO,
        SQL_TXN_READ_COMMITTED, SQL_TXN_SS_SNAPSHOT,
    };
    use crate::api::set_connect_attr::sql_set_connect_attr_w;
    use crate::handles::dbc::{ConnectRetrySettings, VendorConnOverrides};
    use crate::test_support::TestHandles;

    fn install_identity(h: &TestHandles, id: uuid::Uuid) {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.trace.establish(id);
        let mut state = dbc.inner.lock().unwrap();
        state.connection_state = ConnectionState::Connected;
        state.identity.client_connection_id = Some(std::sync::Arc::clone(&dbc.trace));
    }

    #[test]
    fn client_connection_id_is_a_wide_string_and_tracks_reconnect() {
        let h = TestHandles::with_env_dbc();
        for id in [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()] {
            install_identity(&h, id);
            let mut output = [0_u16; 37];
            let mut length = -1;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_CLIENT_CONNECTION_ID,
                        output.as_mut_ptr().cast(),
                        74,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(length, 72);
            assert_eq!(output[36], 0);
            assert_eq!(
                uuid::Uuid::parse_str(&String::from_utf16(&output[..36]).unwrap()).unwrap(),
                id
            );
        }
    }

    #[test]
    fn client_connection_id_length_probe_and_truncation() {
        let h = TestHandles::with_env_dbc();
        install_identity(&h, uuid::Uuid::new_v4());
        let mut length = -1;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    std::ptr::null_mut(),
                    0,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(length, 72);
        let mut output = [0xffff_u16; 5];
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    output.as_mut_ptr().cast(),
                    8,
                    &mut length,
                )
            },
            crate::api::odbc_types::SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(length, 72);
        assert_eq!(output[3], 0);
        assert_eq!(output[4], 0xffff);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            *b"01004"
        );
        for buffer_length in [-2, 0, 1] {
            output.fill(0xffff);
            length = -1;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_CLIENT_CONNECTION_ID,
                        output.as_mut_ptr().cast(),
                        buffer_length,
                        &mut length,
                    )
                },
                crate::api::odbc_types::SQL_SUCCESS_WITH_INFO
            );
            assert_eq!(length, 72);
            assert_eq!(output, [0xffff; 5], "zero capacity must not write");
            assert_eq!(dbc.inner.lock().unwrap().diag_records.len(), 1);
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records[0].sql_state,
                *b"01004"
            );
        }
    }

    #[test]
    fn client_connection_id_requires_a_connection_and_is_read_only() {
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_ERROR
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            *b"08003"
        );
        assert_eq!(
            unsafe {
                crate::api::exports::SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    std::ptr::null_mut(),
                    0,
                )
            },
            SQL_ERROR
        );
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY092
        );
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    std::ptr::null_mut(),
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_INVALID_HANDLE
        );
    }

    #[test]
    fn client_connection_id_accepts_unaligned_and_legacy_unbounded_buffers() {
        let h = TestHandles::with_env_dbc();
        let id = uuid::Uuid::new_v4();
        install_identity(&h, id);
        let mut output = crate::test_support::AlignedBuffer([0xaa_u8; 76]);
        let mut length = -1;
        assert_eq!(
            unsafe {
                crate::api::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    output.0.as_mut_ptr().add(1).cast(),
                    -4,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(length, 72);
        assert_eq!(output.0[0], 0xaa);
        assert_eq!(output.0[75], 0xaa);
        assert_eq!(&output.0[73..75], &[0, 0]);
        let text: Vec<_> = output.0[1..73]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        assert_eq!(
            String::from_utf16(&text).unwrap(),
            id.to_string().to_uppercase()
        );
    }

    #[test]
    fn missing_connected_identity_is_an_explicit_error() {
        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        assert_eq!(
            unsafe {
                crate::api::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_CLIENT_CONNECTION_ID,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_ERROR
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY000
        );
    }

    #[test]
    fn login_timeout_set_get_round_trips() {
        let h = TestHandles::with_env_dbc();
        let set = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_LOGIN_TIMEOUT, 42usize as SqlPointer, 0)
        };
        assert_eq!(set, SQL_SUCCESS);

        let mut out: u32 = 0;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_LOGIN_TIMEOUT,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_SUCCESS);
        assert_eq!(out, 42);
    }

    #[test]
    fn login_timeout_get_reports_default_when_unset() {
        let h = TestHandles::with_env_dbc();
        let mut out: u32 = 999;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_LOGIN_TIMEOUT,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_SUCCESS);
        assert_eq!(out, DEFAULT_LOGIN_TIMEOUT_SECS);
    }

    #[test]
    fn unsupported_attribute_returns_error() {
        let h = TestHandles::with_env_dbc();
        // 99999 is not an attribute identifier in any namespace -> HY092, not
        // silent success, matching the set-side and msodbcsql.
        let mut out: u32 = 0;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                99999,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY092);
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` is settable on a connection but deliberately not
    /// readable from one — msodbcsql answers `HY092`, and mssql-python reads the
    /// timeout back from the statement handle, never the connection.
    #[test]
    fn query_timeout_is_write_only_on_a_connection() {
        let h = TestHandles::with_env_dbc();
        let set = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_ATTR_QUERY_TIMEOUT, 17usize as SqlPointer, 0)
        };
        assert_eq!(set, SQL_SUCCESS);

        let mut out: u32 = 0;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_QUERY_TIMEOUT,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY092);
    }

    /// Reads an attribute back, asserting the call succeeded.
    fn get_u32(dbc: crate::api::odbc_types::SqlHandle, attribute: SqlInteger) -> u32 {
        let mut out: u32 = 0;
        let rc = unsafe {
            sql_get_connect_attr_w(
                dbc,
                attribute,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_SUCCESS, "attribute {attribute} should be readable");
        out
    }

    #[test]
    fn vendor_character_attributes_report_bytes_and_truncation() {
        let h = TestHandles::with_env_dbc();
        let attribute = SQL_COPT_SS_APPLICATION_INTENT;
        let input: Vec<u16> = "rEaDoNlY and ignored suffix".encode_utf16().collect();
        assert_eq!(
            unsafe {
                sql_set_connect_attr_w(h.dbc, attribute, input.as_ptr().cast_mut().cast(), 16)
            },
            SQL_SUCCESS
        );
        let mut bytes = -1;
        let mut out = [0u16; 9];
        for (capacity, expected, text) in [
            (8, SQL_SUCCESS_WITH_INFO, "rEa"),
            (18, SQL_SUCCESS, "rEaDoNlY"),
        ] {
            assert_eq!(
                unsafe {
                    sql_get_connect_attr_w(
                        h.dbc,
                        attribute,
                        out.as_mut_ptr().cast(),
                        capacity,
                        &mut bytes,
                    )
                },
                expected
            );
            assert_eq!(bytes, 16);
            assert_eq!(
                String::from_utf16_lossy(&out[..out.iter().position(|&n| n == 0).unwrap()]),
                text
            );
        }
        // msodbcsql's fCopyStrToBuffer path treats SQL_NO_TOTAL as room for the
        // whole string and NUL (`sqlcmisc.cpp`); other negative lengths have
        // no room, and a null buffer is a length query.
        for (value, capacity, expected, text) in [
            (
                out.as_mut_ptr(),
                SQL_NO_TOTAL as SqlInteger,
                SQL_SUCCESS,
                "rEaDoNlY",
            ),
            (out.as_mut_ptr(), -2, SQL_SUCCESS_WITH_INFO, ""),
            (std::ptr::null_mut(), 0, SQL_SUCCESS, ""),
        ] {
            out = [0; 9];
            bytes = -1;
            assert_eq!(
                unsafe {
                    sql_get_connect_attr_w(h.dbc, attribute, value.cast(), capacity, &mut bytes)
                },
                expected
            );
            assert_eq!(bytes, 16);
            assert_eq!(
                String::from_utf16_lossy(&out[..out.iter().position(|&n| n == 0).unwrap()]),
                text
            );
        }
    }

    #[test]
    fn vendor_authentication_reset_retains_readback_but_disables_override() {
        let h = TestHandles::with_env_dbc();
        let attribute = SQL_COPT_SS_AUTHENTICATION;
        assert_eq!(get_u32(h.dbc, attribute), 0);
        for mode in [1, 2, 3, 4, 6, 7] {
            assert_eq!(
                unsafe { sql_set_connect_attr_w(h.dbc, attribute, mode as SqlPointer, 0) },
                SQL_SUCCESS
            );
            assert_eq!(get_u32(h.dbc, attribute), mode as u32);
        }
        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, attribute, 5usize as SqlPointer, 0) },
            SQL_SUCCESS
        );
        assert_eq!(get_u32(h.dbc, attribute), 7);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(
            !dbc.inner
                .lock()
                .unwrap()
                .vendor_overrides
                .authentication
                .explicit
        );
    }

    #[test]
    fn every_attribute_the_set_side_accepts_can_be_read_back() {
        // The set side reported success for these, so the get side must not
        // answer HYC00 for a value it has just accepted.
        let h = TestHandles::with_env_dbc();
        for (attribute, value) in [
            (SQL_ATTR_ACCESS_MODE, 1u32),
            (SQL_ATTR_CONNECTION_TIMEOUT, 30),
            (SQL_ATTR_PACKET_SIZE, 16384),
            (SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            (SQL_ATTR_TXN_ISOLATION, SQL_TXN_SS_SNAPSHOT),
        ] {
            let set = unsafe {
                sql_set_connect_attr_w(h.dbc, attribute, value as usize as SqlPointer, 0)
            };
            assert_eq!(set, SQL_SUCCESS, "setting {attribute}");
            assert_eq!(get_u32(h.dbc, attribute), value, "reading {attribute} back");
        }
    }

    #[test]
    fn accepted_attributes_report_defaults_when_unset() {
        let h = TestHandles::with_env_dbc();
        assert_eq!(get_u32(h.dbc, SQL_ATTR_ACCESS_MODE), SQL_MODE_READ_WRITE);
        assert_eq!(
            get_u32(h.dbc, SQL_ATTR_CONNECTION_TIMEOUT),
            0,
            "ODBC default is no timeout"
        );
        assert_eq!(get_u32(h.dbc, SQL_ATTR_PACKET_SIZE), DEFAULT_PACKET_SIZE);
        assert_eq!(
            get_u32(h.dbc, SQL_ATTR_AUTOCOMMIT),
            SQL_AUTOCOMMIT_ON,
            "ODBC and msodbcsql both default to autocommit"
        );
        assert_eq!(
            get_u32(h.dbc, SQL_ATTR_TXN_ISOLATION),
            SQL_TXN_READ_COMMITTED
        );
    }

    #[test]
    fn ansi_app_is_not_readable() {
        // Set by the Driver Manager; ODBC defines no way to retrieve it, and
        // msodbcsql's get switch has no arm for it either.
        let h = TestHandles::with_env_dbc();
        let mut out: u32 = 0;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_ANSI_APP,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_ERROR);
    }

    /// `SQL_COPT_SS_MARS_ENABLED` (1224) is readable from msodbcsql, so a
    /// caller probing for MARS must get `HYC00` here rather than `HY092`.
    /// Contrast `query_timeout_is_write_only_on_a_connection`: msodbcsql's
    /// recognized set is not the same for the set and get paths, so the lookup
    /// is keyed by operation as well as scope.
    #[test]
    fn attribute_known_to_msodbcsql_reports_not_implemented() {
        let h = TestHandles::with_env_dbc();
        let mut out: u32 = 0;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                1224,
                &mut out as *mut u32 as SqlPointer,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HYC00);
    }

    /// Reads one of the two connection-dead attributes.
    fn dead_attr(dbc: SqlHandle, attribute: SqlInteger) -> u32 {
        let mut out: u32 = 12345;
        let mut length: SqlInteger = -1;
        let get = unsafe {
            sql_get_connect_attr_w(
                dbc,
                attribute,
                &mut out as *mut u32 as SqlPointer,
                0,
                &mut length,
            )
        };
        assert_eq!(get, SQL_SUCCESS, "attribute {attribute}");
        assert_eq!(length, 4, "attribute {attribute}");
        out
    }

    const DEAD_ATTRS: [SqlInteger; 2] = [SQL_ATTR_CONNECTION_DEAD, SQL_COPT_SS_CONNECTION_DEAD];

    #[test]
    fn connection_dead_reports_true_when_never_connected() {
        // D1: msodbcsql defaults the attribute to DEAD until a token read
        // succeeds; a freshly allocated DBC has no client, so a pool must
        // discard it. The forced probe has no socket to poll and agrees.
        let h = TestHandles::with_env_dbc();
        for attribute in DEAD_ATTRS {
            assert_eq!(dead_attr(h.dbc, attribute), SQL_CD_TRUE, "{attribute}");
        }
    }

    #[test]
    fn connection_dead_reports_false_when_connected_with_client_claimed() {
        // `Connected` with the client momentarily taken means another thread
        // owns it for I/O (`claim_dbc_client`). That is a busy-but-healthy
        // connection, so it must read "not known dead" — reporting DEAD would
        // let a concurrent pool liveness check discard an in-flight connection.
        // The forced probe cannot reach the socket either, and session
        // recovery runs under such a claim, where msodbcsql also reads FALSE.
        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        for attribute in DEAD_ATTRS {
            assert_eq!(dead_attr(h.dbc, attribute), SQL_CD_FALSE, "{attribute}");
        }
    }

    #[test]
    fn connection_dead_reports_false_when_connected_and_alive() {
        use crate::handles::DbcHandle;
        use crate::handles::handle_from_raw;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // A replay-transport client has not been observed dead, so the cached
        // liveness read reports ALIVE. (It has no socket, so the forced probe
        // is covered over a real one in `forced_probe`.)
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(tds_client_from_tokens(vec![]));

        assert_eq!(dead_attr(h.dbc, SQL_ATTR_CONNECTION_DEAD), SQL_CD_FALSE);

        // Clear the client so TestHandles drop does not try to disconnect it.
        dbc.inner.lock().unwrap().wire.clear_client_for_test();
    }

    #[test]
    fn connection_dead_reports_true_when_client_marked_dead() {
        use crate::handles::DbcHandle;
        use crate::handles::handle_from_raw;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // A connected client whose session was left unusable (e.g. a reset whose
        // round trip failed poisons it) must read DEAD so the pool discards it,
        // even though the DBC is still marked Connected.
        {
            let mut state = dbc.inner.lock().unwrap();
            let mut client = tds_client_from_tokens(vec![]);
            client.mark_connection_dead();
            state.wire.put_client_for_test(client);
        }

        for attribute in DEAD_ATTRS {
            assert_eq!(dead_attr(h.dbc, attribute), SQL_CD_TRUE, "{attribute}");
        }

        dbc.inner.lock().unwrap().wire.clear_client_for_test();
    }

    #[test]
    fn forced_connection_dead_probe_accepts_a_null_value_pointer() {
        // msodbcsql writes through `pvParam` unchecked; this driver still
        // probes and reports the width.
        let h = TestHandles::with_env_dbc();
        let mut length: SqlInteger = -1;
        let get = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_COPT_SS_CONNECTION_DEAD,
                std::ptr::null_mut(),
                0,
                &mut length,
            )
        };
        assert_eq!(get, SQL_SUCCESS);
        assert_eq!(length, 4);
    }

    #[test]
    fn vendor_attributes_read_back_the_value_the_set_side_stored() {
        let h = TestHandles::with_env_dbc();
        // 7 exercises the folding the set side applies: any non-zero encrypt
        // value normalizes to on, so the get side must report the stored 1
        // rather than the 7 the caller passed.
        for (attribute, set_value, expected) in [
            (SQL_COPT_SS_ENCRYPT, 0usize, 0u32),
            (SQL_COPT_SS_ENCRYPT, 7, 1),
            (SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, 1, 1),
            (SQL_COPT_SS_INTEGRATED_SECURITY, 1, 1),
        ] {
            let set =
                unsafe { sql_set_connect_attr_w(h.dbc, attribute, set_value as SqlPointer, 0) };
            assert_eq!(set, SQL_SUCCESS, "setting {attribute}");
            assert_eq!(
                get_u32(h.dbc, attribute),
                expected,
                "reading {attribute} back"
            );
        }
    }

    /// Defaults to `SQL_WARN_NO` as msodbcsql's does (`sqlcconn.cpp:625-629`), and
    /// round-trips whatever the set side normalized it to (AB#47598).
    #[test]
    fn warn_on_cp_error_defaults_to_no_and_round_trips() {
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            get_u32(h.dbc, SQL_COPT_SS_WARN_ON_CP_ERROR),
            SQL_WARN_NO as u32
        );

        let set = unsafe {
            sql_set_connect_attr_w(h.dbc, SQL_COPT_SS_WARN_ON_CP_ERROR, 1usize as SqlPointer, 0)
        };
        assert_eq!(set, SQL_SUCCESS);
        assert_eq!(
            get_u32(h.dbc, SQL_COPT_SS_WARN_ON_CP_ERROR),
            SQL_WARN_YES as u32
        );
    }

    #[test]
    fn vendor_attributes_report_driver_defaults_before_connect() {
        // Nothing has resolved yet, so these come from the driver defaults:
        // Encryption and the built-in MSF default are on; TNIR is always off.
        let h = TestHandles::with_env_dbc();
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_ENCRYPT), SQL_EN_ON as u32);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_TRUST_SERVER_CERTIFICATE), 0);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_INTEGRATED_SECURITY), 0);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_MULTISUBNET_FAILOVER), 1);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_TNIR), 0);
    }

    #[test]
    fn vendor_get_uses_effective_values_only_while_connected() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.effective_vendor_settings = Some(VendorConnOverrides {
                encrypt: Some(0),
                trust_server_certificate: Some(1),
                integrated_security: Some(1),
                multi_subnet_failover: Some(1),
                ..VendorConnOverrides::default()
            });
            state.connection_state = ConnectionState::Connected;
        }
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_ENCRYPT), 0);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_MULTISUBNET_FAILOVER), 1);
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_TNIR), 0);

        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;
        assert_eq!(
            get_u32(h.dbc, SQL_COPT_SS_ENCRYPT),
            SQL_EN_ON as u32,
            "a disconnected reusable handle reports its explicit override or default"
        );
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_TNIR), 0);

        let get_text = |attribute| {
            let mut out = [0u16; 64];
            let mut bytes = -1;
            let rc = unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    attribute,
                    out.as_mut_ptr().cast(),
                    std::mem::size_of_val(&out) as SqlInteger,
                    &mut bytes,
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
            String::from_utf16_lossy(&out[..bytes as usize / 2])
        };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.vendor_overrides.application_intent = Some("rEaDoNlY".into());
            state.vendor_overrides.attach_db_file = Some("C:\\attr.mdf".into());
            state.effective_vendor_settings = Some(VendorConnOverrides {
                server_spn: Some("MSSQLSvc/keyword.example".into()),
                application_intent: Some("rEaDoNlY".into()),
                attach_db_file: Some("C:\\attr.mdf".into()),
                ..VendorConnOverrides::default()
            });
            state.connection_state = ConnectionState::Connected;
        }
        assert_eq!(get_text(SQL_COPT_SS_SERVER_SPN), "MSSQLSvc/keyword.example");
        assert_eq!(get_text(SQL_COPT_SS_APPLICATION_INTENT), "rEaDoNlY");
        assert_eq!(get_text(SQL_COPT_SS_ATTACHDBFILENAME), "C:\\attr.mdf");
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;
        assert_eq!(
            get_text(SQL_COPT_SS_SERVER_SPN),
            "",
            "a keyword-only SPN is not retained after disconnect"
        );
        assert_eq!(get_text(SQL_COPT_SS_APPLICATION_INTENT), "rEaDoNlY");
        assert_eq!(get_text(SQL_COPT_SS_ATTACHDBFILENAME), "C:\\attr.mdf");
        dbc.inner.lock().unwrap().vendor_overrides.attach_db_file = None;
        assert_eq!(get_text(SQL_COPT_SS_ATTACHDBFILENAME), "");
    }

    #[test]
    fn long_as_max_defaults_off_and_round_trips_before_and_after_connect() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_LONGASMAX), 0);
        for connected in [false, true] {
            {
                let mut state = dbc.inner.lock().unwrap();
                state.connection_state = if connected {
                    ConnectionState::Connected
                } else {
                    ConnectionState::Disconnected
                };
                state.effective_vendor_settings = connected.then(VendorConnOverrides::default);
            }
            for (raw, expected) in [(0usize, 0u32), (1, 1), (2, 2), (usize::MAX, u32::MAX)] {
                let rc = unsafe {
                    crate::api::exports::SQLSetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_LONGASMAX,
                        raw as SqlPointer,
                        0,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS);
                let mut value = 0u32;
                let mut length = -1;
                let rc = unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_LONGASMAX,
                        (&raw mut value).cast(),
                        0,
                        &mut length,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(value, expected);
                assert_eq!(length, 4);
                assert_eq!(dbc.inner.lock().unwrap().long_as_max(), raw);
            }
        }
    }

    #[test]
    fn long_as_max_null_value_reports_length() {
        use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};

        for version in [SQL_OV_ODBC3, SQL_OV_ODBC3_80] {
            let h = TestHandles::with_env_dbc_version(version);
            let mut length = -99;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_LONGASMAX,
                        std::ptr::null_mut(),
                        0,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(length, 4);
        }
    }

    #[test]
    fn long_as_max_null_length_returns_value() {
        use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};

        for version in [SQL_OV_ODBC3, SQL_OV_ODBC3_80] {
            let h = TestHandles::with_env_dbc_version(version);
            let mut value = u32::MAX;
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_LONGASMAX,
                        (&raw mut value).cast(),
                        0,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(value, 0);
        }
    }

    #[test]
    fn long_as_max_allows_both_outputs_null() {
        use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};

        for version in [SQL_OV_ODBC3, SQL_OV_ODBC3_80] {
            let h = TestHandles::with_env_dbc_version(version);
            assert_eq!(
                unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_LONGASMAX,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
        }
    }

    #[test]
    fn integer_getters_allow_null_value_and_length_outputs() {
        use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};

        let attributes = [
            (SQL_ATTR_ACCESS_MODE, true),
            (SQL_ATTR_LOGIN_TIMEOUT, true),
            (SQL_ATTR_CONNECTION_TIMEOUT, true),
            (SQL_ATTR_PACKET_SIZE, true),
            (SQL_ATTR_AUTOCOMMIT, true),
            (SQL_ATTR_TXN_ISOLATION, true),
            (SQL_COPT_SS_TXN_ISOLATION, true),
            (SQL_COPT_SS_WARN_ON_CP_ERROR, false),
            (SQL_COPT_SS_ENCRYPT, true),
            (SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, true),
            (SQL_COPT_SS_INTEGRATED_SECURITY, true),
            (SQL_COPT_SS_MULTISUBNET_FAILOVER, true),
            (SQL_COPT_SS_TNIR, true),
            (SQL_COPT_SS_USER_DATA, true),
            (SQL_ATTR_CONNECTION_DEAD, true),
        ];

        for version in [SQL_OV_ODBC3, SQL_OV_ODBC3_80] {
            let h = TestHandles::with_env_dbc_version(version);
            for (attribute, writes_length_without_value) in attributes {
                let mut length = -99;
                let rc = unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        attribute,
                        std::ptr::null_mut(),
                        0,
                        &mut length,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS, "null value pointer for {attribute}");
                assert_eq!(
                    length,
                    if writes_length_without_value { 4 } else { -99 },
                    "length output for {attribute}"
                );

                let rc = unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        attribute,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                    )
                };
                assert_eq!(rc, SQL_SUCCESS, "both outputs null for {attribute}");
            }
        }
    }

    /// msodbcsql stores the pointer unchecked in any state and reads it back
    /// through `*(UDWORD*)pvParam = (UDWORD)dwOptions[...]`: four bytes, the
    /// low half of the pointer, StringLength 4. The full value is kept, and
    /// is not reset when the connection drops.
    #[test]
    fn user_data_round_trips_its_low_32_bits_in_any_state() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_USER_DATA), 0, "SQL_UD_NOTSET");

        let wide = 0x1234_5678_9ABC_DEF0_u64 as usize;
        for connected in [false, true] {
            dbc.inner.lock().unwrap().connection_state = if connected {
                ConnectionState::Connected
            } else {
                ConnectionState::Disconnected
            };
            for raw in [0xDEAD_BEEF_usize, usize::MAX, wide, 0] {
                let rc = unsafe {
                    crate::api::exports::SQLSetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_USER_DATA,
                        raw as SqlPointer,
                        0,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS, "set {raw:#x}, connected={connected}");
                assert_eq!(dbc.inner.lock().unwrap().user_data, raw);

                // A pointer-sized buffer: only its first four bytes change.
                let mut out = [0xA5_u8; size_of::<usize>()];
                let mut length: SqlInteger = -1;
                let rc = unsafe {
                    crate::api::exports::SQLGetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_USER_DATA,
                        out.as_mut_ptr().cast(),
                        size_of::<usize>() as SqlInteger,
                        &mut length,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(length, 4);
                assert_eq!(out[..4], (raw as u32).to_ne_bytes());
                assert!(out[4..].iter().all(|&b| b == 0xA5), "wrote past 4 bytes");
            }
        }

        assert_eq!(
            unsafe {
                crate::api::exports::SQLSetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_USER_DATA,
                    wide as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::exports::SQLDisconnect(h.dbc) },
            SQL_SUCCESS
        );
        assert_eq!(
            dbc.inner.lock().unwrap().connection_state,
            ConnectionState::Disconnected
        );
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_USER_DATA), wide as u32);
    }

    #[test]
    fn long_as_max_keyword_does_not_survive_disconnect() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.connection_state = ConnectionState::Connected;
            state.effective_vendor_settings = Some(VendorConnOverrides {
                long_as_max: Some(1),
                ..VendorConnOverrides::default()
            });
        }
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_LONGASMAX), 1);
        dbc.inner.lock().unwrap().connection_state = ConnectionState::Disconnected;
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_LONGASMAX), 0);
    }

    #[test]
    fn vector_getter_defaults_and_reconnect_do_not_promote_keywords() {
        use mssql_tds::connection::client_context::VectorVersion;
        let h = TestHandles::with_env_dbc();
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT), 0);
        let mut length = -1;
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    std::ptr::null_mut(),
                    0,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(length, 4);
        assert_eq!(
            unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.connection_state = ConnectionState::Connected;
            state.effective_vendor_settings = Some(VendorConnOverrides {
                vector_type_support: Some(VectorVersion::V2),
                ..Default::default()
            });
        }
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT), 2);
        assert_eq!(
            unsafe { crate::api::exports::SQLDisconnect(h.dbc) },
            SQL_SUCCESS
        );
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT), 0);
        dbc.inner
            .lock()
            .unwrap()
            .vendor_overrides
            .vector_type_support = Some(VectorVersion::V1);
        {
            let mut state = dbc.inner.lock().unwrap();
            state.connection_state = ConnectionState::Connected;
            state.effective_vendor_settings = Some(VendorConnOverrides {
                vector_type_support: Some(VectorVersion::V1),
                ..Default::default()
            });
        }
        assert_eq!(
            unsafe { crate::api::exports::SQLDisconnect(h.dbc) },
            SQL_SUCCESS
        );
        assert_eq!(get_u32(h.dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT), 1);
    }

    /// msodbcsql writes `sizeof(UDWORD)` for every integer connection attribute
    /// (`GetParamValue` and the getter's shared tail, `sqlcmisc.cpp`); a failed
    /// get leaves the caller's length alone.
    #[test]
    fn integer_gets_report_the_value_width() {
        let h = TestHandles::with_env_dbc();
        for attribute in [
            SQL_ATTR_ACCESS_MODE,
            SQL_ATTR_AUTOCOMMIT,
            SQL_ATTR_LOGIN_TIMEOUT,
            SQL_ATTR_CONNECTION_TIMEOUT,
            SQL_ATTR_PACKET_SIZE,
            SQL_ATTR_TXN_ISOLATION,
            SQL_ATTR_CONNECTION_DEAD,
            SQL_COPT_SS_TXN_ISOLATION,
            SQL_COPT_SS_WARN_ON_CP_ERROR,
            SQL_COPT_SS_ENCRYPT,
            SQL_COPT_SS_TRUST_SERVER_CERTIFICATE,
            SQL_COPT_SS_INTEGRATED_SECURITY,
            SQL_COPT_SS_MULTISUBNET_FAILOVER,
            SQL_COPT_SS_TNIR,
            SQL_COPT_SS_USER_DATA,
        ] {
            let mut value: u32 = 0;
            let mut length: SqlInteger = -777;
            let rc = unsafe {
                crate::api::exports::SQLGetConnectAttrW(
                    h.dbc,
                    attribute,
                    (&mut value as *mut u32).cast(),
                    0,
                    &mut length,
                )
            };
            assert_eq!(rc, SQL_SUCCESS, "attribute {attribute}");
            assert_eq!(length, 4, "attribute {attribute}");
        }

        let mut length: SqlInteger = -777;
        let rc = unsafe {
            crate::api::exports::SQLGetConnectAttrW(
                h.dbc,
                SQL_COPT_SS_TNIR,
                std::ptr::null_mut(),
                0,
                &mut length,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(length, 4);
    }

    /// `SQL_COPT_SS_CONNECTION_DEAD` against a mock server over a real socket.
    mod forced_probe {
        use std::time::{Duration, Instant};

        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use mssql_tds::connection::client_context::ClientContext;

        use super::{DEAD_ATTRS, dead_attr};
        use crate::api::close_cursor::sql_close_cursor;
        use crate::api::disconnect::sql_disconnect;
        use crate::api::exec_direct::sql_exec_direct_w;
        use crate::api::odbc_types::{
            SQL_ATTR_CONNECTION_DEAD, SQL_CD_FALSE, SQL_CD_TRUE, SQL_COPT_SS_CONNECTION_DEAD,
            SQL_ERROR, SQL_HANDLE_STMT, SQL_NO_DATA, SQL_SUCCESS, SqlHandle, SqlInteger, SqlReturn,
        };
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::{MockServer, TestHandles, connect_mock_client};

        const SELECT: &str = "SELECT 1";
        const SELECT_MANY: &str = "SELECT MANY";
        const RESPONSE_ROWS: i32 = 5000;
        const KILL: &str = "KILL ME";
        const SELECT_THEN_CLOSE: &str = "SELECT 1 THEN CLOSE";

        fn connect(dbc: SqlHandle, session_recovery: bool) -> MockServer {
            let server = MockServer::start(|registry| {
                registry.set_session_recovery(session_recovery);
                registry.register(SELECT, QueryResponse::select_one());
                registry.register(
                    SELECT_MANY,
                    QueryResponse::new(
                        vec![ColumnDefinition::new("value", SqlDataType::Int)],
                        (0..RESPONSE_ROWS)
                            .map(|value| Row::new(vec![ColumnValue::Int(value)]))
                            .collect(),
                    ),
                );
                registry.register(KILL, QueryResponse::select_one());
                registry.close_connection_after(KILL);
                registry.register(SELECT_THEN_CLOSE, QueryResponse::select_one());
                registry.close_connection_after(SELECT_THEN_CLOSE);
            });
            let mut context = ClientContext::default();
            // Keep the post-KILL pre-send poll suppressed even on a slow runner.
            context.liveness_check_interval = Duration::MAX;
            connect_mock_client(
                unsafe { handle_from_raw::<DbcHandle>(dbc) },
                server.local_addr(),
                context,
            );
            server
        }

        fn exec(stmt: SqlHandle, sql: &str) -> SqlReturn {
            let text: Vec<u16> = sql.encode_utf16().collect();
            unsafe {
                sql_exec_direct_w(
                    stmt,
                    text.as_ptr(),
                    SqlInteger::try_from(text.len()).unwrap(),
                )
            }
        }

        fn exec_and_close(stmt: SqlHandle, sql: &str) {
            assert_eq!(exec(stmt, sql), SQL_SUCCESS);
            assert_eq!(unsafe { sql_close_cursor(stmt) }, SQL_SUCCESS);
        }

        fn probe(dbc: SqlHandle) -> u32 {
            dead_attr(dbc, SQL_COPT_SS_CONNECTION_DEAD)
        }

        /// Runs `KILL`, after which the server closes the socket, and returns
        /// once the forced probe sees the close, while the normal pre-send
        /// socket poll remains suppressed.
        fn kill_and_await_probe(h: &mut TestHandles) -> SqlHandle {
            let stmt = h.alloc_extra_stmt();
            exec_and_close(stmt, KILL);
            let start = Instant::now();
            while probe(h.dbc) == SQL_CD_FALSE {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "the probe never saw the server close the socket"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            stmt
        }

        #[test]
        fn an_open_connection_reads_alive() {
            let mut h = TestHandles::with_env_dbc();
            let _server = connect(h.dbc, true);
            assert_eq!(probe(h.dbc), SQL_CD_FALSE);
            let stmt = h.alloc_extra_stmt();
            exec_and_close(stmt, SELECT);
            assert_eq!(probe(h.dbc), SQL_CD_FALSE);
        }

        /// msodbcsql's probe sets the TDS-level dead flag, not the cached
        /// `SQL_ATTR_CONNECTION_DEAD`; the next request recovers.
        #[test]
        fn a_closed_socket_reads_dead_and_the_next_request_recovers() {
            let mut h = TestHandles::with_env_dbc();
            let server = connect(h.dbc, true);
            let stmt = kill_and_await_probe(&mut h);
            assert_eq!(probe(h.dbc), SQL_CD_TRUE, "the verdict is kept");
            assert_eq!(dead_attr(h.dbc, SQL_ATTR_CONNECTION_DEAD), SQL_CD_FALSE);

            exec_and_close(stmt, SELECT);
            assert_eq!(
                server.connection_count(),
                2,
                "the request recovered the session"
            );
            for attribute in DEAD_ATTRS {
                assert_eq!(dead_attr(h.dbc, attribute), SQL_CD_FALSE, "{attribute}");
            }
        }

        /// Without recovery the request is sent and fails, as in msodbcsql,
        /// and only then does the cached attribute read dead.
        #[test]
        fn without_recovery_the_next_request_fails() {
            let mut h = TestHandles::with_env_dbc();
            let server = connect(h.dbc, false);
            let stmt = kill_and_await_probe(&mut h);
            assert_eq!(dead_attr(h.dbc, SQL_ATTR_CONNECTION_DEAD), SQL_CD_FALSE);

            assert_eq!(exec(stmt, SELECT), SQL_ERROR);
            let mut state = [0; 6];
            assert_eq!(
                unsafe {
                    crate::api::SQLGetDiagRecW(
                        SQL_HANDLE_STMT,
                        stmt,
                        1,
                        state.as_mut_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS,
            );
            assert_eq!(String::from_utf16(&state[..5]).unwrap(), "08S01");
            assert_eq!(server.connection_count(), 1);
            for attribute in DEAD_ATTRS {
                assert_eq!(dead_attr(h.dbc, attribute), SQL_CD_TRUE, "{attribute}");
            }
        }

        /// Probe throughout a multi-packet response, not just while rows
        /// already buffered by the driver remain unread.
        #[test]
        fn probing_under_unread_results_leaves_them_readable() {
            let mut h = TestHandles::with_env_dbc();
            let _server = connect(h.dbc, true);
            let stmt = h.alloc_extra_stmt();
            assert_eq!(exec(stmt, SELECT_MANY), SQL_SUCCESS);
            assert_eq!(probe(h.dbc), SQL_CD_FALSE);
            for row in 1..=RESPONSE_ROWS {
                assert_eq!(
                    unsafe { crate::api::SQLFetch(stmt) },
                    SQL_SUCCESS,
                    "row {row}"
                );
                if row % 500 == 0 {
                    assert_eq!(probe(h.dbc), SQL_CD_FALSE);
                }
            }
            assert_eq!(unsafe { crate::api::SQLFetch(stmt) }, SQL_NO_DATA);
        }

        /// The probe runs, rather than reading alive, while a statement holds
        /// the wire for unread results, and leaves those results readable.
        #[test]
        fn a_close_behind_reserved_results_reads_dead() {
            let mut h = TestHandles::with_env_dbc();
            let _server = connect(h.dbc, true);
            let stmt = h.alloc_extra_stmt();
            assert_eq!(exec(stmt, SELECT_THEN_CLOSE), SQL_SUCCESS);
            let reserved_by = || {
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                dbc.inner.lock().unwrap().wire.statement_owner()
            };
            assert_eq!(reserved_by(), Some(stmt));

            let start = Instant::now();
            while probe(h.dbc) == SQL_CD_FALSE {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "the probe never saw the server close the socket"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(reserved_by(), Some(stmt), "the probe kept the reservation");
            assert_eq!(unsafe { crate::api::SQLFetch(stmt) }, SQL_SUCCESS);
        }

        #[test]
        fn a_disconnected_handle_reads_dead() {
            let h = TestHandles::with_env_dbc();
            let _server = connect(h.dbc, true);
            assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
            assert_eq!(probe(h.dbc), SQL_CD_TRUE);
        }
    }

    /// Marks the DBC connected with the given effective retry settings, as a
    /// successful `SQLDriverConnect` would.
    fn connect_with_retry(dbc: SqlHandle, count: u32, interval: u32, acknowledged: bool) {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc) };
        let mut state = dbc.inner.lock().unwrap();
        state.connect_retry = Some(ConnectRetrySettings::effective(
            count,
            interval,
            acknowledged,
        ));
        state.connection_state = ConnectionState::Connected;
    }

    /// Reads a retry attribute into a pre-filled `SQLULEN`, returning the
    /// return code, the whole buffer, and the reported length.
    fn get_retry(dbc: SqlHandle, attribute: SqlInteger) -> (SqlReturn, u64, SqlInteger) {
        let mut out: u64 = u64::MAX;
        let mut len: SqlInteger = -1;
        let rc = unsafe {
            sql_get_connect_attr_w(
                dbc,
                attribute,
                &mut out as *mut u64 as SqlPointer,
                std::mem::size_of::<u64>() as SqlInteger,
                &mut len,
            )
        };
        (rc, out, len)
    }

    #[test]
    fn server_spid_requires_a_connection_and_is_read_only() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut out = u32::MAX;
        let mut len = -1;
        assert_eq!(
            unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    SQL_COPT_SS_SPID,
                    std::ptr::from_mut(&mut out).cast(),
                    0,
                    &mut len,
                )
            },
            SQL_ERROR
        );
        assert_eq!(out, u32::MAX);
        assert_eq!(len, -1);
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY011
        );

        assert_eq!(
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_COPT_SS_SPID, 42usize as SqlPointer, 0) },
            SQL_ERROR
        );
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY092
        );
    }

    #[test]
    fn server_spid_reads_mock_login_header_even_while_client_is_leased() {
        use crate::handles::wire::{ClaimPolicy, LeaseReturn, WireOwner};

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = crate::test_support::connect_mock_server_with_spid(dbc, 0xABCD);
        let lease = dbc
            .inner
            .lock()
            .unwrap()
            .wire
            .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
            .unwrap();

        let mut out = [u32::MAX; 2];
        let mut len = -1;
        assert_eq!(
            unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    SQL_COPT_SS_SPID,
                    out.as_mut_ptr().cast(),
                    0,
                    &mut len,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(out, [0xABCD, u32::MAX]);
        assert_eq!(len, 4);
        assert!(
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .restore(lease, LeaseReturn::Release)
        );
    }

    #[test]
    fn connect_retry_attributes_require_a_connection() {
        let h = TestHandles::with_env_dbc();
        for attribute in [
            SQL_COPT_SS_CONNECT_RETRY_COUNT,
            SQL_COPT_SS_CONNECT_RETRY_INTERVAL,
        ] {
            let (rc, out, len) = get_retry(h.dbc, attribute);
            assert_eq!(rc, SQL_ERROR, "{attribute}");
            assert_eq!(out, u64::MAX, "{attribute}: buffer untouched");
            assert_eq!(len, -1, "{attribute}: length untouched");
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_08003);
        }
    }

    #[test]
    fn connect_retry_attributes_write_a_16_bit_value_and_its_width() {
        let h = TestHandles::with_env_dbc();
        connect_with_retry(h.dbc, 255, 60, true);
        for (attribute, expected) in [
            (SQL_COPT_SS_CONNECT_RETRY_COUNT, 255u64),
            (SQL_COPT_SS_CONNECT_RETRY_INTERVAL, 60),
        ] {
            let (rc, out, len) = get_retry(h.dbc, attribute);
            assert_eq!(rc, SQL_SUCCESS, "{attribute}");
            // Only the low two bytes are written; the rest keep the fill.
            assert_eq!(out, 0xFFFF_FFFF_FFFF_0000 | expected, "{attribute}");
            assert_eq!(len, 2, "{attribute}");
        }
    }

    #[test]
    fn connect_retry_count_is_zero_when_recovery_was_not_acknowledged() {
        let h = TestHandles::with_env_dbc();
        connect_with_retry(h.dbc, 3, 20, false);
        let (_, count, _) = get_retry(h.dbc, SQL_COPT_SS_CONNECT_RETRY_COUNT);
        let (_, interval, _) = get_retry(h.dbc, SQL_COPT_SS_CONNECT_RETRY_INTERVAL);
        assert_eq!(count & 0xFFFF, 0);
        assert_eq!(interval & 0xFFFF, 20, "the interval is not zeroed");
    }

    #[test]
    fn connect_retry_null_value_pointer_reports_only_the_length() {
        let h = TestHandles::with_env_dbc();
        connect_with_retry(h.dbc, 1, 10, true);
        let mut len: SqlInteger = -1;
        let rc = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_COPT_SS_CONNECT_RETRY_COUNT,
                std::ptr::null_mut(),
                0,
                &mut len,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(len, 2);
    }

    #[test]
    fn connect_retry_attributes_are_not_settable() {
        let h = TestHandles::with_env_dbc();
        for connected in [false, true] {
            if connected {
                connect_with_retry(h.dbc, 1, 10, true);
            }
            for attribute in [
                SQL_COPT_SS_CONNECT_RETRY_COUNT,
                SQL_COPT_SS_CONNECT_RETRY_INTERVAL,
            ] {
                let set =
                    unsafe { sql_set_connect_attr_w(h.dbc, attribute, 5usize as SqlPointer, 0) };
                assert_eq!(
                    set, SQL_ERROR,
                    "attribute {attribute}, connected: {connected}"
                );
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                let state = dbc.inner.lock().unwrap();
                assert_eq!(
                    state.diag_records[0].sql_state, SQLSTATE_HY092,
                    "attribute {attribute}, connected: {connected}"
                );
            }
        }
    }
}
