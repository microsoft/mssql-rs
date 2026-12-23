// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! C ABI for native sqlcmd.
//!
//! Text crosses the boundary as UTF-16 with an explicit length, which is how
//! native sqlcmd holds its strings on every platform (it builds with
//! `-fshort-wchar` off Windows). Nothing needs a terminating NUL, and a value
//! may contain embedded NULs.
//!
//! The document is an opaque handle owned by the caller between
//! [`mssql_sqlcmd_json_new`] and [`mssql_sqlcmd_json_free`]. A handle is not
//! thread-safe: calls on one handle, including the final free, must not run
//! concurrently (native sqlcmd makes them all from one thread). Different
//! handles are independent. [`mssql_sqlcmd_json_write`] passes the rendered
//! document to a callback in pieces; [`mssql_sqlcmd_json_render`] returns it
//! whole, as a separate allocation released with
//! [`mssql_sqlcmd_free_text`]. Every function that can fail returns an
//! [`MSSQL_SQLCMD_OK`]-style status rather than unwinding: a panic is caught at
//! the boundary and reported as [`MSSQL_SQLCMD_INTERNAL_ERROR`]. The host
//! process's panic hook still runs first, so the panic message goes to stderr;
//! stdout is never written to.
//!
//! The document times the run itself: [`mssql_sqlcmd_json_new`] starts the
//! clock, so native sqlcmd creates it at startup, before it connects.
//!
//! The header for C and C++ callers is `include/mssql_sqlcmd.h`.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[cfg(target_pointer_width = "64")]
use crate::diagnostics::SettingOrigin;
#[cfg(target_pointer_width = "64")]
use crate::diagnostics::{
    self, ApplicationIntent, Authentication, Depth, Dsn, DsnStatus, Encrypt, IpAddressPreference,
    Request, SettingSources,
};
use crate::formatter::contract::ErrorCategory;
use crate::formatter::json::{Column, Connection, JsonDocument, Message, RunEnd};
use crate::i18n;
use crate::server_info::RawServerInfo;
use crate::telemetry::{self, FlushOutcome};

/// The call succeeded.
pub const MSSQL_SQLCMD_OK: i32 = 0;
/// A required pointer was null.
pub const MSSQL_SQLCMD_NULL_ARGUMENT: i32 = 1;
/// The call does not fit the document's state, e.g. a row before any result
/// set, a result set started while another is open, or a row whose value count
/// differs from the column count.
pub const MSSQL_SQLCMD_INVALID_STATE: i32 = 2;
/// A Rust panic was caught at the boundary.
pub const MSSQL_SQLCMD_INTERNAL_ERROR: i32 = 3;
/// An argument is out of its range, e.g. an unknown `MSSQL_SQLCMD_RUN_*` value.
pub const MSSQL_SQLCMD_INVALID_ARGUMENT: i32 = 4;
/// This build does not have the feature: diagnostics in a 32-bit build.
pub const MSSQL_SQLCMD_UNSUPPORTED: i32 = 5;
/// Telemetry flush did not complete before its bounded timeout.
pub const MSSQL_SQLCMD_TELEMETRY_TIMEOUT: i32 = 6;
/// The callback given to [`mssql_sqlcmd_json_write`] could not write a piece.
pub const MSSQL_SQLCMD_WRITE_FAILED: i32 = 7;

/// [`mssql_sqlcmd_json_render`]'s `end`: sqlcmd ran to its end, and the exit
/// code and the errors recorded say whether the work succeeded.
pub const MSSQL_SQLCMD_RUN_FINISHED: i32 = 0;
/// The run was canceled, e.g. with Ctrl+C.
pub const MSSQL_SQLCMD_RUN_CANCELED: i32 = 1;
/// The command line was rejected; nothing ran.
pub const MSSQL_SQLCMD_RUN_INVALID_INVOCATION: i32 = 2;

/// [`MssqlSqlcmdMessage::category`]: the library derives it from the rest.
pub const MSSQL_SQLCMD_CATEGORY_DERIVE: i32 = 0;
/// The server could not be reached, or the connection was lost.
pub const MSSQL_SQLCMD_CATEGORY_CONNECTION: i32 = 1;
/// The server refused the login.
pub const MSSQL_SQLCMD_CATEGORY_AUTHENTICATION: i32 = 2;
/// A statement failed.
pub const MSSQL_SQLCMD_CATEGORY_QUERY: i32 = 3;
/// The operation was canceled.
pub const MSSQL_SQLCMD_CATEGORY_CANCELLATION: i32 = 4;
/// A time limit ran out.
pub const MSSQL_SQLCMD_CATEGORY_TIMEOUT: i32 = 5;
/// The command or option is not supported with `--format json`.
pub const MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION: i32 = 6;

/// [`mssql_sqlcmd_telemetry_record_usage`]'s `command`: not a command measured by name.
pub const MSSQL_SQLCMD_COMMAND_NONE: i32 = 0;
/// `sqlcmd diagnose`.
pub const MSSQL_SQLCMD_COMMAND_DIAGNOSE: i32 = 1;
/// [`mssql_sqlcmd_telemetry_record_usage`]'s `format`: `--format` was not given.
pub const MSSQL_SQLCMD_FORMAT_ABSENT: i32 = 0;
/// `--format json`.
pub const MSSQL_SQLCMD_FORMAT_JSON: i32 = 1;
/// `--format` with a value that is not supported.
pub const MSSQL_SQLCMD_FORMAT_UNRECOGNIZED: i32 = 2;
/// `--format` with no value.
pub const MSSQL_SQLCMD_FORMAT_MISSING: i32 = 3;

/// The crate version, NUL-terminated: the release of the library a caller
/// linked. Test packages (`-dev`, `-nightly`) built from the same crate version
/// report the same value; the package version itself identifies those builds.
static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");

/// Returns the library's crate version as a NUL-terminated UTF-8 string, e.g.
/// `0.1.0`. The string is static: the caller must not free it.
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_version() -> *const std::ffi::c_char {
    VERSION.as_ptr().cast()
}

/// Sets the locale used by Rust-generated human text: the diagnose reports'
/// prose, text and JSON. The JSON report's keys and the values tools match on
/// (ids, names, codes, statuses) are the same in every locale.
///
/// Native sqlcmd calls this once at startup with the language it resolved for
/// SQLCMD.rll. On Windows that may be an LCID as decimal text, for example
/// `1031`. If this is never called, the library resolves the locale from the
/// environment and, on Windows, the user default UI language.
/// The reports are translated into the 10 languages sqlcmd's Windows
/// installer ships SQLCMD.rll in (German, Spanish, French, Italian, Japanese,
/// Korean, Brazilian Portuguese, Russian, Simplified and Traditional Chinese).
/// Any other language, such as `1030` for Danish, is not recognized: it
/// selects English, as sqlcmd is English there, and returns
/// [`MSSQL_SQLCMD_INVALID_ARGUMENT`].
/// A null pointer with zero length resets the locale to the English fallback
/// and returns [`MSSQL_SQLCMD_INVALID_ARGUMENT`] because an empty locale is not
/// recognized. A null pointer with a nonzero length returns
/// [`MSSQL_SQLCMD_NULL_ARGUMENT`] and leaves the locale unchanged.
///
/// # Safety
/// A non-null `locale.data` must point to `locale.len` readable `u16` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_set_locale(locale: MssqlSqlcmdText) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if locale.data.is_null() {
            if locale.len != 0 {
                return MSSQL_SQLCMD_NULL_ARGUMENT;
            }
            i18n::set_locale("");
            return MSSQL_SQLCMD_INVALID_ARGUMENT;
        }
        // SAFETY: forwarded from the caller's guarantees. `read_text` fails
        // only for a null pointer, which is handled above.
        let locale = unsafe { read_text(locale) }.unwrap_or_default();
        if i18n::set_locale(&locale) {
            MSSQL_SQLCMD_OK
        } else {
            MSSQL_SQLCMD_INVALID_ARGUMENT
        }
    }))
    .unwrap_or(MSSQL_SQLCMD_INTERNAL_ERROR)
}

/// Records what this sqlcmd run is, for its one usage event.
///
/// `command` is `MSSQL_SQLCMD_COMMAND_*` and `format` is
/// `MSSQL_SQLCMD_FORMAT_*`; an unknown value is the "not given" case. The
/// version is included only when it is a bounded version-like value. Does
/// nothing unless telemetry is enabled. On Windows, a first run (no device ID
/// yet) can wait up to 500 ms here while another first run creates it. Best
/// effort: a panic is caught and never crosses the ABI.
///
/// # Safety
/// `sqlcmd_version` must satisfy [`read_text`]'s pointer and length requirements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_telemetry_record_usage(
    sqlcmd_version: MssqlSqlcmdText,
    command: i32,
    format: i32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let version = if sqlcmd_version.len <= telemetry::MAX_VERSION_LEN {
            // SAFETY: forwarded from the caller's guarantees.
            unsafe { read_text(sqlcmd_version) }
        } else {
            None
        };
        telemetry::record_usage(telemetry::Invocation {
            version: version.as_deref(),
            command: telemetry::Command::from_abi(command),
            format: telemetry::FormatUse::from_abi(format),
        });
    }));
}

/// Whether this run reports telemetry. Native sqlcmd reads the server
/// properties only when this is nonzero.
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_telemetry_enabled() -> i32 {
    catch_unwind(AssertUnwindSafe(|| i32::from(telemetry::enabled()))).unwrap_or(0)
}

/// The SQL that reads the server properties: one `SELECT` of four columns, in
/// the order of [`MssqlSqlcmdServerInfo`]'s fields. A static, NUL-terminated
/// UTF-8 string with no statement terminator, which the caller must not free.
/// Native sqlcmd sends it in a batch it already sends, ahead of a `SET`
/// statement in that batch and separated from it by a newline or `;`: the `SET`
/// resets `@@ROWCOUNT` to 0, so no round trip is added and the session's
/// `@@ROWCOUNT` is what it would be without telemetry. It is
/// [`crate::server_info::QUERY`], the one definition the diagnose path's
/// columns come from too.
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_telemetry_server_info_query() -> *const std::ffi::c_char {
    crate::server_info::QUERY.as_ptr()
}

/// The row [`mssql_sqlcmd_telemetry_server_info_query`] returns, as native sqlcmd
/// read it. A `NULL` column is a null `data` with zero length. Every text is at
/// most 128 UTF-16 code units.
#[repr(C)]
pub struct MssqlSqlcmdServerInfo {
    /// `EngineEdition`, or a negative value when the row was not read.
    pub engine_edition: i32,
    pub product_version: MssqlSqlcmdText,
    pub os: MssqlSqlcmdText,
    pub arch: MssqlSqlcmdText,
}

/// Records the server properties of the first successful connection, which
/// completes the usage event and starts sending it.
///
/// # Safety
/// `info` must point to a valid [`MssqlSqlcmdServerInfo`] whose texts satisfy
/// [`read_text`]'s pointer and length requirements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_telemetry_record_connection(
    info: *const MssqlSqlcmdServerInfo,
) -> i32 {
    if info.is_null() {
        return MSSQL_SQLCMD_NULL_ARGUMENT;
    }
    // SAFETY: non-null, and valid per the caller's guarantee.
    let info = unsafe { &*info };
    let read = |text: MssqlSqlcmdText| {
        if text.len <= crate::server_info::MAX_TEXT_UNITS {
            // SAFETY: forwarded from the caller's guarantees.
            unsafe { read_text(text) }
        } else {
            None
        }
    };
    match catch_unwind(AssertUnwindSafe(|| {
        telemetry::record_server_info(&RawServerInfo {
            engine_edition: info.engine_edition,
            product_version: read(info.product_version),
            os: read(info.os),
            arch: read(info.arch),
        });
    })) {
        Ok(()) => MSSQL_SQLCMD_OK,
        Err(_) => MSSQL_SQLCMD_INTERNAL_ERROR,
    }
}

/// Flushes and shuts down telemetry within `timeout_ms`, capped at half a second.
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_telemetry_shutdown(timeout_ms: u32) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| {
        telemetry::shutdown(std::time::Duration::from_millis(u64::from(timeout_ms)))
    })) {
        Ok(FlushOutcome::Completed) => MSSQL_SQLCMD_OK,
        Ok(FlushOutcome::TimedOut) => MSSQL_SQLCMD_TELEMETRY_TIMEOUT,
        Ok(FlushOutcome::Failed) | Err(_) => MSSQL_SQLCMD_INTERNAL_ERROR,
    }
}

/// A UTF-16 string with an explicit length. It need not be NUL-terminated and
/// may contain embedded NULs. `data` may be null only where a value is
/// optional, in which case the value is absent (SQL `NULL` for a row value);
/// `len` is then ignored. An empty optional text is absent too, except a row
/// value, which is then the empty string. Invalid UTF-16 is replaced with
/// U+FFFD rather than rejected.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdText {
    pub data: *const u16,
    /// The length in UTF-16 code units, not bytes.
    pub len: usize,
}

/// A result-set column, as the driver describes it. Everything but the name
/// is optional: a negative number or a null or empty type name means the
/// driver did not expose it, and the field is left out of the document.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdColumn {
    /// The column name; null or empty for an unnamed column (JSON `null`).
    pub name: MssqlSqlcmdText,
    /// The type name exactly as the driver reports it, e.g. `nvarchar` or
    /// `int identity`.
    pub driver_type: MssqlSqlcmdText,
    /// Size in characters (character types) or bytes (binary types).
    pub size: i64,
    pub precision: i32,
    pub scale: i32,
    /// 0 not nullable, 1 nullable, anything else unknown.
    pub nullable: i32,
}
/// The `connection` object of the document. A null or empty `server` or
/// `authentication` is unknown (JSON `null`); an unknown `database`, `user` or
/// `encrypt_mode` is left out.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdConnection {
    pub server: MssqlSqlcmdText,
    pub database: MssqlSqlcmdText,
    pub authentication: MssqlSqlcmdText,
    /// 1 when the connection is encrypted, 0 when it is not, and any other
    /// value (e.g. -1) when that is not known: it is then left out.
    pub encrypt: i32,
    /// The encryption mode asked for: `mandatory`, `optional` or `strict`.
    pub encrypt_mode: MssqlSqlcmdText,
    /// 1 when the server's certificate is trusted without validation, 0 when
    /// it is validated, and any other value when that does not apply (no
    /// connection was asked for): it is then left out.
    pub trust_server_certificate: i32,
    /// The login name of a SQL login; null or empty for any other login.
    pub user: MssqlSqlcmdText,
}

/// A message or error, with what the console shows for it. Every text but
/// `text` is optional (null or empty when absent).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdMessage {
    /// Non-zero for an error, zero for an informational message.
    pub is_error: i32,
    /// The error number (`Msg`), 0 when there is none.
    pub number: i32,
    /// The severity (`Level`).
    pub severity: i32,
    pub state: i32,
    /// The line the server reported, or 0 or less for none.
    pub line: i32,
    /// The server that sent it.
    pub server: MssqlSqlcmdText,
    /// The stored procedure it came from.
    pub procedure: MssqlSqlcmdText,
    /// Who reported it when it was not the server: the driver, or `Sqlcmd`.
    pub source: MssqlSqlcmdText,
    /// The ODBC SQLSTATE.
    pub sql_state: MssqlSqlcmdText,
    /// The message text; must have non-null data.
    pub text: MssqlSqlcmdText,
    /// A `MSSQL_SQLCMD_CATEGORY_*` value for an error whose class the caller
    /// knows; 0 leaves it to the library, which derives it from the number,
    /// the SQLSTATE and where the run is. Any other value is
    /// [`MSSQL_SQLCMD_INVALID_ARGUMENT`], and nothing is recorded.
    pub category: i32,
}

/// Opaque JSON document handle.
pub struct MssqlSqlcmdJsonDocument(JsonDocument);

/// Reads `text`, or `None` when its pointer is null.
///
/// # Safety
/// A non-null `text.data` must point to `text.len` readable `u16` values.
unsafe fn read_text(text: MssqlSqlcmdText) -> Option<String> {
    if text.data.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `len` readable values behind a non-null pointer.
    let units = unsafe { std::slice::from_raw_parts(text.data, text.len) };
    Some(String::from_utf16_lossy(units))
}

/// Reads an optional text, where both a null pointer and an empty text mean
/// "absent".
///
/// # Safety
/// As for [`read_text`].
unsafe fn read_optional_text(text: MssqlSqlcmdText) -> Option<String> {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe { read_text(text) }.filter(|text| !text.is_empty())
}

fn source_value_valid(source: i32) -> bool {
    matches!(
        source,
        MSSQL_SQLCMD_SOURCE_UNKNOWN
            | MSSQL_SQLCMD_SOURCE_COMMAND_LINE
            | MSSQL_SQLCMD_SOURCE_ENVIRONMENT
            | MSSQL_SQLCMD_SOURCE_DEFAULT
            | MSSQL_SQLCMD_SOURCE_DSN
    )
}

#[cfg(target_pointer_width = "64")]
/// Converts the C source fields for one setting into a reportable origin.
/// `source_name` names the environment variable or the data source; a
/// data source without one is `dsn`, the one `-D` gave.
///
/// # Safety
/// `source_name`, when non-null, must satisfy [`read_optional_text`]'s
/// pointer and length requirements.
unsafe fn setting_origin(
    source: i32,
    command_name: &str,
    source_name: MssqlSqlcmdText,
    fallback_environment_name: Option<&str>,
    dsn: Option<&str>,
) -> Option<SettingOrigin> {
    match source {
        MSSQL_SQLCMD_SOURCE_COMMAND_LINE => Some(SettingOrigin::command_line(command_name)),
        MSSQL_SQLCMD_SOURCE_ENVIRONMENT => {
            // SAFETY: forwarded from the diagnostics request's text guarantees.
            let name = unsafe { read_optional_text(source_name) }
                .or_else(|| fallback_environment_name.map(ToString::to_string))
                .unwrap_or_default();
            Some(SettingOrigin::environment(name))
        }
        MSSQL_SQLCMD_SOURCE_DSN => {
            // SAFETY: forwarded from the diagnostics request's text guarantees.
            let name = unsafe { read_optional_text(source_name) }
                .or_else(|| dsn.map(ToString::to_string))
                .unwrap_or_default();
            Some(SettingOrigin::dsn(name))
        }
        MSSQL_SQLCMD_SOURCE_DEFAULT => Some(SettingOrigin::default_source()),
        _ => None,
    }
}

/// Reads an array of `count` values with `read`; `None` when `items` is null
/// and `count` is not 0.
///
/// # Safety
/// `items` must point to `count` readable values, each satisfying `read`'s
/// requirements. It may be null only when `count` is 0.
unsafe fn read_array<T: Copy, R>(
    items: *const T,
    count: usize,
    read: impl FnMut(T) -> R,
) -> Option<Vec<R>> {
    if count == 0 {
        return Some(Vec::new());
    }
    if items.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `count` readable values.
    let items = unsafe { std::slice::from_raw_parts(items, count) };
    Some(items.iter().copied().map(read).collect())
}

/// The boundary every document call goes through. A null handle is reported
/// before `body` reads any other input (render alone first clears its outputs;
/// see [`mssql_sqlcmd_json_render`]); `body` reads the inputs and applies
/// the call, returning `Err(status)` to report a failure. A panic anywhere in
/// `body` is caught and reported as [`MSSQL_SQLCMD_INTERNAL_ERROR`] rather
/// than unwinding into the native caller.
///
/// # Safety
/// `document` must be null or a live handle from [`mssql_sqlcmd_json_new`]
/// that no other call is using concurrently: the body gets exclusive access.
unsafe fn with_document(
    document: *mut MssqlSqlcmdJsonDocument,
    body: impl FnOnce(&mut JsonDocument) -> Result<(), i32>,
) -> i32 {
    if document.is_null() {
        return MSSQL_SQLCMD_NULL_ARGUMENT;
    }
    // SAFETY: a non-null handle is live and not aliased, per the caller.
    let document = unsafe { &mut (*document).0 };
    match catch_unwind(AssertUnwindSafe(|| body(document))) {
        Ok(Ok(())) => MSSQL_SQLCMD_OK,
        Ok(Err(status)) => status,
        Err(_) => MSSQL_SQLCMD_INTERNAL_ERROR,
    }
}

/// Creates an empty document and starts its clock. Returns null only if a
/// panic was caught.
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_json_new() -> *mut MssqlSqlcmdJsonDocument {
    catch_unwind(|| Box::into_raw(Box::new(MssqlSqlcmdJsonDocument(JsonDocument::new()))))
        .unwrap_or(std::ptr::null_mut())
}

/// Releases a document. A null handle is ignored. Nothing unwinds across the
/// boundary: a panic while dropping is caught and the handle is gone either way.
///
/// # Safety
/// `document` must be null or a handle from [`mssql_sqlcmd_json_new`] that has
/// not been freed and that no other call is using concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_free(document: *mut MssqlSqlcmdJsonDocument) {
    if !document.is_null() {
        // SAFETY: the handle came from `Box::into_raw` and is freed once.
        let document = unsafe { Box::from_raw(document) };
        let _ = catch_unwind(AssertUnwindSafe(|| drop(document)));
    }
}

/// Notes that sqlcmd started connecting.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_connecting(
    document: *mut MssqlSqlcmdJsonDocument,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document.connecting();
            Ok(())
        })
    }
}

