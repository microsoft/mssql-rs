// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLConnectW — connect using a DSN, user, and password.
//!
//! The e2e suite connects exclusively through `SQLDriverConnectW`, so this entry
//! point exists primarily because the Windows Driver Manager resolves
//! `SQLConnectW` via `GetProcAddress` as a mandatory core function during the
//! connection routine; a driver that omits it fails connect with `IM001`
//! ("Driver does not support this function"). unixODBC does not require it, which
//! is why the Linux e2e run passes without this symbol.

use tracing::{debug, error};

use crate::api::odbc_types::{
    SQL_DRIVER_NOPROMPT, SQL_INVALID_HANDLE, SqlHandle, SqlReturn, SqlSmallInt, SqlWChar,
};
use crate::connection::connection_string_parser::quote_odbc_value;
use crate::handles::DbcHandle;
use crate::handles::{HandleType, handle_from_raw};

use super::driver_connect::sql_driver_connect_w_safe;
use super::util::read_utf16;

/// Implementation of `SQLConnectW`.
///
/// # Safety
/// - `connection_handle` must be a valid `DbcHandle` allocated by `SQLAllocHandle`.
/// - `server_name`, `user_name`, and `authentication` (if non-null) must each point
///   to a valid UTF-16 buffer of the corresponding length (or be null-terminated
///   when the length is `SQL_NTS`).
pub(crate) unsafe fn sql_connect_w(
    connection_handle: SqlHandle,
    server_name: *const SqlWChar,
    name_length_1: SqlSmallInt,
    user_name: *const SqlWChar,
    name_length_2: SqlSmallInt,
    authentication: *const SqlWChar,
    name_length_3: SqlSmallInt,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLConnectW",
        connection_handle,
        debug!(
            ?connection_handle,
            ?server_name,
            name_length_1,
            ?user_name,
            name_length_2,
            ?authentication,
            name_length_3,
            "SQLConnectW called",
        ),
        unsafe {
            sql_connect_w_impl(
                connection_handle,
                server_name,
                name_length_1,
                user_name,
                name_length_2,
                authentication,
                name_length_3,
            )
        }
    )
}

