// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the two JSON documents share: the query output of [`super::json`] and
//! the report of `sqlcmd diagnose` (`diagnostics::report`).
//!
//! Both start with the same header: `contractVersion`, (`command`, in the
//! diagnose report only), `sqlcmd`,
//! `connection`, `startTime`, `durationMs`, `executionStatus`, the outcome
//! (`operationOutcome` for a query, `diagnosticOutcome` for diagnose) and
//! `exitCode`; everything produced during the run follows in one `output`
//! array of typed elements (a query's in the order they began, diagnose's
//! grouped by kind: checks, errors, findings, limitations, observations). The
//! `sqlcmd` and `connection` objects and
//! the error `category` are defined here, once, so the two writers cannot
//! drift apart.

use serde::Serialize;

/// Version of the JSON contract, `major.minor`. After release, the major
/// version changes for an incompatible change; a minor version may add optional
/// fields, output element types or enum values. Unreleased changes keep 1.0.
pub const CONTRACT_VERSION: &str = "1.0";

/// The runtime this library was built for, as a NuGet runtime identifier. A
/// target outside the supported matrix gets the portable identifier of its
/// operating system (`win`, `osx` or `linux`), or `unknown` for any other
/// operating system: a placeholder, not a supported runtime.
pub const PLATFORM: &str = platform();

const fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        if cfg!(target_arch = "x86_64") {
            "win-x64"
        } else if cfg!(target_arch = "x86") {
            "win-x86"
        } else if cfg!(target_arch = "aarch64") {
            "win-arm64"
        } else {
            "win"
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "osx-arm64"
        } else if cfg!(target_arch = "x86_64") {
            "osx-x64"
        } else {
            "osx"
        }
    } else if cfg!(target_os = "linux") {
        let musl = cfg!(target_env = "musl");
        if cfg!(target_arch = "aarch64") {
            if musl {
                "linux-musl-arm64"
            } else {
                "linux-arm64"
            }
        } else if cfg!(target_arch = "x86_64") {
            if musl { "linux-musl-x64" } else { "linux-x64" }
        } else {
            "linux"
        }
    } else {
        "unknown"
    }
}

/// The `sqlcmd` object: the version that ran and the runtime it was built for.
#[derive(Serialize)]
pub(crate) struct SqlcmdView<'a> {
    pub version: &'a str,
    pub platform: &'static str,
}

impl<'a> SqlcmdView<'a> {
    pub(crate) fn new(version: &'a str) -> Self {
        Self {
            version,
            platform: PLATFORM,
        }
    }
}

/// What a document adds to the `connection` object after the shared fields:
/// nothing, for the query output.
#[derive(Serialize)]
pub(crate) struct NoExtras {}

/// The `connection` object, the same in both documents:
///
/// - `server`, `database`, `authentication` and `user`: what the run
///   connected, or tried to connect, to and how. `server` and `authentication`
///   are `null` when unknown; `database` (the one in use once connected,
///   otherwise the one asked for) and `user` (the login name of a SQL login)
///   are left out when there is none.
/// - `encrypt`: whether the connection was encrypted, as far as it is known;
///   left out when no session was established, or the client cannot tell.
/// - `encryptMode`: the mode asked for (`mandatory`, `optional`, `strict`).
/// - `trustServerCertificate`: whether the server's certificate was trusted
///   without validation, as asked for; always `false` with strict
///   encryption, which validates the certificate whatever `-C` asked.
/// - `serverVersion`, `connectMs` and `targetType`: once connected, when known.
///
/// A document's own fields follow, flattened in.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionView<'a, E> {
    pub server: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<&'a str>,
    pub authentication: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypt: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypt_mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_server_certificate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_type: Option<&'static str>,
    #[serde(flatten)]
    pub extras: E,
}

/// The stable, machine-readable class of an error element. An error gets its
/// category in up to three stages, and some get none:
///
/// 1. **Identifiers** ([`ErrorCategory::from_identifiers`]): what its SQL
///    Server error number and ODBC SQLSTATE say of it alone (a refused login,
///    a time limit, a cancellation, a connection that failed). This is only a
///    first pass: a SQL error from a batch, `Invalid column name` for one, says
///    nothing about where it arose.
/// 2. **Context**, when the identifiers are silent. Each writer settles it
///    from where the error arose: the query writer from whether it was
///    connecting or running a batch (`json::classify`), the diagnose report
///    from the check or session it belongs to (`report::error_category`).
///    Only an error of the driver or the server can be given a class this way;
///    sqlcmd's own messages (an unreadable `:r` file, a rejected option) are
///    not about the connection, whatever phase the run is in.
/// 3. **None**: the field is left out for an error that stays unclassified: a
///    message of sqlcmd's own, an informational message (`PRINT`, severity 10
///    or less), or one that is unknown.
///
/// The host that raised an error can also say its category (the `category` of
/// `mssql_sqlcmd_json_add_message`, e.g. `unsupportedOperation` for a command
/// refused in JSON mode); that overrides all three stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// The server could not be reached, or the connection was lost.
    Connection,
    /// The server refused the login.
    Authentication,
    /// A statement failed: a SQL Server error from a batch.
    Query,
    /// The operation was canceled.
    Cancellation,
    /// A time limit ran out.
    Timeout,
    /// The command or option is not supported in this mode.
    UnsupportedOperation,
}