/// Notes that sqlcmd connected, with the version the server reported (null or
/// empty when unknown). The time since [`mssql_sqlcmd_json_connecting`]
/// becomes `connectMs`.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `server_version` follows
/// [`MssqlSqlcmdText`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_connected(
    document: *mut MssqlSqlcmdJsonDocument,
    server_version: MssqlSqlcmdText,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document.connected(read_optional_text(server_version));
            Ok(())
        })
    }
}

/// Starts a batch sent to the server. `text` is the batch as sent, or null or
/// empty to leave it out. A batch still running is ended first, and a result
/// set still open is closed without a count, so the new batch's rows cannot
/// land in it. That close is not reported here; a following
/// [`mssql_sqlcmd_json_add_row`] or [`mssql_sqlcmd_json_end_result_set`]
/// returns [`MSSQL_SQLCMD_INVALID_STATE`].
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `text` follows
/// [`MssqlSqlcmdText`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_begin_batch(
    document: *mut MssqlSqlcmdJsonDocument,
    text: MssqlSqlcmdText,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document.begin_batch(read_optional_text(text));
            Ok(())
        })
    }
}

/// Ends the running batch, recording its duration. Does nothing when no batch
/// is running.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_end_batch(
    document: *mut MssqlSqlcmdJsonDocument,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document.end_batch();
            Ok(())
        })
    }
}

/// Attaches sqlcmd's `-p` values to the most recently started batch.
/// A zero packet size means the driver did not expose it.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_set_batch_statistics(
    document: *mut MssqlSqlcmdJsonDocument,
    packet_size: u32,
    transactions: u32,
    total_ms: u64,
    average_ms: f64,
    per_second: f64,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document
                .set_batch_statistics(crate::formatter::json::BatchStatistics {
                    packet_size: (packet_size != 0).then_some(packet_size),
                    transactions,
                    total_ms,
                    average_ms,
                    per_second,
                })
                .map_err(|_| MSSQL_SQLCMD_INVALID_STATE)
        })
    }
}

/// Starts a result set with `column_count` columns. The previous result set must
/// have been ended: starting one while another is open is
/// [`MSSQL_SQLCMD_INVALID_STATE`], and closes the open one without a count, so
/// no later row can land in it.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `columns` must point to
/// `column_count` columns whose texts follow [`MssqlSqlcmdText`]. It may be null
/// when `column_count` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_begin_result_set(
    document: *mut MssqlSqlcmdJsonDocument,
    columns: *const MssqlSqlcmdColumn,
    column_count: usize,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            let columns = read_array(columns, column_count, |column: MssqlSqlcmdColumn| Column {
                name: read_optional_text(column.name),
                driver_type: read_optional_text(column.driver_type),
                size: (column.size >= 0).then_some(column.size),
                precision: (column.precision >= 0).then_some(column.precision),
                scale: (column.scale >= 0).then_some(column.scale),
                nullable: match column.nullable {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                },
            })
            .ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?;
            document
                .begin_result_set(columns)
                .map_err(|_| MSSQL_SQLCMD_INVALID_STATE)
        })
    }
}

/// Adds a row to the current result set. A value whose `data` is null is SQL
/// `NULL`.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `values` must point to
/// `value_count` texts. It may be null when `value_count` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_add_row(
    document: *mut MssqlSqlcmdJsonDocument,
    values: *const MssqlSqlcmdText,
    value_count: usize,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            let values = read_array(values, value_count, |value| read_text(value))
                .ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?;
            document
                .add_row(values)
                .map_err(|_| MSSQL_SQLCMD_INVALID_STATE)
        })
    }
}

/// Ends the current result set with the "(n rows affected)" sqlcmd reports
/// for it, when `has_count` is non-zero, or with none (`SET NOCOUNT ON`).
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_end_result_set(
    document: *mut MssqlSqlcmdJsonDocument,
    has_count: i32,
    count: i64,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document
                .end_result_set((has_count != 0).then_some(count))
                .map_err(|_| MSSQL_SQLCMD_INVALID_STATE)
        })
    }
}

/// Records the "(n rows affected)" of a statement that returned no result set.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_add_rows_affected(
    document: *mut MssqlSqlcmdJsonDocument,
    count: i64,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            document.add_rows_affected(count);
            Ok(())
        })
    }
}

/// Records a message or error.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `message` must point to a
/// readable [`MssqlSqlcmdMessage`] whose texts follow [`MssqlSqlcmdText`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_add_message(
    document: *mut MssqlSqlcmdJsonDocument,
    message: *const MssqlSqlcmdMessage,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            if message.is_null() {
                return Err(MSSQL_SQLCMD_NULL_ARGUMENT);
            }
            let message = *message;
            document.add_message(Message {
                is_error: message.is_error != 0,
                number: message.number,
                severity: message.severity,
                state: message.state,
                server: read_optional_text(message.server),
                procedure: read_optional_text(message.procedure),
                line: (message.line > 0).then_some(message.line),
                source: read_optional_text(message.source),
                sql_state: read_optional_text(message.sql_state),
                category: category_from(message.category).ok_or(MSSQL_SQLCMD_INVALID_ARGUMENT)?,
                text: read_text(message.text).ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?,
            });
            Ok(())
        })
    }
}

/// Records the server names `sqlcmd -L` (or `-Lc`) discovered as one
/// `serverList` entry, in the order given, duplicates included. `count` may be
/// 0, with `servers` null or not, for a discovery that found nothing: the list
/// is then present and empty. A failed discovery adds no list; its errors go
/// through [`mssql_sqlcmd_json_add_message`]. The entry implies no connection.
///
/// A server is a name, not a value that can be absent: unlike a row value, an
/// element whose `data` is null is [`MSSQL_SQLCMD_NULL_ARGUMENT`], and nothing is
/// recorded. An element that is empty, with non-null data, is the empty string.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `servers` must point to
/// `count` texts. It may be null when `count` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_add_server_list(
    document: *mut MssqlSqlcmdJsonDocument,
    servers: *const MssqlSqlcmdText,
    count: usize,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            let servers = read_array(servers, count, |server| read_text(server))
                .ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?
                .into_iter()
                .collect::<Option<Vec<String>>>()
                .ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?;
            document.add_server_list(servers);
            Ok(())
        })
    }
}

/// A tri-state flag from the C side: 1 is true, 0 is false, anything else
/// (e.g. -1) is unknown.
fn flag_from(value: i32) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// The category for a `MSSQL_SQLCMD_CATEGORY_*` value: `Some(None)` for
/// `MSSQL_SQLCMD_CATEGORY_DERIVE`, which leaves the library to derive it, and
/// `None` for a value that is none of them.
fn category_from(value: i32) -> Option<Option<ErrorCategory>> {
    match value {
        MSSQL_SQLCMD_CATEGORY_DERIVE => Some(None),
        MSSQL_SQLCMD_CATEGORY_CONNECTION => Some(Some(ErrorCategory::Connection)),
        MSSQL_SQLCMD_CATEGORY_AUTHENTICATION => Some(Some(ErrorCategory::Authentication)),
        MSSQL_SQLCMD_CATEGORY_QUERY => Some(Some(ErrorCategory::Query)),
        MSSQL_SQLCMD_CATEGORY_CANCELLATION => Some(Some(ErrorCategory::Cancellation)),
        MSSQL_SQLCMD_CATEGORY_TIMEOUT => Some(Some(ErrorCategory::Timeout)),
        MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION => {
            Some(Some(ErrorCategory::UnsupportedOperation))
        }
        _ => None,
    }
}

/// The run end for a `MSSQL_SQLCMD_RUN_*` value; `None` for an unknown value.
fn run_end_from(value: i32) -> Option<RunEnd> {
    match value {
        MSSQL_SQLCMD_RUN_FINISHED => Some(RunEnd::Finished),
        MSSQL_SQLCMD_RUN_CANCELED => Some(RunEnd::Canceled),
        MSSQL_SQLCMD_RUN_INVALID_INVOCATION => Some(RunEnd::InvalidInvocation),
        _ => None,
    }
}

/// Renders the document as UTF-16 into a new allocation, stored in `*out` with
/// its length in UTF-16 code units (not bytes) in `*out_len`. Release it with
/// [`mssql_sqlcmd_free_text`], passing that same length back. The
/// document itself is unchanged and still has to be freed. On any failure
/// `*out` is null and `*out_len` is 0, so nothing stale can be freed.
///
/// Unlike the other calls, `out` and `out_len` are cleared first, each one that
/// is non-null, before the handle is checked: that is what keeps a failure from
/// leaving them stale, a null handle or the other output being null included.
///
/// `end` is a `MSSQL_SQLCMD_RUN_*` value: whether the run was canceled or its
/// command line rejected; otherwise the exit code and the errors recorded
/// decide the outcome.
///
/// # Safety
/// `document` as for [`mssql_sqlcmd_json_free`]; `version` must have non-null
/// data; the texts in `connection` follow [`MssqlSqlcmdText`]; `out` and
/// `out_len` must be valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_render(
    document: *mut MssqlSqlcmdJsonDocument,
    version: MssqlSqlcmdText,
    connection: MssqlSqlcmdConnection,
    exit_code: i32,
    end: i32,
    out: *mut *const u16,
    out_len: *mut usize,
) -> i32 {
    // Each output is cleared on its own, so one null cannot leave the other stale.
    // SAFETY: each is written only when non-null; the caller guarantees it is
    // then writable.
    unsafe {
        if !out.is_null() {
            *out = std::ptr::null();
        }
        if !out_len.is_null() {
            *out_len = 0;
        }
    }
    if out.is_null() || out_len.is_null() {
        return MSSQL_SQLCMD_NULL_ARGUMENT;
    }
    // SAFETY: both were checked non-null and are writable, per the caller;
    // the rest is forwarded from the caller's guarantees.
    unsafe {
        with_render_input(
            document,
            version,
            connection,
            end,
            |document, version, connection, end| {
                let rendered: Box<[u16]> = document
                    .render(version, connection, exit_code, end)
                    .map_err(|_| MSSQL_SQLCMD_INTERNAL_ERROR)?
                    .encode_utf16()
                    .collect();
                *out_len = rendered.len();
                *out = Box::into_raw(rendered).cast::<u16>().cast_const();
                Ok(())
            },
        )
    }
}

/// [`with_document`] for the calls that render the document: `body` also gets
/// the inputs they share, checked.
///
/// # Safety
/// `document` as for [`with_document`]; `version` and the texts in
/// `connection` follow [`MssqlSqlcmdText`].
unsafe fn with_render_input(
    document: *mut MssqlSqlcmdJsonDocument,
    version: MssqlSqlcmdText,
    connection: MssqlSqlcmdConnection,
    end: i32,
    body: impl FnOnce(&JsonDocument, &str, &Connection, RunEnd) -> Result<(), i32>,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_document(document, |document| {
            let end = run_end_from(end).ok_or(MSSQL_SQLCMD_INVALID_ARGUMENT)?;
            let version = read_text(version).ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?;
            let connection = Connection {
                server: read_optional_text(connection.server),
                database: read_optional_text(connection.database),
                authentication: read_optional_text(connection.authentication),
                encrypt: flag_from(connection.encrypt),
                encrypt_mode: read_optional_text(connection.encrypt_mode),
                trust_server_certificate: flag_from(connection.trust_server_certificate),
                user: read_optional_text(connection.user),
            };
            body(document, &version, &connection, end)
        })
    }
}

/// Releases text returned by [`mssql_sqlcmd_json_render`] or
/// [`mssql_sqlcmd_diagnostics_run`]. A null pointer is ignored. Nothing unwinds
/// across the boundary.
///
/// # Safety
/// `text` and `len` must be exactly what a render call returned (`len` in
/// UTF-16 code units, not bytes), freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_free_text(text: *const u16, len: usize) {
    if !text.is_null() {
        // SAFETY: rebuilds the boxed slice `mssql_sqlcmd_json_render` leaked;
        // it was allocated mutable, so casting back is sound.
        let text =
            unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(text.cast_mut(), len)) };
        let _ = catch_unwind(AssertUnwindSafe(|| drop(text)));
    }
}

/// Writes the next piece of the document [`mssql_sqlcmd_json_write`] renders.
/// Returns [`MSSQL_SQLCMD_OK`], or any other value when the piece could not be
/// written. `piece` is neither empty nor split inside a surrogate pair, and is
/// valid only during the call.
pub type MssqlSqlcmdWriteText = Option<MssqlSqlcmdWriteTextFn>;

pub type MssqlSqlcmdWriteTextFn =
    unsafe extern "C" fn(context: *mut std::ffi::c_void, piece: MssqlSqlcmdText) -> i32;

/// The UTF-16 code units in every piece but the last, or one less where a
/// surrogate pair would be split. Small and fixed, because native code copies
/// each piece to write it and macOS's allocator keeps large freed blocks: pieces
/// of up to 2 MB that varied in size took up to 120 MB more memory.
const PIECE_UNITS: usize = 32 * 1024;

/// Passes the text written to it on to a callback, as UTF-16 in pieces of
/// [`PIECE_UNITS`].
struct Pieces {
    write: MssqlSqlcmdWriteTextFn,
    context: *mut std::ffi::c_void,
    piece: Vec<u16>,
    /// The status of a failure: the rendering's until the callback has one.
    failure: i32,
}

impl Pieces {
    fn new(write: MssqlSqlcmdWriteTextFn, context: *mut std::ffi::c_void) -> Self {
        Self {
            write,
            context,
            piece: Vec::with_capacity(PIECE_UNITS),
            failure: MSSQL_SQLCMD_INTERNAL_ERROR,
        }
    }
}

impl io::Write for Pieces {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let mut rest = str::from_utf8(text).map_err(io::Error::other)?;
        while let Some(next) = rest.chars().next() {
            let room = PIECE_UNITS - self.piece.len();
            if next.len_utf16() > room {
                self.flush()?;
                continue;
            }
            // UTF-16 takes at most one unit per byte of UTF-8, so as many bytes
            // as there are free units always fit. At the end of a piece that
            // can be less than `next`, whose units still fit.
            let end = rest.floor_char_boundary(room).max(next.len_utf8());
            let (fits, after) = rest.split_at(end);
            if fits.is_ascii() {
                self.piece.extend(fits.bytes().map(u16::from));
            } else {
                self.piece.extend(fits.encode_utf16());
            }
            rest = after;
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.piece.is_empty() {
            return Ok(());
        }
        let piece = MssqlSqlcmdText {
            data: self.piece.as_ptr(),
            len: self.piece.len(),
        };
        // SAFETY: the caller of mssql_sqlcmd_json_write supplied the callback
        // and its context; the piece outlives the call.
        let status = unsafe { (self.write)(self.context, piece) };
        self.piece.clear();
        if status != MSSQL_SQLCMD_OK {
            self.failure = MSSQL_SQLCMD_WRITE_FAILED;
            return Err(io::Error::other("the callback could not write a piece"));
        }
        Ok(())
    }
}

/// Renders the document [`mssql_sqlcmd_json_render`] returns, but passes it to
/// `write` in pieces, in order, and never builds its whole text in memory. The
/// arguments before `write`, `end` included, are the ones
/// [`mssql_sqlcmd_json_render`] takes; `context` is handed to `write` as it is.
///
/// Returns [`MSSQL_SQLCMD_OK`] only when `write` wrote every piece. After a
/// piece it could not write, `write` is not called again and the status is
/// [`MSSQL_SQLCMD_WRITE_FAILED`]. The inputs are checked before the first
/// piece; after any later failure, the pieces written are an incomplete
/// document. The document itself is unchanged and still has to be freed.
///
/// # Safety
/// `document`, `version` and `connection` as for [`mssql_sqlcmd_json_render`];
/// `write` must be null or safe to call with `context` from this thread until
/// this call returns. It must not use `document` or unwind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_json_write(
    document: *mut MssqlSqlcmdJsonDocument,
    version: MssqlSqlcmdText,
    connection: MssqlSqlcmdConnection,
    exit_code: i32,
    end: i32,
    write: MssqlSqlcmdWriteText,
    context: *mut std::ffi::c_void,
) -> i32 {
    // SAFETY: forwarded from the caller's guarantees.
    unsafe {
        with_render_input(
            document,
            version,
            connection,
            end,
            |document, version, connection, end| {
                let write = write.ok_or(MSSQL_SQLCMD_NULL_ARGUMENT)?;
                let mut pieces = Pieces::new(write, context);
                document
                    .write(version, connection, exit_code, end, &mut pieces)
                    .map_err(|_| pieces.failure)
            },
        )
    }
}

/// `authentication` of [`MssqlSqlcmdDiagnosticsRequest`]: SQL Server
/// authentication with `user` and `password`.
pub const MSSQL_SQLCMD_AUTH_SQL_PASSWORD: i32 = 0;
/// Windows authentication (Kerberos off Windows); `user` and `password` are
/// ignored.
pub const MSSQL_SQLCMD_AUTH_INTEGRATED: i32 = 1;
/// Microsoft Entra password authentication (`-G` with `-U`), with `user` and
/// `password`. diagnose does not acquire the token, so the login is not
/// evaluated.
pub const MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD: i32 = 2;
/// A Microsoft Entra access token (`-G -P` without `-U`): `password` is the
/// `-P` value, the file sqlcmd reads the token from; `user` is ignored.
pub const MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN: i32 = 3;
/// Microsoft Entra integrated authentication (`-G` without `-U` or `-P`,
/// `ActiveDirectoryIntegrated`); `user` and `password` are ignored. sqlcmd's
/// driver logs in with Microsoft Entra when the server's pre-login answer
/// requires it on an encrypted connection, and with Windows authentication
/// (Kerberos off Windows) otherwise.
pub const MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED: i32 = 4;
/// A login method from outside the ones above, which today only a data source
/// can give (`-D`, Linux and macOS: its `Authentication` keyword, e.g.
/// `ActiveDirectoryMsi`). `authentication_name` is required (not null, not
/// empty, not only whitespace) and names the method; surrounding whitespace is
/// trimmed (the name is reported trimmed). `authentication_source` and its name
/// say where it came from. The name of a method the library evaluates
/// (`SqlPassword`, `ActiveDirectoryPassword`, `ActiveDirectoryIntegrated`, in
/// any case) is
/// invalid here: the caller passes those as their own `authentication` values.
/// sqlcmd's driver logs in with it. diagnose reports the method
/// by name, makes no login of its own, assumes nothing about `user` and
/// `password` (they may be absent, and are ignored and never reported) and
/// says in a limitation that it does not evaluate the method: the result of
/// `driver_connect` is authoritative.
pub const MSSQL_SQLCMD_AUTH_OTHER: i32 = 5;

/// The `authentication` of a [`MssqlSqlcmdDiagnosticsRequest`], read once from
/// its `MSSQL_SQLCMD_AUTH_*` value. Each use matches every kind, so a kind added
/// later does not compile until every use handles it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthKind {
    SqlPassword,
    Integrated,
    EntraPassword,
    EntraAccessToken,
    EntraIntegrated,
    Other,
}

impl AuthKind {
    /// The kind an `MSSQL_SQLCMD_AUTH_*` value names, or `None` for any other
    /// value.
    fn from_c(value: i32) -> Option<Self> {
        Some(match value {
            MSSQL_SQLCMD_AUTH_SQL_PASSWORD => Self::SqlPassword,
            MSSQL_SQLCMD_AUTH_INTEGRATED => Self::Integrated,
            MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD => Self::EntraPassword,
            MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN => Self::EntraAccessToken,
            MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED => Self::EntraIntegrated,
            MSSQL_SQLCMD_AUTH_OTHER => Self::Other,
            _ => return None,
        })
    }

    /// Whether a login of this kind needs `user`.
    fn needs_user(self) -> bool {
        match self {
            Self::SqlPassword | Self::EntraPassword => true,
            Self::Integrated | Self::EntraAccessToken | Self::EntraIntegrated | Self::Other => {
                false
            }
        }
    }

    /// Whether a login of this kind needs `password`: an empty password is a
    /// value, and an access token's is the file `-P` names.
    fn needs_password(self) -> bool {
        match self {
            Self::SqlPassword | Self::EntraPassword | Self::EntraAccessToken => true,
            Self::Integrated | Self::EntraIntegrated | Self::Other => false,
        }
    }

    /// The option that selects this kind on sqlcmd's command line, or for
    /// [`Self::Other`] the data source keyword that does.
    #[cfg(target_pointer_width = "64")]
    fn command_name(self) -> &'static str {
        match self {
            Self::SqlPassword => "-U",
            Self::Integrated => "-E",
            Self::EntraPassword | Self::EntraAccessToken | Self::EntraIntegrated => "-G",
            Self::Other => "Authentication",
        }
    }
}

/// `encrypt` of [`MssqlSqlcmdDiagnosticsRequest`], as sqlcmd's `-N` sets it.
pub const MSSQL_SQLCMD_ENCRYPT_OPTIONAL: i32 = 0;
pub const MSSQL_SQLCMD_ENCRYPT_MANDATORY: i32 = 1;
pub const MSSQL_SQLCMD_ENCRYPT_STRICT: i32 = 2;

/// `format` of [`mssql_sqlcmd_diagnostics_run`].
pub const MSSQL_SQLCMD_REPORT_TEXT: i32 = 0;
pub const MSSQL_SQLCMD_REPORT_JSON: i32 = 1;