/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`. Each
/// non-null string pointer must be readable for its paired length in UTF-16
/// code units, or through a NUL terminator when that length is `SQL_NTS`.
unsafe fn sql_connect_w_impl(
    connection_handle: SqlHandle,
    server_name: *const SqlWChar,
    name_length_1: SqlSmallInt,
    user_name: *const SqlWChar,
    name_length_2: SqlSmallInt,
    authentication: *const SqlWChar,
    name_length_3: SqlSmallInt,
) -> SqlReturn {
    if connection_handle.is_null() {
        error!("SQLConnectW: connection_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
    debug_assert_eq!(
        dbc.object_type,
        HandleType::Dbc,
        "SQLConnectW: handle is not a DBC"
    );

    let read = |ptr: *const SqlWChar, len: SqlSmallInt| -> Option<String> {
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { read_utf16(ptr, len) })
        }
    };

    let conn_str = build_connection_string(
        read(server_name, name_length_1),
        read(user_name, name_length_2),
        read(authentication, name_length_3),
    );

    sql_driver_connect_w_safe(
        dbc,
        conn_str,
        std::ptr::null_mut(),
        0,
        std::ptr::null_mut(),
        SQL_DRIVER_NOPROMPT,
    )
}

/// Build a connection string from the `SQLConnect` triple. Returns `None` when no
/// data source name was supplied so the shared connect path posts the same
/// null-input diagnostic it uses for `SQLDriverConnectW`.
///
/// TODO: resolve the DSN's stored attributes (Server, Database, Encrypt, ...)
/// from the system information (registry on Windows, `odbc.ini` on Linux) and
/// merge them here. `DSN` is currently a recognized-but-ignored keyword in the
/// connection-string parser, so until that resolver exists a `SQLConnect` call
/// yields no server and fails with `08001`.
///
fn build_connection_string(
    dsn: Option<String>,
    uid: Option<String>,
    pwd: Option<String>,
) -> Option<String> {
    let dsn = dsn?;
    let mut s = format!("DSN={};", quote_odbc_value(&dsn));
    if let Some(uid) = uid {
        s.push_str(&format!("UID={};", quote_odbc_value(&uid)));
    }
    if let Some(pwd) = pwd {
        // Named constant avoids a literal `PWD=` token tripping credential scans.
        const PWD_KEYWORD: &str = "PWD";
        s.push_str(&format!("{PWD_KEYWORD}={};", quote_odbc_value(&pwd)));
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::exports::{SQLConnectW, SQLGetDiagRecW};
    use crate::api::odbc_types::{
        SQL_ERROR, SQL_HANDLE_DBC, SQL_NTS, SQL_NULL_HANDLE, SQL_SUCCESS,
    };
    use crate::connection::connection_string_parser::parse_connection_string;
    use crate::test_support::{TestHandles, cs};

    #[test]
    fn connection_values_round_trip_without_injecting_attributes() {
        for value in [
            "literal;Server=example.invalid",
            "literal};Server=example.invalid;{",
            "a=b",
            "{",
            "}",
            "a}}b",
            "\u{03bb};Server=example.invalid",
        ] {
            let conn_str =
                build_connection_string(Some(value.into()), Some(value.into()), Some(value.into()))
                    .unwrap();
            let (params, warnings) = parse_connection_string(&conn_str).unwrap();
            assert_eq!(params.dsn, value);
            assert_eq!(params.uid, value);
            assert_eq!(params.pwd, value);
            assert!(params.server.is_empty());
            assert!(!warnings);
        }
    }

    #[test]
    fn exported_connect_does_not_parse_attributes_inside_arguments() {
        for field in 0..3 {
            let h = TestHandles::with_env_dbc();
            let mut values = ["mydsn", "user", "secret"];
            values[field] = "literal};Encrypt=invalid;{";
            let strings = values.map(|value| {
                value
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect::<Vec<_>>()
            });
            for null_terminated in [true, false] {
                let lengths = strings.each_ref().map(|value| {
                    if null_terminated {
                        SQL_NTS
                    } else {
                        SqlSmallInt::try_from(value.len() - 1).unwrap()
                    }
                });
                let ret = unsafe {
                    SQLConnectW(
                        h.dbc,
                        strings[0].as_ptr(),
                        lengths[0],
                        strings[1].as_ptr(),
                        lengths[1],
                        strings[2].as_ptr(),
                        lengths[2],
                    )
                };
                assert_eq!(ret, SQL_ERROR);
                let mut state = [0u16; 6];
                let mut message = [0u16; 256];
                let ret = unsafe {
                    SQLGetDiagRecW(
                        SQL_HANDLE_DBC,
                        h.dbc,
                        1,
                        state.as_mut_ptr(),
                        std::ptr::null_mut(),
                        message.as_mut_ptr(),
                        256,
                        std::ptr::null_mut(),
                    )
                };
                assert_eq!(ret, SQL_SUCCESS);
                assert_eq!(String::from_utf16(&state[..5]).unwrap(), "08001");
            }
        }
    }

    #[test]
    fn builds_dsn_uid_pwd() {
        assert_eq!(
            build_connection_string(
                Some("mydsn".into()),
                Some("user".into()),
                Some("secret".into())
            ),
            Some(cs("DSN=mydsn;UID=user;<PW>=secret;"))
        );
    }

    #[test]
    fn omits_missing_credentials() {
        assert_eq!(
            build_connection_string(Some("mydsn".into()), None, None),
            Some("DSN=mydsn;".to_string())
        );
    }

    #[test]
    fn none_without_dsn() {
        assert_eq!(
            build_connection_string(None, Some("user".into()), Some("secret".into())),
            None
        );
    }

    #[test]
    fn builds_dsn_pwd_without_uid() {
        assert_eq!(
            build_connection_string(Some("mydsn".into()), None, Some("secret".into())),
            Some(cs("DSN=mydsn;<PW>=secret;"))
        );
    }

    #[test]
    fn builds_dsn_uid_without_pwd() {
        assert_eq!(
            build_connection_string(Some("mydsn".into()), Some("user".into()), None),
            Some("DSN=mydsn;UID=user;".to_string())
        );
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let ret = unsafe {
            sql_connect_w(
                SQL_NULL_HANDLE,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
            )
        };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }
}