/// The errors SQL Server raises when it refuses a login.
pub const LOGIN_ERRORS: [u32; 6] = [18452, 18456, 18470, 18486, 18487, 18488];

/// The errors whose text quotes the login: the refusals above, and the other
/// login errors whose message names the user (a logon trigger that failed, a
/// login that is disabled, locked out or has to change its password, or one
/// that only administrators may use at this time: 18451, whose cause is the
/// server's state). For redaction only: they do not make the failure a refused
/// login.
pub const LOGIN_NAMING_ERRORS: [u32; 12] = [
    17892, 18401, 18451, 18452, 18456, 18461, 18462, 18470, 18471, 18486, 18487, 18488,
];

/// The login succeeded but the database could not be opened.
pub const DATABASE_ERRORS: [u32; 2] = [4060, 4064];

/// The SQLSTATE of ODBC Driver 18's failure to authenticate a user with
/// Microsoft Entra ID (`IDS_FA_AUTH_FAILED`): it could not get a token for the
/// login. Defined here, which every target compiles, and re-exported by
/// `diagnostics::driver`, which only 64-bit targets do.
pub const ENTRA_TOKEN_FAILED: &str = "FA004";

/// Whether an ODBC SQLSTATE says the driver could not be loaded or used for
/// a connection (data source not found, driver not found or not loadable,
/// environment or connection allocation failed). Other `IM` states are not
/// about connecting: `IM001`, the driver not supporting a function, can come
/// from a statement after the connection was made.
pub fn driver_load_failure(state: &str) -> bool {
    matches!(state, "IM002" | "IM003" | "IM004" | "IM005" | "IM014")
}

/// `trustServerCertificate` as a document reports it: whether the server's
/// certificate is trusted without validation. Strict encryption validates it
/// whatever `-C` or a data source asked, so it is `false` there; `None` (no
/// connection was asked for) stays unknown.
pub fn trust_server_certificate(encrypt_mode: Option<&str>, trusted: Option<bool>) -> Option<bool> {
    trusted.map(|trusted| trusted && encrypt_mode != Some("strict"))
}

/// Whether a message is informational, not an error whatever list it travels
/// in: its class is 10 or lower (the `Changed database context…` and `Changed
/// language setting…` of a login, 5701 and 5703), or its SQLSTATE is a warning
/// (`01…`). The one exception is `01000` without a server error number, the
/// state unixODBC's driver manager reports, with number 0, when it cannot load
/// the driver (`Can't open lib`) and the connection fails. The driver's own
/// warnings (`01S00`, `01S02`) come with a connection that succeeded and stay
/// informational. An informational message has no category.
pub fn is_informational(sql_state: Option<&str>, number: Option<i64>, class: Option<i64>) -> bool {
    let warning = sql_state.is_some_and(|state| {
        state.starts_with("01") && (state != "01000" || number.is_some_and(|n| n != 0))
    });
    warning || class.is_some_and(|c| (1..=10).contains(&c))
}