/// `depth` of [`MssqlSqlcmdDiagnosticsRequest`]: how far the diagnosis goes.
/// Each depth includes the ones before it.
pub const MSSQL_SQLCMD_DEPTH_DEFAULT: i32 = -1;
pub const MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT: i32 = 0;
pub const MSSQL_SQLCMD_DEPTH_ENDPOINT_RESOLUTION: i32 = 1;
pub const MSSQL_SQLCMD_DEPTH_NETWORK_REACHABILITY: i32 = 2;
pub const MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT: i32 = 3;
pub const MSSQL_SQLCMD_DEPTH_SESSION_VALIDATION: i32 = 4;

/// Source values for resolved diagnose connection settings.
pub const MSSQL_SQLCMD_SOURCE_UNKNOWN: i32 = 0;
pub const MSSQL_SQLCMD_SOURCE_COMMAND_LINE: i32 = 1;
pub const MSSQL_SQLCMD_SOURCE_ENVIRONMENT: i32 = 2;
pub const MSSQL_SQLCMD_SOURCE_DEFAULT: i32 = 3;
/// The ODBC data source (DSN) given with `-D` supplied the setting; its
/// `*_source_name` names the data source (or, when empty, `dsn` does).
pub const MSSQL_SQLCMD_SOURCE_DSN: i32 = 4;

/// `dsn_status` of [`MssqlSqlcmdDiagnosticsRequest`]: what sqlcmd found for the
/// data source `-D` names (Linux and macOS).
pub const MSSQL_SQLCMD_DSN_NONE: i32 = 0;
/// Found: the settings it supplied carry [`MSSQL_SQLCMD_SOURCE_DSN`], and
/// `server` is the server it names.
pub const MSSQL_SQLCMD_DSN_FOUND: i32 = 1;
/// No data source of that name, with a driver, in the user or system
/// `odbc.ini`; `server` may be empty.
pub const MSSQL_SQLCMD_DSN_NOT_FOUND: i32 = 2;
/// Found, but it names no server: as the driver does then, `server` is the
/// data source name (from [`MSSQL_SQLCMD_SOURCE_DEFAULT`]). The other settings
/// it supplied carry [`MSSQL_SQLCMD_SOURCE_DSN`].
pub const MSSQL_SQLCMD_DSN_NO_SERVER: i32 = 3;

/// `application_intent` of [`MssqlSqlcmdDiagnosticsRequest`], as sqlcmd's `-K`
/// sets it.
pub const MSSQL_SQLCMD_INTENT_DEFAULT: i32 = 0;
pub const MSSQL_SQLCMD_INTENT_READ_WRITE: i32 = 1;
pub const MSSQL_SQLCMD_INTENT_READ_ONLY: i32 = 2;

/// `ip_address_preference` of [`MssqlSqlcmdDiagnosticsRequest`], as the data
/// source's `IpAddressPreference` sets it; 0 when not given (IPv4 first).
pub const MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT: i32 = 0;
pub const MSSQL_SQLCMD_IP_PREFERENCE_IPV4_FIRST: i32 = 1;
pub const MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST: i32 = 2;
pub const MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT: i32 = 3;

/// `transparent_network_ip_resolution` of [`MssqlSqlcmdDiagnosticsRequest`], as
/// the data source's `TransparentNetworkIPResolution` sets it; 0 when not given.
pub const MSSQL_SQLCMD_TNIR_DEFAULT: i32 = 0;
pub const MSSQL_SQLCMD_TNIR_ENABLED: i32 = 1;
pub const MSSQL_SQLCMD_TNIR_DISABLED: i32 = 2;
/// The packet sizes sqlcmd's `-a` takes, in bytes.
const PACKET_SIZES: std::ops::RangeInclusive<i32> = 512..=32767;
/// The login methods the library evaluates, which the caller passes as their
/// own `authentication` values, never as [`MSSQL_SQLCMD_AUTH_OTHER`].
const MODELED_METHOD_NAMES: [&str; 3] = [
    "SqlPassword",
    "ActiveDirectoryPassword",
    "ActiveDirectoryIntegrated",
];

/// Whether `name`, already trimmed, is a method from outside the modeled ones,
/// as [`MSSQL_SQLCMD_AUTH_OTHER`] requires: none of [`MODELED_METHOD_NAMES`],
/// whatever the case.
fn is_unmodeled_method_name(name: &str) -> bool {
    !MODELED_METHOD_NAMES
        .iter()
        .any(|modeled| name.eq_ignore_ascii_case(modeled))
}
/// One diagnostic record of sqlcmd's own driver connection, as sqlcmd reads it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdDriverRecord {
    /// The ODBC SQLSTATE.
    pub sql_state: MssqlSqlcmdText,
    /// SQL Server's error number, or the driver's native error (0 for none).
    pub native_error: i32,
    /// SQL Server's severity, or -1 for a record the driver raised itself.
    pub severity: i32,
    /// SQL Server's state, or -1.
    pub state: i32,
    /// The message without the driver's `[vendor][component]` prefix.
    pub message: MssqlSqlcmdText,
    /// The line sqlcmd prints for the record; null or empty when it prints none.
    pub line: MssqlSqlcmdText,
}

/// What sqlcmd's own driver connection did; filled by the callback.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdDriverResult {
    /// Non-zero when the connection succeeded.
    pub connected: i32,
    /// Connection/setup duration from callback entry, excluding query/disconnect.
    pub connect_ms: i64,
    /// Non-zero when the query was given, the connection succeeded and the
    /// query failed.
    pub query_failed: i32,
    /// Minimal-query duration, excluding disconnect and result cleanup.
    pub query_ms: i64,
    /// The query's first row, one text per column; a null `data` is SQL NULL.
    /// Values 3 to 6 (`driver::column::VERSION` to `DATABASE`) are optional and
    /// positional: the server version as `SQL_DBMS_VER` gives it (e.g.
    /// `17.00.4085`, not `ProductVersion`), the transport (e.g. `TCP`), the
    /// server name and the database. A caller passes a null `data` for one that
    /// is not known, and `value_count` may end after the last one given.
    pub values: *const MssqlSqlcmdText,
    pub value_count: usize,
    /// The connection's records, then the query's, in order.
    pub records: *const MssqlSqlcmdDriverRecord,
    pub record_count: usize,
    /// e.g. `Microsoft ODBC Driver 18 for SQL Server`; null or empty if unknown.
    pub driver_name: MssqlSqlcmdText,
    /// Prefix of records produced by connecting; at most `record_count`.
    pub connect_record_count: usize,
}

/// sqlcmd's own driver connection: connects with sqlcmd's driver and settings
/// within `timeout_seconds`, runs `query` when it is not null or empty,
/// disconnects, and fills `*result`. Returns [`MSSQL_SQLCMD_OK`] (a failed
/// connection is a result, not an error). Called at most once per diagnosis,
/// on the thread that called [`mssql_sqlcmd_diagnostics_run`]; what
/// `*result` points to must stay valid until that call returns.
/// A non-zero status may supply diagnostic records; the same buffer-lifetime
/// requirement applies. Its connection and row are not treated as successful.
pub type MssqlSqlcmdDriverConnect = Option<MssqlSqlcmdDriverConnectFn>;

pub type MssqlSqlcmdDriverConnectFn = unsafe extern "C" fn(
    context: *mut std::ffi::c_void,
    query: MssqlSqlcmdText,
    timeout_seconds: i32,
    result: *mut MssqlSqlcmdDriverResult,
) -> i32;

/// What `sqlcmd diagnose` checks.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MssqlSqlcmdDiagnosticsRequest {
    /// As given to `-S`. Required.
    pub server: MssqlSqlcmdText,
    /// Null or empty: the login's default database.
    pub database: MssqlSqlcmdText,
    /// An `MSSQL_SQLCMD_AUTH_*` value.
    pub authentication: i32,
    /// `-U`. Required (not null) for a valid [`MSSQL_SQLCMD_AUTH_SQL_PASSWORD`]
    /// or [`MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD`] request; ignored otherwise.
    pub user: MssqlSqlcmdText,
    /// `-P`. Required (not null, but may be empty) where `user` is. With
    /// [`MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN`], the access token file, and
    /// required.
    pub password: MssqlSqlcmdText,
    /// An `MSSQL_SQLCMD_ENCRYPT_*` value.
    pub encrypt: i32,
    /// Non-zero for `-C`.
    pub trust_server_certificate: i32,
    /// `-F`; null or empty when not given.
    pub host_name_in_certificate: MssqlSqlcmdText,
    /// `-l`, in seconds; 0 or less for the default.
    pub login_timeout_seconds: i32,
    /// An `MSSQL_SQLCMD_DEPTH_*` value; [`MSSQL_SQLCMD_DEPTH_DEFAULT`] is session
    /// validation, the deepest.
    pub depth: i32,
    /// Non-zero to show database and user names as they are instead of labels.
    pub local_detail: i32,
    /// Why sqlcmd rejected the request; null or empty when it is valid. A
    /// rejected request runs nothing and reports itself as an invalid
    /// invocation (`server` may then be empty).
    pub invalid_reason: MssqlSqlcmdText,
    pub server_source: i32,
    pub database_source: i32,
    pub user_source: i32,
    pub authentication_source: i32,
    pub encrypt_source: i32,
    pub trust_server_certificate_source: i32,
    pub host_name_in_certificate_source: i32,
    pub login_timeout_source: i32,
    pub server_source_name: MssqlSqlcmdText,
    pub database_source_name: MssqlSqlcmdText,
    pub user_source_name: MssqlSqlcmdText,
    pub authentication_source_name: MssqlSqlcmdText,
    pub encrypt_source_name: MssqlSqlcmdText,
    pub trust_server_certificate_source_name: MssqlSqlcmdText,
    pub host_name_in_certificate_source_name: MssqlSqlcmdText,
    pub login_timeout_source_name: MssqlSqlcmdText,
    /// `-D`: the data source name given to `-S`; null or empty without `-D`.
    pub dsn: MssqlSqlcmdText,
    /// An `MSSQL_SQLCMD_DSN_*` value: what sqlcmd found for `dsn`.
    pub dsn_status: i32,
    /// sqlcmd's own driver connection, or null. When given, the connection
    /// attempt and session validation are made through it and decide the
    /// result; `mssql-tds` then only adds evidence where the driver's errors
    /// leave the cause open.
    pub driver_connect: MssqlSqlcmdDriverConnect,
    /// Passed to `driver_connect` as it is.
    pub driver_context: *mut std::ffi::c_void,
    /// `-K`: an `MSSQL_SQLCMD_INTENT_*` value; [`MSSQL_SQLCMD_INTENT_DEFAULT`]
    /// (0) when not given, which is read-write.
    pub application_intent: i32,
    /// Non-zero for `-M` (MultiSubnetFailover).
    pub multi_subnet_failover: i32,
    /// `-a`, in bytes, 512 to 32767; 0 for the default.
    pub packet_size: i32,
    /// Non-zero for `-A` (a dedicated administrator connection).
    pub dedicated_admin: i32,
    /// `-H`; its source distinguishes omitted from explicitly empty.
    pub workstation_name: MssqlSqlcmdText,
    pub application_intent_source: i32,
    pub multi_subnet_failover_source: i32,
    pub packet_size_source: i32,
    pub dedicated_admin_source: i32,
    pub workstation_name_source: i32,
    pub application_intent_source_name: MssqlSqlcmdText,
    pub multi_subnet_failover_source_name: MssqlSqlcmdText,
    pub packet_size_source_name: MssqlSqlcmdText,
    pub dedicated_admin_source_name: MssqlSqlcmdText,
    pub workstation_name_source_name: MssqlSqlcmdText,
    /// The data source's `ServerSPN`; null or empty when not given.
    pub server_spn: MssqlSqlcmdText,
    /// The data source's `AttachDBFileName`; null or empty when not given.
    pub attach_db_file: MssqlSqlcmdText,
    /// `-J` or the data source's `ServerCertificate`: a certificate file; null
    /// or empty when not given.
    pub server_certificate: MssqlSqlcmdText,
    /// The data source's `Failover_Partner`; null or empty when not given.
    pub failover_partner: MssqlSqlcmdText,
    /// An `MSSQL_SQLCMD_IP_PREFERENCE_*` value.
    pub ip_address_preference: i32,
    /// An `MSSQL_SQLCMD_TNIR_*` value.
    pub transparent_network_ip_resolution: i32,
    pub server_spn_source: i32,
    pub attach_db_file_source: i32,
    pub server_certificate_source: i32,
    pub failover_partner_source: i32,
    pub ip_address_preference_source: i32,
    pub transparent_network_ip_resolution_source: i32,
    pub server_spn_source_name: MssqlSqlcmdText,
    pub attach_db_file_source_name: MssqlSqlcmdText,
    pub server_certificate_source_name: MssqlSqlcmdText,
    pub failover_partner_source_name: MssqlSqlcmdText,
    pub ip_address_preference_source_name: MssqlSqlcmdText,
    pub transparent_network_ip_resolution_source_name: MssqlSqlcmdText,
    /// The method name for [`MSSQL_SQLCMD_AUTH_OTHER`], e.g.
    /// `ActiveDirectoryMsi`; required (not null, not empty, not only
    /// whitespace) with it, ignored otherwise; surrounding whitespace is
    /// trimmed (the name is reported trimmed). The name of a method the
    /// library evaluates (`SqlPassword`,
    /// `ActiveDirectoryPassword`, `ActiveDirectoryIntegrated`) is invalid
    /// with it. The method's source is `authentication_source` and
    /// `authentication_source_name`.
    pub authentication_name: MssqlSqlcmdText,
    /// Non-zero when the data source sets `ClientCertificate` (mutual TLS):
    /// only that it is set, never its value, which can carry the private key's
    /// password. Requires a data source that was found (`dsn_status`
    /// [`MSSQL_SQLCMD_DSN_FOUND`] or [`MSSQL_SQLCMD_DSN_NO_SERVER`]), which is
    /// its source. diagnose then makes no TLS handshake of its own (so
    /// reports no certificate details or TLS timing and makes no login of its
    /// own) and says so in a limitation: the result of `driver_connect` is
    /// authoritative. 0 or 1; any other value is invalid.
    pub client_certificate_set: i32,
}

/// Diagnoses the connection `request` describes, up to its depth, and renders
/// the report as text or JSON (`format`, an `MSSQL_SQLCMD_REPORT_*` value) into
/// `*out` / `*out_len`, as UTF-16; release it with [`mssql_sqlcmd_free_text`].
/// `*exit_code` is sqlcmd's exit code for the outcome: 0 passed, 1 issue
/// detected, 2 inconclusive or not evaluated, 3 partial, 4 canceled, 5 internal
/// failure, 6 invalid invocation. Opens at most one connection, and runs only a
/// minimal query on it (session validation); blocks until the diagnosis ends.
/// `version` is sqlcmd's, for the JSON report.
///
/// A failed connection is a report, not an error: the call returns
/// [`MSSQL_SQLCMD_OK`]. On an error `*out` is null, `*out_len` 0 and
/// `*exit_code` 5.
///
/// # Safety
/// `request`, `out`, `out_len` and `exit_code` must be null or valid; the
/// texts in `request` and `version` follow [`MssqlSqlcmdText`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mssql_sqlcmd_diagnostics_run(
    request: *const MssqlSqlcmdDiagnosticsRequest,
    version: MssqlSqlcmdText,
    format: i32,
    out: *mut *const u16,
    out_len: *mut usize,
    exit_code: *mut i32,
) -> i32 {
    // Each output is cleared on its own, so one null cannot leave another stale.
    // SAFETY: each is written only when non-null, and is then writable, per the caller.
    unsafe {
        if !out.is_null() {
            *out = std::ptr::null();
        }
        if !out_len.is_null() {
            *out_len = 0;
        }
        if !exit_code.is_null() {
            *exit_code = 5;
        }
    }
    if out.is_null() || out_len.is_null() || exit_code.is_null() {
        return MSSQL_SQLCMD_NULL_ARGUMENT;
    }
    if request.is_null() {
        return MSSQL_SQLCMD_NULL_ARGUMENT;
    }
    // SAFETY: a non-null request is valid, per the caller.
    let request = unsafe { *request };
    let sources = [
        request.server_source,
        request.database_source,
        request.user_source,
        request.authentication_source,
        request.encrypt_source,
        request.trust_server_certificate_source,
        request.host_name_in_certificate_source,
        request.login_timeout_source,
        request.application_intent_source,
        request.multi_subnet_failover_source,
        request.packet_size_source,
        request.dedicated_admin_source,
        request.workstation_name_source,
        request.server_spn_source,
        request.attach_db_file_source,
        request.server_certificate_source,
        request.failover_partner_source,
        request.ip_address_preference_source,
        request.transparent_network_ip_resolution_source,
    ];
    let Some(authentication) = AuthKind::from_c(request.authentication) else {
        return MSSQL_SQLCMD_INVALID_ARGUMENT;
    };
    // SAFETY: the text follows the caller's guarantees.
    let authentication_name = unsafe { read_optional_text(request.authentication_name) }
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    if authentication == AuthKind::Other
        && !authentication_name
            .as_deref()
            .is_some_and(is_unmodeled_method_name)
    {
        return MSSQL_SQLCMD_INVALID_ARGUMENT;
    }
    // Only the other kind has a name; it is ignored for the rest.
    let authentication_name = authentication_name.filter(|_| authentication == AuthKind::Other);
    let valid = matches!(
        request.encrypt,
        MSSQL_SQLCMD_ENCRYPT_OPTIONAL
            | MSSQL_SQLCMD_ENCRYPT_MANDATORY
            | MSSQL_SQLCMD_ENCRYPT_STRICT
    ) && matches!(format, MSSQL_SQLCMD_REPORT_TEXT | MSSQL_SQLCMD_REPORT_JSON)
        && (MSSQL_SQLCMD_DEPTH_DEFAULT..=MSSQL_SQLCMD_DEPTH_SESSION_VALIDATION)
            .contains(&request.depth)
        && (MSSQL_SQLCMD_INTENT_DEFAULT..=MSSQL_SQLCMD_INTENT_READ_ONLY)
            .contains(&request.application_intent)
        // As sqlcmd's -a takes it.
        && (request.packet_size == 0 || PACKET_SIZES.contains(&request.packet_size))
        && (MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT..=MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT)
            .contains(&request.ip_address_preference)
        && (MSSQL_SQLCMD_TNIR_DEFAULT..=MSSQL_SQLCMD_TNIR_DISABLED)
            .contains(&request.transparent_network_ip_resolution)
        && sources.into_iter().all(source_value_valid)
        && (MSSQL_SQLCMD_DSN_NONE..=MSSQL_SQLCMD_DSN_NO_SERVER).contains(&request.dsn_status)
        && matches!(request.client_certificate_set, 0 | 1)
        // A client certificate is a data source's setting.
        && (request.client_certificate_set == 0
            || matches!(
                request.dsn_status,
                MSSQL_SQLCMD_DSN_FOUND | MSSQL_SQLCMD_DSN_NO_SERVER
            ))
        // Only a data source that was found supplies settings.
        && (matches!(
            request.dsn_status,
            MSSQL_SQLCMD_DSN_FOUND | MSSQL_SQLCMD_DSN_NO_SERVER
        ) || !sources.contains(&MSSQL_SQLCMD_SOURCE_DSN));
    if !valid {
        return MSSQL_SQLCMD_INVALID_ARGUMENT;
    }
    // A data source that was not found leaves no server: connection input
    // reports it, and nothing after it runs.
    let dsn_unusable = request.dsn_status == MSSQL_SQLCMD_DSN_NOT_FOUND;
    // SAFETY: the texts follow the caller's guarantees.
    let input = unsafe {
        let invalid_reason = read_optional_text(request.invalid_reason);
        let dsn = read_optional_text(request.dsn);
        if request.dsn_status != MSSQL_SQLCMD_DSN_NONE && dsn.is_none() {
            return MSSQL_SQLCMD_NULL_ARGUMENT;
        }
        let server = read_optional_text(request.server);
        let Some(server) =
            server.or_else(|| (invalid_reason.is_some() || dsn_unusable).then(String::new))
        else {
            return MSSQL_SQLCMD_NULL_ARGUMENT;
        };
        let Some(version) = read_text(version) else {
            return MSSQL_SQLCMD_NULL_ARGUMENT;
        };
        let user = read_text(request.user);
        let password = read_text(request.password);
        // A login that will run has what its kind needs.
        if invalid_reason.is_none()
            && !dsn_unusable
            && ((authentication.needs_user() && user.is_none())
                || (authentication.needs_password() && password.is_none()))
        {
            return MSSQL_SQLCMD_NULL_ARGUMENT;
        }
        #[cfg(target_pointer_width = "64")]
        let authentication_command_name = authentication.command_name();
        #[cfg(target_pointer_width = "64")]
        let dsn_name = dsn.as_deref();
        #[cfg(target_pointer_width = "64")]
        let sources = SettingSources {
            server: setting_origin(
                request.server_source,
                "-S",
                request.server_source_name,
                Some("SQLCMDSERVER"),
                dsn_name,
            ),
            database: setting_origin(
                request.database_source,
                "-d",
                request.database_source_name,
                Some("SQLCMDDBNAME"),
                dsn_name,
            ),
            user: setting_origin(
                request.user_source,
                "-U",
                request.user_source_name,
                Some("SQLCMDUSER"),
                dsn_name,
            ),
            authentication: setting_origin(
                request.authentication_source,
                authentication_command_name,
                request.authentication_source_name,
                Some("SQLCMDUSER"),
                dsn_name,
            ),
            encrypt: setting_origin(
                request.encrypt_source,
                "-N",
                request.encrypt_source_name,
                None,
                dsn_name,
            ),
            trust_server_certificate: setting_origin(
                request.trust_server_certificate_source,
                "-C",
                request.trust_server_certificate_source_name,
                None,
                dsn_name,
            ),
            host_name_in_certificate: setting_origin(
                request.host_name_in_certificate_source,
                "-F",
                request.host_name_in_certificate_source_name,
                None,
                dsn_name,
            ),
            login_timeout: setting_origin(
                request.login_timeout_source,
                "-l",
                request.login_timeout_source_name,
                Some("SQLCMDLOGINTIMEOUT"),
                dsn_name,
            ),
            application_intent: setting_origin(
                request.application_intent_source,
                "-K",
                request.application_intent_source_name,
                None,
                dsn_name,
            ),
            multi_subnet_failover: setting_origin(
                request.multi_subnet_failover_source,
                "-M",
                request.multi_subnet_failover_source_name,
                None,
                dsn_name,
            ),
            packet_size: setting_origin(
                request.packet_size_source,
                "-a",
                request.packet_size_source_name,
                Some("SQLCMDPACKETSIZE"),
                dsn_name,
            ),
            dedicated_admin: setting_origin(
                request.dedicated_admin_source,
                "-A",
                request.dedicated_admin_source_name,
                None,
                dsn_name,
            ),
            workstation_name: setting_origin(
                request.workstation_name_source,
                "-H",
                request.workstation_name_source_name,
                Some("SQLCMDWORKSTATION"),
                dsn_name,
            ),
            server_spn: setting_origin(
                request.server_spn_source,
                "ServerSPN",
                request.server_spn_source_name,
                None,
                dsn_name,
            ),
            attach_db_file: setting_origin(
                request.attach_db_file_source,
                "AttachDBFileName",
                request.attach_db_file_source_name,
                None,
                dsn_name,
            ),
            server_certificate: setting_origin(
                request.server_certificate_source,
                "-J",
                request.server_certificate_source_name,
                None,
                dsn_name,
            ),
            failover_partner: setting_origin(
                request.failover_partner_source,
                "Failover_Partner",
                request.failover_partner_source_name,
                None,
                dsn_name,
            ),
            ip_address_preference: setting_origin(
                request.ip_address_preference_source,
                "IpAddressPreference",
                request.ip_address_preference_source_name,
                None,
                dsn_name,
            ),
            transparent_network_ip_resolution: setting_origin(
                request.transparent_network_ip_resolution_source,
                "TransparentNetworkIPResolution",
                request.transparent_network_ip_resolution_source_name,
                None,
                dsn_name,
            ),
        };
        DiagnosticsInput {
            server,
            database: read_optional_text(request.database),
            authentication,
            authentication_name: authentication_name.unwrap_or_default(),
            user: user.unwrap_or_default(),
            password: password.unwrap_or_default(),
            encrypt: request.encrypt,
            trust_server_certificate: request.trust_server_certificate != 0,
            host_name_in_certificate: read_optional_text(request.host_name_in_certificate),
            login_timeout_seconds: u32::try_from(request.login_timeout_seconds).unwrap_or(0),
            depth: request.depth,
            local_detail: request.local_detail != 0,
            invalid_reason,
            version,
            json: format == MSSQL_SQLCMD_REPORT_JSON,
            #[cfg(target_pointer_width = "64")]
            sources,
            dsn: dsn.filter(|_| request.dsn_status != MSSQL_SQLCMD_DSN_NONE),
            dsn_status: request.dsn_status,
            #[cfg(target_pointer_width = "64")]
            driver: request
                .driver_connect
                .map(|connect| driver_hook(connect, request.driver_context)),
            read_only_intent: request.application_intent == MSSQL_SQLCMD_INTENT_READ_ONLY,
            multi_subnet_failover: request.multi_subnet_failover != 0,
            packet_size: u16::try_from(request.packet_size)
                .ok()
                .filter(|size| *size != 0),
            dedicated_admin: request.dedicated_admin != 0,
            workstation_name: if matches!(
                request.workstation_name_source,
                MSSQL_SQLCMD_SOURCE_COMMAND_LINE
                    | MSSQL_SQLCMD_SOURCE_ENVIRONMENT
                    | MSSQL_SQLCMD_SOURCE_DSN
            ) {
                Some(read_text(request.workstation_name).unwrap_or_default())
            } else {
                read_optional_text(request.workstation_name)
            },
            server_spn: read_optional_text(request.server_spn),
            attach_db_file: read_optional_text(request.attach_db_file),
            server_certificate: read_optional_text(request.server_certificate),
            failover_partner: read_optional_text(request.failover_partner),
            ip_address_preference: request.ip_address_preference,
            transparent_network_ip_resolution: request.transparent_network_ip_resolution,
            client_certificate_set: request.client_certificate_set != 0,
        }
    };

    let Ok(rendered) = catch_unwind(AssertUnwindSafe(|| diagnose(input))) else {
        return MSSQL_SQLCMD_INTERNAL_ERROR;
    };
    let Some((text, code)) = rendered else {
        return MSSQL_SQLCMD_UNSUPPORTED;
    };
    let rendered: Box<[u16]> = text.encode_utf16().collect();
    // SAFETY: checked non-null and writable above.
    unsafe {
        *out_len = rendered.len();
        *out = Box::into_raw(rendered).cast::<u16>().cast_const();
        *exit_code = code;
    }
    MSSQL_SQLCMD_OK
}

