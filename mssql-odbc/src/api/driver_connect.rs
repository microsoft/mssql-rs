// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLDriverConnectW — connect using a connection string.

use tracing::{debug, error};

use crate::api::odbc_types::{
    SQL_DRIVER_NOPROMPT, SQL_EN_OFF, SQL_EN_ON, SQL_EN_STRICT, SQL_ERROR, SQL_INVALID_HANDLE,
    SQL_NTS, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlHWnd, SqlHandle, SqlReturn, SqlSmallInt,
    SqlUSmallInt, SqlWChar,
};
use crate::api::sqlstate::{
    ERR_FUNCTION_SEQUENCE, ERR_INVALID_CONNECTION_STRING_ATTRIBUTE, ERR_INVALID_NULL_POINTER,
    SQLSTATE_08001, SQLSTATE_HY024, SQLSTATE_HY110, SQLSTATE_HYC00, WARN_STRING_TRUNCATION,
    post_diag, post_tds_error, post_tds_info_messages,
};
use crate::api::txn::apply_post_connect_txn_settings;
use crate::api::util::{copy_with_nul, write_if_some};
use crate::error::{free_errors, post_sql_error};
use crate::handles::DbcHandle;
use crate::handles::dbc::{
    ConnectRetrySettings, ConnectionIdentity, ConnectionState, DbcState, VendorConnOverrides,
};
use crate::handles::{HandleType, handle_from_raw};

use mssql_tds::connection::client_context::{
    ClientContext, DriverVersion, IPAddressPreference, VectorVersion,
};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
use mssql_tds::message::login_options::ApplicationIntent;
use mssql_tds::token::data_classification::DataClassificationVersion;
use std::{path::PathBuf, sync::OnceLock};

use super::util::read_utf16;
use crate::auth::{UnsupportedAuth, configure_auth};
use crate::connection::odbc_authentication_transformer::transform_auth;
use crate::connection::odbc_authentication_validator::validate_auth;
use crate::connection::odbc_supported_auth_keywords::{
    auth_attribute_from_keyword, keyword_from_auth_attribute,
};
use crate::connection::{ConnectionParams, parse_connection_string};

/// Implementation of `SQLDriverConnectW`.
///
/// # Safety
/// - `connection_handle` must be a valid `DbcHandle` allocated by `SQLAllocHandle`.
/// - `window_handle` (if non-null) must be a valid parent window handle for dialog display.
/// - `in_connection_string` must point to a valid UTF-16 buffer.
/// - `out_connection_string` (if non-null) must point to a writable buffer of at least
///   `buffer_length` wide characters.
/// - `string_length_2_ptr` (if non-null) must point to a writable `SqlSmallInt`.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn sql_driver_connect_w(
    connection_handle: SqlHandle,
    _window_handle: SqlHWnd,
    in_connection_string: *const SqlWChar,
    string_length_1: SqlSmallInt,
    out_connection_string: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    string_length_2_ptr: *mut SqlSmallInt,
    driver_completion: SqlUSmallInt,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLDriverConnectW",
        connection_handle,
        debug!(
            ?connection_handle,
            window_handle = ?_window_handle,
            ?in_connection_string,
            string_length_1,
            ?out_connection_string,
            buffer_length,
            ?string_length_2_ptr,
            driver_completion,
            "SQLDriverConnectW called",
        ),
        unsafe {
            sql_driver_connect_w_impl(
                connection_handle,
                in_connection_string,
                string_length_1,
                out_connection_string,
                buffer_length,
                string_length_2_ptr,
                driver_completion,
            )
        }
    )
}

