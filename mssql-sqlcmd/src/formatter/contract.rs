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
/// The host that raised an error can also say its category
/// ([`ErrorCategory::from_code`], e.g. `unsupportedOperation` for a command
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

    /// The category for a `MSSQL_SQLCMD_CATEGORY_*` value; `None` for 0, which
    /// leaves the library to derive it, and for an unknown value.
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            1 => Some(ErrorCategory::Connection),
            2 => Some(ErrorCategory::Authentication),
            3 => Some(ErrorCategory::Query),
            4 => Some(ErrorCategory::Cancellation),
            5 => Some(ErrorCategory::Timeout),
            6 => Some(ErrorCategory::UnsupportedOperation),
            _ => None,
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
        // The errors SQL Server raises when it refuses a login.
        const LOGIN_ERRORS: [i64; 7] = [18451, 18452, 18456, 18470, 18486, 18487, 18488];
        // The driver could not get a Microsoft Entra token for the login.
        const ENTRA_TOKEN_FAILED: &str = "FA004";
        let state = sql_state.unwrap_or_default();
        if number.is_some_and(|n| LOGIN_ERRORS.contains(&n))
            || state.starts_with("28")
            || state == ENTRA_TOKEN_FAILED
        {
            Some(ErrorCategory::Authentication)
        } else if matches!(state, "HYT00" | "HYT01") {
            Some(ErrorCategory::Timeout)
        } else if state == "HY008" {
            Some(ErrorCategory::Cancellation)
        } else if state.starts_with("08") || state.starts_with("IM") {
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
            (None, Some("FA004"), ErrorCategory::Authentication),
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
        assert_eq!(ErrorCategory::from_identifiers(None, None), None);
    }

    #[test]
    fn categories_have_stable_names_and_codes() {
        let all = [
            (1, "connection"),
            (2, "authentication"),
            (3, "query"),
            (4, "cancellation"),
            (5, "timeout"),
            (6, "unsupportedOperation"),
        ];
        for (code, name) in all {
            assert_eq!(ErrorCategory::from_code(code).unwrap().name(), name);
        }
        assert_eq!(ErrorCategory::from_code(0), None);
        assert_eq!(ErrorCategory::from_code(7), None);
    }
}