/// A diagnostics request read from its C form, with the arguments already
/// checked.
#[cfg_attr(not(target_pointer_width = "64"), allow(dead_code))]
struct DiagnosticsInput {
    server: String,
    database: Option<String>,
    authentication: AuthKind,
    /// The method name of [`AuthKind::Other`]; empty for any other kind.
    authentication_name: String,
    user: String,
    password: String,
    encrypt: i32,
    trust_server_certificate: bool,
    host_name_in_certificate: Option<String>,
    login_timeout_seconds: u32,
    depth: i32,
    local_detail: bool,
    invalid_reason: Option<String>,
    version: String,
    json: bool,
    #[cfg(target_pointer_width = "64")]
    sources: SettingSources,
    /// The data source `-D` named; `None` without `-D`.
    dsn: Option<String>,
    /// An `MSSQL_SQLCMD_DSN_*` value.
    dsn_status: i32,
    #[cfg(target_pointer_width = "64")]
    driver: Option<diagnostics::driver::DriverHook>,
    /// `-K ReadOnly`.
    read_only_intent: bool,
    multi_subnet_failover: bool,
    /// `-a`; `None` for the default.
    packet_size: Option<u16>,
    dedicated_admin: bool,
    workstation_name: Option<String>,
    server_spn: Option<String>,
    attach_db_file: Option<String>,
    server_certificate: Option<String>,
    failover_partner: Option<String>,
    /// An `MSSQL_SQLCMD_IP_PREFERENCE_*` value.
    ip_address_preference: i32,
    /// An `MSSQL_SQLCMD_TNIR_*` value.
    transparent_network_ip_resolution: i32,
    /// The data source sets `ClientCertificate`.
    client_certificate_set: bool,
}

/// The caller's context pointer, passed back to its callback as it is.
#[cfg(target_pointer_width = "64")]
struct DriverContext(*mut std::ffi::c_void);

// SAFETY: the pointer is only handed back to the caller's callback, which the
// library calls on the thread that called mssql_sqlcmd_diagnostics_run.
#[cfg(target_pointer_width = "64")]
unsafe impl Send for DriverContext {}
// SAFETY: as for Send; the library never dereferences it.
#[cfg(target_pointer_width = "64")]
unsafe impl Sync for DriverContext {}

#[cfg(target_pointer_width = "64")]
impl DriverContext {
    fn get(&self) -> *mut std::ffi::c_void {
        self.0
    }
}

/// sqlcmd's driver connection callback as a [`DriverHook`].
#[cfg(target_pointer_width = "64")]
fn driver_hook(
    connect: MssqlSqlcmdDriverConnectFn,
    context: *mut std::ffi::c_void,
) -> diagnostics::driver::DriverHook {
    let context = DriverContext(context);
    diagnostics::driver::DriverHook::new(move |query, seconds| {
        call_driver(connect, context.get(), query, seconds)
    })
}