/// # Safety
/// `connection_handle` must be null or point to a live `DbcHandle`.
/// `in_connection_string`, when non-null, must be readable for
/// `string_length_1` UTF-16 code units, or through a NUL terminator when the
/// length is `SQL_NTS`. `out_connection_string`, when non-null, must be writable
/// for `buffer_length` UTF-16 code units, and `string_length_2_ptr`, when
/// non-null, must be writable for one `SqlSmallInt`.
unsafe fn sql_driver_connect_w_impl(
    connection_handle: SqlHandle,
    in_connection_string: *const SqlWChar,
    string_length_1: SqlSmallInt,
    out_connection_string: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    string_length_2_ptr: *mut SqlSmallInt,
    driver_completion: SqlUSmallInt,
) -> SqlReturn {
    if connection_handle.is_null() {
        error!("SQLDriverConnectW: connection_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let dbc = unsafe { handle_from_raw::<DbcHandle>(connection_handle) };
    debug_assert_eq!(
        dbc.object_type,
        HandleType::Dbc,
        "SQLDriverConnectW: handle is not a DBC"
    );

    debug_assert!(
        string_length_1 == SQL_NTS || string_length_1 >= 0,
        "SQLDriverConnectW: string_length_1 must be SQL_NTS or non-negative (HY090)"
    );

    // Read the input connection string up-front so the inner helper works on `String`.
    // `do_connect` still needs to validate the null-pointer case (it posts a diagnostic),
    // so we capture that condition here and pass an `Option`.
    let conn_str = if in_connection_string.is_null() {
        None
    } else {
        Some(unsafe { read_utf16(in_connection_string, string_length_1) })
    };

    sql_driver_connect_w_safe(
        dbc,
        conn_str,
        out_connection_string,
        buffer_length,
        string_length_2_ptr,
        driver_completion,
    )
}

pub(crate) fn sql_driver_connect_w_safe(
    dbc: &DbcHandle,
    conn_str: Option<String>,
    out_connection_string: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    string_length_2_ptr: *mut SqlSmallInt,
    driver_completion: SqlUSmallInt,
) -> SqlReturn {
    let Ok(mut state) = dbc.inner.lock() else {
        error!("SQLDriverConnectW: dbc mutex poisoned");
        return SQL_ERROR;
    };

    if state.connection_state == ConnectionState::Disconnected {
        dbc.trace.clear();
    }
    free_errors(&mut state);

    // Only SQL_DRIVER_NOPROMPT is supported (no UI prompting).
    if driver_completion != SQL_DRIVER_NOPROMPT {
        error!(
            driver_completion,
            "SQLDriverConnectW: only SQL_DRIVER_NOPROMPT is supported"
        );
        post_sql_error(&mut state, SQLSTATE_HY110, 0, "Invalid driver completion");
        return SQL_ERROR;
    }

    // HY090 (negative buffer_length) is DM-enforced per spec.
    // https://learn.microsoft.com/en-us/sql/odbc/reference/syntax/sqldriverconnect-function
    debug_assert!(
        buffer_length >= 0,
        "SQLDriverConnectW: DM should reject negative buffer_length (HY090)"
    );

    // Transition to Connecting state under lock - prevents concurrent connect race.
    // Without a Driver Manager's 08002 check a second connect lands here; fail
    // it without touching the live connection.
    if state.connection_state != ConnectionState::Disconnected {
        error!(
            state = ?state.connection_state,
            "SQLDriverConnectW: connection already open or in progress"
        );
        post_diag(&mut state, ERR_FUNCTION_SEQUENCE);
        return SQL_ERROR;
    }
    state.connection_state = ConnectionState::Connecting;

    // From here on, any early return must reset state to Disconnected.
    let result = do_connect(
        dbc,
        &mut state,
        conn_str,
        out_connection_string,
        buffer_length,
        string_length_2_ptr,
    );

    if result != SQL_SUCCESS && result != SQL_SUCCESS_WITH_INFO {
        // Reset state on failure
        state.connection_state = ConnectionState::Disconnected;
        return result;
    }

    // Autocommit and isolation level set before connecting had no session to
    // apply to; push them now. Needs the DBC lock and network I/O, so it runs
    // only once the connect path has released the lock. A settings failure
    // downgrades the connect to SQL_SUCCESS_WITH_INFO only while the session
    // remains usable. A retired or concurrently disconnected session fails it.
    drop(state);
    combine_connect_results(result, apply_post_connect_txn_settings(dbc))
}

fn combine_connect_results(connect_result: SqlReturn, settings_result: SqlReturn) -> SqlReturn {
    match settings_result {
        SQL_ERROR => SQL_ERROR,
        SQL_SUCCESS_WITH_INFO => SQL_SUCCESS_WITH_INFO,
        _ => connect_result,
    }
}

/// Lets the `SQL_COPT_SS_*` attribute forms win over the connection-string
/// keywords they duplicate.
///
/// Only a caller-set attribute (`Some`) displaces anything, so a connection
/// string on its own still behaves exactly as it did before.
fn apply_vendor_overrides(params: &mut ConnectionParams, overrides: &VendorConnOverrides) {
    if let Some(encrypt) = overrides.encrypt {
        params.encrypt = Some(
            match u64::from(encrypt) {
                SQL_EN_OFF => "no",
                SQL_EN_STRICT => "strict",
                _ => "yes",
            }
            .to_string(),
        );
    }
    if let Some(trust) = overrides.trust_server_certificate {
        params.trust_server_certificate = trust != 0;
    }
    if let Some(integrated) = overrides.integrated_security {
        params.trusted_connection = Some(integrated != 0);
    }
    if let Some(multi_subnet_failover) = overrides.multi_subnet_failover {
        params.multi_subnet_failover = Some(multi_subnet_failover != 0);
    }
    if let Some(long_as_max) = overrides.long_as_max {
        params.long_as_max = Some(long_as_max);
    }
    // ResolveFromPreconnAttrs (connecthelper.hpp:309) gives explicit OFF the
    // same precedence as V1/V2, rather than treating it as an absent override.
    if let Some(version) = overrides.vector_type_support {
        params.vector_type_support = Some(version);
    }
    if let Some(spn) = &overrides.server_spn {
        params.server_spn = Some(spn.clone());
    }
    if let Some(attach_db_file) = &overrides.attach_db_file {
        params.attach_db_file = Some(attach_db_file.clone());
    }
    if let Some(intent) = &overrides.application_intent {
        params.application_intent = Some(intent.clone());
    }
    if overrides.authentication.explicit {
        params.authentication =
            keyword_from_auth_attribute(overrides.authentication.value).map(str::to_owned);
    }
}

/// Resolves the `Encrypt=` keyword vocabulary onto an mssql-tds setting.
///
/// `ENCRYPT_VALUES` accepts five spellings; `mandatory`/`optional` are the
/// aliases of `yes`/`no`. An unspecified keyword means encryption on, which is
/// the ODBC Driver 18 default.
fn encryption_setting(encrypt: Option<&str>) -> EncryptionSetting {
    match encrypt {
        Some(e) if e.eq_ignore_ascii_case("no") || e.eq_ignore_ascii_case("optional") => {
            EncryptionSetting::PreferOff
        }
        Some(e) if e.eq_ignore_ascii_case("strict") => EncryptionSetting::Strict,
        _ => EncryptionSetting::On,
    }
}

/// The settings a post-connect get should report, taken from the connection as
/// it actually negotiated.
///
/// Measured against msodbcsql: a get returns the effective value regardless of
/// which path produced it. `Encrypt=no` reads back `0` when the server permits
/// plaintext and `1` when the server forces TLS, so neither the caller's raw
/// input nor a fixed default would match.
fn effective_vendor_settings(
    params: &ConnectionParams,
    connection_is_encrypted: bool,
    multi_subnet_failover: bool,
) -> VendorConnOverrides {
    let mode = encryption_setting(params.encrypt.as_deref());
    let encrypt = match (mode, connection_is_encrypted) {
        (EncryptionSetting::Strict, _) => SQL_EN_STRICT,
        (_, true) => SQL_EN_ON,
        (_, false) => SQL_EN_OFF,
    };
    let trust = connection_is_encrypted && params.trust_server_certificate;
    VendorConnOverrides {
        encrypt: Some(encrypt as u32),
        trust_server_certificate: Some(u32::from(trust)),
        integrated_security: Some(u32::from(params.trusted_connection.unwrap_or(false))),
        multi_subnet_failover: Some(u32::from(multi_subnet_failover)),
        long_as_max: Some(params.long_as_max.unwrap_or(0)),
        vector_type_support: Some(params.vector_type_support.unwrap_or(VectorVersion::Off)),
        server_spn: params.server_spn.clone(),
        attach_db_file: params.attach_db_file.clone(),
        application_intent: params.application_intent.clone(),
        ..VendorConnOverrides::default()
    }
}

/// Maps the stored `SQL_COPT_SS_DATACLASSIFICATION_VERSION` (already validated
/// to `1..=2` by the setter) to the LOGIN7 request.
fn requested_data_classification_version(version: u8) -> Option<DataClassificationVersion> {
    DataClassificationVersion::try_from(version).ok()
}

fn initial_database(database_keyword: &str, current_catalog: Option<&str>) -> String {
    if database_keyword.is_empty() {
        current_catalog.unwrap_or_default().to_string()
    } else {
        database_keyword.to_string()
    }
}

const ODBC_LIBRARY_NAME: &str = "ODBC";
const ODBC_USER_AGENT_LIBRARY_NAME: &str = "MS-ODBCRS";
// Driver-owned, like USERAGENT_DRIVER_PROPERTY_BIT_FIELD in msodbcsql's TdsSend.cpp.
const ODBC_USER_AGENT_DRIVER_PROPERTIES: u64 = 0;
const ODBC_DRIVER_VERSION_STRING: &str = env!("CARGO_PKG_VERSION");
static ODBC_DRIVER_VERSION: OnceLock<DriverVersion> = OnceLock::new();

fn odbc_driver_version() -> DriverVersion {
    *ODBC_DRIVER_VERSION.get_or_init(parse_odbc_driver_version)
}

fn parse_version_part_u8(part: Option<&str>) -> u8 {
    part.and_then(|part| part.parse().ok()).unwrap_or(0)
}

fn parse_build_part(part: Option<&str>) -> u16 {
    let Some(part) = part else {
        return 0;
    };
    let digit_len = part
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(part.len());
    if digit_len == 0 {
        return 0;
    }
    part[..digit_len].parse().unwrap_or(0)
}

fn parse_odbc_driver_version() -> DriverVersion {
    let mut parts = ODBC_DRIVER_VERSION_STRING.split('.');
    DriverVersion::new(
        parse_version_part_u8(parts.next()),
        parse_version_part_u8(parts.next()),
        parse_build_part(parts.next()),
    )
}

fn configure_driver_identity(context: &mut ClientContext, registered_application: u16) {
    context.library_name = ODBC_LIBRARY_NAME.to_string();
    context.driver_version = odbc_driver_version();
    // Counted from the last response, as SqlClient's `CheckConnectionWindow`
    // (5 ms) and JDBC (15 s) do; msodbcsql probes at most every 5 ms instead.
    // 1 s per PR #947 review: idle disconnects never come that soon. ODBC
    // recovers on the next request after one fails on a connection closed in
    // the window (parity registry entry 55).
    context.liveness_check_interval = std::time::Duration::from_secs(1);
    context.user_agent.application_id = registered_application;
    context.user_agent.driver_properties = ODBC_USER_AGENT_DRIVER_PROPERTIES;
    context
        .user_agent
        .set_library_name(ODBC_USER_AGENT_LIBRARY_NAME.to_string());
    context
        .user_agent
        .set_driver_version(ODBC_DRIVER_VERSION_STRING.to_string());
}

/// Inner connect logic, separated so the caller can reset state on failure.
fn do_connect(
    dbc: &DbcHandle,
    state: &mut DbcState,
    conn_str: Option<String>,
    out_connection_string: *mut SqlWChar,
    buffer_length: SqlSmallInt,
    string_length_2_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    let Some(conn_str) = conn_str else {
        error!("SQLDriverConnectW: in_connection_string is null");
        post_diag(state, ERR_INVALID_NULL_POINTER);
        return SQL_ERROR;
    };

    // Parse connection string - malformed tokens produce warnings (01S00),
    // invalid attribute values produce errors.
    let (params, has_warnings) = match parse_connection_string(&conn_str) {
        Ok(result) => result,
        Err(e) => {
            error!(%e, "SQLDriverConnectW: invalid connection string attribute value");
            post_sql_error(state, SQLSTATE_HY024, 0, e.to_string());
            return SQL_ERROR;
        }
    };

    if params.transparent_network_ip_resolution == Some(true) {
        error!("SQLDriverConnectW: TNIR is not supported; use MultiSubnetFailover");
        post_diag(state, super::sqlstate::ERR_TNIR_NOT_SUPPORTED);
        return SQL_ERROR;
    }

    // Pre-connect vendor attributes override the matching keyword, which is the
    // reverse of the `Database=` / `SQL_ATTR_CURRENT_CATALOG` ranking applied
    // below. Both directions were measured, not assumed.
    let mut params = params;
    apply_vendor_overrides(&mut params, &state.vendor_overrides);
    let params = params;

    // Validate required fields. Let mssql-tds validate based on auth method.
    if params.server.is_empty() {
        error!("SQLDriverConnectW: Server not specified in connection string");
        post_sql_error(
            state,
            SQLSTATE_08001,
            0,
            "Server not specified in connection string",
        );
        return SQL_ERROR;
    }

    if !state.vendor_overrides.authentication.explicit {
        state.vendor_overrides.authentication.value =
            auth_attribute_from_keyword(params.authentication.as_deref());
    }

    // Resolve authentication. Validate the ODBC keyword/credential combination,
    // then transform it into a concrete method with cleaned credentials. Any
    // access token was supplied before connect via SQL_COPT_SS_ACCESS_TOKEN.
    if let Err(e) = validate_auth(
        params.authentication.as_deref(),
        params.trusted_connection,
        &params.uid,
        &params.pwd,
        state.access_token.as_deref(),
    ) {
        error!(%e, "SQLDriverConnectW: authentication validation failed");
        post_sql_error(state, SQLSTATE_HY024, 0, e.to_string());
        return SQL_ERROR;
    }
    let resolved = transform_auth(
        params.authentication.as_deref(),
        params.trusted_connection,
        &params.uid,
        &params.pwd,
        state.access_token.as_deref(),
    );

    // Build ClientContext. T1 wired SQL password, integrated (SSPI/GSSAPI), and
    // pre-acquired access tokens; T2 added Entra service principal (secret) and
    // managed identity; T3 adds interactive sign-in (Windows only, matching
    // msodbcsql); T4 adds AD integrated — all via a token factory. Methods that
    // still need token acquisition (AD password, device code, workload
    // identity, default credential) are rejected with HYC00. Off Windows an
    // interactive request resolves to AD integrated, as it does in msodbcsql.
    let mut context = ClientContext::default();
    context.set_connection_trace(std::sync::Arc::clone(&dbc.trace));
    configure_driver_identity(&mut context, state.registered_application);

    // The connection string wins over a pre-connect
    // `SQLSetConnectAttr(SQL_ATTR_CURRENT_CATALOG)`: msodbcsql overwrites the
    // attribute's `conninfo.DataBase` while parsing the keywords, so a caller
    // supplying both logs in to the `Database=` one.
    context.database = initial_database(&params.database, state.current_catalog.as_deref());

    // Apply an app-set SQL_ATTR_LOGIN_TIMEOUT before configuring auth so an
    // explicit login timeout takes precedence over any method-specific default
    // (e.g. the larger default interactive sign-in installs).
    if let Some(secs) = state.login_timeout {
        context.login_timeout = Some(secs);
    }
    context.requested_data_classification_version =
        requested_data_classification_version(state.data_classification_version);

    if let Err(UnsupportedAuth(method)) = configure_auth(&mut context, resolved, &params.server) {
        error!(
            ?method,
            "SQLDriverConnectW: authentication method not implemented"
        );
        post_sql_error(
            state,
            SQLSTATE_HYC00,
            0,
            format!("Authentication method {method:?} is not yet supported"),
        );
        return SQL_ERROR;
    }

    context.encryption_options = EncryptionOptions {
        trust_server_certificate: params.trust_server_certificate,
        mode: encryption_setting(params.encrypt.as_deref()),
        host_name_in_cert: None,
        server_certificate: None,
    };

    seed_and_apply_connection_params(&mut context, state.packet_size, &params);
    // Capture the fully-resolved pre-negotiation size (attr seed, then any
    // `PacketSize=` override) before `context` is moved into
    // `create_client` below; only published to `state.effective_packet_size`
    // once the connection actually succeeds (see the success path), so a
    // failed attempt does not leave a reusable DBC requesting a size it never
    // actually established.
    let resolved_packet_size = u32::from(context.packet_size);
    let configured_retry = (context.connect_retry_count, context.connect_retry_interval);

    // Connect via mssql-tds. The caller's DBC lock is still held across this
    // I/O, so other entry points block here rather than observing 'Connecting'.
    let provider = TdsConnectionProvider::new();
    let client = dbc
        .runtime
        .block_on(provider.create_client(context, &params.server, None));

    let mut client = match client {
        Ok(c) => c,
        Err(e) => {
            error!(%e, "SQLDriverConnectW: connection failed");
            post_tds_error(state, &e, SQLSTATE_08001);
            return SQL_ERROR;
        }
    };
    debug!(
        json_version = ?client.negotiated_json_version(),
        "SQLDriverConnectW: JSON feature negotiation completed"
    );
    let info_messages = client.take_info_messages();

    // Write output connection string
    // TODO: build completed output connection string from resolved attributes and negotiated
    // settings; current output is reconstructed from parsed input fields with password redacted.
    let redacted_conn_str = params.fmt_as_odbc_conn_str();
    let out_utf16: Vec<u16> = redacted_conn_str.encode_utf16().collect();
    let actual_len = out_utf16.len();
    let out_len = SqlSmallInt::try_from(actual_len).unwrap_or(SqlSmallInt::MAX);

    unsafe { write_if_some(string_length_2_ptr, out_len) };

    let mut truncated = actual_len > SqlSmallInt::MAX as usize;
    truncated |=
        unsafe { copy_with_nul(out_connection_string, buffer_length as usize, &out_utf16) };

    let has_server_info = post_tds_info_messages(state, &info_messages);

    // Publish resolved values only after the connection succeeds. Explicit
    // attribute overrides remain separate so a reusable DBC does not feed a
    // previous connection string back into its next connection attempt.
    let Some(network_policy) = client.multi_subnet_failover_policy() else {
        error!("SQLDriverConnectW: connected client has no resolved network policy");
        post_sql_error(
            state,
            super::sqlstate::SQLSTATE_HY000,
            0,
            "Missing connection network policy",
        );
        return SQL_ERROR;
    };
    state.effective_vendor_settings = Some(effective_vendor_settings(
        &params,
        client.is_encrypted(),
        network_policy.enabled,
    ));
    dbc.publish_data_classification_version(client.negotiated_data_classification_version());
    dbc.publish_vector_version(client.negotiated_vector_version());
    state.identity = ConnectionIdentity {
        client_connection_id: Some(std::sync::Arc::clone(&dbc.trace)),
        data_source_name: params.dsn.clone(),
        // The server names itself in the INFO tokens it sends at login; the host
        // the caller dialled is only a fallback for a server that sent none.
        server_name: client
            .server_reported_name()
            .filter(|name| !name.is_empty())
            .unwrap_or(params.server.as_str())
            .to_string(),
    };
    // Belt-and-braces: `sql_disconnect_safe` already clears these, and the DM
    // rejects a connect on a still-connected handle with `08002`, so no
    // reachable path arrives here with an entry. Kept because this block is
    // where the new session is published, and deliberately *not* pinned by a
    // test — removing it changes no observable behavior, so any test for it
    // would have to write the field by hand and would pin nothing.
    state.database_user_name = None;
    state.database_read_only = None;
    state.alias_types = None;
    // Bumped on every successful connect, and read by `publish_lookup` to tell
    // whether the session a lookup queried is still the one on the handle. The
    // other half of that check, `connection_state != Connected`, is false in
    // exactly the case this counter exists for — a reconnect that has already
    // completed — so this is what distinguishes the sessions. Pinned by
    // `connect_advances_the_session_generation_and_clears_the_database_user`.
    state.session_generation = state.session_generation.wrapping_add(1);
    // Published here (not right after resolving it above) for the same
    // failed-connect reason as the other fields in this block: kept separate
    // from `state.packet_size` (the app-set attribute/default) so a
    // connection-string keyword never outlives this connection and leaks
    // onto the handle's next attempt — cleared again in `sql_disconnect_safe`.
    // Never the ENVCHANGE-negotiated value: msodbcsql's own
    // `SQLGetConnectAttr`/`SQLGetInfo` both read the single `dwOptions`
    // slot that only ever holds the requested size (`sqlcconn.cpp:3326`
    // builds LOGIN7 from it, `sqlcmisc.cpp:3465`/`sqlcinfo.cpp:1186` read it
    // back) — nothing in msodbcsql writes the negotiated size into that
    // slot; the negotiated value only resizes msodbcsql's own TDS buffer
    // (`TdsHlp.cpp: BATCHCTX::NewPacketSize`), a separate internal detail.
    state.effective_packet_size = Some(resolved_packet_size);
    // msodbcsql reports the configured values, except that it zeroes the count
    // when the server did not acknowledge session recovery (`sqlcconn.cpp:943`):
    // such a session can never be recovered, which mssql-tds also enforces.
    state.connect_retry = Some(ConnectRetrySettings::effective(
        configured_retry.0,
        configured_retry.1,
        client.is_session_recovery_enabled(),
    ));
    state.server_version = client.server_version();
    // Recorded now, not only when a lease returns: after a login to a
    // case-sensitive database, the first call to claim the client would
    // otherwise leave `SQL_IDENTIFIER_CASE` answering from a stale `false`.
    state.case_sensitive_collation_seen = client.case_sensitive_collation_seen();
    state.wire.install(client);
    state.applied_max_length = Some(0);
    state.connection_state = ConnectionState::Connected;
    debug!("SQLDriverConnectW: connected successfully");

    if has_warnings || truncated || has_server_info {
        if has_warnings {
            post_diag(state, ERR_INVALID_CONNECTION_STRING_ATTRIBUTE);
        }
        if truncated {
            post_diag(state, WARN_STRING_TRUNCATION);
        }
        SQL_SUCCESS_WITH_INFO
    } else {
        SQL_SUCCESS
    }
}

/// TDS packet-size range accepted by `mssql-tds` (`DefaultClientContextValidator`).
/// Unlike `ConnectRetryCount` / `ConnectRetryInterval` (which the parser rejects
/// out-of-range to match msodbcsql), `PacketSize` is clamped to this range.
///
/// Also reused by `set_connect_attr::SQL_ATTR_PACKET_SIZE` to clamp
/// `DbcState::packet_size` at the point it is set, so no unclamped value can
/// reach `get_info::max_statement_len`'s `128 * packet_size` before connect.
pub(super) const MIN_PACKET_SIZE: u32 = 512;
pub(super) const MAX_PACKET_SIZE: u32 = 32768;

/// Maps parsed [`ConnectionParams`] onto a [`ClientContext`]. `ConnectRetryCount`
/// and `ConnectRetryInterval` are already range-validated during parsing;
/// `PacketSize` is clamped here to the range `mssql-tds` accepts. Enum strings are
/// mapped to their variant with a default fallback — validated during parsing,
/// except `IpAddressPreference`, whose unknown values fall back to `IPv4First`
/// (matching msodbcsql). Kept separate from `do_connect` so the mapping is
/// unit-testable without a live server.
fn apply_connection_params(context: &mut ClientContext, params: &ConnectionParams) {
    // ODBC defaults OFF; other mssql-tds consumers retain the core V2 default.
    context.vector_version = params.vector_type_support.unwrap_or(VectorVersion::Off);
    context.encryption_options.host_name_in_cert = params.host_name_in_certificate.clone();
    context.encryption_options.server_certificate =
        params.server_certificate.as_deref().map(PathBuf::from);

    if let Some(server_spn) = params.server_spn.as_ref().filter(|spn| !spn.is_empty()) {
        context.server_spn = Some(server_spn.clone());
    }
    if let Some(attach_db_file) = &params.attach_db_file {
        context.attach_db_file.clone_from(attach_db_file);
    }
    if let Some(application_name) = &params.application_name {
        context.application_name = application_name.clone();
    }
    if let Some(intent) = &params.application_intent {
        context.application_intent = if intent.eq_ignore_ascii_case("readonly") {
            ApplicationIntent::ReadOnly
        } else {
            ApplicationIntent::ReadWrite
        };
    }
    if let Some(multi_subnet_failover) = params.multi_subnet_failover {
        context.multi_subnet_failover = Some(multi_subnet_failover);
    }
    if let Some(partner) = &params.failover_partner {
        context.failover_partner.clone_from(partner);
    }
    if let Some(count) = params.connect_retry_count {
        context.connect_retry_count = count;
    }
    if let Some(interval) = params.connect_retry_interval {
        context.connect_retry_interval = interval;
    }
    // ODBC expresses KeepAlive/KeepAliveInterval in seconds; mssql-tds stores
    // milliseconds. Saturate so a large value can't overflow.
    if let Some(secs) = params.keep_alive {
        context.keep_alive_in_ms = secs.saturating_mul(1000);
    }
    if let Some(secs) = params.keep_alive_interval {
        context.keep_alive_interval_in_ms = secs.saturating_mul(1000);
    }
    if let Some(pref) = &params.ip_address_preference {
        context.ipaddress_preference = if pref.eq_ignore_ascii_case("ipv6first") {
            IPAddressPreference::IPv6First
        } else if pref.eq_ignore_ascii_case("useplatformdefault") {
            IPAddressPreference::UsePlatformDefault
        } else {
            IPAddressPreference::IPv4First
        };
    }
    // A `PacketSize=0` keyword is msodbcsql's same "unspecified" sentinel as
    // `SQL_ATTR_PACKET_SIZE, 0` (`sqlcconn.cpp` stores the keyword's parsed
    // value into the same `dwOptions[SQL_PACKET_SIZE]` slot verbatim, with no
    // clamp of its own), so it is exempted here too and `context.packet_size`
    // keeps its `ClientContext::default()` value instead of being forced to
    // `MIN_PACKET_SIZE` — seeding a literal `0` would fail `ClientContext`'s
    // `[MIN_PACKET_SIZE, MAX_PACKET_SIZE]` validation regardless.
    if let Some(size) = params.packet_size
        && size != 0
    {
        context.packet_size =
            u16::try_from(size.clamp(MIN_PACKET_SIZE, MAX_PACKET_SIZE)).unwrap_or(u16::MAX);
    }
}

/// Seeds `context.packet_size` from any pre-connect
/// `SQLSetConnectAttr(SQL_ATTR_PACKET_SIZE)` (msodbcsql applies the attribute
/// to the connect request too) before applying the rest of the connection
/// params, so a `PacketSize=` connection-string keyword still overrides it.
/// Zero is msodbcsql's sentinel for "unspecified" (`sqlcmisc.cpp:1909-1917`
/// exempts it from the packet-size clamp), so it is left out of the seed
/// entirely and `context.packet_size` keeps its `ClientContext::default()`
/// value instead — seeding zero directly would fail `ClientContext`'s
/// `[MIN_PACKET_SIZE, MAX_PACKET_SIZE]` validation. Any other
/// `state_packet_size` is always clamped to `[MIN_PACKET_SIZE,
/// MAX_PACKET_SIZE]` (both well within u16), so that cast never truncates.
/// Extracted out of `do_connect` so a test can drive it directly rather than
/// re-typing its two statements, which would silently stop guarding the real
/// code path the moment the two drifted apart.
fn seed_and_apply_connection_params(
    context: &mut ClientContext,
    state_packet_size: u32,
    params: &ConnectionParams,
) {
    if state_packet_size != 0 {
        context.packet_size = state_packet_size as u16;
    }
    apply_connection_params(context, params);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::exports::{
        SQLDisconnect, SQLDriverConnectW, SQLGetConnectAttrW, SQLSetConnectAttrW,
    };
    use crate::api::get_diag::sql_get_diag_rec_w;
    use crate::api::odbc_types::{
        SQL_COPT_SS_REGISTERED_APPLICATION, SQL_DRIVER_COMPLETE, SQL_HANDLE_DBC,
        SQL_INVALID_HANDLE, SQL_IS_UINTEGER, SQL_IS_USMALLINT, SQL_NTS, SQL_NULL_HANDLE,
    };
    use crate::test_support::{TestHandles, cs};

    #[test]
    fn stale_post_connect_session_overrides_login_success() {
        assert_eq!(combine_connect_results(SQL_SUCCESS, SQL_ERROR), SQL_ERROR);
        assert_eq!(
            combine_connect_results(SQL_SUCCESS, SQL_SUCCESS_WITH_INFO),
            SQL_SUCCESS_WITH_INFO
        );
        assert_eq!(
            combine_connect_results(SQL_SUCCESS_WITH_INFO, SQL_SUCCESS),
            SQL_SUCCESS_WITH_INFO
        );
    }

    #[test]
    fn initial_database_uses_keyword_then_attribute_then_login_default() {
        assert_eq!(
            initial_database("keyword_db", Some("attribute_db")),
            "keyword_db"
        );
        assert_eq!(initial_database("", Some("attribute_db")), "attribute_db");
        assert_eq!(initial_database("", Some("")), "");
        assert_eq!(initial_database("", None), "");
    }

    #[test]
    fn odbc_driver_identity_is_seeded_into_client_context() {
        let mut context = ClientContext::default();
        context.user_agent.driver_properties = u64::MAX;
        configure_driver_identity(&mut context, 0x1234);

        let expected_driver_version = DriverVersion::new(
            env!("CARGO_PKG_VERSION_MAJOR")
                .parse()
                .expect("major version should parse"),
            env!("CARGO_PKG_VERSION_MINOR")
                .parse()
                .expect("minor version should parse"),
            env!("CARGO_PKG_VERSION_PATCH")
                .parse()
                .expect("patch version should parse"),
        );

        assert_eq!(context.library_name, ODBC_LIBRARY_NAME);
        assert_eq!(context.user_agent.application_id, 0x1234);
        assert_eq!(context.user_agent.driver_properties, 0);
        assert_eq!(
            context.user_agent.library_name,
            ODBC_USER_AGENT_LIBRARY_NAME
        );
        assert_eq!(context.driver_version, expected_driver_version);
        assert_eq!(
            context.user_agent.driver_version,
            ODBC_DRIVER_VERSION_STRING
        );
        assert_eq!(
            context.liveness_check_interval,
            std::time::Duration::from_secs(1)
        );
    }

    fn assert_registered_application(h: &TestHandles, expected: u16) {
        for buffer_length in [2, SQL_IS_USMALLINT] {
            let mut output = [!expected, 0xcafe];
            let mut length = -1;
            assert_eq!(
                unsafe {
                    SQLGetConnectAttrW(
                        h.dbc,
                        1406,
                        output.as_mut_ptr().cast(),
                        buffer_length,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(output, [expected, 0xcafe]);
            assert_eq!(length, 2);
        }
    }

    #[test]
    fn registered_application_validates_the_full_integer_and_is_per_dbc() {
        use crate::api::odbc_types::*;

        let h = TestHandles::with_env_dbc();
        let other = TestHandles::with_env_dbc();
        let set = |value: usize| unsafe {
            SQLSetConnectAttrW(
                h.dbc,
                SQL_COPT_SS_REGISTERED_APPLICATION,
                value as SqlPointer,
                0,
            )
        };
        assert_registered_application(&h, 0);
        for (id, expected) in [
            (SQL_REGISTERED_APPLICATION_PYTHON, 1),
            (SQL_REGISTERED_APPLICATION_PHP, 2),
            (SQL_REGISTERED_APPLICATION_PYTHON_DJANGO, 3),
            (SQL_REGISTERED_APPLICATION_SQLCMD, 4),
            (SQL_REGISTERED_APPLICATION_BCP, 5),
            (SQL_REGISTERED_APPLICATION_PYTHON_SQLALCHEMY, 6),
            (SQL_REGISTERED_APPLICATION_SSCM, 7),
            (SQL_REGISTERED_APPLICATION_DYNAMICS, 8),
            (SQL_REGISTERED_APPLICATION_SQLSRV32, 9),
            (SQL_REGISTERED_APPLICATION_UNKNOWN, 0),
            (0xffff, 0xffff),
        ] {
            assert_eq!(set(usize::from(id)), SQL_SUCCESS);
            assert_registered_application(&h, expected);
        }
        assert_registered_application(&other, 0);

        for invalid in [65536, 0x10001, usize::MAX, 1usize << (usize::BITS - 1)] {
            assert_eq!(set(invalid), SQL_ERROR);
            assert_eq!(unsafe { diag_sqlstate(h.dbc, 1) }, "HY024");
            assert_registered_application(&h, 0xffff);
        }

        let mut output = [0u16, 0xcafe];
        assert_eq!(
            unsafe {
                SQLGetConnectAttrW(
                    h.dbc,
                    1406,
                    output.as_mut_ptr().cast(),
                    2,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(output, [0xffff, 0xcafe]);
    }

    #[test]
    fn registered_application_driver_connect_emits_odbc_user_agent_metadata() {
        use crate::api::odbc_types::SQL_REGISTERED_APPLICATION_PYTHON_DJANGO;
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (server_addr, connection_store, shutdown_tx, server_handle) =
            server_runtime.block_on(async {
                let server = MockTdsServer::new("127.0.0.1:0")
                    .await
                    .expect("failed to start mock server");
                let addr = server.local_addr();
                let store = server.connection_store();
                let (tx, rx) = tokio::sync::oneshot::channel();
                let handle = tokio::spawn(async move {
                    let _ = server.run_with_shutdown(rx).await;
                });
                tokio::time::sleep(Duration::from_millis(100)).await;
                (addr, store, tx, handle)
            });

        let h = TestHandles::with_env_dbc();
        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes",
            server_addr.ip(),
            server_addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let set = |value: usize| unsafe {
            SQLSetConnectAttrW(
                h.dbc,
                SQL_COPT_SS_REGISTERED_APPLICATION,
                value as _,
                SQL_IS_UINTEGER,
            )
        };
        for (index, (id, expected, hex)) in [
            (None, 0, "0"),
            (Some(SQL_REGISTERED_APPLICATION_PYTHON_DJANGO), 3, "3"),
            (None, 3, "3"),
            (Some(0xffff), 0xffff, "FFFF"),
            (Some(0), 0, "0"),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(id) = id {
                assert_eq!(set(usize::from(id)), SQL_SUCCESS);
            }
            let ret = unsafe {
                SQLDriverConnectW(
                    h.dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(
                matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                "connect failed: {ret}"
            );

            let user_agent = server_runtime.block_on(async {
                let store = connection_store.lock().await;
                assert_eq!(store.count(), index + 1);
                store
                    .all()
                    .values()
                    .next_back()
                    .and_then(|connection| connection.received_user_agent())
            });
            let user_agent = user_agent.expect("mock server should capture the Login7 user agent");
            let parts: Vec<&str> = user_agent.split('|').collect();
            assert_eq!(parts.len(), 9);
            assert_eq!(parts[0], "2");
            assert_eq!(parts.get(1), Some(&ODBC_USER_AGENT_LIBRARY_NAME));
            assert_eq!(parts.get(2), Some(&ODBC_DRIVER_VERSION_STRING));
            assert_eq!(parts[7], hex);
            assert_eq!(parts[8], "0");

            for value in [4, 65536] {
                assert_eq!(set(value), SQL_ERROR);
                assert_eq!(unsafe { diag_sqlstate(h.dbc, 1) }, "HY011");
                assert_registered_application(&h, expected);
            }
            assert_eq!(unsafe { SQLDisconnect(h.dbc) }, SQL_SUCCESS);
        }

        let _ = shutdown_tx.send(());
        let _ = server_runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    /// The value a get reports must match the encryption the connection
    /// actually uses. These are two separate mappings over the same keyword
    /// vocabulary, so pin them together rather than trusting them to stay in
    /// step.
    #[test]
    fn reported_encrypt_matches_the_negotiated_setting() {
        for (keyword, setting, connection_is_encrypted, code) in [
            (Some("yes"), EncryptionSetting::On, true, 1u32),
            (Some("mandatory"), EncryptionSetting::On, true, 1),
            (Some("no"), EncryptionSetting::PreferOff, false, 0),
            (Some("no"), EncryptionSetting::PreferOff, true, 1),
            (Some("optional"), EncryptionSetting::PreferOff, false, 0),
            (Some("strict"), EncryptionSetting::Strict, true, 2),
            (Some("STRICT"), EncryptionSetting::Strict, true, 2),
            (None, EncryptionSetting::On, true, 1),
        ] {
            assert_eq!(encryption_setting(keyword), setting, "keyword {keyword:?}");

            let (mut params, _) = parse_connection_string(&cs("Server=h;UID=u;<PW>=p")).unwrap();
            params.encrypt = keyword.map(str::to_string);
            assert_eq!(
                effective_vendor_settings(&params, connection_is_encrypted, true).encrypt,
                Some(code),
                "keyword {keyword:?}"
            );
        }
    }

    #[test]
    fn vendor_overrides_displace_the_matching_keyword() {
        let base = cs(
            "Server=h;UID=u;<PW>=p;Encrypt=no;TrustServerCertificate=yes;\
             MultiSubnetFailover=yes;TransparentNetworkIPResolution=Disabled",
        );
        let (params, _) = parse_connection_string(&base).unwrap();

        // Nothing set: the connection string is left exactly as parsed.
        let mut untouched = params.clone();
        apply_vendor_overrides(&mut untouched, &VendorConnOverrides::default());
        assert_eq!(untouched.encrypt, params.encrypt);
        assert_eq!(
            untouched.trust_server_certificate,
            params.trust_server_certificate
        );
        assert_eq!(untouched.trusted_connection, params.trusted_connection);
        assert_eq!(untouched.multi_subnet_failover, Some(true));
        assert_eq!(untouched.transparent_network_ip_resolution, Some(false));

        // Each attribute wins over the keyword it duplicates.
        let mut overridden = params.clone();
        apply_vendor_overrides(
            &mut overridden,
            &VendorConnOverrides {
                encrypt: Some(2),
                trust_server_certificate: Some(0),
                integrated_security: Some(1),
                multi_subnet_failover: Some(0),
                ..VendorConnOverrides::default()
            },
        );
        assert_eq!(overridden.encrypt.as_deref(), Some("strict"));
        assert!(!overridden.trust_server_certificate);
        assert_eq!(overridden.trusted_connection, Some(true));
        assert_eq!(overridden.multi_subnet_failover, Some(false));
        assert_eq!(overridden.transparent_network_ip_resolution, Some(false));
    }

    #[test]
    fn login_attributes_override_keywords_before_building_the_client_context() {
        let (params, _) = parse_connection_string(&cs(
            "Server=h;ServerSPN=MSSQLSvc/keyword;ApplicationIntent=ReadWrite;Authentication=ActiveDirectoryPassword",
        ))
        .unwrap();
        let mut overridden = params.clone();
        let mut overrides = VendorConnOverrides {
            server_spn: Some("MSSQLSvc/attribute".to_owned()),
            application_intent: Some("rEaDoNlY".to_owned()),
            authentication: crate::handles::dbc::AuthenticationAttr {
                value: 1,
                explicit: true,
            },
            ..VendorConnOverrides::default()
        };
        apply_vendor_overrides(&mut overridden, &overrides);
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &overridden);
        assert_eq!(context.server_spn.as_deref(), Some("MSSQLSvc/attribute"));
        assert_eq!(context.application_intent, ApplicationIntent::ReadOnly);
        assert_eq!(overridden.authentication.as_deref(), Some("SqlPassword"));

        overrides.authentication.value = 0;
        overrides.server_spn = Some(String::new());
        apply_vendor_overrides(&mut overridden, &overrides);
        assert_eq!(overridden.authentication, None);
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &overridden);
        assert_eq!(context.server_spn, None);
    }

    #[test]
    fn attach_db_file_attribute_overrides_keyword_and_empty_sends_none() {
        let (params, _) =
            parse_connection_string(&cs("Server=h;AttachDBFileName=C:\\kw.mdf")).unwrap();
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &params);
        assert_eq!(context.attach_db_file, "C:\\kw.mdf");

        let mut overridden = params.clone();
        let mut overrides = VendorConnOverrides {
            attach_db_file: Some("C:\\attr.mdf".to_owned()),
            ..VendorConnOverrides::default()
        };
        apply_vendor_overrides(&mut overridden, &overrides);
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &overridden);
        assert_eq!(context.attach_db_file, "C:\\attr.mdf");

        overrides.attach_db_file = Some(String::new());
        apply_vendor_overrides(&mut overridden, &overrides);
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &overridden);
        assert_eq!(context.attach_db_file, "");
    }

    #[test]
    fn authentication_readback_preserves_override_until_reset() {
        use crate::api::exports::{
            SQLDisconnect, SQLDriverConnectW, SQLGetConnectAttrW, SQLSetConnectAttrW,
        };
        use crate::api::odbc_types::{
            SQL_AU_NONE, SQL_AU_PASSWORD, SQL_AU_RESET, SQL_COPT_SS_AUTHENTICATION, SqlInteger,
            SqlPointer,
        };
        use mssql_mock_tds::MockTdsServer;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (address, shutdown, server_task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let (shutdown, receiver) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
            (address, shutdown, task)
        });
        let input: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Encrypt=no;Authentication=SqlPassword;",
            address.ip(),
            address.port()
        ))
        .encode_utf16()
        .chain([0])
        .collect();
        let setters = [
            SQLSetConnectAttrW,
            #[cfg(not(windows))]
            crate::api::exports::SQLSetConnectAttr,
        ];
        let attr = SQL_COPT_SS_AUTHENTICATION;
        for set in setters {
            for (reset, expected) in [(false, SQL_AU_NONE), (true, SQL_AU_PASSWORD)] {
                let handles = TestHandles::with_env_dbc();
                assert_eq!(
                    unsafe { set(handles.dbc, attr, SQL_AU_NONE as usize as SqlPointer, 0) },
                    SQL_SUCCESS
                );
                if reset {
                    assert_eq!(
                        unsafe { set(handles.dbc, attr, SQL_AU_RESET as usize as SqlPointer, 0) },
                        SQL_SUCCESS
                    );
                }
                let result = unsafe {
                    SQLDriverConnectW(
                        handles.dbc,
                        std::ptr::null_mut(),
                        input.as_ptr(),
                        SQL_NTS,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        SQL_DRIVER_NOPROMPT,
                    )
                };
                assert!(matches!(result, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO));
                let mut value = u32::MAX;
                assert_eq!(
                    unsafe {
                        SQLGetConnectAttrW(
                            handles.dbc,
                            attr,
                            (&mut value as *mut u32).cast(),
                            size_of::<u32>() as SqlInteger,
                            std::ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(value, expected, "reset={reset}");
                assert_eq!(unsafe { SQLDisconnect(handles.dbc) }, SQL_SUCCESS);
            }
        }
        shutdown.send(()).unwrap();
        runtime.block_on(server_task).unwrap().unwrap();
    }

    #[test]
    fn application_intent_reaches_login7() {
        use crate::api::exports::{SQLDisconnect, SQLDriverConnectW, SQLSetConnectAttrW};
        use crate::api::odbc_types::{SQL_COPT_SS_APPLICATION_INTENT, SqlInteger};
        use mssql_mock_tds::MockTdsServer;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (address, connections, shutdown, server_task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let connections = server.connection_store();
            let (shutdown, receiver) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
            (address, connections, shutdown, task)
        });
        for (attributes, keyword, read_only) in [
            (&[][..], "", false),
            (&[], "ApplicationIntent=ReadOnly;", true),
            (
                &[("rEaDoNlY", SQL_SUCCESS)],
                "ApplicationIntent=ReadWrite;",
                true,
            ),
            (
                &[("ReadWrite", SQL_SUCCESS)],
                "ApplicationIntent=ReadOnly;",
                false,
            ),
            (
                &[("ReadWrite", SQL_SUCCESS), ("Read", SQL_ERROR)],
                "ApplicationIntent=ReadOnly;",
                true,
            ),
        ] {
            let handles = TestHandles::with_env_dbc();
            for &(value, expected) in attributes {
                let mut value: Vec<u16> = value.encode_utf16().chain([0]).collect();
                let bytes = ((value.len() - 1) * size_of::<u16>()) as SqlInteger;
                let attr = SQL_COPT_SS_APPLICATION_INTENT;
                let set = unsafe {
                    SQLSetConnectAttrW(handles.dbc, attr, value.as_mut_ptr().cast(), bytes)
                };
                assert_eq!(set, expected);
            }
            let input: Vec<u16> = cs(&format!(
                "Server=tcp:{},{};UID=sa;<PW>=unused;Encrypt=no;{keyword}",
                address.ip(),
                address.port()
            ))
            .encode_utf16()
            .chain([0])
            .collect();
            let result = unsafe {
                SQLDriverConnectW(
                    handles.dbc,
                    std::ptr::null_mut(),
                    input.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(matches!(result, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO));
            let sent = runtime.block_on(async {
                let store = connections.lock().await;
                let id = *store.all().last_key_value().unwrap().0;
                store.login_details(id).unwrap().read_only_intent
            });
            assert_eq!(
                sent, read_only,
                "attributes={attributes:?} keyword={keyword}"
            );
            assert_eq!(unsafe { SQLDisconnect(handles.dbc) }, SQL_SUCCESS);
        }
        shutdown.send(()).unwrap();
        runtime.block_on(server_task).unwrap().unwrap();
    }

    #[test]
    fn attach_db_file_reaches_login7_and_reads_back_while_connected() {
        use crate::api::exports::{
            SQLCloseCursor, SQLDisconnect, SQLDriverConnectW, SQLExecDirectW, SQLGetConnectAttrW,
            SQLSetConnectAttrW,
        };
        use crate::api::odbc_types::{
            MAX_ATTACH_DB_FILE_PATH, SQL_COPT_SS_ATTACHDBFILENAME, SqlInteger,
        };
        use crate::api::sqlstate::SQLSTATE_HY090;
        use mssql_mock_tds::{MockTdsServer, QueryResponse};

        const DROP_SOCKET: &str = "SELECT 1 AS drop_socket";
        const AFTER_RECOVERY: &str = "SELECT 1 AS after_recovery";
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (address, connections, shutdown, server_task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let connections = server.connection_store();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                registry.set_session_recovery(true);
                registry.register(DROP_SOCKET, QueryResponse::select_one());
                registry.close_connection_after(DROP_SOCKET);
                registry.register(AFTER_RECOVERY, QueryResponse::select_one());
            }
            let (shutdown, receiver) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
            (address, connections, shutdown, task)
        });
        let latest_login = || {
            runtime.block_on(async {
                let store = connections.lock().await;
                let id = *store.all().last_key_value().unwrap().0;
                (id, store.login_details(id).unwrap().clone())
            })
        };
        #[derive(Debug, Clone, Copy)]
        enum Setup {
            Unset,
            File,
            Null,
            Oversized,
        }
        let keyword = "AttachDBFileName=C:\\kw.mdf;";
        let mut connection_ids = Vec::new();
        for (setup, keyword, sent) in [
            (Setup::Unset, "", None),
            (Setup::Unset, keyword, Some("C:\\kw.mdf")),
            (Setup::File, keyword, Some("C:\\attr.mdf")),
            (Setup::Null, keyword, None),
            (Setup::Oversized, keyword, Some("C:\\kw.mdf")),
        ] {
            let mut handles = TestHandles::with_env_dbc();
            if !matches!(setup, Setup::Unset) {
                let mut wide: Vec<u16> = match setup {
                    Setup::File => "C:\\attr.mdf".encode_utf16().chain([0]).collect(),
                    Setup::Oversized => vec![u16::from(b'x'); MAX_ATTACH_DB_FILE_PATH + 2],
                    Setup::Unset | Setup::Null => Vec::new(),
                };
                let ptr = if wide.is_empty() {
                    std::ptr::null_mut()
                } else {
                    *wide.last_mut().unwrap() = 0;
                    wide.as_mut_ptr().cast()
                };
                let set = unsafe {
                    SQLSetConnectAttrW(
                        handles.dbc,
                        SQL_COPT_SS_ATTACHDBFILENAME,
                        ptr,
                        SqlInteger::from(SQL_NTS),
                    )
                };
                if matches!(setup, Setup::Oversized) {
                    assert_eq!(set, SQL_ERROR);
                    let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
                    let state = dbc.inner.lock().unwrap();
                    assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY090);
                    assert_eq!(state.vendor_overrides.attach_db_file, None);
                } else {
                    assert_eq!(set, SQL_SUCCESS);
                }
            }
            let input: Vec<u16> = cs(&format!(
                "Server=tcp:{},{};UID=sa;<PW>=unused;Encrypt=no;ConnectRetryCount=1;{keyword}",
                address.ip(),
                address.port()
            ))
            .encode_utf16()
            .chain([0])
            .collect();
            let result = unsafe {
                SQLDriverConnectW(
                    handles.dbc,
                    std::ptr::null_mut(),
                    input.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(matches!(result, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO));
            let (id, login) = latest_login();
            connection_ids.push(id);
            assert_eq!(login.attach_db_file.as_deref(), sent, "setup={setup:?}");
            let expected_units = sent.unwrap_or_default().encode_utf16().count() as u16;
            assert_eq!(login.attach_db_file_units, Some(expected_units));

            if matches!(setup, Setup::File) {
                let stmt = handles.alloc_extra_stmt();
                for sql in [DROP_SOCKET, AFTER_RECOVERY] {
                    let text: Vec<u16> = sql.encode_utf16().collect();
                    let rc =
                        unsafe { SQLExecDirectW(stmt, text.as_ptr(), text.len() as SqlInteger) };
                    assert!(
                        matches!(rc, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                        "{sql}: {rc}"
                    );
                    assert_eq!(unsafe { SQLCloseCursor(stmt) }, SQL_SUCCESS);
                    if sql == DROP_SOCKET {
                        runtime.block_on(async {
                            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                                loop {
                                    if connections.lock().await.is_transport_closed(id) {
                                        break;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                }
                            })
                            .await
                            .expect("mock server must close the transport before recovery");
                        });
                        unsafe { handle_from_raw::<DbcHandle>(handles.dbc) }
                            .inner
                            .lock()
                            .unwrap()
                            .wire
                            .client_mut_for_test()
                            .unwrap()
                            .expire_liveness_check_for_test();
                    }
                }
                let (recovered_id, recovered) = latest_login();
                assert_ne!(id, recovered_id, "session recovery must open a new socket");
                connection_ids.push(recovered_id);
                assert_eq!(recovered.attach_db_file.as_deref(), sent);
                assert_eq!(recovered.attach_db_file_units, Some(expected_units));
            }

            let mut buf = [0u16; 64];
            let mut len: SqlInteger = 0;
            let get = unsafe {
                SQLGetConnectAttrW(
                    handles.dbc,
                    SQL_COPT_SS_ATTACHDBFILENAME,
                    buf.as_mut_ptr().cast(),
                    size_of_val(&buf) as SqlInteger,
                    &mut len,
                )
            };
            assert_eq!(get, SQL_SUCCESS);
            let read = String::from_utf16(&buf[..len as usize / 2]).unwrap();
            assert_eq!(read, sent.unwrap_or_default());
            assert_eq!(unsafe { SQLDisconnect(handles.dbc) }, SQL_SUCCESS);
        }
        shutdown.send(()).unwrap();
        runtime.block_on(server_task).unwrap().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let all_closed = {
                        let store = connections.lock().await;
                        connection_ids
                            .iter()
                            .all(|id| store.is_transport_closed(*id))
                    };
                    if all_closed {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("all original and recovery transports must close");
            let store = connections.lock().await;
            for id in &connection_ids {
                let details = store
                    .smp_details(*id)
                    .expect("every connection must publish mock telemetry");
                assert!(
                    details.protocol_violations.is_empty(),
                    "connection {id} protocol violations: {:?}",
                    details.protocol_violations
                );
            }
        });
    }

    #[test]
    fn failed_login_reports_the_attempted_keyword_authentication() {
        use crate::api::exports::{SQLDriverConnectW, SQLGetConnectAttrW};
        use crate::api::odbc_types::{SQL_AU_AD_PASSWORD, SQL_COPT_SS_AUTHENTICATION, SqlInteger};

        // msodbcsql 18.07 also reports the attempted keyword mode after its
        // FA001 failure for this combination.
        let handles = TestHandles::with_env_dbc();
        let input: Vec<u16> = cs(
            "Server=tcp:127.0.0.1,1;Authentication=ActiveDirectoryPassword;UID=u;<PW>=p;\
             Trusted_Connection=yes",
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let result = unsafe {
            SQLDriverConnectW(
                handles.dbc,
                std::ptr::null_mut(),
                input.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(result, SQL_ERROR);
        let mut value = u32::MAX;
        assert_eq!(
            unsafe {
                SQLGetConnectAttrW(
                    handles.dbc,
                    SQL_COPT_SS_AUTHENTICATION,
                    (&mut value as *mut u32).cast(),
                    size_of::<u32>() as SqlInteger,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, SQL_AU_AD_PASSWORD);
    }

    #[test]
    fn tnir_keyword_on_and_invalid_values_have_distinct_diagnostics() {
        for (value, expected_state) in [("Enabled", "HYC00"), ("invalid", "HY024")] {
            let handles = TestHandles::with_env_dbc();
            let input: Vec<u16> = format!("Server=host;TransparentNetworkIPResolution={value}")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let result = unsafe {
                crate::api::exports::SQLDriverConnectW(
                    handles.dbc,
                    std::ptr::null_mut(),
                    input.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert_eq!(result, SQL_ERROR);
            assert_eq!(unsafe { diag_sqlstate(handles.dbc, 1) }, expected_state);
        }
    }

    #[test]
    fn msf_getter_tracks_connected_policy_without_leaking_keywords_to_reconnects() {
        use crate::api::exports::{
            SQLDisconnect, SQLDriverConnectW, SQLGetConnectAttrW, SQLSetConnectAttrW,
        };
        use crate::api::odbc_types::{
            SQL_COPT_SS_MULTISUBNET_FAILOVER, SQL_COPT_SS_TNIR, SqlPointer,
        };
        use mssql_mock_tds::MockTdsServer;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (address, shutdown, server_task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let (shutdown, receiver) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move { server.run_with_shutdown(receiver).await });
            (address, shutdown, task)
        });
        let server = format!("Server=tcp:{},{};", address.ip(), address.port());
        let address_override = format!(
            "Server=localhost;Address={},{};",
            address.ip(),
            address.port(),
        );
        for (keyword, attribute, effective) in [
            ("", None, 1),
            ("MultiSubnetFailover=No;", None, 0),
            ("MultiSubnetFailover=Yes;", Some(0), 0),
            ("MultiSubnetFailover=No;", Some(1), 1),
            ("TransparentNetworkIPResolution=Disabled;", None, 1),
            ("Failover_Partner=mirror;", None, 0),
            ("FailoverPartner=mirror;", None, 0),
        ] {
            let handles = TestHandles::with_env_dbc();
            if let Some(value) = attribute {
                assert_eq!(
                    unsafe {
                        SQLSetConnectAttrW(
                            handles.dbc,
                            SQL_COPT_SS_MULTISUBNET_FAILOVER,
                            value as SqlPointer,
                            0,
                        )
                    },
                    SQL_SUCCESS,
                );
            }
            for (endpoint, options, expected) in [
                (&server, keyword, effective),
                (&address_override, "", attribute.unwrap_or(1)),
            ] {
                let input: Vec<u16> = cs(&format!(
                    "{endpoint}UID=sa;<PW>=unused;Encrypt=no;TrustServerCertificate=yes;{options}",
                ))
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
                let result = unsafe {
                    SQLDriverConnectW(
                        handles.dbc,
                        std::ptr::null_mut(),
                        input.as_ptr(),
                        SQL_NTS,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        SQL_DRIVER_NOPROMPT,
                    )
                };
                assert!(
                    matches!(result, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                    "{options}: {result}"
                );
                for (attr, expected) in [
                    (SQL_COPT_SS_MULTISUBNET_FAILOVER, expected),
                    (SQL_COPT_SS_TNIR, 0),
                ] {
                    let mut value = u32::MAX;
                    let mut length = -1;
                    assert_eq!(
                        unsafe {
                            SQLGetConnectAttrW(
                                handles.dbc,
                                attr,
                                (&mut value as *mut u32).cast(),
                                4,
                                &mut length,
                            )
                        },
                        SQL_SUCCESS,
                    );
                    assert_eq!(value, expected as u32, "{options}");
                    assert_eq!(length, 4);
                }
                assert_eq!(unsafe { SQLDisconnect(handles.dbc) }, SQL_SUCCESS);
                let mut value = u32::MAX;
                assert_eq!(
                    unsafe {
                        SQLGetConnectAttrW(
                            handles.dbc,
                            SQL_COPT_SS_MULTISUBNET_FAILOVER,
                            (&mut value as *mut u32).cast(),
                            4,
                            std::ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS,
                );
                assert_eq!(value, attribute.unwrap_or(1) as u32);
            }
        }
        shutdown.send(()).unwrap();
        runtime.block_on(server_task).unwrap().unwrap();
    }

    #[test]
    fn effective_settings_report_the_resolved_connection() {
        // A get reads back what the connection resolved to, from whichever path
        // set it -- measured: `Encrypt=no` with no attribute reads back 0.
        let (params, _) =
            parse_connection_string(&cs("Server=h;Trusted_Connection=yes;Encrypt=no")).unwrap();
        assert_eq!(
            effective_vendor_settings(&params, false, true),
            VendorConnOverrides {
                encrypt: Some(0),
                trust_server_certificate: Some(0),
                integrated_security: Some(1),
                multi_subnet_failover: Some(1),
                long_as_max: Some(0),
                vector_type_support: Some(VectorVersion::Off),
                ..VendorConnOverrides::default()
            }
        );

        let (params, _) = parse_connection_string(&cs(
            "Server=h;MultiSubnetFailover=yes;TransparentNetworkIPResolution=Disabled",
        ))
        .unwrap();
        let settings = effective_vendor_settings(&params, false, false);
        // The captured policy, not the original keyword, controls the getter.
        assert_eq!(settings.multi_subnet_failover, Some(0));
    }

    #[test]
    fn msf_mapping_preserves_unspecified_and_explicit_false() {
        let mut context = ClientContext::default();
        assert_eq!(context.multi_subnet_failover, None);

        let (params, _) = parse_connection_string(&cs(
            "Server=h;MultiSubnetFailover=no;TransparentNetworkIPResolution=Disabled",
        ))
        .unwrap();
        apply_connection_params(&mut context, &params);
        assert_eq!(context.multi_subnet_failover, Some(false));

        let (params, _) = parse_connection_string(&cs("Server=h")).unwrap();
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &params);
        assert_eq!(context.multi_subnet_failover, None);
    }

    #[test]
    fn long_as_max_attribute_overrides_keyword_and_preserves_raw_value() {
        for keyword in ["", ";LongAsMax=No", ";LongAsMax=Yes"] {
            for raw in [0, 1, 2, usize::MAX] {
                let (mut params, _) =
                    parse_connection_string(&format!("Server=h{keyword}")).unwrap();
                apply_vendor_overrides(
                    &mut params,
                    &VendorConnOverrides {
                        long_as_max: Some(raw),
                        ..VendorConnOverrides::default()
                    },
                );
                assert_eq!(params.long_as_max, Some(raw));
                assert_eq!(
                    effective_vendor_settings(&params, false, false).long_as_max,
                    Some(raw)
                );
            }
        }
    }

    #[test]
    fn vector_option_defaults_off_and_attribute_overrides_keyword() {
        assert_eq!(ClientContext::default().vector_version, VectorVersion::V2);
        let mut context = ClientContext::default();
        apply_connection_params(&mut context, &ConnectionParams::default());
        assert_eq!(context.vector_version, VectorVersion::Off);

        for keyword in [
            "",
            ";VectorTypeSupport=off",
            ";VectorTypeSupport=v1",
            ";VectorTypeSupport=v2",
        ] {
            let (params, _) = parse_connection_string(&cs(&format!("Server=h{keyword}"))).unwrap();
            for version in [VectorVersion::Off, VectorVersion::V1, VectorVersion::V2] {
                let mut params = params.clone();
                apply_vendor_overrides(
                    &mut params,
                    &VendorConnOverrides {
                        vector_type_support: Some(version),
                        ..Default::default()
                    },
                );
                apply_connection_params(&mut context, &params);
                assert_eq!(context.vector_version, version);
                assert_eq!(
                    effective_vendor_settings(&params, false, false).vector_type_support,
                    Some(version)
                );
            }
        }
    }

    #[test]
    fn vector_invalid_keyword_fails_connect_before_network_io() {
        let handles = TestHandles::with_env_dbc();
        let input: Vec<u16> = cs("Server=host;VectorTypeSupport=bad")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe {
            sql_driver_connect_w(
                handles.dbc,
                std::ptr::null_mut(),
                input.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(rc, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(handles.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY024);
        assert_eq!(state.connection_state, ConnectionState::Disconnected);
        assert_eq!(state.vendor_overrides.vector_type_support, None);
    }

    /// The trust flag reports the effective certificate policy, not the
    /// keyword. Encryption off means there is no certificate in play, and
    /// msodbcsql reports 0 for it even when `TrustServerCertificate=Yes` was
    /// asked for -- found by running the e2e parity variation against the
    /// vendor driver.
    #[test]
    fn trust_is_only_reported_when_the_connection_is_encrypted() {
        for (keywords, connection_is_encrypted, expected) in [
            ("Encrypt=yes;TrustServerCertificate=yes", true, 1),
            ("Encrypt=yes;TrustServerCertificate=no", true, 0),
            ("Encrypt=no;TrustServerCertificate=yes", false, 0),
            ("Encrypt=no;TrustServerCertificate=no", false, 0),
            ("Encrypt=no;TrustServerCertificate=yes", true, 1),
            ("Encrypt=no;TrustServerCertificate=no", true, 0),
        ] {
            let (params, _) =
                parse_connection_string(&cs(&format!("Server=h;UID=u;<PW>=p;{keywords}"))).unwrap();
            assert_eq!(
                effective_vendor_settings(&params, connection_is_encrypted, true)
                    .trust_server_certificate,
                Some(expected),
                "{keywords}, encrypted={connection_is_encrypted}"
            );
        }
    }

    /// Read SQLSTATE for record `rec_number` on a DBC handle by calling the
    /// driver's own `SQLGetDiagRecW` entry point. Tests use this to verify
    /// the diagnostic surface that real ODBC apps see, not just the internal
    /// `diag_records` vec.
    ///
    /// # Safety
    /// `dbc` must point to a live `DbcHandle`.
    unsafe fn diag_sqlstate(dbc: SqlHandle, rec_number: SqlSmallInt) -> String {
        let mut state_buf = [0u16; 6];
        let mut msg_buf = [0u16; 256];
        let ret = unsafe {
            sql_get_diag_rec_w(
                SQL_HANDLE_DBC,
                dbc,
                rec_number,
                state_buf.as_mut_ptr(),
                std::ptr::null_mut(),
                msg_buf.as_mut_ptr(),
                msg_buf.len() as SqlSmallInt,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(
            ret, SQL_SUCCESS,
            "SQLGetDiagRecW(rec={rec_number}) returned {ret}"
        );
        let len = state_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(state_buf.len());
        String::from_utf16(&state_buf[..len]).unwrap()
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let conn_str: Vec<u16> = cs("Server=host;UID=u;<PW>=p")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            sql_driver_connect_w(
                SQL_NULL_HANDLE,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    /// The losing call of two racing connects on one DBC, when no Driver
    /// Manager turns it away first: it fails, and the winner's connection
    /// survives (no panic under the DBC lock, which would poison it).
    #[test]
    fn connect_on_connected_dbc_fails_without_poisoning_it() {
        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let conn_str: Vec<u16> = cs("Server=host;UID=u;<PW>=p")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(h.dbc, 1) }, "HY010");
        let state = dbc.inner.lock().expect("DBC mutex must not be poisoned");
        assert_eq!(state.connection_state, ConnectionState::Connected);
    }

    #[test]
    fn unsupported_driver_completion() {
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        let conn_str: Vec<u16> = cs("Server=host;UID=u;<PW>=p")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_COMPLETE,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "HY110");
    }

    #[test]
    fn null_connection_string_returns_error() {
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;

        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                std::ptr::null(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "HY009");
    }

    #[test]
    fn device_code_method_not_implemented_returns_hyc00() {
        // ActiveDirectoryDeviceCodeFlow is recognized but not yet implemented;
        // the gate must reject it with HYC00 before any network activity. (T2
        // implements ServicePrincipal and ManagedIdentity and T3 implements
        // Interactive, so those no longer hit this gate.)
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        let conn_str: Vec<u16> = cs("Server=s;Authentication=ActiveDirectoryDeviceCodeFlow")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "HYC00");
    }

    #[test]
    fn authentication_with_trusted_connection_conflicts() {
        // Authentication and Trusted_Connection are mutually exclusive; the
        // validator must reject the combination (HY024) before connecting.
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        let conn_str: Vec<u16> = cs("Server=s;Authentication=SqlPassword;Trusted_Connection=yes")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "HY024");
    }

    #[test]
    fn missing_server_returns_error() {
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        let conn_str: Vec<u16> = cs("UID=u;<PW>=p")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "08001");
    }

    #[test]
    fn failed_connects_do_not_promote_keywords_to_reusable_attribute_overrides() {
        let h = TestHandles::with_env_dbc();
        for encrypt in ["no", "yes"] {
            let conn_str: Vec<u16> = cs(&format!("UID=u;<PW>=p;Encrypt={encrypt}"))
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let ret = unsafe {
                sql_driver_connect_w(
                    h.dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert_eq!(ret, SQL_ERROR, "attempt with Encrypt={encrypt}");

            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.connection_state, ConnectionState::Disconnected);
            assert_eq!(state.vendor_overrides, VendorConnOverrides::default());
            assert_eq!(state.effective_vendor_settings, None);
        }
    }

    #[test]
    fn explicit_string_length() {
        // Pass an explicit length instead of SQL_NTS — extra chars after length are ignored.
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        // The first 11 chars are a Server-less connection string, so validation fails.
        // But we're testing that explicit length is respected (no null terminator needed).
        let conn_str: Vec<u16> = cs("UID=u;<PW>=pGARBAGE").encode_utf16().collect();

        let ret = unsafe {
            sql_driver_connect_w(
                dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                11, // truncate before "GARBAGE"
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        // Missing server → error, but proves explicit length was used
        assert_eq!(ret, SQL_ERROR);
        assert_eq!(unsafe { diag_sqlstate(dbc, 1) }, "08001");
    }

    #[test]
    fn all_driver_completion_modes_rejected_except_noprompt() {
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc;
        let conn_str: Vec<u16> = cs("Server=h;UID=u;<PW>=p")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        for mode in [
            SQL_DRIVER_COMPLETE,
            2u16, /* PROMPT */
            3u16, /* COMPLETE_REQUIRED */
        ] {
            let ret = unsafe {
                sql_driver_connect_w(
                    dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    mode,
                )
            };
            assert_eq!(ret, SQL_ERROR, "mode {mode} should be rejected");
            assert_eq!(
                unsafe { diag_sqlstate(dbc, 1) },
                "HY110",
                "mode {mode} should post HY110"
            );
        }
    }

    #[test]
    fn apply_params_maps_tls_identity_fields() {
        let mut ctx = ClientContext::default();
        let params = ConnectionParams {
            host_name_in_certificate: Some("cn.contoso.com".to_string()),
            server_certificate: Some("/etc/ssl/server.pem".to_string()),
            ..Default::default()
        };
        apply_connection_params(&mut ctx, &params);
        assert_eq!(
            ctx.encryption_options.host_name_in_cert.as_deref(),
            Some("cn.contoso.com")
        );
        assert_eq!(
            ctx.encryption_options.server_certificate,
            Some(PathBuf::from("/etc/ssl/server.pem"))
        );
    }

    #[test]
    fn apply_params_passes_through_connect_retry_values() {
        // The parser range-validates these, so the mapping stores them verbatim.
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                connect_retry_count: Some(255),
                connect_retry_interval: Some(60),
                ..Default::default()
            },
        );
        assert_eq!(ctx.connect_retry_count, 255);
        assert_eq!(ctx.connect_retry_interval, 60);
    }

    #[test]
    fn apply_params_falls_back_unknown_ip_preference_to_ipv4first() {
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                ip_address_preference: Some("IPv7".to_string()),
                ..Default::default()
            },
        );
        assert!(matches!(
            ctx.ipaddress_preference,
            IPAddressPreference::IPv4First
        ));
    }

    #[test]
    fn apply_params_clamps_packet_size_to_tds_range() {
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                packet_size: Some(100),
                ..Default::default()
            },
        );
        assert_eq!(ctx.packet_size, 512);
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                packet_size: Some(70_000),
                ..Default::default()
            },
        );
        assert_eq!(ctx.packet_size, 32768);
    }

    #[test]
    fn apply_params_leaves_packet_size_zero_keyword_unseeded() {
        // `PacketSize=0` is msodbcsql's same "unspecified" sentinel as
        // `SQL_ATTR_PACKET_SIZE, 0` — both write the same dwOptions slot
        // verbatim with no clamp — so it must not be forced up to
        // `MIN_PACKET_SIZE` any more than the attribute path is.
        let default_packet_size = ClientContext::default().packet_size;
        let mut ctx = ClientContext::default();
        ctx.packet_size = 4096; // simulate a prior nonzero seed being left alone
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                packet_size: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(ctx.packet_size, 4096, "a zero keyword must not overwrite");

        let mut fresh_ctx = ClientContext::default();
        apply_connection_params(
            &mut fresh_ctx,
            &ConnectionParams {
                packet_size: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(fresh_ctx.packet_size, default_packet_size);
    }

    #[test]
    fn apply_params_maps_keepalive_seconds_to_millis() {
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                keep_alive: Some(30),
                keep_alive_interval: Some(5),
                ..Default::default()
            },
        );
        assert_eq!(ctx.keep_alive_in_ms, 30_000);
        assert_eq!(ctx.keep_alive_interval_in_ms, 5_000);
    }

    #[test]
    fn apply_params_maps_validated_enums() {
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                application_intent: Some("ReadOnly".to_string()),
                ip_address_preference: Some("IPv6First".to_string()),
                multi_subnet_failover: Some(true),
                server_spn: Some("MSSQLSvc/host:1433".to_string()),
                ..Default::default()
            },
        );
        assert!(matches!(
            ctx.application_intent,
            ApplicationIntent::ReadOnly
        ));
        assert!(matches!(
            ctx.ipaddress_preference,
            IPAddressPreference::IPv6First
        ));
        assert_eq!(ctx.multi_subnet_failover, Some(true));
        assert_eq!(ctx.server_spn.as_deref(), Some("MSSQLSvc/host:1433"));
    }

    #[test]
    fn apply_params_maps_app_to_application_name() {
        let mut ctx = ClientContext::default();
        apply_connection_params(
            &mut ctx,
            &ConnectionParams {
                application_name: Some("MSSQL-Python".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(ctx.application_name, "MSSQL-Python");
    }

    #[test]
    fn apply_params_leaves_unset_fields_at_defaults() {
        let mut ctx = ClientContext::default();
        let before_packet = ctx.packet_size;
        let before_retry = ctx.connect_retry_count;
        let before_app_name = ctx.application_name.clone();
        apply_connection_params(&mut ctx, &ConnectionParams::default());
        assert_eq!(ctx.packet_size, before_packet);
        assert_eq!(ctx.connect_retry_count, before_retry);
        assert_eq!(ctx.application_name, before_app_name);
        assert_eq!(ctx.encryption_options.host_name_in_cert, None);
        assert_eq!(ctx.encryption_options.server_certificate, None);
    }

    /// Drives `do_connect`'s actual `seed_and_apply_connection_params` helper
    /// (not a re-typed copy of it): a pre-connect
    /// `SQLSetConnectAttr(SQL_ATTR_PACKET_SIZE)` must reach the login
    /// request when the connection string is silent on `PacketSize=`, but a
    /// `PacketSize=` keyword must still win when both are present. Deleting
    /// the seeding line inside the helper fails this test.
    #[test]
    fn preconnect_packet_size_attr_seeds_context_but_connection_string_keyword_wins() {
        let mut ctx = ClientContext::default();
        seed_and_apply_connection_params(&mut ctx, 16384, &ConnectionParams::default());
        assert_eq!(
            ctx.packet_size, 16384,
            "a pre-connect SQL_ATTR_PACKET_SIZE must reach the login request"
        );

        let mut ctx = ClientContext::default();
        seed_and_apply_connection_params(
            &mut ctx,
            16384,
            &ConnectionParams {
                packet_size: Some(4096),
                ..Default::default()
            },
        );
        assert_eq!(
            ctx.packet_size, 4096,
            "PacketSize= in the connection string must override the pre-connect attribute"
        );
    }

    /// `SQLSetConnectAttr(SQL_ATTR_PACKET_SIZE, 0)` stores the msodbcsql
    /// "unspecified" sentinel (`set_connect_attr.rs`), which this helper must
    /// not seed verbatim: `ClientContext` rejects a zero packet size
    /// (`client_context.rs`'s `[MIN_PACKET_SIZE, MAX_PACKET_SIZE]`
    /// validation), so seeding it would turn every connect attempt on a
    /// zeroed handle into a hard failure instead of falling back to the
    /// context's own default.
    #[test]
    fn zero_state_packet_size_leaves_the_context_default_unseeded() {
        let default_packet_size = ClientContext::default().packet_size;

        let mut ctx = ClientContext::default();
        seed_and_apply_connection_params(&mut ctx, 0, &ConnectionParams::default());
        assert_eq!(
            ctx.packet_size, default_packet_size,
            "a zero SQL_ATTR_PACKET_SIZE must not override the context default"
        );

        // A `PacketSize=` keyword must still be honored even though the
        // attribute itself is the zero sentinel.
        let mut ctx = ClientContext::default();
        seed_and_apply_connection_params(
            &mut ctx,
            0,
            &ConnectionParams {
                packet_size: Some(4096),
                ..Default::default()
            },
        );
        assert_eq!(
            ctx.packet_size, 4096,
            "PacketSize= must still apply when the pre-connect attribute is the zero sentinel"
        );
    }

    /// `SQLGetConnectAttr(SQL_ATTR_PACKET_SIZE)` and `SQLGetInfo`'s
    /// `128 * packet_size` limits must both keep reporting the *requested*
    /// packet size after connecting, even though the server negotiates a
    /// different one, matching msodbcsql: its `SQLGetConnectAttr`/
    /// `SQLGetInfo` read the single `dwOptions` slot the LOGIN7 request was
    /// built from, and nothing writes the ENVCHANGE-negotiated size back
    /// into it. This mock server always negotiates down to 4096 regardless
    /// of what is requested (`mssql-mock-tds/src/protocol.rs`), so
    /// requesting a different size reliably exercises this.
    #[test]
    fn connect_keeps_reporting_the_requested_packet_size_not_the_negotiated_one() {
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::get_info::sql_get_info_w;
        use crate::api::odbc_types::{
            SQL_ATTR_PACKET_SIZE, SQL_MAX_CHAR_LITERAL_LEN, SqlInteger, SqlPointer, SqlSmallInt,
        };
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (server_addr, shutdown_tx, server_handle) = server_runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                let _ = server.run_with_shutdown(rx).await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, tx, handle)
        });

        let h = TestHandles::with_env_dbc();
        let requested_packet_size: u32 = 16384;
        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes;PacketSize={requested_packet_size}",
            server_addr.ip(),
            server_addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert!(
            matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
            "connect failed: {ret}"
        );

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let negotiated = dbc
            .inner
            .lock()
            .unwrap()
            .wire
            .client()
            .expect("connected")
            .packet_size();
        assert_eq!(
            negotiated, 4096,
            "mock server is expected to always negotiate down to 4096"
        );

        let mut reported: u32 = 0;
        let get_ret = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_PACKET_SIZE,
                &mut reported as *mut u32 as SqlPointer,
                std::mem::size_of::<u32>() as SqlInteger,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get_ret, SQL_SUCCESS);
        assert_eq!(
            reported, requested_packet_size,
            "SQLGetConnectAttr must keep reporting the requested size, not the negotiated one"
        );

        let mut max_char_literal_len: u32 = 0;
        let info_ret = unsafe {
            sql_get_info_w(
                h.dbc,
                SQL_MAX_CHAR_LITERAL_LEN,
                &mut max_char_literal_len as *mut u32 as SqlPointer,
                std::mem::size_of::<u32>() as SqlSmallInt,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(info_ret, SQL_SUCCESS);
        assert_eq!(
            max_char_literal_len,
            128 * requested_packet_size,
            "SQLGetInfo must derive the limit from the requested size too, agreeing with \
             SQLGetConnectAttr"
        );

        let _ = shutdown_tx.send(());
        let _ = server_runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    /// `SQLDisconnect` must reset `SQL_ATTR_PACKET_SIZE` (and the derived
    /// `SQLGetInfo` limits) back to the handle's pre-connect value: a
    /// connection-string `PacketSize=` must not outlive the connection it
    /// came from and leak onto the handle's next connect attempt.
    #[test]
    fn packet_size_resets_on_disconnect_to_pre_connect_value() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::odbc_types::{
            DEFAULT_PACKET_SIZE, SQL_ATTR_PACKET_SIZE, SqlInteger, SqlPointer,
        };
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (server_addr, shutdown_tx, server_handle) = server_runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                let _ = server.run_with_shutdown(rx).await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, tx, handle)
        });

        let h = TestHandles::with_env_dbc();
        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes;PacketSize=16384",
            server_addr.ip(),
            server_addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert!(
            matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
            "connect failed: {ret}"
        );

        let disconnect_ret = unsafe { sql_disconnect(h.dbc) };
        assert_eq!(disconnect_ret, SQL_SUCCESS);

        let mut reported: u32 = 0;
        let get_ret = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_PACKET_SIZE,
                &mut reported as *mut u32 as SqlPointer,
                std::mem::size_of::<u32>() as SqlInteger,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get_ret, SQL_SUCCESS);
        assert_eq!(
            reported, DEFAULT_PACKET_SIZE,
            "a keyword-derived packet size must not survive SQLDisconnect"
        );

        let _ = shutdown_tx.send(());
        let _ = server_runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    /// A connect attempt that fails after resolving its packet size (but
    /// before mssql-tds returns a client) must not leave that attempted size
    /// behind on the DBC: a subsequent connect on the same handle should
    /// still request the handle's prior value, not the failed attempt's.
    #[test]
    fn failed_connect_does_not_persist_the_attempted_packet_size() {
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::odbc_types::{
            DEFAULT_PACKET_SIZE, SQL_ATTR_PACKET_SIZE, SqlInteger, SqlPointer,
        };

        let h = TestHandles::with_env_dbc();

        // Reserve a port, then drop the listener so nothing accepts on it —
        // `create_client` fails quickly with a real connection error, well
        // past connection-string validation and packet-size resolution.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        drop(listener);

        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes;PacketSize=16384;ConnectRetryCount=0",
            addr.ip(),
            addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR, "connect to an unused port must fail");

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().connection_state,
            ConnectionState::Disconnected
        );

        let mut reported: u32 = 0;
        let get_ret = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_PACKET_SIZE,
                &mut reported as *mut u32 as SqlPointer,
                std::mem::size_of::<u32>() as SqlInteger,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get_ret, SQL_SUCCESS);
        assert_eq!(
            reported, DEFAULT_PACKET_SIZE,
            "a failed connect must not leave the attempted PacketSize= behind"
        );
    }

    /// A pre-connect `SQLSetConnectAttr(SQL_ATTR_PACKET_SIZE, 0)` — the
    /// msodbcsql "unspecified" sentinel — must survive a failed connect
    /// attempt exactly like any other stored value: unlike `packet_size`
    /// itself, `effective_packet_size` is never populated on a failed
    /// attempt, so the handle must keep reporting the zero it was
    /// explicitly given, not silently drift to `DEFAULT_PACKET_SIZE`.
    #[test]
    fn zero_packet_size_survives_a_failed_connect() {
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::odbc_types::{SQL_ATTR_PACKET_SIZE, SqlInteger, SqlPointer};
        use crate::api::set_connect_attr::sql_set_connect_attr_w;

        let h = TestHandles::with_env_dbc();
        let set_ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 0usize as SqlPointer, 0) };
        assert_eq!(set_ret, SQL_SUCCESS);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        drop(listener);

        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes;ConnectRetryCount=0",
            addr.ip(),
            addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let ret = unsafe {
            sql_driver_connect_w(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        };
        assert_eq!(ret, SQL_ERROR, "connect to an unused port must fail");

        let mut reported: u32 = 0xAAAA_AAAA;
        let get_ret = unsafe {
            sql_get_connect_attr_w(
                h.dbc,
                SQL_ATTR_PACKET_SIZE,
                &mut reported as *mut u32 as SqlPointer,
                std::mem::size_of::<u32>() as SqlInteger,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(get_ret, SQL_SUCCESS);
        assert_eq!(
            reported, 0,
            "a failed connect must not disturb the explicitly-set zero sentinel"
        );
    }

    /// The zero sentinel must round-trip through a full successful
    /// connect/disconnect/reconnect cycle: while connected,
    /// `SQL_ATTR_PACKET_SIZE` reports the resolved (non-zero) size actually
    /// used for the login, but after `SQLDisconnect` it must go back to
    /// reporting the zero the caller explicitly asked for — not
    /// `DEFAULT_PACKET_SIZE` — and a second connect must resolve the same
    /// way.
    #[test]
    fn zero_packet_size_survives_connect_disconnect_reconnect() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::odbc_types::{SQL_ATTR_PACKET_SIZE, SqlInteger, SqlPointer};
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (server_addr, shutdown_tx, server_handle) = server_runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                let _ = server.run_with_shutdown(rx).await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, tx, handle)
        });

        let h = TestHandles::with_env_dbc();
        let set_ret =
            unsafe { sql_set_connect_attr_w(h.dbc, SQL_ATTR_PACKET_SIZE, 0usize as SqlPointer, 0) };
        assert_eq!(set_ret, SQL_SUCCESS);

        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes",
            server_addr.ip(),
            server_addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        for _ in 0..2 {
            let ret = unsafe {
                sql_driver_connect_w(
                    h.dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(
                matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                "connect failed: {ret}"
            );

            let mut connected_reported: u32 = 0;
            let get_ret = unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    SQL_ATTR_PACKET_SIZE,
                    &mut connected_reported as *mut u32 as SqlPointer,
                    std::mem::size_of::<u32>() as SqlInteger,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(get_ret, SQL_SUCCESS);
            assert_ne!(
                connected_reported, 0,
                "while connected the zero sentinel must resolve to an actual size"
            );

            let disconnect_ret = unsafe { sql_disconnect(h.dbc) };
            assert_eq!(disconnect_ret, SQL_SUCCESS);

            let mut reported: u32 = 0xAAAA_AAAA;
            let get_ret = unsafe {
                sql_get_connect_attr_w(
                    h.dbc,
                    SQL_ATTR_PACKET_SIZE,
                    &mut reported as *mut u32 as SqlPointer,
                    std::mem::size_of::<u32>() as SqlInteger,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(get_ret, SQL_SUCCESS);
            assert_eq!(
                reported, 0,
                "SQLDisconnect must restore the explicitly-set zero sentinel, not \
                 DEFAULT_PACKET_SIZE"
            );
        }

        let _ = shutdown_tx.send(());
        let _ = server_runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    /// A successful connect must advance `session_generation` and clear the
    /// cached database principal.
    ///
    /// `do_connect` is the only producer of `session_generation` in the crate;
    /// everything else reads it. `publish_lookup` compares it to decide whether
    /// the session it queried is still the one on the handle, and without the
    /// bump that comparison can never fire from a real connect — leaving only
    /// the `connection_state != Connected` half of the condition, which is
    /// false in exactly the case the counter exists for: a reconnect that has
    /// already completed, so the handle is `Connected` again on a *different*
    /// session.
    ///
    /// Driven through a real connect rather than by writing the field, so the
    /// producer is pinned and not just the comparison.
    #[test]
    fn connect_advances_the_session_generation_and_clears_the_database_user() {
        use crate::api::disconnect::sql_disconnect;
        use crate::handles::dbc::{CachedDatabaseReadOnly, CachedDatabaseUserName};
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (server_addr, shutdown_tx, server_handle) = server_runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                let _ = server.run_with_shutdown(rx).await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, tx, handle)
        });

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes",
            server_addr.ip(),
            server_addr.port()
        ))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let connect = || {
            let ret = unsafe {
                sql_driver_connect_w(
                    h.dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(
                matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                "connect failed: {ret}"
            );
        };

        connect();
        let first = dbc.inner.lock().unwrap().session_generation;

        // Stand in for a lookup having cached this session's principal, and
        // replace the session underneath it.
        {
            let mut state = dbc.inner.lock().unwrap();
            state.database_user_name = Some(CachedDatabaseUserName {
                catalog: "master".to_string(),
                database_change_count: 0,
                value: "first_session_user".to_string(),
            });
            state.database_read_only = Some(Box::new(CachedDatabaseReadOnly {
                catalog: "master".to_string(),
                database_change_count: 0,
                read_only: true,
            }));
        }
        assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
        assert!(dbc.inner.lock().unwrap().database_read_only.is_none());
        dbc.inner.lock().unwrap().database_read_only = Some(Box::new(CachedDatabaseReadOnly {
            catalog: "master".to_string(),
            database_change_count: 0,
            read_only: true,
        }));
        connect();

        let state = dbc.inner.lock().unwrap();
        assert_ne!(
            state.session_generation, first,
            "a lookup in flight across this reconnect must be able to tell the sessions apart"
        );
        assert!(
            state.database_user_name.is_none(),
            "the new session's principal is unrelated to the old one's"
        );
        assert!(state.database_read_only.is_none());
        drop(state);

        let _ = shutdown_tx.send(());
        let _ = server_runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    #[test]
    fn connect_retry_getters_report_values_from_the_negotiated_session() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::get_connect_attr::sql_get_connect_attr_w;
        use crate::api::odbc_types::{
            SQL_COPT_SS_CONNECT_RETRY_COUNT, SQL_COPT_SS_CONNECT_RETRY_INTERVAL, SqlInteger,
            SqlPointer,
        };
        use mssql_mock_tds::MockTdsServer;
        use std::time::Duration;

        let runtime = tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (addr, registry, shutdown_tx, server_handle) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let registry = server.query_registry();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(server.run_with_shutdown(rx));
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, registry, tx, handle)
        });

        for recovery_acknowledged in [false, true] {
            runtime.block_on(async {
                registry
                    .lock()
                    .await
                    .set_session_recovery(recovery_acknowledged);
            });

            let h = TestHandles::with_env_dbc();
            let conn_str: Vec<u16> = cs(&format!(
                "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
                 TrustServerCertificate=yes;ConnectRetryCount=3;ConnectRetryInterval=20",
                addr.ip(),
                addr.port()
            ))
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
            let ret = unsafe {
                sql_driver_connect_w(
                    h.dbc,
                    std::ptr::null_mut(),
                    conn_str.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            };
            assert!(
                matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO),
                "connect failed with session-recovery acknowledgement \
                 {recovery_acknowledged}: {ret}"
            );

            let expected_count = if recovery_acknowledged { 3 } else { 0 };
            for (attribute, expected) in [
                (SQL_COPT_SS_CONNECT_RETRY_COUNT, expected_count),
                (SQL_COPT_SS_CONNECT_RETRY_INTERVAL, 20),
            ] {
                let mut actual: SqlSmallInt = -1;
                let mut string_length: SqlInteger = -1;
                let get_ret = unsafe {
                    sql_get_connect_attr_w(
                        h.dbc,
                        attribute,
                        &mut actual as *mut SqlSmallInt as SqlPointer,
                        std::mem::size_of::<SqlSmallInt>() as SqlInteger,
                        &mut string_length,
                    )
                };
                assert_eq!(
                    get_ret, SQL_SUCCESS,
                    "attribute {attribute}, recovery acknowledged: {recovery_acknowledged}"
                );
                assert_eq!(actual, expected);
                assert_eq!(string_length, 2);
            }

            assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
        }

        let _ = shutdown_tx.send(());
        let _ = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), server_handle).await });
    }

    fn connect_to_json_mock(h: &TestHandles, addr: std::net::SocketAddr) -> SqlReturn {
        let conn_str: Vec<u16> = cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Database=master;Encrypt=no;\
             TrustServerCertificate=yes;ConnectRetryCount=0",
            addr.ip(),
            addr.port()
        ))
        .encode_utf16()
        .collect();
        unsafe {
            crate::api::exports::SQLDriverConnectW(
                h.dbc,
                std::ptr::null_mut(),
                conn_str.as_ptr(),
                SqlSmallInt::try_from(conn_str.len()).unwrap(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            )
        }
    }

    #[test]
    fn json_feature_is_negotiated_again_on_each_odbc_connect() {
        use crate::api::disconnect::sql_disconnect;
        use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};
        use mssql_mock_tds::MockTdsServer;
        use mssql_mock_tds::protocol::FEATURE_EXT_JSON;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (addr, registry, store, shutdown, task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr();
            let registry = server.query_registry();
            let store = server.connection_store();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(server.run_with_shutdown(rx));
            (addr, registry, store, tx, task)
        });

        for odbc_version in [SQL_OV_ODBC3, SQL_OV_ODBC3_80] {
            let h = TestHandles::with_env_dbc_version(odbc_version);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let other = TestHandles::with_env_dbc_version(odbc_version);
            let other_dbc = unsafe { handle_from_raw::<DbcHandle>(other.dbc) };
            runtime.block_on(async { registry.lock().await.set_json_ack(Some(vec![1])) });
            let ret = connect_to_json_mock(&other, addr);
            assert!(matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{ret}");
            for (ack, expected) in [
                (Some(vec![1]), Some(1)),
                (None, None),
                (Some(vec![1]), Some(1)),
                (Some(vec![0]), None),
            ] {
                runtime.block_on(async { registry.lock().await.set_json_ack(ack) });
                let ret = connect_to_json_mock(&h, addr);
                assert!(matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{ret}");
                assert_eq!(
                    dbc.inner
                        .lock()
                        .unwrap()
                        .wire
                        .client()
                        .unwrap()
                        .negotiated_json_version(),
                    expected
                );
                runtime.block_on(async {
                    let store = store.lock().await;
                    let login = store.all().values().last().unwrap();
                    assert_eq!(
                        login
                            .requested_feature_ids
                            .iter()
                            .filter(|id| **id == FEATURE_EXT_JSON)
                            .count(),
                        1
                    );
                });
                assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
                assert!(dbc.inner.lock().unwrap().wire.client().is_none());
                assert_eq!(
                    other_dbc
                        .inner
                        .lock()
                        .unwrap()
                        .wire
                        .client()
                        .unwrap()
                        .negotiated_json_version(),
                    Some(1),
                    "another connection's login must not change this session"
                );
            }
            assert_eq!(unsafe { sql_disconnect(other.dbc) }, SQL_SUCCESS);
        }
        shutdown.send(()).unwrap();
        runtime.block_on(task).unwrap().unwrap();
    }

    #[test]
    fn malformed_json_ack_fails_odbc_login_without_poisoning_reconnect() {
        use crate::api::disconnect::sql_disconnect;
        use mssql_mock_tds::MockTdsServer;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (addr, registry, shutdown, task) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr();
            let registry = server.query_registry();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(server.run_with_shutdown(rx));
            (addr, registry, tx, task)
        });
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for payload in [vec![], vec![2], vec![0x80], vec![255], vec![1, 0]] {
            runtime.block_on(async { registry.lock().await.set_json_ack(Some(payload)) });
            assert_eq!(connect_to_json_mock(&h, addr), SQL_ERROR);
            {
                let state = dbc.inner.lock().unwrap();
                assert_eq!(state.connection_state, ConnectionState::Disconnected);
                assert!(state.wire.client().is_none());
                let diag = state.diag_records.last().unwrap();
                assert_eq!(diag.sql_state, SQLSTATE_08001);
                assert!(diag.message.contains("JSON"), "{}", diag.message);
            }
            runtime.block_on(async { registry.lock().await.set_json_ack(Some(vec![1])) });
            let ret = connect_to_json_mock(&h, addr);
            assert!(matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{ret}");
            assert_eq!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .wire
                    .client()
                    .unwrap()
                    .negotiated_json_version(),
                Some(1)
            );
            assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
        }
        shutdown.send(()).unwrap();
        runtime.block_on(task).unwrap().unwrap();
    }

    #[test]
    fn json_feature_uses_the_redirect_targets_acknowledgement() {
        use crate::api::disconnect::sql_disconnect;
        use mssql_mock_tds::{MockTdsServer, RedirectionConfig};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        for enhanced in [false, true] {
            let (addr, registry, shutdowns, tasks) = runtime.block_on(async {
                let target = MockTdsServer::new("127.0.0.1:0").await.unwrap();
                let target_addr = target.local_addr();
                let registry = target.query_registry();
                let redirection = if enhanced {
                    RedirectionConfig::enhanced("127.0.0.1", target_addr.port(), "master")
                } else {
                    RedirectionConfig::new("127.0.0.1", target_addr.port())
                };
                let gateway =
                    MockTdsServer::new_with_redirection_config("127.0.0.1:0", redirection)
                        .await
                        .unwrap();
                let addr = gateway.local_addr();
                let (target_tx, target_rx) = tokio::sync::oneshot::channel();
                let (gateway_tx, gateway_rx) = tokio::sync::oneshot::channel();
                let tasks = [
                    tokio::spawn(target.run_with_shutdown(target_rx)),
                    tokio::spawn(gateway.run_with_shutdown(gateway_rx)),
                ];
                (addr, registry, [target_tx, gateway_tx], tasks)
            });
            let h = TestHandles::with_env_dbc();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            for (ack, expected) in [
                (Some(vec![1]), Some(1)),
                (None, None),
                (Some(vec![0]), None),
            ] {
                runtime.block_on(async { registry.lock().await.set_json_ack(ack) });
                let ret = connect_to_json_mock(&h, addr);
                assert!(matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{ret}");
                assert_eq!(
                    dbc.inner
                        .lock()
                        .unwrap()
                        .wire
                        .client()
                        .unwrap()
                        .negotiated_json_version(),
                    expected
                );
                assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
            }
            for payload in [vec![], vec![2], vec![0x80], vec![1, 1]] {
                runtime.block_on(async { registry.lock().await.set_json_ack(Some(payload)) });
                assert_eq!(connect_to_json_mock(&h, addr), SQL_ERROR);
                {
                    let state = dbc.inner.lock().unwrap();
                    assert_eq!(state.connection_state, ConnectionState::Disconnected);
                    assert!(state.wire.client().is_none());
                    let diag = state.diag_records.last().unwrap();
                    assert_eq!(diag.sql_state, SQLSTATE_08001);
                    assert!(diag.message.contains("JSON"), "{}", diag.message);
                }
                runtime.block_on(async { registry.lock().await.set_json_ack(Some(vec![1])) });
                let ret = connect_to_json_mock(&h, addr);
                assert!(matches!(ret, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{ret}");
                assert_eq!(
                    dbc.inner
                        .lock()
                        .unwrap()
                        .wire
                        .client()
                        .unwrap()
                        .negotiated_json_version(),
                    Some(1)
                );
                assert_eq!(unsafe { sql_disconnect(h.dbc) }, SQL_SUCCESS);
            }
            for shutdown in shutdowns {
                shutdown.send(()).unwrap();
            }
            for task in tasks {
                runtime.block_on(task).unwrap().unwrap();
            }
        }
    }
}