impl ErrorCategory {
    pub fn name(self) -> &'static str {
        match self {
            ErrorCategory::Connection => "connection",
            ErrorCategory::Authentication => "authentication",
            ErrorCategory::Query => "query",
            ErrorCategory::Cancellation => "cancellation",
            ErrorCategory::Timeout => "timeout",
            ErrorCategory::UnsupportedOperation => "unsupportedOperation",
        }
    }

    /// The class of a refusal the server reports together with a
    /// [`DATABASE_ERRORS`] one in the same connection attempt: the login was
    /// accepted and the database could not be opened, so the refusal is not
    /// about the credentials. Both documents use it.
    pub fn when_login_accepted(self) -> Self {
        match self {
            ErrorCategory::Authentication => ErrorCategory::Connection,
            other => other,
        }
    }

    /// Stage 1 of the classification, the first pass only: what an error's SQL
    /// Server number and ODBC SQLSTATE say of it alone: a refused login, a
    /// time limit that ran out, a canceled operation, a connection that
    /// failed. `None` when they say nothing, which is no verdict: the writer
    /// then settles it from where the error arose (stage 2), and may find none
    /// (stage 3). The list is deliberately short: it holds the identifiers
    /// whose meaning does not depend on the context.
    pub fn from_identifiers(number: Option<i64>, sql_state: Option<&str>) -> Option<Self> {
        let state = sql_state.unwrap_or_default();
        if number
            .and_then(|n| u32::try_from(n).ok())
            .is_some_and(|n| LOGIN_ERRORS.contains(&n))
            || state.starts_with("28")
            || state == ENTRA_TOKEN_FAILED
        {
            Some(ErrorCategory::Authentication)
        } else if matches!(state, "HYT00" | "HYT01") {
            Some(ErrorCategory::Timeout)
        } else if state == "HY008" {
            Some(ErrorCategory::Cancellation)
        } else if state.starts_with("08") || driver_load_failure(state) {
            Some(ErrorCategory::Connection)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_classify_what_they_can() {
        for (number, state, expected) in [
            (Some(18456), Some("28000"), ErrorCategory::Authentication),
            (Some(18456), None, ErrorCategory::Authentication),
            (None, Some("28000"), ErrorCategory::Authentication),
            (
                None,
                Some(ENTRA_TOKEN_FAILED),
                ErrorCategory::Authentication,
            ),
            (Some(0), Some("HYT00"), ErrorCategory::Timeout),
            (None, Some("HYT01"), ErrorCategory::Timeout),
            (None, Some("HY008"), ErrorCategory::Cancellation),
            (Some(-1), Some("08001"), ErrorCategory::Connection),
            (None, Some("08S01"), ErrorCategory::Connection),
            (None, Some("IM002"), ErrorCategory::Connection),
        ] {
            assert_eq!(
                ErrorCategory::from_identifiers(number, state),
                Some(expected),
                "{number:?} {state:?}"
            );
        }
        // A syntax error or a missing column says nothing about where it arose.
        assert_eq!(
            ErrorCategory::from_identifiers(Some(207), Some("42S22")),
            None
        );
        // `IM001` (a function the driver does not support) is not about
        // loading it, and can come from a statement.
        assert_eq!(ErrorCategory::from_identifiers(None, Some("IM001")), None);
        assert_eq!(
            ErrorCategory::from_identifiers(None, Some("IM014")),
            Some(ErrorCategory::Connection)
        );
        assert_eq!(ErrorCategory::from_identifiers(None, None), None);
    }

    #[test]
    fn categories_have_stable_names() {
        for (category, name) in [
            (ErrorCategory::Connection, "connection"),
            (ErrorCategory::Authentication, "authentication"),
            (ErrorCategory::Query, "query"),
            (ErrorCategory::Cancellation, "cancellation"),
            (ErrorCategory::Timeout, "timeout"),
            (ErrorCategory::UnsupportedOperation, "unsupportedOperation"),
        ] {
            assert_eq!(category.name(), name);
        }
    }

    #[test]
    fn strict_encryption_never_trusts_the_certificate() {
        for (mode, trusted, reported) in [
            (Some("strict"), Some(true), Some(false)),
            (Some("strict"), Some(false), Some(false)),
            (Some("strict"), None, None),
            (Some("mandatory"), Some(true), Some(true)),
            (Some("optional"), Some(true), Some(true)),
            (Some("mandatory"), Some(false), Some(false)),
            (None, Some(true), Some(true)),
            (None, None, None),
        ] {
            assert_eq!(
                trust_server_certificate(mode, trusted),
                reported,
                "{mode:?} {trusted:?}"
            );
        }
    }

    #[test]
    fn a_refusal_that_comes_with_a_database_error_is_not_about_the_credentials() {
        assert_eq!(
            ErrorCategory::Authentication.when_login_accepted(),
            ErrorCategory::Connection
        );
        assert_eq!(
            ErrorCategory::Timeout.when_login_accepted(),
            ErrorCategory::Timeout
        );
    }

    #[test]
    fn informational_messages_are_told_by_sqlstate_or_class() {
        assert!(is_informational(Some("01000"), Some(5701), Some(10)));
        assert!(is_informational(None, None, Some(10)));
        assert!(is_informational(Some("01000"), Some(5701), None));
        assert!(!is_informational(Some("28000"), Some(18456), Some(14)));
        assert!(!is_informational(Some("HYT00"), None, Some(0)));
        assert!(!is_informational(None, None, None));
        // unixODBC's `Can't open lib` is `01000` with number 0; the driver's
        // own `01S00` with number 0 comes with a connection that succeeded.
        assert!(!is_informational(Some("01000"), Some(0), None));
        assert!(!is_informational(Some("01000"), None, Some(0)));
        assert!(is_informational(Some("01S00"), Some(0), None));
        assert!(is_informational(Some("01S02"), None, None));
    }

    #[test]
    fn the_names_a_login_error_quotes_include_every_refusal() {
        for number in LOGIN_ERRORS {
            assert!(LOGIN_NAMING_ERRORS.contains(&number), "{number}");
        }
    }
}