/// Calls the driver connection and reads what it returned.
#[cfg(target_pointer_width = "64")]
fn call_driver(
    connect: MssqlSqlcmdDriverConnectFn,
    context: *mut std::ffi::c_void,
    query: Option<&str>,
    seconds: u32,
) -> diagnostics::driver::DriverOutcome {
    use diagnostics::driver::{DriverOutcome, DriverRecord};
    let query: Vec<u16> = query.unwrap_or_default().encode_utf16().collect();
    let query = MssqlSqlcmdText {
        data: if query.is_empty() {
            std::ptr::null()
        } else {
            query.as_ptr()
        },
        len: query.len(),
    };
    let none = MssqlSqlcmdText {
        data: std::ptr::null(),
        len: 0,
    };
    let mut result = MssqlSqlcmdDriverResult {
        connected: 0,
        connect_ms: 0,
        query_failed: 0,
        query_ms: 0,
        values: std::ptr::null(),
        value_count: 0,
        records: std::ptr::null(),
        record_count: 0,
        driver_name: none,
        connect_record_count: 0,
    };
    // SAFETY: the caller of mssql_sqlcmd_diagnostics_run supplied the callback
    // and its context; the query and result outlive the call.
    let status = unsafe {
        connect(
            context,
            query,
            i32::try_from(seconds).unwrap_or(i32::MAX),
            &mut result,
        )
    };
    if result.connect_record_count > result.record_count
        || (status == MSSQL_SQLCMD_OK && result.value_count != 0 && result.values.is_null())
        || (result.record_count != 0 && result.records.is_null())
    {
        return DriverOutcome {
            failed_status: Some(MSSQL_SQLCMD_INVALID_ARGUMENT),
            ..DriverOutcome::default()
        };
    }
    // SAFETY: the callback filled *result with arrays and texts valid until
    // mssql_sqlcmd_diagnostics_run returns.
    unsafe {
        let row = if status == MSSQL_SQLCMD_OK {
            read_array(result.values, result.value_count, |value| read_text(value))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let records = read_array(result.records, result.record_count, |r| DriverRecord {
            sql_state: read_text(r.sql_state).unwrap_or_default(),
            native_error: r.native_error,
            severity: (r.severity >= 0).then_some(r.severity),
            state: (r.state >= 0).then_some(r.state),
            message: read_text(r.message).unwrap_or_default(),
            line: read_text(r.line).unwrap_or_default(),
        })
        .unwrap_or_default();
        DriverOutcome {
            connected: status == MSSQL_SQLCMD_OK && result.connected != 0,
            connect_ms: u64::try_from(result.connect_ms).unwrap_or(0),
            query_failed: result.query_failed != 0,
            query_ms: u64::try_from(result.query_ms).unwrap_or(0),
            row,
            records,
            connect_record_count: result.connect_record_count,
            driver_name: read_optional_text(result.driver_name),
            failed_status: (status != MSSQL_SQLCMD_OK).then_some(status),
        }
    }
}

/// Runs the diagnosis and renders the report, with sqlcmd's exit code.
#[cfg(target_pointer_width = "64")]
fn diagnose(input: DiagnosticsInput) -> Option<(String, i32)> {
    let request = Request {
        server: input.server,
        database: input.database,
        authentication: match input.authentication {
            AuthKind::SqlPassword => Authentication::SqlPassword {
                user: input.user,
                password: input.password,
            },
            AuthKind::Integrated => Authentication::Integrated,
            AuthKind::EntraPassword => Authentication::EntraPassword {
                user: input.user,
                password: input.password,
            },
            AuthKind::EntraAccessToken => Authentication::EntraAccessToken {
                file: input.password,
            },
            AuthKind::EntraIntegrated => Authentication::EntraIntegrated,
            AuthKind::Other => Authentication::Other {
                name: input.authentication_name,
            },
        },
        encrypt: match input.encrypt {
            MSSQL_SQLCMD_ENCRYPT_OPTIONAL => Encrypt::Optional,
            MSSQL_SQLCMD_ENCRYPT_STRICT => Encrypt::Strict,
            _ => Encrypt::Mandatory,
        },
        trust_server_certificate: input.trust_server_certificate,
        host_name_in_certificate: input.host_name_in_certificate,
        login_timeout_seconds: input.login_timeout_seconds,
        depth: match input.depth {
            MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT => Depth::ConnectionInput,
            MSSQL_SQLCMD_DEPTH_ENDPOINT_RESOLUTION => Depth::EndpointResolution,
            MSSQL_SQLCMD_DEPTH_NETWORK_REACHABILITY => Depth::NetworkReachability,
            MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT => Depth::ConnectionAttempt,
            _ => Depth::SessionValidation,
        },
        depth_selected: input.depth != MSSQL_SQLCMD_DEPTH_DEFAULT,
        local_detail: input.local_detail,
        invalid: input.invalid_reason,
        sources: input.sources,
        dsn: input.dsn.map(|name| Dsn {
            name,
            status: match input.dsn_status {
                MSSQL_SQLCMD_DSN_FOUND => DsnStatus::Found,
                MSSQL_SQLCMD_DSN_NOT_FOUND => DsnStatus::NotFound,
                _ => DsnStatus::NoServer,
            },
        }),
        driver: input.driver,
        application_intent: if input.read_only_intent {
            ApplicationIntent::ReadOnly
        } else {
            ApplicationIntent::ReadWrite
        },
        multi_subnet_failover: input.multi_subnet_failover,
        packet_size: input.packet_size,
        dedicated_admin: input.dedicated_admin,
        workstation_name: input.workstation_name,
        server_spn: input.server_spn,
        attach_db_file: input.attach_db_file,
        server_certificate: input.server_certificate,
        failover_partner: input.failover_partner,
        ip_address_preference: match input.ip_address_preference {
            MSSQL_SQLCMD_IP_PREFERENCE_IPV4_FIRST => IpAddressPreference::IPv4First,
            MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST => IpAddressPreference::IPv6First,
            MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT => IpAddressPreference::UsePlatformDefault,
            _ => IpAddressPreference::Default,
        },
        transparent_network_ip_resolution: match input.transparent_network_ip_resolution {
            MSSQL_SQLCMD_TNIR_ENABLED => Some(true),
            MSSQL_SQLCMD_TNIR_DISABLED => Some(false),
            _ => None,
        },
        client_certificate_set: input.client_certificate_set,
    };
    let mut report = diagnostics::run(request);
    // An empty version would leave a dangling "; sqlcmd " on the Client line.
    report.sqlcmd_version = Some(input.version).filter(|version| !version.is_empty());
    let text = if input.json {
        // These view types cannot fail to serialize; if they did, the FFI
        // boundary reports the panic as an internal error.
        diagnostics::report::json(&report).expect("a report always serializes")
    } else {
        diagnostics::report::text(&report)
    };
    Some((text, report.exit_code()))
}

/// 32-bit builds have no diagnose: `mssql-tds` is 64-bit only.
#[cfg(not(target_pointer_width = "64"))]
fn diagnose(_input: DiagnosticsInput) -> Option<(String, i32)> {
    None
}
/// Cancels the diagnosis [`mssql_sqlcmd_diagnostics_run`] is running: it
/// returns soon after with the checks that finished, the others skipped as
/// canceled, and exit code 4. Callable from any thread, a console control or
/// signal handler included (it only updates an atomic, without locking).
/// Does nothing when no diagnosis is running, and never cancels a later one. 32-bit builds return
/// [`MSSQL_SQLCMD_UNSUPPORTED`].
#[unsafe(no_mangle)]
pub extern "C" fn mssql_sqlcmd_diagnostics_cancel() -> i32 {
    #[cfg(target_pointer_width = "64")]
    {
        crate::diagnostics::cancel();
        MSSQL_SQLCMD_OK
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        MSSQL_SQLCMD_UNSUPPORTED
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_crate_version() {
        // SAFETY: `mssql_sqlcmd_version` returns a static NUL-terminated string.
        let version = unsafe { std::ffi::CStr::from_ptr(mssql_sqlcmd_version()) };
        assert_eq!(version.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    }

    fn utf16(value: &str) -> Vec<u16> {
        value.encode_utf16().collect()
    }

    fn text(units: &[u16]) -> MssqlSqlcmdText {
        MssqlSqlcmdText {
            data: units.as_ptr(),
            len: units.len(),
        }
    }

    const NULL_TEXT: MssqlSqlcmdText = MssqlSqlcmdText {
        data: std::ptr::null(),
        len: 0,
    };

    const NO_CONNECTION: MssqlSqlcmdConnection = MssqlSqlcmdConnection {
        server: NULL_TEXT,
        database: NULL_TEXT,
        authentication: NULL_TEXT,
        encrypt: 0,
        encrypt_mode: NULL_TEXT,
        trust_server_certificate: -1,
        user: NULL_TEXT,
    };

    fn column(name: &[u16], driver_type: &[u16], size: i64) -> MssqlSqlcmdColumn {
        MssqlSqlcmdColumn {
            name: text(name),
            driver_type: text(driver_type),
            size,
            precision: -1,
            scale: -1,
            nullable: -1,
        }
    }

    fn render_with(
        document: *mut MssqlSqlcmdJsonDocument,
        connection: MssqlSqlcmdConnection,
        exit_code: i32,
        end: i32,
    ) -> String {
        let version = utf16("18.5");
        let mut out = std::ptr::null();
        let mut out_len = 0;
        // SAFETY: test pointers are valid for the call.
        let status = unsafe {
            mssql_sqlcmd_json_render(
                document,
                text(&version),
                connection,
                exit_code,
                end,
                &mut out,
                &mut out_len,
            )
        };
        assert_eq!(status, MSSQL_SQLCMD_OK);
        // SAFETY: `out` holds `out_len` values until it is freed below.
        let rendered =
            String::from_utf16(unsafe { std::slice::from_raw_parts(out, out_len) }).unwrap();
        // SAFETY: exactly what render returned, freed once.
        unsafe { mssql_sqlcmd_free_text(out, out_len) };
        let mut written = Collected::default();
        let status = write_with(document, connection, exit_code, end, &mut written);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(
            without_durations(&written.texts().concat()),
            without_durations(&rendered)
        );
        rendered
    }

    /// The pieces [`mssql_sqlcmd_json_write`] hands over, until the callback
    /// fails with the status in `refuse` at the piece with that index.
    #[derive(Default)]
    struct Collected {
        pieces: Vec<Vec<u16>>,
        refuse: Option<(usize, i32)>,
    }

    impl Collected {
        /// Each piece decoded on its own, so a surrogate pair split between two
        /// pieces fails here.
        fn texts(&self) -> Vec<String> {
            self.pieces
                .iter()
                .map(|piece| String::from_utf16(piece).unwrap())
                .collect()
        }

        fn sizes(&self) -> Vec<usize> {
            self.pieces.iter().map(Vec::len).collect()
        }
    }

    /// # Safety
    /// `context` must point to a live [`Collected`], and `piece` must be valid
    /// for the call.
    unsafe extern "C" fn collect(context: *mut std::ffi::c_void, piece: MssqlSqlcmdText) -> i32 {
        // SAFETY: forwarded from the caller's guarantees; nothing else uses the
        // Collected during the call.
        let (collected, piece) = unsafe {
            (
                &mut *context.cast::<Collected>(),
                std::slice::from_raw_parts(piece.data, piece.len),
            )
        };
        let index = collected.pieces.len();
        collected.pieces.push(piece.to_vec());
        match collected.refuse {
            Some((refused, status)) if refused == index => status,
            _ => MSSQL_SQLCMD_OK,
        }
    }

    fn write_with(
        document: *mut MssqlSqlcmdJsonDocument,
        connection: MssqlSqlcmdConnection,
        exit_code: i32,
        end: i32,
        collected: &mut Collected,
    ) -> i32 {
        let version = utf16("18.5");
        // SAFETY: test pointers are valid for the call, and `collect` takes the
        // Collected it is given.
        unsafe {
            mssql_sqlcmd_json_write(
                document,
                text(&version),
                connection,
                exit_code,
                end,
                Some(collect),
                std::ptr::from_mut(collected).cast(),
            )
        }
    }

    /// The text with every `durationMs`, which depends on when a document is
    /// rendered, set to 0.
    fn without_durations(json: &str) -> String {
        let mut parts = json.split("\"durationMs\": ");
        let mut text = parts.next().unwrap_or_default().to_string();
        for part in parts {
            text.push_str("\"durationMs\": 0");
            text.push_str(part.trim_start_matches(|c: char| c.is_ascii_digit()));
        }
        text
    }

    /// A message with only its text and the required numbers set.
    fn message(is_error: i32, text_units: &[u16]) -> MssqlSqlcmdMessage {
        MssqlSqlcmdMessage {
            is_error,
            number: 0,
            severity: 0,
            state: 1,
            line: 0,
            server: NULL_TEXT,
            procedure: NULL_TEXT,
            source: NULL_TEXT,
            sql_state: NULL_TEXT,
            text: text(text_units),
            category: MSSQL_SQLCMD_CATEGORY_DERIVE,
        }
    }

    fn render(document: *mut MssqlSqlcmdJsonDocument, connection: MssqlSqlcmdConnection) -> String {
        render_with(document, connection, 0, MSSQL_SQLCMD_RUN_FINISHED)
    }

    /// The `output` array of a rendered document, from its opening bracket.
    fn output(rendered: &str) -> &str {
        rendered.split_once("\"output\": ").unwrap().1
    }

    /// Starts a result set whose columns have only a name.
    fn begin_result_set(document: *mut MssqlSqlcmdJsonDocument, names: &[&str]) {
        let names: Vec<_> = names.iter().map(|name| utf16(name)).collect();
        let columns: Vec<_> = names.iter().map(|name| column(name, &[], -1)).collect();
        // SAFETY: the columns and their names outlive the call.
        let status = unsafe {
            mssql_sqlcmd_json_begin_result_set(document, columns.as_ptr(), columns.len())
        };
        assert_eq!(status, MSSQL_SQLCMD_OK);
    }

    fn add_row(document: *mut MssqlSqlcmdJsonDocument, values: &[Option<&str>]) {
        let values: Vec<_> = values.iter().map(|value| value.map(utf16)).collect();
        let texts: Vec<_> = values
            .iter()
            .map(|value| value.as_deref().map_or(NULL_TEXT, text))
            .collect();
        // SAFETY: the texts outlive the call.
        let status = unsafe { mssql_sqlcmd_json_add_row(document, texts.as_ptr(), texts.len()) };
        assert_eq!(status, MSSQL_SQLCMD_OK);
    }

    fn end_result_set(document: *mut MssqlSqlcmdJsonDocument, count: Option<i64>) {
        // SAFETY: a live handle, used by this call only.
        let status = unsafe {
            mssql_sqlcmd_json_end_result_set(
                document,
                i32::from(count.is_some()),
                count.unwrap_or(0),
            )
        };
        assert_eq!(status, MSSQL_SQLCMD_OK);
    }

    #[test]
    fn native_batch_statistics_validate_state_and_render_after_end_batch() {
        let document = mssql_sqlcmd_json_new();
        // SAFETY: the live document is freed once after these calls.
        unsafe {
            assert_eq!(
                mssql_sqlcmd_json_set_batch_statistics(std::ptr::null_mut(), 0, 1, 1, 1.0, 1000.0),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_set_batch_statistics(document, 0, 1, 1, 1.0, 1000.0),
                MSSQL_SQLCMD_INVALID_STATE
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_batch(document, NULL_TEXT),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(mssql_sqlcmd_json_end_batch(document), MSSQL_SQLCMD_OK);
            assert_eq!(
                mssql_sqlcmd_json_set_batch_statistics(document, 0, 0, 1, 1.0, 1000.0),
                MSSQL_SQLCMD_INVALID_STATE
            );
            assert_eq!(
                mssql_sqlcmd_json_set_batch_statistics(document, 0, 1, 1, f64::NAN, 1000.0),
                MSSQL_SQLCMD_INVALID_STATE
            );
            assert_eq!(
                mssql_sqlcmd_json_set_batch_statistics(document, 0, 1, 1, 1.0, 1000.0),
                MSSQL_SQLCMD_OK
            );
        }
        let rendered = render(
            document,
            MssqlSqlcmdConnection {
                server: NULL_TEXT,
                database: NULL_TEXT,
                authentication: NULL_TEXT,
                encrypt: -1,
                encrypt_mode: NULL_TEXT,
                trust_server_certificate: -1,
                user: NULL_TEXT,
            },
        );
        assert!(rendered.contains("\"statistics\":"));
        assert!(rendered.contains("\"packetSize\": null"));
        // SAFETY: this is the live allocation above, freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
    }

    /// The full sequence a native caller makes: values in as UTF-16, the
    /// document out as UTF-16, NULL kept apart from text.
    #[test]
    fn a_native_caller_builds_and_renders_a_document() {
        let document = mssql_sqlcmd_json_new();
        let (id, name, int, nvarchar) =
            (utf16("id"), utf16("name"), utf16("int"), utf16("nvarchar"));
        let (one, a, batch) = (utf16("1"), utf16("é"), utf16("SELECT 1"));
        // Both nullability answers the driver gives, so each mapping is pinned.
        let columns = [
            MssqlSqlcmdColumn {
                nullable: 0,
                ..column(&id, &int, 4)
            },
            MssqlSqlcmdColumn {
                nullable: 1,
                ..column(&name, &nvarchar, 50)
            },
        ];
        let empty = utf16("");
        let row = [text(&one), NULL_TEXT];
        let row2 = [text(&one), text(&a)];
        // An empty row value is the empty string, unlike other empty texts.
        let row3 = [text(&empty), NULL_TEXT];
        let (message_text, procedure, db01, sql_state) =
            (utf16("boom"), utf16("p"), utf16("db01"), utf16("42000"));
        let (server, server_version) = (utf16("localhost"), utf16("17.00.1000"));
        let (database, authentication) = (utf16("master"), utf16("SqlPassword"));
        let encrypt_mode = utf16("mandatory");
        let user = utf16("app");
        // SAFETY: test pointers are valid for each call.
        unsafe {
            assert_eq!(mssql_sqlcmd_json_connecting(document), MSSQL_SQLCMD_OK);
            assert_eq!(
                mssql_sqlcmd_json_connected(document, text(&server_version)),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_batch(document, text(&batch)),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, columns.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, row.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, row2.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, row3.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_end_result_set(document, 1, 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_rows_affected(document, 3),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(
                    document,
                    &MssqlSqlcmdMessage {
                        number: 50000,
                        severity: 16,
                        line: 2,
                        server: text(&db01),
                        procedure: text(&procedure),
                        sql_state: text(&sql_state),
                        ..message(1, &message_text)
                    }
                ),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(mssql_sqlcmd_json_end_batch(document), MSSQL_SQLCMD_OK);
        }

        let rendered = render_with(
            document,
            MssqlSqlcmdConnection {
                server: text(&server),
                database: text(&database),
                authentication: text(&authentication),
                encrypt: 1,
                encrypt_mode: text(&encrypt_mode),
                trust_server_certificate: 0,
                user: text(&user),
            },
            1,
            MSSQL_SQLCMD_RUN_FINISHED,
        );
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };

        for expected in [
            "\"contractVersion\": \"1.0\"",
            "\"server\": \"localhost\"",
            "\"database\": \"master\"",
            "\"authentication\": \"SqlPassword\",\n    \"user\": \"app\",\n    \"encrypt\": true,\n    \"encryptMode\": \"mandatory\",\n    \"trustServerCertificate\": false",
            "\"serverVersion\": \"17.00.1000\"",
            "\"connectMs\": ",
            "\"startTime\": \"",
            "\"durationMs\": ",
            "\"executionStatus\": \"completed\",\n  \"operationOutcome\": \"failed\",\n  \"exitCode\": 1",
            "\"type\": \"batch\",\n      \"index\": 1,\n      \"durationMs\": ",
            "\"text\": \"SELECT 1\"",
            "\"rowsAffected\": 2",
            "\"count\": 3",
            "\"number\": 50000,\n      \"severity\": 16,\n      \"state\": 1,\n      \"server\": \"db01\",\n      \"procedure\": \"p\",\n      \"line\": 2,\n      \"sqlState\": \"42000\",\n      \"category\": \"query\",\n      \"text\": \"boom\"",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in {rendered}"
            );
        }
        let document: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let result_set = &document["output"][1];
        assert_eq!(
            result_set["columns"],
            serde_json::json!([
                { "ordinal": 0, "name": "id", "driverType": "int", "size": 4, "nullable": false },
                { "ordinal": 1, "name": "name", "driverType": "nvarchar", "size": 50, "nullable": true }
            ]),
            "{rendered}"
        );
        assert_eq!(
            result_set["rows"],
            serde_json::json!([["1", null], ["1", "é"], ["", null]]),
            "{rendered}"
        );
    }

    /// Every kind of value a row can hold, beside the JSON text it becomes.
    #[test]
    fn row_values_are_written_as_json_strings() {
        let cases = [
            (None, "null"),
            (Some(""), r#""""#),
            (Some("NULL"), r#""NULL""#),
            (Some(r#"say "hi""#), r#""say \"hi\"""#),
            (Some(r"C:\temp\"), r#""C:\\temp\\""#),
            (Some("\u{8}\t\n\u{b}\u{c}\r"), r#""\b\t\n\u000b\f\r""#),
            (Some("\0\u{1}\u{1f}"), r#""\u0000\u0001\u001f""#),
            (
                Some("a/b\u{7f}\u{85}\u{2028}"),
                "\"a/b\u{7f}\u{85}\u{2028}\"",
            ),
            (Some("é漢字😀"), "\"é漢字😀\""),
        ];
        let document = mssql_sqlcmd_json_new();
        begin_result_set(document, &["v"]);
        for (value, _) in cases {
            add_row(document, &[value]);
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let rows = cases
            .map(|(_, json)| format!("        [{json}]"))
            .join(",\n");
        assert!(
            rendered.ends_with(&format!("\"rows\": [\n{rows}\n      ]\n    }}\n  ]\n}}\n")),
            "{rendered}"
        );
    }

    /// Result sets with rows, without rows and without columns, one of them
    /// interrupted by a message and one still open when rendered.
    #[test]
    fn each_result_set_keeps_its_own_rows() {
        let document = mssql_sqlcmd_json_new();
        let warning = utf16("between two rows");
        begin_result_set(document, &["a", "b"]);
        add_row(document, &[Some("1"), None]);
        // SAFETY: the message and its text outlive the call.
        let status = unsafe { mssql_sqlcmd_json_add_message(document, &message(0, &warning)) };
        assert_eq!(status, MSSQL_SQLCMD_OK);
        add_row(document, &[Some("2"), Some("x")]);
        end_result_set(document, Some(2));
        begin_result_set(document, &["none"]);
        end_result_set(document, Some(0));
        begin_result_set(document, &[]);
        add_row(document, &[]);
        add_row(document, &[]);
        end_result_set(document, None);
        begin_result_set(document, &["c"]);
        add_row(document, &[Some("3")]);
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        assert_eq!(
            output(&rendered),
            r#"[
    {
      "type": "resultSet",
      "columns": [
        { "ordinal": 0, "name": "a" },
        { "ordinal": 1, "name": "b" }
      ],
      "rows": [
        ["1", null],
        ["2", "x"]
      ],
      "rowsAffected": 2
    },
    {
      "type": "message",
      "text": "between two rows"
    },
    {
      "type": "resultSet",
      "columns": [
        { "ordinal": 0, "name": "none" }
      ],
      "rows": [],
      "rowsAffected": 0
    },
    {
      "type": "resultSet",
      "columns": [],
      "rows": [
        [],
        []
      ]
    },
    {
      "type": "resultSet",
      "columns": [
        { "ordinal": 0, "name": "c" }
      ],
      "rows": [
        ["3"]
      ]
    }
  ]
}
"#
        );
    }

    /// A nullability the driver does not know leaves `nullable` out; precision
    /// and scale cross as given, a scale of 0 included.
    #[test]
    fn column_details_cross_as_the_driver_gives_them() {
        let document = mssql_sqlcmd_json_new();
        let (id, int, amount, decimal) =
            (utf16("id"), utf16("int"), utf16("amount"), utf16("decimal"));
        let columns = [
            column(&id, &int, 4),
            MssqlSqlcmdColumn {
                precision: 10,
                scale: 0,
                ..column(&amount, &decimal, 10)
            },
        ];
        // SAFETY: test pointers are valid for the call.
        let status = unsafe { mssql_sqlcmd_json_begin_result_set(document, columns.as_ptr(), 2) };
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            parsed["output"][0]["columns"],
            serde_json::json!([
                { "ordinal": 0, "name": "id", "driverType": "int", "size": 4 },
                {
                    "ordinal": 1, "name": "amount", "driverType": "decimal", "size": 10,
                    "precision": 10, "scale": 0
                }
            ]),
            "{rendered}"
        );
    }

    /// A null or empty batch text leaves the text out; an empty or null server version,
    /// and an empty or null optional message field, or a line of 0, are absent.
    #[test]
    fn absent_optional_values_are_left_out() {
        let document = mssql_sqlcmd_json_new();
        let (empty, hi) = (utf16(""), utf16("hi"));
        // SAFETY: test pointers are valid for each call.
        unsafe {
            mssql_sqlcmd_json_connected(document, text(&empty));
            mssql_sqlcmd_json_begin_batch(document, NULL_TEXT);
            mssql_sqlcmd_json_begin_batch(document, text(&empty));
            let mut entry = message(0, &hi);
            entry.server = text(&empty);
            entry.procedure = text(&empty);
            mssql_sqlcmd_json_add_message(document, &entry);
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let batches: Vec<_> = parsed["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["type"] == "batch")
            .collect();
        assert_eq!(batches.len(), 2, "{rendered}");
        for batch in batches {
            assert!(batch.get("text").is_none(), "batch text in {rendered}");
        }
        let entry = rendered.split("\"type\": \"message\"").nth(1).unwrap();
        for absent in [
            "\"line\"",
            "\"procedure\"",
            "\"server\"",
            "\"source\"",
            "\"sqlState\"",
        ] {
            assert!(!entry.contains(absent), "{absent} in {rendered}");
        }
        assert!(entry.contains("\"text\": \"hi\""), "{rendered}");
        assert!(!rendered.contains("serverVersion"), "{rendered}");
        assert!(rendered.contains("\"connectMs\": "), "{rendered}");
        assert!(
            rendered.contains("\"operationOutcome\": \"succeeded\""),
            "{rendered}"
        );
    }

    /// An empty connection text or column type is unknown, as a null one is:
    /// `null` in the connection, left out of the column.
    #[test]
    fn empty_connection_texts_and_type_names_are_absent() {
        let (empty, v) = (utf16(""), utf16("v"));
        let document = mssql_sqlcmd_json_new();
        // SAFETY: test pointers are valid for the call.
        let status = unsafe {
            mssql_sqlcmd_json_begin_result_set(document, [column(&v, &empty, -1)].as_ptr(), 1)
        };
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let rendered = render(
            document,
            MssqlSqlcmdConnection {
                server: text(&empty),
                database: text(&empty),
                authentication: text(&empty),
                encrypt: 0,
                encrypt_mode: text(&empty),
                trust_server_certificate: -1,
                user: text(&empty),
            },
        );
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        for expected in ["\"server\": null", "\"authentication\": null"] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in {rendered}"
            );
        }
        // An unknown database and user are left out, not null.
        assert!(!rendered.contains("\"database\""), "{rendered}");
        assert!(!rendered.contains("\"user\""), "{rendered}");
        let document: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            document["output"][0]["columns"],
            serde_json::json!([{ "ordinal": 0, "name": "v" }]),
            "{rendered}"
        );
    }
    #[test]
    fn every_run_end_value_maps_to_its_end() {
        assert_eq!(
            run_end_from(MSSQL_SQLCMD_RUN_FINISHED),
            Some(RunEnd::Finished)
        );
        assert_eq!(
            run_end_from(MSSQL_SQLCMD_RUN_CANCELED),
            Some(RunEnd::Canceled)
        );
        assert_eq!(
            run_end_from(MSSQL_SQLCMD_RUN_INVALID_INVOCATION),
            Some(RunEnd::InvalidInvocation)
        );
        assert_eq!(run_end_from(3), None);
        assert_eq!(run_end_from(-1), None);
    }

    /// Each run end reaches the document's statuses through the ABI.
    #[test]
    fn the_run_end_and_exit_code_decide_the_statuses() {
        for (end, exit_code, expected) in [
            (
                MSSQL_SQLCMD_RUN_FINISHED,
                0,
                "\"completed\",\n  \"operationOutcome\": \"succeeded\"",
            ),
            (
                MSSQL_SQLCMD_RUN_FINISHED,
                1,
                "\"completed\",\n  \"operationOutcome\": \"failed\"",
            ),
            (
                MSSQL_SQLCMD_RUN_CANCELED,
                0,
                "\"canceled\",\n  \"operationOutcome\": \"canceled\"",
            ),
            (
                MSSQL_SQLCMD_RUN_INVALID_INVOCATION,
                1,
                "\"invalidInvocation\",\n  \"operationOutcome\": \"notExecuted\"",
            ),
        ] {
            let document = mssql_sqlcmd_json_new();
            let rendered = render_with(document, NO_CONNECTION, exit_code, end);
            // SAFETY: freed once.
            unsafe { mssql_sqlcmd_json_free(document) };
            assert!(
                rendered.contains(&format!("\"executionStatus\": {expected}")),
                "{rendered}"
            );
            assert!(!rendered.contains("failure"), "{rendered}");
        }
    }

    /// A surrogate pair that does not fit in a piece starts the next one. Any
    /// other piece but the last is full, also when its text takes more bytes in
    /// UTF-8 than it has units, and no empty piece follows a full one.
    #[test]
    fn pieces_are_full_but_never_split_a_surrogate_pair() {
        let a = |count| "a".repeat(count);
        let euros = |count| "€".repeat(count);
        for (written, expected) in [
            (
                a(PIECE_UNITS - 1) + "😀b",
                vec![a(PIECE_UNITS - 1), "😀b".to_string()],
            ),
            (a(PIECE_UNITS - 2) + "😀", vec![a(PIECE_UNITS - 2) + "😀"]),
            (a(PIECE_UNITS), vec![a(PIECE_UNITS)]),
            (
                a(2 * PIECE_UNITS + 1),
                vec![a(PIECE_UNITS), a(PIECE_UNITS), a(1)],
            ),
            (euros(PIECE_UNITS + 1), vec![euros(PIECE_UNITS), euros(1)]),
        ] {
            let mut collected = Collected::default();
            let mut pieces = Pieces::new(collect, std::ptr::from_mut(&mut collected).cast());
            io::Write::write_all(&mut pieces, written.as_bytes()).unwrap();
            io::Write::flush(&mut pieces).unwrap();
            assert!(collected.texts() == expected, "{:?}", collected.sizes());
        }
    }

    /// Bytes that are not UTF-8 are an error of the rendering, not replaced and
    /// not blamed on the callback, which gets no empty piece either.
    #[test]
    fn pieces_reject_bytes_that_are_not_text() {
        let mut collected = Collected::default();
        let mut pieces = Pieces::new(collect, std::ptr::from_mut(&mut collected).cast());
        assert!(io::Write::write_all(&mut pieces, b"a\xff").is_err());
        assert_eq!(pieces.failure, MSSQL_SQLCMD_INTERNAL_ERROR);
        io::Write::flush(&mut pieces).unwrap();
        assert!(collected.pieces.is_empty());
    }

    /// A document with three pieces. Before the value, the text has a few
    /// hundred units. Then come 20,000 pairs, an `a` and 20,000 more pairs, so
    /// the second piece ends inside the second run of pairs, after an odd
    /// number of units.
    fn document_in_three_pieces() -> (*mut MssqlSqlcmdJsonDocument, String) {
        let pairs = "😀".repeat(20_000);
        let value = format!("{pairs}a{pairs}");
        let document = mssql_sqlcmd_json_new();
        begin_result_set(document, &["v"]);
        add_row(document, &[Some(&value)]);
        (document, value)
    }

    #[test]
    fn a_large_document_is_written_in_whole_pieces() {
        let (document, value) = document_in_three_pieces();
        let rendered = render(document, NO_CONNECTION);
        let mut collected = Collected::default();
        let status = write_with(
            document,
            NO_CONNECTION,
            0,
            MSSQL_SQLCMD_RUN_FINISHED,
            &mut collected,
        );
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let sizes = collected.sizes();
        assert_eq!(sizes.len(), 3, "{sizes:?}");
        // The header promises at most 32,768 code units.
        assert!((32_767..=32_768).contains(&sizes[0]), "{sizes:?}");
        assert_eq!(sizes[1], 32_767, "{sizes:?}");
        let written = collected.texts().concat();
        assert!(
            written.ends_with(&format!(
                "\"rows\": [\n        [\"{value}\"]\n      ]\n    }}\n  ]\n}}\n"
            )),
            "{sizes:?}"
        );
        assert!(without_durations(&written) == without_durations(&rendered));
    }

    /// Whichever piece the callback cannot write, and whatever it returns, the
    /// write stops there and says so; the document is unchanged.
    #[test]
    fn a_piece_that_cannot_be_written_stops_the_write() {
        let (large, _) = document_in_three_pieces();
        let small = mssql_sqlcmd_json_new();
        for (document, index, status) in [
            (large, 0, -1),
            (large, 1, 1),
            (large, 2, i32::MIN),
            (small, 0, MSSQL_SQLCMD_WRITE_FAILED),
        ] {
            let before = render(document, NO_CONNECTION);
            let mut collected = Collected {
                refuse: Some((index, status)),
                ..Collected::default()
            };
            let status = write_with(
                document,
                NO_CONNECTION,
                0,
                MSSQL_SQLCMD_RUN_FINISHED,
                &mut collected,
            );
            assert_eq!(status, MSSQL_SQLCMD_WRITE_FAILED);
            assert_eq!(collected.pieces.len(), index + 1);
            assert!(
                without_durations(&render(document, NO_CONNECTION)) == without_durations(&before)
            );
        }
        for document in [large, small] {
            // SAFETY: each is freed once.
            unsafe { mssql_sqlcmd_json_free(document) };
        }
    }

    /// Inputs that cannot be used are reported before the callback is called.
    #[test]
    fn a_write_with_unusable_inputs_hands_over_nothing() {
        let document = mssql_sqlcmd_json_new();
        let version = utf16("18.5");
        let version = text(&version);
        let finished = MSSQL_SQLCMD_RUN_FINISHED;
        for (document, version, end, write, expected) in [
            (
                std::ptr::null_mut(),
                version,
                finished,
                Some(collect as MssqlSqlcmdWriteTextFn),
                MSSQL_SQLCMD_NULL_ARGUMENT,
            ),
            (
                document,
                NULL_TEXT,
                finished,
                Some(collect),
                MSSQL_SQLCMD_NULL_ARGUMENT,
            ),
            (
                document,
                version,
                99,
                Some(collect),
                MSSQL_SQLCMD_INVALID_ARGUMENT,
            ),
            (
                document,
                version,
                finished,
                None,
                MSSQL_SQLCMD_NULL_ARGUMENT,
            ),
        ] {
            let mut collected = Collected::default();
            // SAFETY: test pointers are valid for the call; nulls are what is
            // under test.
            let status = unsafe {
                mssql_sqlcmd_json_write(
                    document,
                    version,
                    NO_CONNECTION,
                    0,
                    end,
                    write,
                    std::ptr::from_mut(&mut collected).cast(),
                )
            };
            assert_eq!(status, expected);
            assert!(collected.pieces.is_empty());
        }
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
    }

    #[test]
    fn an_unknown_run_end_is_rejected_and_clears_the_outputs() {
        let document = mssql_sqlcmd_json_new();
        let version = utf16("18.5");
        let mut out = std::ptr::NonNull::<u16>::dangling().as_ptr().cast_const();
        let mut out_len = 42;
        // SAFETY: test pointers are valid for the call.
        let status = unsafe {
            mssql_sqlcmd_json_render(
                document,
                text(&version),
                NO_CONNECTION,
                1,
                99,
                &mut out,
                &mut out_len,
            )
        };
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        assert_eq!(status, MSSQL_SQLCMD_INVALID_ARGUMENT);
        assert!(out.is_null());
        assert_eq!(out_len, 0);
    }

    /// The native caller's discovery: names in as UTF-16, one entry out; null
    /// and zero-count lists, a null name, invalid UTF-16 and a failed
    /// discovery.
    #[test]
    fn a_native_caller_adds_a_server_list() {
        let document = mssql_sqlcmd_json_new();
        let host = utf16("HOST1");
        let instance = utf16("HOST2\\INST");
        let unicode = utf16("Ünïcode \"😀\"");
        let empty = utf16("");
        let lone_surrogate = [0x0041, 0xD800, 0x0042];
        let servers = [
            text(&host),
            text(&instance),
            text(&host),
            text(&unicode),
            text(&empty),
            text(&lone_surrogate),
        ];
        let with_null = [text(&host), NULL_TEXT];
        // SAFETY: test pointers are valid for each call.
        unsafe {
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(document, std::ptr::null(), 3),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(document, with_null.as_ptr(), 2),
                MSSQL_SQLCMD_NULL_ARGUMENT,
                "a name cannot be absent, and nothing is recorded"
            );
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(document, std::ptr::null(), 0),
                MSSQL_SQLCMD_OK,
                "an empty list may be null"
            );
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(document, servers.as_ptr(), 0),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(document, servers.as_ptr(), servers.len()),
                MSSQL_SQLCMD_OK
            );
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let output =
            serde_json::from_str::<serde_json::Value>(&rendered).unwrap()["output"].clone();
        assert_eq!(
            output,
            serde_json::json!([
                { "type": "serverList", "servers": [] },
                { "type": "serverList", "servers": [] },
                {
                    "type": "serverList",
                    "servers": [
                        "HOST1", "HOST2\\INST", "HOST1", "Ünïcode \"😀\"", "", "A\u{FFFD}B"
                    ]
                }
            ])
        );
        assert!(rendered.contains("\"server\": null"), "{rendered}");
        assert!(rendered.contains("\"servers\": []"), "{rendered}");
    }

    /// A failed discovery is reported through errors alone, beside a document
    /// that found servers.
    #[test]
    fn a_failed_discovery_is_errors_and_no_server_list() {
        let (found, failed) = (mssql_sqlcmd_json_new(), mssql_sqlcmd_json_new());
        let (host, instance) = (utf16("HOST1"), utf16("HOST2\\INST"));
        let (source, reason) = (
            utf16("Microsoft ODBC Driver 18 for SQL Server"),
            utf16("Unable to browse for servers."),
        );
        let servers = [text(&host), text(&instance)];
        // SAFETY: test pointers are valid for each call.
        unsafe {
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(found, servers.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(
                    failed,
                    &MssqlSqlcmdMessage {
                        source: text(&source),
                        ..message(1, &reason)
                    }
                ),
                MSSQL_SQLCMD_OK
            );
        }
        let found_json = render(found, NO_CONNECTION);
        let failed_json = render_with(failed, NO_CONNECTION, 1, MSSQL_SQLCMD_RUN_FINISHED);
        // SAFETY: each freed once.
        unsafe {
            mssql_sqlcmd_json_free(found);
            mssql_sqlcmd_json_free(failed);
        }
        assert!(
            found_json.contains(
                "\"operationOutcome\": \"succeeded\",\n  \"exitCode\": 0,\n  \"output\": [\n    \
                 {\n      \"type\": \"serverList\",\n      \"servers\": [\n        \"HOST1\",\n        \
                 \"HOST2\\\\INST\"\n      ]\n    }\n  ]\n}\n"
            ),
            "{found_json}"
        );
        assert!(!failed_json.contains("serverList"), "{failed_json}");
        assert!(
            failed_json.contains(
                "\"operationOutcome\": \"failed\",\n  \"exitCode\": 1,\n  \"output\": [\n    \
                 {\n      \"type\": \"error\",\n      \
                 \"source\": \"Microsoft ODBC Driver 18 for SQL Server\",\n      \
                 \"text\": \"Unable to browse for servers.\"\n    }\n  ]\n}\n"
            ),
            "{failed_json}"
        );
    }

    /// A caller that knows an error's class passes it; one it leaves at 0 is
    /// derived from the SQLSTATE and the connection phase.
    #[test]
    fn an_errors_category_is_given_or_derived() {
        let document = mssql_sqlcmd_json_new();
        let (refused, timeout, own) = (utf16("refused"), utf16("timed out"), utf16("no"));
        let (source, hyt00, sqlcmd) = (utf16("driver"), utf16("HYT00"), utf16("Sqlcmd"));
        // SAFETY: test pointers are valid for each call.
        unsafe {
            assert_eq!(mssql_sqlcmd_json_connecting(document), MSSQL_SQLCMD_OK);
            assert_eq!(
                mssql_sqlcmd_json_add_message(
                    document,
                    &MssqlSqlcmdMessage {
                        source: text(&sqlcmd),
                        category: MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION,
                        ..message(1, &refused)
                    }
                ),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(
                    document,
                    &MssqlSqlcmdMessage {
                        source: text(&source),
                        sql_state: text(&hyt00),
                        ..message(1, &timeout)
                    }
                ),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(document, &message(1, &own)),
                MSSQL_SQLCMD_OK
            );
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let categories: Vec<_> = parsed["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["category"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            categories,
            ["unsupportedOperation", "timeout", "connection"],
            "{rendered}"
        );
        assert_eq!(parsed["operationOutcome"], "failed");
        assert_eq!(parsed["output"][1]["sqlState"], "HYT00");
    }

    /// A category that is none of `MSSQL_SQLCMD_CATEGORY_*` is the caller's
    /// mistake, reported and not recorded, as an unknown run end is.
    #[test]
    fn an_unknown_category_is_an_invalid_argument() {
        let document = mssql_sqlcmd_json_new();
        let body = utf16("boom");
        for category in [-1, 7] {
            // SAFETY: test pointers are valid for each call.
            let status = unsafe {
                mssql_sqlcmd_json_add_message(
                    document,
                    &MssqlSqlcmdMessage {
                        category,
                        ..message(1, &body)
                    },
                )
            };
            assert_eq!(status, MSSQL_SQLCMD_INVALID_ARGUMENT, "{category}");
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert!(
            parsed["output"].as_array().unwrap().is_empty(),
            "{rendered}"
        );
        for (code, expected) in [
            (MSSQL_SQLCMD_CATEGORY_DERIVE, None),
            (
                MSSQL_SQLCMD_CATEGORY_CONNECTION,
                Some(ErrorCategory::Connection),
            ),
            (
                MSSQL_SQLCMD_CATEGORY_AUTHENTICATION,
                Some(ErrorCategory::Authentication),
            ),
            (MSSQL_SQLCMD_CATEGORY_QUERY, Some(ErrorCategory::Query)),
            (
                MSSQL_SQLCMD_CATEGORY_CANCELLATION,
                Some(ErrorCategory::Cancellation),
            ),
            (MSSQL_SQLCMD_CATEGORY_TIMEOUT, Some(ErrorCategory::Timeout)),
            (
                MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION,
                Some(ErrorCategory::UnsupportedOperation),
            ),
        ] {
            assert_eq!(category_from(code), Some(expected), "{code}");
        }
        assert_eq!(category_from(-1), None);
        assert_eq!(category_from(7), None);
    }

    #[test]
    fn null_arguments_are_reported_not_dereferenced() {
        let one = utf16("1");
        let row = [text(&one)];
        let entry = message(1, &one);
        // SAFETY: null handles and pointers are what is under test.
        unsafe {
            // A null handle is reported for every entry point that takes one,
            // before any other input is read.
            assert_eq!(
                mssql_sqlcmd_json_add_row(std::ptr::null_mut(), row.as_ptr(), 1),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_add_server_list(std::ptr::null_mut(), row.as_ptr(), 1),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_connecting(std::ptr::null_mut()),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_connected(std::ptr::null_mut(), text(&one)),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_batch(std::ptr::null_mut(), text(&one)),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_end_batch(std::ptr::null_mut()),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_end_result_set(std::ptr::null_mut(), 0, 0),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_add_rows_affected(std::ptr::null_mut(), 1),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(std::ptr::null_mut(), std::ptr::null(), 0),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(std::ptr::null_mut(), &entry),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            let document = mssql_sqlcmd_json_new();
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, std::ptr::null(), 1),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, std::ptr::null(), 0),
                MSSQL_SQLCMD_OK,
                "an empty column list may be null"
            );
            assert_eq!(
                mssql_sqlcmd_json_end_result_set(document, 0, 0),
                MSSQL_SQLCMD_OK
            );
            let bare = MssqlSqlcmdColumn {
                name: NULL_TEXT,
                driver_type: NULL_TEXT,
                ..column(&one, &one, -1)
            };
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, [bare].as_ptr(), 1),
                MSSQL_SQLCMD_OK,
                "a column needs neither a name nor any metadata"
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(document, std::ptr::null()),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_add_message(document, &message(1, &[])),
                MSSQL_SQLCMD_OK,
                "an empty text is a text"
            );
            let no_text = MssqlSqlcmdMessage {
                text: NULL_TEXT,
                ..entry
            };
            assert_eq!(
                mssql_sqlcmd_json_add_message(document, &no_text),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_render(
                    document,
                    text(&one),
                    NO_CONNECTION,
                    0,
                    MSSQL_SQLCMD_RUN_FINISHED,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(
                mssql_sqlcmd_json_write(
                    std::ptr::null_mut(),
                    text(&one),
                    NO_CONNECTION,
                    0,
                    MSSQL_SQLCMD_RUN_FINISHED,
                    None,
                    std::ptr::null_mut(),
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            mssql_sqlcmd_json_free(document);
            mssql_sqlcmd_json_free(std::ptr::null_mut());
            mssql_sqlcmd_free_text(std::ptr::null(), 0);
        }
    }
    #[test]
    fn rows_and_counts_that_do_not_fit_the_result_set_are_rejected() {
        let (one, int) = (utf16("1"), utf16("int"));
        let row = [text(&one)];
        let document = mssql_sqlcmd_json_new();
        // SAFETY: test pointers are valid for each call.
        unsafe {
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, row.as_ptr(), 1),
                MSSQL_SQLCMD_INVALID_STATE,
                "no result set yet"
            );
            assert_eq!(
                mssql_sqlcmd_json_end_result_set(document, 1, 1),
                MSSQL_SQLCMD_INVALID_STATE,
                "no result set to end"
            );
            let columns = [column(&one, &int, 4), column(&one, &int, 4)];
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, columns.as_ptr(), 2),
                MSSQL_SQLCMD_OK
            );
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, row.as_ptr(), 1),
                MSSQL_SQLCMD_INVALID_STATE,
                "one value for two columns"
            );
            assert_eq!(
                mssql_sqlcmd_json_begin_result_set(document, columns.as_ptr(), 2),
                MSSQL_SQLCMD_INVALID_STATE,
                "a result set started while one is open"
            );
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, [text(&one), text(&one)].as_ptr(), 2),
                MSSQL_SQLCMD_INVALID_STATE,
                "the rejected call closed the open set, so a matching row is not put in it"
            );
            mssql_sqlcmd_json_free(document);
        }
    }

    /// Invalid UTF-16 from the caller is replaced, not rejected, so one bad
    /// value cannot lose the whole document.
    #[test]
    fn unpaired_surrogates_are_replaced() {
        let document = mssql_sqlcmd_json_new();
        let (name, int) = (utf16("v"), utf16("int"));
        let lone = [0xD800_u16];
        // SAFETY: test pointers are valid for each call.
        unsafe {
            mssql_sqlcmd_json_begin_result_set(document, [column(&name, &int, 4)].as_ptr(), 1);
            assert_eq!(
                mssql_sqlcmd_json_add_row(document, [text(&lone)].as_ptr(), 1),
                MSSQL_SQLCMD_OK
            );
        }
        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        let document: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            document["output"][0]["rows"],
            serde_json::json!([["\u{FFFD}"]]),
            "{rendered}"
        );
    }

    /// A panic inside a call is caught at the boundary and reported as a
    /// status, rather than unwinding into the native caller; the handle stays
    /// usable afterwards.
    #[test]
    fn a_panic_is_reported_as_an_internal_error() {
        let document = mssql_sqlcmd_json_new();
        // SAFETY: a live handle, used by this call only.
        let status = unsafe {
            with_document(document, |_| -> Result<(), i32> {
                panic!("forced panic at the boundary")
            })
        };
        assert_eq!(status, MSSQL_SQLCMD_INTERNAL_ERROR);

        let rendered = render(document, NO_CONNECTION);
        // SAFETY: freed once.
        unsafe { mssql_sqlcmd_json_free(document) };
        assert!(rendered.contains("\"output\": []"), "{rendered}");
    }

    /// A failed render leaves the caller's out-parameters null and empty, so
    /// an error path that frees them anyway frees nothing. That holds for a
    /// null handle too: render clears its outputs before checking the handle.
    #[test]
    fn a_failed_render_clears_the_outputs() {
        let version = utf16("18.5");
        let mut out = std::ptr::NonNull::<u16>::dangling().as_ptr().cast_const();
        let mut out_len = 42;
        // SAFETY: the outputs are valid for writes; the null document is
        // reported before any other input is read.
        let status = unsafe {
            mssql_sqlcmd_json_render(
                std::ptr::null_mut(),
                text(&version),
                NO_CONNECTION,
                0,
                MSSQL_SQLCMD_RUN_FINISHED,
                &mut out,
                &mut out_len,
            )
        };
        assert_eq!(status, MSSQL_SQLCMD_NULL_ARGUMENT);
        assert!(out.is_null());
        assert_eq!(out_len, 0);
    }

    /// With one output null, the other is still cleared.
    #[test]
    fn a_null_output_still_clears_the_other() {
        let document = mssql_sqlcmd_json_new();
        let version = utf16("18.5");
        let mut out = std::ptr::NonNull::<u16>::dangling().as_ptr().cast_const();
        let mut out_len = 42;
        // SAFETY: the non-null output is valid for writes; the null one is
        // reported, not written.
        let (out_only, len_only) = unsafe {
            let out_only = mssql_sqlcmd_json_render(
                document,
                text(&version),
                NO_CONNECTION,
                0,
                MSSQL_SQLCMD_RUN_FINISHED,
                &mut out,
                std::ptr::null_mut(),
            );
            let len_only = mssql_sqlcmd_json_render(
                document,
                text(&version),
                NO_CONNECTION,
                0,
                MSSQL_SQLCMD_RUN_FINISHED,
                std::ptr::null_mut(),
                &mut out_len,
            );
            mssql_sqlcmd_json_free(document);
            (out_only, len_only)
        };
        assert_eq!(out_only, MSSQL_SQLCMD_NULL_ARGUMENT);
        assert_eq!(len_only, MSSQL_SQLCMD_NULL_ARGUMENT);
        assert!(out.is_null());
        assert_eq!(out_len, 0);
    }

    fn diagnostics_request(
        server: &[u16],
        user: &[u16],
        password: &[u16],
    ) -> MssqlSqlcmdDiagnosticsRequest {
        MssqlSqlcmdDiagnosticsRequest {
            server: text(server),
            database: NULL_TEXT,
            authentication: MSSQL_SQLCMD_AUTH_SQL_PASSWORD,
            user: text(user),
            password: text(password),
            encrypt: MSSQL_SQLCMD_ENCRYPT_MANDATORY,
            trust_server_certificate: 1,
            host_name_in_certificate: NULL_TEXT,
            login_timeout_seconds: 5,
            depth: MSSQL_SQLCMD_DEPTH_DEFAULT,
            local_detail: 0,
            invalid_reason: NULL_TEXT,
            server_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            database_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            user_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            authentication_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            encrypt_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            trust_server_certificate_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            host_name_in_certificate_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            login_timeout_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            server_source_name: NULL_TEXT,
            database_source_name: NULL_TEXT,
            user_source_name: NULL_TEXT,
            authentication_source_name: NULL_TEXT,
            encrypt_source_name: NULL_TEXT,
            trust_server_certificate_source_name: NULL_TEXT,
            host_name_in_certificate_source_name: NULL_TEXT,
            login_timeout_source_name: NULL_TEXT,
            dsn: NULL_TEXT,
            dsn_status: MSSQL_SQLCMD_DSN_NONE,
            driver_connect: None,
            driver_context: std::ptr::null_mut(),
            application_intent: MSSQL_SQLCMD_INTENT_DEFAULT,
            multi_subnet_failover: 0,
            packet_size: 0,
            dedicated_admin: 0,
            workstation_name: NULL_TEXT,
            application_intent_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            multi_subnet_failover_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            packet_size_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            dedicated_admin_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            workstation_name_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            application_intent_source_name: NULL_TEXT,
            multi_subnet_failover_source_name: NULL_TEXT,
            packet_size_source_name: NULL_TEXT,
            dedicated_admin_source_name: NULL_TEXT,
            workstation_name_source_name: NULL_TEXT,
            server_spn: NULL_TEXT,
            attach_db_file: NULL_TEXT,
            server_certificate: NULL_TEXT,
            failover_partner: NULL_TEXT,
            ip_address_preference: MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT,
            transparent_network_ip_resolution: MSSQL_SQLCMD_TNIR_DEFAULT,
            server_spn_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            attach_db_file_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            server_certificate_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            failover_partner_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            ip_address_preference_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            transparent_network_ip_resolution_source: MSSQL_SQLCMD_SOURCE_UNKNOWN,
            server_spn_source_name: NULL_TEXT,
            attach_db_file_source_name: NULL_TEXT,
            server_certificate_source_name: NULL_TEXT,
            failover_partner_source_name: NULL_TEXT,
            ip_address_preference_source_name: NULL_TEXT,
            transparent_network_ip_resolution_source_name: NULL_TEXT,
            authentication_name: NULL_TEXT,
            client_certificate_set: 0,
        }
    }

    fn run_diagnostics(request: &MssqlSqlcmdDiagnosticsRequest, format: i32) -> (i32, String, i32) {
        let version = utf16("18.7.0001.1");
        let mut out = std::ptr::null();
        let mut out_len = 0;
        let mut exit_code = -1;
        // SAFETY: every pointer is valid for the call.
        let status = unsafe {
            mssql_sqlcmd_diagnostics_run(
                request,
                text(&version),
                format,
                &mut out,
                &mut out_len,
                &mut exit_code,
            )
        };
        let rendered = if out.is_null() {
            String::new()
        } else {
            // SAFETY: the library returned `out_len` values at `out`, freed once here.
            unsafe {
                let rendered = String::from_utf16_lossy(std::slice::from_raw_parts(out, out_len));
                mssql_sqlcmd_free_text(out, out_len);
                rendered
            }
        };
        (status, rendered, exit_code)
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn the_native_callback_boundary_copies_values_records_and_status() {
        struct Fixture {
            values: Vec<MssqlSqlcmdText>,
            records: Vec<MssqlSqlcmdDriverRecord>,
            calls: usize,
            status: i32,
        }
        /// # Safety
        /// `context` and `result` must point to the test's live allocations.
        unsafe extern "C" fn connect(
            context: *mut std::ffi::c_void,
            _query: MssqlSqlcmdText,
            seconds: i32,
            result: *mut MssqlSqlcmdDriverResult,
        ) -> i32 {
            // SAFETY: this test supplies live Fixture/result allocations.
            unsafe {
                let fixture = &mut *context.cast::<Fixture>();
                fixture.calls += 1;
                if seconds <= 0 {
                    return MSSQL_SQLCMD_INVALID_ARGUMENT;
                }
                (*result).connected = 1;
                (*result).query_failed = 1;
                (*result).values = fixture.values.as_ptr();
                (*result).value_count = fixture.values.len();
                (*result).records = fixture.records.as_ptr();
                (*result).record_count = fixture.records.len();
                (*result).connect_record_count = 1;
                fixture.status
            }
        }
        let (info, error, state) = (
            utf16("Changed database context"),
            utf16("actual query error"),
            utf16("42000"),
        );
        let mut fixture = Fixture {
            values: vec![NULL_TEXT],
            records: vec![
                MssqlSqlcmdDriverRecord {
                    sql_state: NULL_TEXT,
                    native_error: 5701,
                    severity: -1,
                    state: -1,
                    message: text(&info),
                    line: NULL_TEXT,
                },
                MssqlSqlcmdDriverRecord {
                    sql_state: text(&state),
                    native_error: 50000,
                    severity: 16,
                    state: 1,
                    message: text(&error),
                    line: NULL_TEXT,
                },
            ],
            calls: 0,
            status: MSSQL_SQLCMD_OK,
        };
        let context = std::ptr::from_mut(&mut fixture).cast();
        let outcome = call_driver(connect, context, Some("SELECT 1"), 1);
        assert_eq!(outcome.row, [None]);
        assert_eq!(outcome.records[0].severity, None);
        assert_eq!(outcome.records[0].state, None);
        assert_eq!(outcome.records[1].severity, Some(16));
        assert_eq!(outcome.connect_record_count, 1);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = utf16(&format!(
            "tcp:127.0.0.1,{}",
            listener.local_addr().unwrap().port()
        ));
        let (user, password) = (utf16("sa"), utf16("not-shown"));
        let mut request = diagnostics_request(&server, &user, &password);
        request.driver_connect = Some(connect);
        request.driver_context = context;
        let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert!(rendered.contains("actual query error"), "{rendered}");
        assert_eq!(fixture.calls, 2);
        fixture.status = MSSQL_SQLCMD_INTERNAL_ERROR;
        let context = std::ptr::from_mut(&mut fixture).cast();
        let failed = call_driver(connect, context, None, 1);
        assert_eq!(failed.failed_status, Some(MSSQL_SQLCMD_INTERNAL_ERROR));
        assert!(!failed.connected);
        assert!(failed.row.is_empty());
        assert!(
            failed
                .records
                .iter()
                .any(|r| r.message == "actual query error")
        );
        fixture.status = MSSQL_SQLCMD_OK;
        fixture.records.clear();
        let context = std::ptr::from_mut(&mut fixture).cast();
        assert_eq!(
            call_driver(connect, context, None, 1).failed_status,
            Some(MSSQL_SQLCMD_INVALID_ARGUMENT)
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_of_a_refused_connection_renders_as_text_and_json() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("not-shown"));
        let request = diagnostics_request(&server, &user, &password);

        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_TEXT);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 1, "issue detected");
        assert!(
            rendered.starts_with(
                "Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.\n\nsqlcmd diagnose: tcp:127.0.0.1,1\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("TCP connect           DIAGNOSED"),
            "{rendered}"
        );
        assert!(!rendered.contains("not-shown"));
        assert!(
            rendered.contains("SqlPassword login user-1;"),
            "the login is a label by default: {rendered}"
        );

        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 1);
        assert!(rendered.contains("\"command\": \"diagnose\""), "{rendered}");
        assert!(
            rendered.contains("\"sharingWarning\": \"Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.\""),
            "{rendered}"
        );
        assert!(rendered.contains("\"localDetail\": false"), "{rendered}");
        assert!(
            rendered.contains("\"diagnosticOutcome\": \"issueDetected\""),
            "{rendered}"
        );
        assert!(rendered.contains("\"exitCode\": 1"), "{rendered}");
        assert!(!rendered.contains("not-shown"));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_honours_depth_local_detail_and_an_invalid_request() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("x"));
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        request.local_detail = 1;
        request.server_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        request.database_source = MSSQL_SQLCMD_SOURCE_DEFAULT;
        request.user_source = MSSQL_SQLCMD_SOURCE_ENVIRONMENT;
        request.authentication_source = MSSQL_SQLCMD_SOURCE_ENVIRONMENT;
        let user_source = utf16("OSQLUSER");
        request.user_source_name = text(&user_source);
        request.authentication_source_name = text(&user_source);
        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 0, "parsing alone passes");
        assert!(
            rendered.contains("\"requestedDepth\": \"connectionInput\""),
            "{rendered}"
        );
        assert!(rendered.contains("\"localDetail\": true"), "{rendered}");
        assert!(rendered.contains("\"user\": \"sa\""), "{rendered}");
        assert!(rendered.contains("\"host\": \"127.0.0.1\""), "{rendered}");
        assert!(
            rendered.contains("\"server\": { \"source\": \"commandLine\", \"name\": \"-S\" }"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"database\": { \"source\": \"default\" }"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"user\": { \"source\": \"environment\", \"name\": \"OSQLUSER\" }"),
            "{rendered}"
        );
        assert!(!rendered.contains("tcpConnect"), "{rendered}");

        // Credentials are needed only by a SQL login that runs: an empty
        // password is accepted, and nulls are ignored otherwise.
        let empty: [u16; 0] = [];
        let mut empty_password = diagnostics_request(&server, &user, &empty);
        empty_password.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        let mut integrated = diagnostics_request(&server, &user, &password);
        integrated.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        integrated.authentication = MSSQL_SQLCMD_AUTH_INTEGRATED;
        integrated.user = NULL_TEXT;
        integrated.password = NULL_TEXT;
        for accepted in [empty_password, integrated] {
            let (status, _, exit_code) = run_diagnostics(&accepted, MSSQL_SQLCMD_REPORT_JSON);
            assert_eq!((status, exit_code), (MSSQL_SQLCMD_OK, 0));
        }

        let reason = utf16("-Q cannot be used");
        let mut invalid = diagnostics_request(&[], &user, &password);
        invalid.server = NULL_TEXT;
        invalid.user = NULL_TEXT;
        invalid.password = NULL_TEXT;
        invalid.invalid_reason = text(&reason);
        let (status, rendered, exit_code) = run_diagnostics(&invalid, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 6);
        assert!(
            rendered.contains("\"executionStatus\": \"invalidInvocation\""),
            "{rendered}"
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_reports_entra_methods_from_the_g_switch() {
        use crate::diagnostics::entra::testing::{file_with, utf16le};
        let token = file_with(&utf16le("token"));
        let token_file = utf16(&token.0.to_string_lossy());
        let (server, user, password) = (
            utf16("tcp:db01.database.windows.net,1433"),
            utf16("alice@contoso.com"),
            utf16("Sentinel-Pa55word"),
        );
        for authentication in [
            MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD,
            MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN,
            MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED,
        ] {
            let mut request = diagnostics_request(&server, &user, &password);
            request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
            request.authentication = authentication;
            request.authentication_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
            if authentication == MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN {
                request.user = NULL_TEXT;
                request.password = text(&token_file);
            }
            if authentication == MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED {
                request.user = NULL_TEXT;
                request.password = NULL_TEXT;
            }
            let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
            assert_eq!((status, exit_code), (MSSQL_SQLCMD_OK, 0), "{rendered}");
            assert!(
                rendered.contains(
                    "\"authentication\": { \"source\": \"commandLine\", \"name\": \"-G\" }"
                ),
                "{rendered}"
            );
            assert!(!rendered.contains("Sentinel"), "{rendered}");
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_invalid_target_renders_in_the_selected_locale() {
        let pseudo = utf16("qps-ploc");
        // SAFETY: test text points to readable UTF-16 data.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(text(&pseudo)) },
            MSSQL_SQLCMD_OK
        );

        let (server, user, password) = (utf16("tcp:127.0.0.1,99999"), utf16("sa"), utf16("x"));
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        // The text report follows the locale.
        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_TEXT);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 1);
        assert!(rendered.starts_with("[!!!"), "{rendered}");
        assert!(
            !rendered.contains("is not a port number from 0 to 65535"),
            "{rendered}"
        );
        // So does the JSON document's prose; its contract values do not.
        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        assert_eq!(exit_code, 1);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert!(
            value["sharingWarning"]
                .as_str()
                .unwrap()
                .starts_with("[!!!"),
            "{rendered}"
        );
        let errors = crate::diagnostics::report::elements(&value, "error");
        assert!(
            !errors[0]["text"]
                .as_str()
                .unwrap()
                .contains("is not a port number from 0 to 65535"),
            "{rendered}"
        );
        assert_eq!(value["executionStatus"], "completed");
        assert_eq!(errors[0]["code"], "invalidPort");
        assert!(crate::i18n::set_locale("en-US"));
    }

    #[cfg(not(target_pointer_width = "64"))]
    #[test]
    fn diagnostics_are_unsupported_in_a_32_bit_build() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("x"));
        let request = diagnostics_request(&server, &user, &password);
        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_TEXT);
        assert_eq!(status, MSSQL_SQLCMD_UNSUPPORTED);
        assert_eq!(rendered, "");
        assert_eq!(exit_code, 5);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn explicitly_empty_workstation_is_not_the_omitted_default() {
        let (server, user, password) = (utf16("127.0.0.1"), utf16("sa"), utf16("x"));
        let empty = utf16("");
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        request.local_detail = 1;
        for source in [
            MSSQL_SQLCMD_SOURCE_UNKNOWN,
            MSSQL_SQLCMD_SOURCE_COMMAND_LINE,
            MSSQL_SQLCMD_SOURCE_ENVIRONMENT,
        ] {
            request.workstation_name_source = source;
            for value in [NULL_TEXT, text(&empty)] {
                request.workstation_name = value;
                let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
                assert_eq!(status, MSSQL_SQLCMD_OK);
                let json: serde_json::Value = serde_json::from_str(&rendered).unwrap();
                if source == MSSQL_SQLCMD_SOURCE_UNKNOWN {
                    assert!(json["connection"].get("workstationName").is_none());
                } else {
                    assert_eq!(json["connection"]["workstationName"], "");
                }
            }
        }
    }

    /// The data source's ServerSPN, AttachDBFileName, ServerCertificate,
    /// Failover_Partner, IpAddressPreference and TransparentNetworkIPResolution,
    /// with where each came from, reach the report; values outside what the
    /// header defines are refused.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_reports_the_data_source_settings_it_was_given() {
        let (server, user, password) = (utf16("127.0.0.1"), utf16("sa"), utf16("x"));
        let (spn, file, certificate, partner, dsn) = (
            utf16("MSSQLSvc/db01.contoso.com:1433"),
            utf16("/data/sales.mdf"),
            utf16("/etc/ssl/server.pem"),
            utf16("dbmirror"),
            utf16("Prod"),
        );
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        let (status, plain, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let plain: serde_json::Value = serde_json::from_str(&plain).unwrap();
        for key in [
            "serverSpn",
            "attachDbFile",
            "serverCertificate",
            "failoverPartner",
            "ipAddressPreference",
            "transparentNetworkIpResolution",
        ] {
            assert!(plain["connection"].get(key).is_none(), "{key}: {plain}");
        }

        request.dsn = text(&dsn);
        request.dsn_status = MSSQL_SQLCMD_DSN_FOUND;
        request.server_spn = text(&spn);
        request.attach_db_file = text(&file);
        request.server_certificate = text(&certificate);
        request.failover_partner = text(&partner);
        request.ip_address_preference = MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST;
        request.transparent_network_ip_resolution = MSSQL_SQLCMD_TNIR_ENABLED;
        request.server_spn_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.attach_db_file_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.server_certificate_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        request.failover_partner_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.ip_address_preference_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.transparent_network_ip_resolution_source = MSSQL_SQLCMD_SOURCE_DSN;
        let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let target = &value["connection"];
        assert_eq!(target["serverSpn"], "MSSQLSvc/db01.contoso.com:1433");
        assert_eq!(target["attachDbFile"], "file-1");
        assert_eq!(target["serverCertificate"], "file-2");
        assert_eq!(target["failoverPartner"], "dbmirror");
        assert_eq!(target["ipAddressPreference"], "IPv6First");
        assert_eq!(target["transparentNetworkIpResolution"], "enabled");
        let dsn_source = serde_json::json!({ "source": "dsn", "name": "Prod" });
        let checks = crate::diagnostics::report::elements(&value, "check");
        let sources = &checks[0]["sources"];
        assert_eq!(sources["serverSpn"], dsn_source, "{rendered}");
        assert_eq!(sources["attachDbFile"], dsn_source);
        assert_eq!(sources["failoverPartner"], dsn_source);
        assert_eq!(
            sources["serverCertificate"],
            serde_json::json!({ "source": "commandLine", "name": "-J" })
        );

        for invalid in [-1, 4] {
            request.ip_address_preference = invalid;
            let (status, _, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
            assert_eq!(status, MSSQL_SQLCMD_INVALID_ARGUMENT, "{invalid}");
        }
        request.ip_address_preference = MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT;
        for invalid in [-1, 3] {
            request.transparent_network_ip_resolution = invalid;
            let (status, _, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
            assert_eq!(status, MSSQL_SQLCMD_INVALID_ARGUMENT, "{invalid}");
        }
    }

    /// -K, -M, -a, -A and -H, with where each came from, reach the report;
    /// left zeroed, the request reports as it did before them.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_reports_the_connection_options_it_was_given() {
        let (server, user, password) = (utf16("127.0.0.1"), utf16("sa"), utf16("x"));
        let workstation = utf16("WS01");
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        let (status, plain, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let plain: serde_json::Value = serde_json::from_str(&plain).unwrap();
        for key in [
            "applicationIntent",
            "multiSubnetFailover",
            "packetSize",
            "dedicatedAdminConnection",
            "workstationName",
        ] {
            assert!(plain["connection"].get(key).is_none(), "{key}: {plain}");
        }
        let expected = if cfg!(windows) { "auto" } else { "tcp" };
        assert_eq!(
            crate::diagnostics::report::elements(&plain, "check")[0]["protocol"],
            expected
        );

        request.application_intent = MSSQL_SQLCMD_INTENT_READ_ONLY;
        request.multi_subnet_failover = 1;
        request.packet_size = 8192;
        request.workstation_name = text(&workstation);
        request.application_intent_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        request.multi_subnet_failover_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        request.packet_size_source = MSSQL_SQLCMD_SOURCE_ENVIRONMENT;
        request.workstation_name_source = MSSQL_SQLCMD_SOURCE_ENVIRONMENT;
        let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        let target = &value["connection"];
        assert_eq!(target["server"], "127.0.0.1");
        assert_eq!(target["applicationIntent"], "readOnly");
        assert_eq!(target["multiSubnetFailover"], true);
        assert_eq!(target["packetSize"], 8192);
        assert_eq!(target["workstationName"], "WS01");
        assert!(
            target.get("dedicatedAdminConnection").is_none(),
            "{rendered}"
        );
        // -M connects over TCP only.
        let checks = crate::diagnostics::report::elements(&value, "check");
        assert_eq!(checks[0]["protocol"], "tcp", "{rendered}");
        let sources = &checks[0]["sources"];
        assert_eq!(
            sources["applicationIntent"],
            serde_json::json!({ "source": "commandLine", "name": "-K" })
        );
        assert_eq!(
            sources["multiSubnetFailover"],
            serde_json::json!({ "source": "commandLine", "name": "-M" })
        );
        // Without a source name, the environment variable is sqlcmd's own.
        assert_eq!(
            sources["packetSize"],
            serde_json::json!({ "source": "environment", "name": "SQLCMDPACKETSIZE" })
        );
        assert_eq!(
            sources["workstationName"],
            serde_json::json!({ "source": "environment", "name": "SQLCMDWORKSTATION" })
        );

        let mut dac = diagnostics_request(&server, &user, &password);
        dac.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        dac.dedicated_admin = 1;
        dac.dedicated_admin_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        let (status, rendered, _) = run_diagnostics(&dac, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["connection"]["server"], "127.0.0.1");
        assert_eq!(value["connection"]["dedicatedAdminConnection"], true);
        // -A connects as admin:, the dedicated administrator connection.
        let checks = crate::diagnostics::report::elements(&value, "check");
        assert_eq!(checks[0]["protocol"], "admin", "{rendered}");
        assert_eq!(
            checks[0]["sources"]["dedicatedAdminConnection"],
            serde_json::json!({ "source": "commandLine", "name": "-A" })
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_reports_a_dsn_and_the_settings_it_supplied() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("x"));
        let dsn = utf16("SalesDsn");
        let mut request = diagnostics_request(&server, &user, &password);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        request.dsn = text(&dsn);
        request.dsn_status = MSSQL_SQLCMD_DSN_FOUND;
        // Without a source name, a setting from the data source names `dsn`.
        request.server_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.user_source = MSSQL_SQLCMD_SOURCE_COMMAND_LINE;
        let (status, rendered, exit_code) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!((status, exit_code), (MSSQL_SQLCMD_OK, 0), "{rendered}");
        assert!(rendered.contains("\"dsn\": \"SalesDsn\""), "{rendered}");
        assert!(
            rendered.contains("\"server\": { \"source\": \"dsn\", \"name\": \"SalesDsn\" }"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"user\": { \"source\": \"commandLine\", \"name\": \"-U\" }"),
            "{rendered}"
        );

        // A data source that was not found has no server, and nothing runs
        // that needs credentials.
        let mut missing = diagnostics_request(&[], &user, &password);
        missing.server = NULL_TEXT;
        missing.user = NULL_TEXT;
        missing.password = NULL_TEXT;
        missing.dsn = text(&dsn);
        missing.dsn_status = MSSQL_SQLCMD_DSN_NOT_FOUND;
        let (status, rendered, exit_code) = run_diagnostics(&missing, MSSQL_SQLCMD_REPORT_TEXT);
        assert_eq!((status, exit_code), (MSSQL_SQLCMD_OK, 1), "{rendered}");
        assert!(
            rendered.contains("sqlcmd diagnose: DSN SalesDsn\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("was not found in the user or system odbc.ini"),
            "{rendered}"
        );

        // A data source that names no server is its own server, from the
        // default, and still supplies its other settings.
        let mut no_server = diagnostics_request(&dsn, &user, &password);
        no_server.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        no_server.dsn = text(&dsn);
        no_server.dsn_status = MSSQL_SQLCMD_DSN_NO_SERVER;
        no_server.server_source = MSSQL_SQLCMD_SOURCE_DEFAULT;
        no_server.trust_server_certificate_source = MSSQL_SQLCMD_SOURCE_DSN;
        let (status, rendered, exit_code) = run_diagnostics(&no_server, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!((status, exit_code), (MSSQL_SQLCMD_OK, 0), "{rendered}");
        assert!(rendered.contains("\"host\": \"SalesDsn\""), "{rendered}");
        assert!(
            rendered.contains("names no server, so sqlcmd uses the DSN name as the server"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\"trustServerCertificate\": { \"source\": \"dsn\", \"name\": \"SalesDsn\" }"
            ),
            "{rendered}"
        );
    }

    /// A login method a data source gave, and its client certificate, are
    /// reported by name and as a fact with their limitations: the password
    /// the caller also has (and a user) is never used or shown, and the
    /// certificate has no value to show. Nothing is evaluated without the
    /// driver's connection.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn diagnose_reports_a_login_method_and_a_client_certificate_a_data_source_gave() {
        let (server, user, password) = (
            utf16("tcp:127.0.0.1,1"),
            utf16("marker-user-4f1c"),
            utf16("marker-password-9d3a"),
        );
        let (dsn, method) = (utf16("Prod"), utf16("ActiveDirectoryMsi"));
        let mut request = diagnostics_request(&server, &user, &password);
        request.authentication = MSSQL_SQLCMD_AUTH_OTHER;
        request.authentication_name = text(&method);
        request.authentication_source = MSSQL_SQLCMD_SOURCE_DSN;
        request.dsn = text(&dsn);
        request.dsn_status = MSSQL_SQLCMD_DSN_FOUND;
        request.client_certificate_set = 1;
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT;
        let mut renderings = Vec::new();
        for format in [MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_REPORT_JSON] {
            let (status, rendered, _) = run_diagnostics(&request, format);
            assert_eq!(status, MSSQL_SQLCMD_OK, "{rendered}");
            for marker in ["marker-password-9d3a", "marker-user-4f1c"] {
                assert!(!rendered.contains(marker), "{marker} in {rendered}");
            }
            for expected in [
                "ActiveDirectoryMsi",
                "The data source Prod sets Authentication=ActiveDirectoryMsi.",
                "The data source Prod sets ClientCertificate. diagnose cannot present a client certificate",
            ] {
                assert!(rendered.contains(expected), "{expected}: {rendered}");
            }
            // The key is named, never a value.
            assert!(!rendered.contains("ClientCertificate="), "{rendered}");
            renderings.push(rendered);
        }
        let value: serde_json::Value = serde_json::from_str(&renderings[1]).unwrap();
        let checks = crate::diagnostics::report::elements(&value, "check");
        assert_eq!(
            checks[0]["sources"]["authentication"],
            serde_json::json!({ "source": "dsn", "name": "Prod" })
        );
        let limitations = crate::diagnostics::report::elements(&value, "limitation");
        let limitations = limitations.as_array().unwrap();
        assert_eq!(limitations.len(), 2, "{limitations:?}");

        // Without the client certificate only the method is reported, and
        // below the connection attempt neither is.
        request.client_certificate_set = 0;
        let (_, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            crate::diagnostics::report::elements(&value, "limitation")
                .as_array()
                .unwrap()
                .len(),
            1
        );
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
        let (_, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert!(
            crate::diagnostics::report::elements(&value, "limitation")
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    /// The names of methods the library does not evaluate are accepted with
    /// AUTH_OTHER (the modeled ones are rejected, see
    /// `diagnostics_reject_bad_arguments_before_connecting`).
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn a_method_from_outside_the_modeled_ones_is_accepted_as_other() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("x"));
        for name in [
            "ActiveDirectoryMsi",
            "ActiveDirectoryInteractive",
            "ActiveDirectoryServicePrincipal",
        ] {
            let method = utf16(name);
            let mut request = diagnostics_request(&server, &user, &password);
            request.authentication = MSSQL_SQLCMD_AUTH_OTHER;
            request.authentication_name = text(&method);
            request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT;
            let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_TEXT);
            assert_eq!(status, MSSQL_SQLCMD_OK, "{name}: {rendered}");
            assert!(rendered.contains(name), "{name}: {rendered}");
        }
        // The name is kept trimmed.
        let padded = utf16("  ActiveDirectoryMsi ");
        let mut request = diagnostics_request(&server, &user, &password);
        request.authentication = MSSQL_SQLCMD_AUTH_OTHER;
        request.authentication_name = text(&padded);
        request.depth = MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT;
        let (status, rendered, _) = run_diagnostics(&request, MSSQL_SQLCMD_REPORT_JSON);
        assert_eq!(status, MSSQL_SQLCMD_OK, "{rendered}");
        assert!(
            rendered.contains("The login method is ActiveDirectoryMsi. diagnose"),
            "{rendered}"
        );
    }

    #[test]
    fn diagnostics_reject_bad_arguments_before_connecting() {
        let (server, user, password) = (utf16("tcp:127.0.0.1,1"), utf16("sa"), utf16("x"));
        let empty: [u16; 0] = [];
        let mut cases = Vec::new();
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = 7;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_OTHER + 1;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        // A login method from outside the modeled ones needs its name.
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_OTHER;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_OTHER;
        bad.authentication_name = text(&empty);
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        // A name of only whitespace is no name.
        let blank = utf16("   ");
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_OTHER;
        bad.authentication_name = text(&blank);
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        // The modeled methods are their own `authentication` values, not names
        // for AUTH_OTHER, whatever the case or the spaces around the name.
        let modeled: Vec<Vec<u16>> = [
            "SqlPassword",
            "ActiveDirectoryPassword",
            "ActiveDirectoryIntegrated",
            "  activedirectoryintegrated ",
        ]
        .iter()
        .map(|name| utf16(name))
        .collect();
        for name in &modeled {
            let mut bad = diagnostics_request(&server, &user, &password);
            bad.authentication = MSSQL_SQLCMD_AUTH_OTHER;
            bad.authentication_name = text(name);
            cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        }
        // A client certificate is 0 or 1, and a data source's setting.
        let dsn_name = utf16("Prod");
        for flag in [-1, 2] {
            let mut bad = diagnostics_request(&server, &user, &password);
            bad.dsn = text(&dsn_name);
            bad.dsn_status = MSSQL_SQLCMD_DSN_FOUND;
            bad.client_certificate_set = flag;
            cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        }
        for dsn_status in [MSSQL_SQLCMD_DSN_NONE, MSSQL_SQLCMD_DSN_NOT_FOUND] {
            let mut bad = diagnostics_request(&server, &user, &password);
            bad.dsn = text(&dsn_name);
            bad.dsn_status = dsn_status;
            bad.client_certificate_set = 1;
            cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        }
        // An Entra password login needs its user, as a SQL login does; an
        // access token needs its file.
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD;
        bad.user = NULL_TEXT;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.authentication = MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN;
        bad.password = NULL_TEXT;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.encrypt = -1;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let good = diagnostics_request(&server, &user, &password);
        cases.push((good, 9, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.depth = 5;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.server_source = 99;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        for intent in [-1, MSSQL_SQLCMD_INTENT_READ_ONLY + 1] {
            let mut bad = diagnostics_request(&server, &user, &password);
            bad.application_intent = intent;
            cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        }
        // sqlcmd's -a takes 512 to 32767 bytes; 0 is the default.
        for size in [-1, 1, 511, 32768] {
            let mut bad = diagnostics_request(&server, &user, &password);
            bad.packet_size = size;
            cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        }
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.packet_size_source = 99;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.workstation_name_source = MSSQL_SQLCMD_SOURCE_DSN;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.dsn_status = MSSQL_SQLCMD_DSN_NO_SERVER + 1;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        // Only a data source that was found supplies settings.
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.server_source = MSSQL_SQLCMD_SOURCE_DSN;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_INVALID_ARGUMENT));
        // -D needs the data source's name.
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.dsn_status = MSSQL_SQLCMD_DSN_FOUND;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        // A data source that names no server still needs the server: its name.
        let dsn = utf16("SalesDsn");
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.server = NULL_TEXT;
        bad.dsn = text(&dsn);
        bad.dsn_status = MSSQL_SQLCMD_DSN_NO_SERVER;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.server = text(&empty);
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.server = NULL_TEXT;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        // A SQL login needs both credentials; an empty password is not null.
        let mut bad = diagnostics_request(&server, &user, &password);
        assert_eq!(bad.authentication, MSSQL_SQLCMD_AUTH_SQL_PASSWORD);
        bad.user = NULL_TEXT;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        let mut bad = diagnostics_request(&server, &user, &password);
        bad.password = NULL_TEXT;
        cases.push((bad, MSSQL_SQLCMD_REPORT_TEXT, MSSQL_SQLCMD_NULL_ARGUMENT));
        for (request, format, expected) in cases {
            let (status, rendered, exit_code) = run_diagnostics(&request, format);
            assert_eq!(status, expected);
            assert_eq!(rendered, "");
            assert_eq!(exit_code, 5);
        }

        let version = utf16("v");
        let request = diagnostics_request(&server, &user, &password);
        let (mut out, mut out_len, mut exit_code) = (std::ptr::null(), 0, 0);
        // SAFETY: null pointers are what is being tested; the rest are valid.
        unsafe {
            assert_eq!(
                mssql_sqlcmd_diagnostics_run(
                    std::ptr::null(),
                    text(&version),
                    0,
                    &mut out,
                    &mut out_len,
                    &mut exit_code
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!(exit_code, 5);
            // One null output: the others are still cleared.
            (out_len, exit_code) = (42, 0);
            assert_eq!(
                mssql_sqlcmd_diagnostics_run(
                    &request,
                    text(&version),
                    0,
                    std::ptr::null_mut(),
                    &mut out_len,
                    &mut exit_code
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert_eq!((out_len, exit_code), (0, 5));
            let stale = std::ptr::NonNull::<u16>::dangling().as_ptr().cast_const();
            (out, exit_code) = (stale, 0);
            assert_eq!(
                mssql_sqlcmd_diagnostics_run(
                    &request,
                    text(&version),
                    0,
                    &mut out,
                    std::ptr::null_mut(),
                    &mut exit_code
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert!(out.is_null());
            assert_eq!(exit_code, 5);
            (out, out_len) = (stale, 42);
            assert_eq!(
                mssql_sqlcmd_diagnostics_run(
                    &request,
                    text(&version),
                    0,
                    &mut out,
                    &mut out_len,
                    std::ptr::null_mut()
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
            assert!(out.is_null());
            assert_eq!(out_len, 0);
            assert_eq!(
                mssql_sqlcmd_diagnostics_run(
                    &request,
                    NULL_TEXT,
                    0,
                    &mut out,
                    &mut out_len,
                    &mut exit_code
                ),
                MSSQL_SQLCMD_NULL_ARGUMENT
            );
        }
    }

    #[test]
    fn set_locale_reports_status() {
        let german = utf16("1031");
        // SAFETY: test text points to readable UTF-16 data.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(text(&german)) },
            MSSQL_SQLCMD_OK
        );
        assert_eq!(crate::i18n::locale(), "de-DE");

        // SAFETY: null with zero length is the documented empty-locale reset.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(NULL_TEXT) },
            MSSQL_SQLCMD_INVALID_ARGUMENT
        );
        assert_eq!(crate::i18n::locale(), "en-US");

        // SAFETY: test text points to readable UTF-16 data.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(text(&german)) },
            MSSQL_SQLCMD_OK
        );

        let invalid = utf16("not-a-locale");
        // SAFETY: test text points to readable UTF-16 data.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(text(&invalid)) },
            MSSQL_SQLCMD_INVALID_ARGUMENT
        );
        assert_eq!(crate::i18n::locale(), "en-US");

        let null_with_len = MssqlSqlcmdText {
            data: std::ptr::null(),
            len: 1,
        };
        // SAFETY: null data is passed to validate the FFI error path.
        assert_eq!(
            unsafe { mssql_sqlcmd_set_locale(null_with_len) },
            MSSQL_SQLCMD_NULL_ARGUMENT
        );
    }

    /// The exported query is the NUL-terminated one `server_info` defines.
    #[test]
    fn the_exported_server_info_query_is_the_one_server_info_defines() {
        // SAFETY: the function returns a pointer to a static NUL-terminated string.
        let exported =
            unsafe { std::ffi::CStr::from_ptr(mssql_sqlcmd_telemetry_server_info_query()) };
        assert_eq!(exported, crate::server_info::QUERY);
    }

    /// The header declares exactly the functions this module exports, and its
    /// constants have the values of the Rust ones.
    #[test]
    fn the_header_matches_the_exports() {
        let header = include_str!("../include/mssql_sqlcmd.h");
        let source = include_str!("ffi.rs");
        let mut declared: Vec<&str> = header
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|word| word.starts_with("mssql_sqlcmd_"))
            .collect();
        declared.sort_unstable();
        declared.dedup();
        let mut exported: Vec<&str> = source
            .lines()
            .filter(|line| line.trim().starts_with("pub "))
            .filter_map(|line| line.trim().split_once("extern \"C\" fn "))
            .map(|(_, rest)| rest.split('(').next().unwrap_or_default())
            .collect();
        exported.sort_unstable();
        assert_eq!(declared, exported);

        let constants = [
            ("MSSQL_SQLCMD_OK", MSSQL_SQLCMD_OK),
            ("MSSQL_SQLCMD_NULL_ARGUMENT", MSSQL_SQLCMD_NULL_ARGUMENT),
            ("MSSQL_SQLCMD_INVALID_STATE", MSSQL_SQLCMD_INVALID_STATE),
            ("MSSQL_SQLCMD_INTERNAL_ERROR", MSSQL_SQLCMD_INTERNAL_ERROR),
            (
                "MSSQL_SQLCMD_INVALID_ARGUMENT",
                MSSQL_SQLCMD_INVALID_ARGUMENT,
            ),
            ("MSSQL_SQLCMD_UNSUPPORTED", MSSQL_SQLCMD_UNSUPPORTED),
            (
                "MSSQL_SQLCMD_TELEMETRY_TIMEOUT",
                MSSQL_SQLCMD_TELEMETRY_TIMEOUT,
            ),
            ("MSSQL_SQLCMD_WRITE_FAILED", MSSQL_SQLCMD_WRITE_FAILED),
            ("MSSQL_SQLCMD_RUN_FINISHED", MSSQL_SQLCMD_RUN_FINISHED),
            ("MSSQL_SQLCMD_RUN_CANCELED", MSSQL_SQLCMD_RUN_CANCELED),
            (
                "MSSQL_SQLCMD_RUN_INVALID_INVOCATION",
                MSSQL_SQLCMD_RUN_INVALID_INVOCATION,
            ),
            ("MSSQL_SQLCMD_COMMAND_NONE", MSSQL_SQLCMD_COMMAND_NONE),
            (
                "MSSQL_SQLCMD_COMMAND_DIAGNOSE",
                MSSQL_SQLCMD_COMMAND_DIAGNOSE,
            ),
            ("MSSQL_SQLCMD_FORMAT_ABSENT", MSSQL_SQLCMD_FORMAT_ABSENT),
            ("MSSQL_SQLCMD_FORMAT_JSON", MSSQL_SQLCMD_FORMAT_JSON),
            (
                "MSSQL_SQLCMD_FORMAT_UNRECOGNIZED",
                MSSQL_SQLCMD_FORMAT_UNRECOGNIZED,
            ),
            ("MSSQL_SQLCMD_FORMAT_MISSING", MSSQL_SQLCMD_FORMAT_MISSING),
            ("MSSQL_SQLCMD_CATEGORY_DERIVE", MSSQL_SQLCMD_CATEGORY_DERIVE),
            (
                "MSSQL_SQLCMD_CATEGORY_CONNECTION",
                MSSQL_SQLCMD_CATEGORY_CONNECTION,
            ),
            (
                "MSSQL_SQLCMD_CATEGORY_AUTHENTICATION",
                MSSQL_SQLCMD_CATEGORY_AUTHENTICATION,
            ),
            ("MSSQL_SQLCMD_CATEGORY_QUERY", MSSQL_SQLCMD_CATEGORY_QUERY),
            (
                "MSSQL_SQLCMD_CATEGORY_CANCELLATION",
                MSSQL_SQLCMD_CATEGORY_CANCELLATION,
            ),
            (
                "MSSQL_SQLCMD_CATEGORY_TIMEOUT",
                MSSQL_SQLCMD_CATEGORY_TIMEOUT,
            ),
            (
                "MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION",
                MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION,
            ),
            (
                "MSSQL_SQLCMD_AUTH_SQL_PASSWORD",
                MSSQL_SQLCMD_AUTH_SQL_PASSWORD,
            ),
            ("MSSQL_SQLCMD_AUTH_INTEGRATED", MSSQL_SQLCMD_AUTH_INTEGRATED),
            (
                "MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD",
                MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD,
            ),
            (
                "MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN",
                MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN,
            ),
            (
                "MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED",
                MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED,
            ),
            ("MSSQL_SQLCMD_AUTH_OTHER", MSSQL_SQLCMD_AUTH_OTHER),
            (
                "MSSQL_SQLCMD_ENCRYPT_OPTIONAL",
                MSSQL_SQLCMD_ENCRYPT_OPTIONAL,
            ),
            (
                "MSSQL_SQLCMD_ENCRYPT_MANDATORY",
                MSSQL_SQLCMD_ENCRYPT_MANDATORY,
            ),
            ("MSSQL_SQLCMD_ENCRYPT_STRICT", MSSQL_SQLCMD_ENCRYPT_STRICT),
            ("MSSQL_SQLCMD_REPORT_TEXT", MSSQL_SQLCMD_REPORT_TEXT),
            ("MSSQL_SQLCMD_REPORT_JSON", MSSQL_SQLCMD_REPORT_JSON),
            ("MSSQL_SQLCMD_DEPTH_DEFAULT", MSSQL_SQLCMD_DEPTH_DEFAULT),
            (
                "MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT",
                MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT,
            ),
            (
                "MSSQL_SQLCMD_DEPTH_ENDPOINT_RESOLUTION",
                MSSQL_SQLCMD_DEPTH_ENDPOINT_RESOLUTION,
            ),
            (
                "MSSQL_SQLCMD_DEPTH_NETWORK_REACHABILITY",
                MSSQL_SQLCMD_DEPTH_NETWORK_REACHABILITY,
            ),
            (
                "MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT",
                MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT,
            ),
            (
                "MSSQL_SQLCMD_DEPTH_SESSION_VALIDATION",
                MSSQL_SQLCMD_DEPTH_SESSION_VALIDATION,
            ),
            ("MSSQL_SQLCMD_SOURCE_UNKNOWN", MSSQL_SQLCMD_SOURCE_UNKNOWN),
            (
                "MSSQL_SQLCMD_SOURCE_COMMAND_LINE",
                MSSQL_SQLCMD_SOURCE_COMMAND_LINE,
            ),
            (
                "MSSQL_SQLCMD_SOURCE_ENVIRONMENT",
                MSSQL_SQLCMD_SOURCE_ENVIRONMENT,
            ),
            ("MSSQL_SQLCMD_SOURCE_DEFAULT", MSSQL_SQLCMD_SOURCE_DEFAULT),
            ("MSSQL_SQLCMD_SOURCE_DSN", MSSQL_SQLCMD_SOURCE_DSN),
            ("MSSQL_SQLCMD_DSN_NONE", MSSQL_SQLCMD_DSN_NONE),
            ("MSSQL_SQLCMD_DSN_FOUND", MSSQL_SQLCMD_DSN_FOUND),
            ("MSSQL_SQLCMD_DSN_NOT_FOUND", MSSQL_SQLCMD_DSN_NOT_FOUND),
            ("MSSQL_SQLCMD_DSN_NO_SERVER", MSSQL_SQLCMD_DSN_NO_SERVER),
            ("MSSQL_SQLCMD_INTENT_DEFAULT", MSSQL_SQLCMD_INTENT_DEFAULT),
            (
                "MSSQL_SQLCMD_INTENT_READ_WRITE",
                MSSQL_SQLCMD_INTENT_READ_WRITE,
            ),
            (
                "MSSQL_SQLCMD_INTENT_READ_ONLY",
                MSSQL_SQLCMD_INTENT_READ_ONLY,
            ),
            (
                "MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT",
                MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT,
            ),
            (
                "MSSQL_SQLCMD_IP_PREFERENCE_IPV4_FIRST",
                MSSQL_SQLCMD_IP_PREFERENCE_IPV4_FIRST,
            ),
            (
                "MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST",
                MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST,
            ),
            (
                "MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT",
                MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT,
            ),
            ("MSSQL_SQLCMD_TNIR_DEFAULT", MSSQL_SQLCMD_TNIR_DEFAULT),
            ("MSSQL_SQLCMD_TNIR_ENABLED", MSSQL_SQLCMD_TNIR_ENABLED),
            ("MSSQL_SQLCMD_TNIR_DISABLED", MSSQL_SQLCMD_TNIR_DISABLED),
        ];
        let defines: Vec<(&str, i32)> = header
            .lines()
            .filter_map(|line| line.strip_prefix("#define MSSQL_SQLCMD_"))
            .filter_map(|rest| {
                let mut words = rest.split_whitespace();
                let name = words.next()?;
                let value = words.next()?.parse().ok()?;
                Some((name, value))
            })
            .collect();
        assert_eq!(defines.len(), constants.len(), "{defines:?}");
        for (name, value) in constants {
            let short = name.trim_start_matches("MSSQL_SQLCMD_");
            assert!(
                defines.contains(&(short, value)),
                "{name} = {value} in the header"
            );
        }
    }

    /// The header declares the diagnostics request with the fields of the
    /// Rust struct, in the same order: callers only ever see fields appended.
    #[test]
    fn the_header_request_has_the_rust_fields_in_order() {
        fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
            let from = text.find(start).expect(start) + start.len();
            let to = from + text[from..].find(end).expect(end);
            &text[from..to]
        }
        for name in [
            "MssqlSqlcmdDiagnosticsRequest",
            "MssqlSqlcmdDriverRecord",
            "MssqlSqlcmdDriverResult",
        ] {
            let header = between(
                include_str!("../include/mssql_sqlcmd.h"),
                &format!("typedef struct {name} {{"),
                &format!("}} {name};"),
            );
            // Each declaration ends at its `;`; comments, which may span lines,
            // are dropped first.
            let mut code = String::new();
            let mut rest = header;
            while let Some(start) = rest.find("/*") {
                code.push_str(&rest[..start]);
                rest = &rest[start + rest[start..].find("*/").expect("*/") + 2..];
            }
            code.push_str(rest);
            let declared: Vec<&str> = code
                .split(';')
                .filter_map(|declaration| declaration.split_whitespace().last())
                .map(|name| name.trim_start_matches('*'))
                .collect();
            let source = between(
                include_str!("ffi.rs"),
                &format!("pub struct {name} {{"),
                "\n}",
            );
            let fields: Vec<&str> = source
                .lines()
                .filter_map(|line| line.trim().strip_prefix("pub "))
                .filter_map(|line| line.split_once(':'))
                .map(|(name, _)| name)
                .collect();
            assert_eq!(declared, fields);
            if name == "MssqlSqlcmdDiagnosticsRequest" {
                assert!(fields.ends_with(&[
                    "driver_context",
                    "application_intent",
                    "multi_subnet_failover",
                    "packet_size",
                    "dedicated_admin",
                    "workstation_name",
                    "application_intent_source",
                    "multi_subnet_failover_source",
                    "packet_size_source",
                    "dedicated_admin_source",
                    "workstation_name_source",
                    "application_intent_source_name",
                    "multi_subnet_failover_source_name",
                    "packet_size_source_name",
                    "dedicated_admin_source_name",
                    "workstation_name_source_name",
                    "server_spn",
                    "attach_db_file",
                    "server_certificate",
                    "failover_partner",
                    "ip_address_preference",
                    "transparent_network_ip_resolution",
                    "server_spn_source",
                    "attach_db_file_source",
                    "server_certificate_source",
                    "failover_partner_source",
                    "ip_address_preference_source",
                    "transparent_network_ip_resolution_source",
                    "server_spn_source_name",
                    "attach_db_file_source_name",
                    "server_certificate_source_name",
                    "failover_partner_source_name",
                    "ip_address_preference_source_name",
                    "transparent_network_ip_resolution_source_name",
                    "authentication_name",
                    "client_certificate_set",
                ]));
            }
        }
    }
    #[test]
    fn cancel_is_safe_to_call_with_no_diagnosis_running() {
        // Hold the run lock, so this cannot cancel another test's diagnosis.
        #[cfg(target_pointer_width = "64")]
        let _only = crate::diagnostics::RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expected = if cfg!(target_pointer_width = "64") {
            MSSQL_SQLCMD_OK
        } else {
            MSSQL_SQLCMD_UNSUPPORTED
        };
        assert_eq!(mssql_sqlcmd_diagnostics_cancel(), expected);
    }
}
