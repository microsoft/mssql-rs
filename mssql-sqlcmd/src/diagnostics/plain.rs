// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! End-user wording for failures of diagnose's own checks.
//!
//! The client library's errors (`mssql_tds::error::Error`) are written for
//! programmers: they name platform functions, hex statuses and Rust types.
//! The reports say what happened in plain words instead, from the typed
//! error and, for a TLS failure, from the stable symbolic status the library
//! text carries (`SEC_E_UNTRUSTED_ROOT`). The library's own text is never
//! echoed into either report: the JSON report's error records carry the same
//! plain words, with the symbolic status in their `code`.

use mssql_tds::error::Error;
use mssql_tds::security::SecurityError;

use super::stages::Stage;
use super::{LocalizedArg, LocalizedText, kerberos};

/// The words of the operating system's own error, without the wrappers Rust
/// puts around them: a leading `IO error:` and the `(os error N)` suffix
/// (the number is in the record's `osError`).
pub(super) fn strip_rust_wrappers(text: &str) -> String {
    let mut text = text.trim().to_string();
    if let Some(rest) = text.strip_prefix("IO error:") {
        text = rest.trim_start().to_string();
    }
    while let Some(at) = text.rfind(" (os error ") {
        let tail = &text[at + " (os error ".len()..];
        let digits = tail.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 || !tail[digits..].starts_with(')') {
            break;
        }
        let rest = tail[digits + 1..].to_string();
        text.truncate(at);
        text.push_str(&rest);
    }
    text
}

/// The operating system's words for a failure, as the system gave them
/// without Rust's wrappers or the period they end with: sqlcmd's own sentence
/// adds the punctuation.
pub(super) fn os_text(text: &str) -> String {
    strip_rust_wrappers(text)
        .trim_end_matches(['.', ' '])
        .to_string()
}

/// The operating system's words for a failure, as the system gave them,
/// unless the text is the client library's own (see [`plain_or`]), which a
/// plain sentence replaces.
pub(super) fn os_words(text: &str) -> LocalizedText {
    plain_or(text, || {
        LocalizedText::new(
            "diagnose.error.io_failed",
            "an input or output operation failed",
            vec![],
        )
    })
}

/// The words for an I/O failure's text: the operating system's own, without
/// Rust's wrappers, as the system gave them; a sentence for a text the client
/// library builds itself (the LocalDB ones, see [`tds_io_words`]); and
/// `fallback` for any other text that names the library's internals (function
/// names, hex codes).
fn plain_or(text: &str, fallback: impl FnOnce() -> LocalizedText) -> LocalizedText {
    let words = os_text(text);
    if let Some(known) = tds_io_words(&words) {
        known
    } else if carries_internals(&words) {
        fallback()
    } else {
        LocalizedText::literal(words)
    }
}

/// A status LocalDB's instance API returns, as the client library writes it
/// after `error code: 0x` (an HRESULT whose low word is the status's event
/// ID, as documented in "LocalDB error message reference",
/// <https://learn.microsoft.com/en-us/sql/relational-databases/express-localdb-error-messages/sql-server-express-localdb-reference-error-messages>),
/// with the plain sentence for it, which gives the documented user action
/// when it is short.
struct LocalDbStatus {
    code: u32,
    name: &'static str,
    id: &'static str,
    english: &'static str,
}

/// The statuses `LocalDBStartInstance` or `LocalDBGetInstanceInfo` document
/// as returned (the only LocalDB calls the client library makes) that a user
/// can act on, with the documented action when it is short. Statuses with no
/// documented action, or that report a bug in the caller (invalid parameter,
/// insufficient buffer), and the internal error are not mapped: they keep the
/// generic sentence. Sources: the two function pages under
/// <https://learn.microsoft.com/en-us/sql/relational-databases/express-localdb-instance-apis/>.
const LOCALDB_STATUSES: [LocalDbStatus; 9] = [
    LocalDbStatus {
        code: 0x89C5_0107,
        name: "LOCALDB_ERROR_UNKNOWN_INSTANCE",
        id: "diagnose.error.localdb_unknown_instance",
        english: "the LocalDB instance does not exist; check the instance name",
    },
    LocalDbStatus {
        code: 0x89C5_011B,
        name: "LOCALDB_ERROR_INVALID_INSTANCE_NAME",
        id: "diagnose.error.localdb_invalid_instance_name",
        english: "the LocalDB instance name contains invalid characters or is too long",
    },
    LocalDbStatus {
        code: 0x89C5_0116,
        name: "LOCALDB_ERROR_NOT_INSTALLED",
        id: "diagnose.error.localdb_not_installed",
        english: "LocalDB is not installed on this computer",
    },
    LocalDbStatus {
        code: 0x89C5_010A,
        name: "LOCALDB_ERROR_SQL_SERVER_STARTUP_FAILED",
        id: "diagnose.error.localdb_sql_server_failed",
        english: "SQL Server failed to start for the LocalDB instance; see the Windows \
                  Application event log",
    },
    LocalDbStatus {
        code: 0x89C5_010C,
        name: "LOCALDB_ERROR_CANNOT_CREATE_SQL_PROCESS",
        id: "diagnose.error.localdb_cannot_create_process",
        english: "the SQL Server process for the LocalDB instance could not be created; see \
                  the Windows Application event log",
    },
    LocalDbStatus {
        code: 0x89C5_010B,
        name: "LOCALDB_ERROR_INSTANCE_CONFIGURATION_CORRUPT",
        id: "diagnose.error.localdb_instance_corrupt",
        english: "the LocalDB instance's configuration is corrupted; repair or delete the \
                  instance",
    },
    LocalDbStatus {
        code: 0x89C5_0115,
        name: "LOCALDB_ERROR_WAIT_TIMEOUT",
        id: "diagnose.error.localdb_wait_timeout",
        english: "LocalDB timed out waiting for another operation; try again",
    },
    LocalDbStatus {
        code: 0x89C5_0118,
        name: "LOCALDB_ERROR_AUTO_INSTANCE_CREATE_FAILED",
        id: "diagnose.error.localdb_auto_instance_failed",
        english: "the automatic LocalDB instance could not be created; see the Windows \
                  Application event log",
    },
    LocalDbStatus {
        code: 0x89C5_0104,
        name: "LOCALDB_ERROR_INSTANCE_FOLDER_PATH_TOO_LONG",
        id: "diagnose.error.localdb_path_too_long",
        english: "the path of the LocalDB instance's folder in the user profile is too long; use \
                  a shorter instance name",
    },
];

/// The status in [`LOCALDB_STATUSES`] a LocalDB start or query failure's text
/// carries; other statuses, documented or not, are not mapped. The client
/// library writes `... for instance '<name>' with error code: 0x{:08X}`, with
/// the status last, so it is read from the end: the instance name is the
/// user's and can hold the marker or a hex number itself. The status is
/// exactly eight hex digits ending the text, or there is none.
fn localdb_status(text: &str) -> Option<&'static LocalDbStatus> {
    if !(text.starts_with("LocalDBStartInstance failed")
        || text.starts_with("LocalDBGetInstanceInfo failed"))
    {
        return None;
    }
    let digits = text.rsplit_once(" with error code: 0x")?.1;
    if digits.len() != 8 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let code = u32::from_str_radix(digits, 16).ok()?;
    LOCALDB_STATUSES.iter().find(|status| status.code == code)
}

/// The symbolic name of the LocalDB status an I/O error's text carries, for
/// the record's `code`, as a TLS record carries `SEC_E_UNTRUSTED_ROOT`.
pub(super) fn localdb_status_name(text: &str) -> Option<&'static str> {
    localdb_status(&os_text(text)).map(|status| status.name)
}

/// The words for an I/O error the client library builds itself (LocalDB's
/// start, query and load failures), which are not the operating system's:
/// they name library functions and hex codes. A start or query failure with a
/// status in [`LOCALDB_STATUSES`] says what it means; the instance is named in
/// the check's fields.
fn tds_io_words(text: &str) -> Option<LocalizedText> {
    if let Some(status) = localdb_status(text) {
        return Some(LocalizedText::new(status.id, status.english, vec![]));
    }
    let (id, english) = if text.starts_with("LocalDBStartInstance failed") {
        (
            "diagnose.error.localdb_start_failed",
            "the LocalDB instance could not be started",
        )
    } else if text.starts_with("LocalDBGetInstanceInfo failed") {
        (
            "diagnose.error.localdb_info_failed",
            "the LocalDB instance's information could not be read",
        )
    } else if text.starts_with("LocalDB registry key not found")
        || text.starts_with("No valid LocalDB versions found")
        || text.starts_with("Failed to open LocalDB version key")
        || text.starts_with("InstanceAPIPath registry value")
        || text.starts_with("Failed to load sqluserinstance.dll")
        || text.ends_with("function not found in sqluserinstance.dll")
    {
        (
            "diagnose.error.localdb_not_loaded",
            "LocalDB could not be loaded on this computer",
        )
    } else {
        return None;
    };
    Some(LocalizedText::new(id, english, vec![]))
}

/// A TLS failure's text without the host it names
/// (`TLS handshake failed for '<host>': `): the host is the user's input, so a
/// status or phrase in it is not the failure's.
fn without_host(text: &str) -> &str {
    text.strip_prefix("TLS handshake failed for '")
        .and_then(|rest| rest.split_once("': "))
        .map_or(text, |(_, failure)| failure)
}

/// The stable symbolic status a library text carries (`SEC_E_UNTRUSTED_ROOT`),
/// as the platform documents it, without the function that returned it or the
/// hex value.
pub(super) fn symbolic_status(text: &str) -> Option<String> {
    let text = without_host(text);
    const PREFIXES: [&str; 5] = ["SEC_E_", "SEC_I_", "CERT_E_", "TRUST_E_", "CRYPT_E_"];
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|token| {
            PREFIXES.iter().any(|prefix| {
                token.strip_prefix(prefix).is_some_and(|rest| {
                    !rest.is_empty()
                        && rest
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                })
            })
        })
        .map(str::to_string)
        .or_else(|| apple_status(text).map(|status| status.name.to_string()))
}

/// A Security.framework / Secure Transport status that macOS's TLS stack
/// returns for a certificate failure, as the client library's error text
/// shows it. The text is `SecCopyErrorMessageString`'s message for the status
/// (or `error code <N>` when it has none), as `security-framework`'s
/// `Error` displays it. Apple builds those messages from the comments that
/// follow the constants in `SecBase.h` (`generateErrStrings.pl`), so each
/// `message` below is that comment, and `name` and `code` that constant
/// (apple-oss-distributions/Security, `base/SecBase.h`, which
/// `security-framework-sys` mirrors for the errSSL codes and errSecNotTrusted).
struct AppleStatus {
    code: i32,
    name: &'static str,
    /// The reason the reports give for it; its category is
    /// [`TlsReason::category`].
    reason: TlsReason,
    /// The message, lower case.
    message: &'static str,
}

const APPLE_TLS_STATUSES: [AppleStatus; 12] = [
    AppleStatus {
        code: -9807,
        name: "errSSLXCertChainInvalid",
        reason: TlsReason::UntrustedChain,
        message: "invalid certificate chain",
    },
    AppleStatus {
        code: -9812,
        name: "errSSLUnknownRootCert",
        reason: TlsReason::UntrustedChain,
        message: "valid cert chain, untrusted root",
    },
    AppleStatus {
        code: -9813,
        name: "errSSLNoRootCert",
        reason: TlsReason::UntrustedChain,
        message: "cert chain not verified by root",
    },
    AppleStatus {
        code: -67843,
        name: "errSecNotTrusted",
        reason: TlsReason::UntrustedChain,
        message: "the certificate was not trusted",
    },
    AppleStatus {
        code: -67826,
        name: "errSecInvalidCertAuthority",
        reason: TlsReason::UntrustedChain,
        message: "the certificate authority was not valid",
    },
    // macOS turns down a TLS server certificate issued after 2019-07-01 that
    // is valid for more than 825 days (398 days for one from a root that ships
    // with macOS). Security.framework reports one status, so this one says
    // nothing about whether the chain is trusted.
    // Sources: https://support.apple.com/en-us/103769 (825 days) and
    // https://support.apple.com/en-us/102028 (398 days). The JSON category
    // stays `trustChain`: the certificate is not acceptable to the client's
    // trust evaluation.
    AppleStatus {
        code: -67901,
        name: "errSecCertificateValidityPeriodTooLong",
        reason: TlsReason::ValidityTooLong,
        message: "the validity period in the certificate exceeds the maximum allowed",
    },
    AppleStatus {
        code: -9814,
        name: "errSSLCertExpired",
        reason: TlsReason::OutsideValidity,
        message: "chain had an expired cert",
    },
    AppleStatus {
        code: -67818,
        name: "errSecCertificateExpired",
        reason: TlsReason::OutsideValidity,
        message: "an expired certificate was detected",
    },
    AppleStatus {
        code: -9815,
        name: "errSSLCertNotYetValid",
        reason: TlsReason::OutsideValidity,
        message: "chain had a cert not yet valid",
    },
    AppleStatus {
        code: -67819,
        name: "errSecCertificateNotValidYet",
        reason: TlsReason::OutsideValidity,
        message: "the certificate is not yet valid",
    },
    AppleStatus {
        code: -9843,
        name: "errSSLHostNameMismatch",
        reason: TlsReason::NameMismatch,
        message: "peer host name mismatch",
    },
    AppleStatus {
        code: -67602,
        name: "errSecHostNameMismatch",
        reason: TlsReason::NameMismatch,
        message: "a host name mismatch has occurred",
    },
];

/// The status in [`APPLE_TLS_STATUSES`] a text carries, by its message or by
/// the `error code <N>` the library writes when Apple has no message. The
/// number is read once, from the last marker, and compared as an integer.
fn apple_status(text: &str) -> Option<&'static AppleStatus> {
    let text = text.to_ascii_lowercase();
    let code = text.rfind("error code ").and_then(|at| {
        let rest = &text[at + "error code ".len()..];
        let end = rest
            .char_indices()
            .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-')))
            .map_or(rest.len(), |(i, _)| i);
        rest[..end].parse::<i32>().ok()
    });
    APPLE_TLS_STATUSES
        .iter()
        .find(|status| text.contains(status.message) || code == Some(status.code))
}

/// Why a TLS handshake failed, in the words the report uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TlsReason {
    /// The client's own check: the certificate has expired.
    CertificateExpired,
    /// Read from the library's text: expired or not yet valid.
    OutsideValidity,
    UntrustedChain,
    NameMismatch,
    Protocol,
    Cipher,
    ConnectionEnded,
    /// The pinned certificate file is not the one the server presented.
    PinnedCertificateDiffers,
    NoCertificate,
    CertificateFileNotFound,
    CertificateFileInvalid,
    /// Read from the library's text (macOS): the certificate is valid for
    /// longer than the client's trust policy allows.
    ValidityTooLong,
}

impl TlsReason {
    /// Every reason, for tests.
    #[cfg(test)]
    pub(super) const ALL: [Self; 12] = [
        Self::CertificateExpired,
        Self::OutsideValidity,
        Self::UntrustedChain,
        Self::NameMismatch,
        Self::Protocol,
        Self::Cipher,
        Self::ConnectionEnded,
        Self::PinnedCertificateDiffers,
        Self::NoCertificate,
        Self::CertificateFileNotFound,
        Self::CertificateFileInvalid,
        Self::ValidityTooLong,
    ];

    /// The reason a TLS failure shows: the typed error first, then the
    /// reason read from the library's text. A typed error's text is never
    /// read, nor is that of an error that names the user's certificate file
    /// ([`names_a_path`]).
    pub(super) fn of(error: &Error) -> Option<Self> {
        Self::typed(error).or_else(|| {
            (!names_a_path(error))
                .then(|| Self::of_text(&error.to_string()))
                .flatten()
        })
    }

    /// The reason a typed error names by itself.
    pub(super) fn typed(error: &Error) -> Option<Self> {
        match error {
            Error::CertificateExpired => Some(Self::CertificateExpired),
            Error::CertificateMismatch => Some(Self::PinnedCertificateDiffers),
            Error::NoServerCertificate => Some(Self::NoCertificate),
            Error::CertificateNotFound { .. } => Some(Self::CertificateFileNotFound),
            Error::InvalidCertificateFormat { .. } => Some(Self::CertificateFileInvalid),
            _ => None,
        }
    }

    /// The `tlsFailure` category token a reason is reported under, the inverse
    /// of the match in [`TlsReason::of_text`]: a certificate valid for too long is, like a pinned
    /// certificate that differs or none presented, not acceptable to the
    /// client's trust evaluation, so `trustChain`. The certificate file
    /// errors have none.
    pub(super) fn category(self) -> Option<&'static str> {
        match self {
            Self::CertificateExpired | Self::OutsideValidity => Some("expired"),
            Self::UntrustedChain
            | Self::ValidityTooLong
            | Self::PinnedCertificateDiffers
            | Self::NoCertificate => Some("trustChain"),
            Self::NameMismatch => Some("hostnameMismatch"),
            Self::Protocol => Some("protocol"),
            Self::Cipher => Some("cipher"),
            Self::ConnectionEnded => Some("reset"),
            Self::CertificateFileNotFound | Self::CertificateFileInvalid => None,
        }
    }

    /// The reason read from the library's text, for a failure only its text
    /// is known of (a handshake phase the client recorded).
    fn of_text(text: &str) -> Option<Self> {
        let text = without_host(text);
        // macOS: Security.framework's status first, which can be a reason
        // of its own within a category.
        if let Some(status) = apple_status(text) {
            return Some(status.reason);
        }
        match super::tls_category_by_needles(text)? {
            "expired" => Some(Self::OutsideValidity),
            "trustChain" => Some(Self::UntrustedChain),
            "hostnameMismatch" => Some(Self::NameMismatch),
            "protocol" => Some(Self::Protocol),
            "cipher" => Some(Self::Cipher),
            "reset" => Some(Self::ConnectionEnded),
            _ => None,
        }
    }

    pub(super) fn text(self) -> LocalizedText {
        let (id, english) = match self {
            Self::CertificateExpired => (
                "diagnose.tls_reason.certificate_expired",
                "the server's certificate has expired",
            ),
            Self::OutsideValidity => (
                "diagnose.tls_reason.outside_validity",
                "the server's certificate is outside its validity period (it has expired or is \
                 not yet valid)",
            ),
            Self::UntrustedChain => (
                "diagnose.tls_reason.untrusted_chain",
                "the server's certificate chain was issued by an authority that is not trusted",
            ),
            Self::NameMismatch => (
                "diagnose.tls_reason.name_mismatch",
                "the server's certificate does not name the host that was connected to",
            ),
            Self::Protocol => (
                "diagnose.tls_reason.protocol",
                "the client and the server could not agree on a TLS protocol version",
            ),
            Self::Cipher => (
                "diagnose.tls_reason.cipher",
                "the client and the server share no TLS cipher suite",
            ),
            Self::ConnectionEnded => (
                "diagnose.tls_reason.connection_ended",
                "the connection was ended during the handshake",
            ),
            Self::PinnedCertificateDiffers => (
                "diagnose.tls_reason.pinned_certificate_differs",
                "the server's certificate is not the one in the certificate file that was given",
            ),
            Self::NoCertificate => (
                "diagnose.tls_reason.no_certificate",
                "the server did not present a certificate",
            ),
            Self::CertificateFileNotFound => (
                "diagnose.tls_reason.certificate_file_not_found",
                "the server certificate file that was given was not found",
            ),
            Self::CertificateFileInvalid => (
                "diagnose.tls_reason.certificate_file_invalid",
                "the server certificate file that was given is not a valid certificate",
            ),
            Self::ValidityTooLong => (
                "diagnose.tls_reason.validity_too_long",
                "the server's certificate is valid for longer than this computer accepts",
            ),
        };
        LocalizedText::new(id, english, vec![])
    }
}

/// The short phrase for the Connection attempt row's TLS failure, from the
/// category token the JSON keeps (`tlsFailure`), unless the reason says more:
/// `row_reason` (see [`tls_row_reason`]) names a failure the category folds
/// into `trustChain`.
pub(super) fn tls_row_phrase(category: &str, row_reason: Option<&str>) -> Option<LocalizedText> {
    let (id, english) = match (row_reason, category) {
        (Some(PINNED_CERTIFICATE_DIFFERS), _) => (
            "diagnose.tls_failure.pinned_certificate_differs",
            "certificate differs from the certificate file",
        ),
        (Some(NO_CERTIFICATE), _) => (
            "diagnose.tls_failure.no_certificate",
            "no server certificate presented",
        ),
        (Some(VALIDITY_TOO_LONG), _) => (
            "diagnose.tls_failure.validity_too_long",
            "certificate valid for longer than allowed",
        ),
        (_, "expired") => (
            "diagnose.tls_failure.outside_validity",
            "certificate expired or not yet valid",
        ),
        (_, "trustChain") => (
            "diagnose.tls_failure.untrusted_chain",
            "untrusted certificate chain",
        ),
        (_, "hostnameMismatch") => (
            "diagnose.tls_failure.name_mismatch",
            "certificate does not name the host",
        ),
        (_, "protocol") => (
            "diagnose.tls_failure.protocol",
            "no common protocol version",
        ),
        (_, "cipher") => ("diagnose.tls_failure.cipher", "no common cipher suite"),
        (_, "reset") => (
            "diagnose.tls_failure.connection_ended",
            "connection ended during the handshake",
        ),
        _ => return None,
    };
    Some(LocalizedText::new(id, english, vec![]))
}

/// The row-only value for a TLS failure that the JSON's `tlsFailure` category
/// (`trustChain`) does not tell apart from an untrusted chain.
const PINNED_CERTIFICATE_DIFFERS: &str = "pinnedCertificateDiffers";
const NO_CERTIFICATE: &str = "noCertificate";
const VALIDITY_TOO_LONG: &str = "certificateValidityTooLong";

/// The reason for the row's phrase, kept in a check field the JSON leaves
/// out, when `error` is one the category `trustChain` also covers: a pinned
/// certificate that differs or none presented (typed errors), or the macOS
/// status for a certificate valid for too long (read from the library's text).
pub(super) fn tls_row_reason(error: &Error) -> Option<&'static str> {
    match error {
        Error::CertificateMismatch => Some(PINNED_CERTIFICATE_DIFFERS),
        Error::NoServerCertificate => Some(NO_CERTIFICATE),
        _ => {
            (TlsReason::of(error) == Some(TlsReason::ValidityTooLong)).then_some(VALIDITY_TOO_LONG)
        }
    }
}

/// What a failed TLS handshake says in the error chain and where the text
/// names it: the reason, with the symbolic status in parentheses when the
/// library's text carries one; without a reason, the plain statement.
pub(super) fn tls_error_text(error: &Error) -> LocalizedText {
    let (reason, status) = reason_and_status(error);
    tls_words(reason, status)
}

/// The reason and the symbolic status of a TLS failure. A typed error's text,
/// and the text of an error that names the user's certificate file, can hold
/// the user's path: neither is read. The text of the others is read once.
/// The file guard is defense in depth here: every caller already excludes a
/// certificate file I/O error (`is_tls_error`, `error_text`), and the unit
/// test calls it directly.
fn reason_and_status(error: &Error) -> (Option<TlsReason>, Option<String>) {
    if let Some(reason) = TlsReason::typed(error) {
        return (Some(reason), None);
    }
    if names_a_path(error) {
        return (None, None);
    }
    let text = error.to_string();
    (TlsReason::of_text(&text), symbolic_status(&text))
}

/// Whether the error's text holds the path of the certificate file the user
/// gave, which is input and says nothing about the TLS failure.
fn names_a_path(error: &Error) -> bool {
    matches!(
        error,
        Error::CertificateNotFound { .. }
            | Error::InvalidCertificateFormat { .. }
            | Error::CertificateFileIoError { .. }
    )
}

/// The symbolic status a TLS failure's reports show, if its text carries one.
pub(super) fn tls_status(error: &Error) -> Option<String> {
    reason_and_status(error).1
}

/// What a failed TLS handshake says: the `reason`, with the symbolic `status`
/// in parentheses when there is one.
fn tls_words(reason: Option<TlsReason>, status: Option<String>) -> LocalizedText {
    match (reason, status) {
        (Some(reason), Some(status)) => {
            let reason = reason.text();
            LocalizedText::new_with_args(
                "diagnose.error.tls_reason_with_status",
                format!("{reason} ({status})"),
                vec![
                    LocalizedArg::localized_text("reason", &reason),
                    LocalizedArg::text("status", status),
                ],
            )
        }
        (Some(reason), None) => reason.text(),
        (None, Some(status)) => LocalizedText::new(
            "diagnose.error.tls_failed_with_status",
            format!("the TLS handshake failed ({status})"),
            vec![("status", status)],
        ),
        (None, None) => LocalizedText::new(
            "diagnose.error.tls_failed",
            "the TLS handshake failed",
            vec![],
        ),
    }
}

/// The finding for a TLS handshake that failed: starts with the plain
/// statement, then the reason in words.
pub(super) fn tls_finding(error: &Error) -> LocalizedText {
    match reason_and_status(error) {
        (Some(reason), status) => {
            let reason = tls_words(Some(reason), status);
            LocalizedText::new_with_args(
                "diagnose.finding.tls_handshake_failed_with_reason",
                format!("The TLS handshake failed: {reason}."),
                vec![LocalizedArg::localized_text("reason", &reason)],
            )
        }
        (None, Some(status)) => LocalizedText::new(
            "diagnose.finding.tls_handshake_failed_unspecified_with_status",
            format!("The TLS handshake failed ({status})."),
            vec![("status", status)],
        ),
        (None, None) => LocalizedText::new(
            "diagnose.finding.tls_handshake_failed_unspecified",
            "The TLS handshake failed.",
            vec![],
        ),
    }
}

/// A failure of the security package for integrated authentication, in plain
/// words: no function names or hex statuses, only the symbolic status name
/// the platform documents when it has one.
pub(super) fn security_text(error: &SecurityError) -> LocalizedText {
    let (id, english) = match error {
        SecurityError::LoadLibraryFailed(_) => (
            "diagnose.error.security_library_not_loaded",
            "the security library for integrated authentication could not be loaded",
        ),
        SecurityError::InvalidToken => (
            "diagnose.error.security_invalid_token",
            "the server's security token was not valid",
        ),
        SecurityError::TargetUnknown(_) => (
            "diagnose.error.security_target_unknown",
            "the SPN of the target is not known to the security package",
        ),
        SecurityError::InvalidSpnFormat(_) => (
            "diagnose.error.security_invalid_spn",
            "the SPN is not in a valid format",
        ),
        SecurityError::Timeout => (
            "diagnose.error.security_timed_out",
            "the security package did not answer in time",
        ),
        SecurityError::CredentialsExpired => (
            "diagnose.error.security_credentials_expired",
            "the credentials have expired",
        ),
        SecurityError::NoCredentials => (
            "diagnose.error.security_no_credentials",
            "no credentials are available for integrated authentication",
        ),
        SecurityError::AuthenticationDenied(_) => (
            "diagnose.error.security_denied",
            "the server denied the authentication",
        ),
        SecurityError::NotSupported(_) => (
            "diagnose.error.security_not_supported",
            "integrated authentication is not supported in this configuration",
        ),
        SecurityError::InternalError(_) => (
            "diagnose.error.security_internal",
            "integrated authentication failed inside the client",
        ),
        _ => {
            let codes = kerberos::SecurityCodes::of(error);
            let name = codes
                .sspi
                .and_then(kerberos::sspi_status_name)
                .or_else(|| codes.gss_major.and_then(kerberos::gss_major_name))
                .or_else(|| codes.gss_minor.and_then(kerberos::krb5_error_name));
            return match name {
                Some(name) => LocalizedText::new(
                    "diagnose.error.security_failed_with_status",
                    format!("the integrated login's security package reported an error ({name})"),
                    vec![("status", name.to_string())],
                ),
                None => LocalizedText::new(
                    "diagnose.error.security_failed",
                    "the integrated login's security package reported an error",
                    vec![],
                ),
            };
        }
    };
    LocalizedText::new(id, english, vec![])
}

/// The catalog id of the sentence that quotes the operating system's reason a
/// certificate file could not be read.
pub(super) const CERTIFICATE_FILE_UNREADABLE: &str = "diagnose.error.certificate_file_unreadable";

/// A client failure in plain words, from its type. The operating system's and
/// SQL Server's own messages stay as they are (without Rust's wrappers); the
/// client library's text is never echoed.
pub(super) fn error_text(error: &Error) -> LocalizedText {
    match error {
        Error::Io(io) => os_words(&io.to_string()),
        Error::SqlServerError { .. } => LocalizedText::literal(error.to_string()),
        Error::Security(security) => security_text(security),
        // Not a TLS error, but the certificate file could not be read: the
        // operating system's words say why, the path is labelled elsewhere.
        Error::CertificateFileIoError { error, .. } => {
            let reason = os_text(error);
            LocalizedText::new(
                CERTIFICATE_FILE_UNREADABLE,
                format!("the server certificate file that was given could not be read: {reason}"),
                vec![("reason", reason)],
            )
        }
        Error::TimeoutError(_) => LocalizedText::new(
            "diagnose.error.client_timed_out",
            "the operation did not finish within the time limit",
            vec![],
        ),
        Error::ConnectionClosed(_) => LocalizedText::new(
            "diagnose.error.client_connection_closed",
            "the connection was closed before the operation finished",
            vec![],
        ),
        _ if super::is_tls_error(error) => tls_error_text(error),
        Error::ConnectionError(_) => LocalizedText::new(
            "diagnose.error.client_connection_failed",
            "the connection could not be established",
            vec![],
        ),
        Error::ProtocolError(_) => LocalizedText::new(
            "diagnose.error.client_protocol",
            "the server's response was not what the client expected",
            vec![],
        ),
        _ => LocalizedText::new(
            "diagnose.error.client_failed",
            "the check could not be completed",
            vec![],
        ),
    }
}

/// A failed connection phase in plain words, from the text the client
/// recorded for it (no typed error is known): a handshake's reason, or an I/O
/// error's words as [`os_words`] gives them (the operating system's without
/// Rust's wrappers, or a LocalDB sentence), with the phase's name when the
/// text names the library's internals.
pub(super) fn phase_words(stage: Stage, text: &str) -> LocalizedText {
    if stage == Stage::Tls {
        return tls_words(TlsReason::of_text(text), symbolic_status(text));
    }
    plain_or(text, || {
        LocalizedText::new(stage.title_id(), stage.title_english(), vec![])
    })
}

/// Text from the client library or the platform that must not reach a
/// report.
const INTERNALS: [&str; 18] = [
    "InitializeSecurityContext",
    "AcquireCredentials",
    "QueryContextAttributes",
    "gss_",
    "status=0x",
    "error code: 0x",
    "error code -",
    "LocalDBStartInstance",
    "LocalDBGetInstanceInfo",
    "LocalDBCreateInstance",
    "LocalDBStopInstance",
    "win_tls",
    "os error",
    "IO error",
    "Error::",
    "Some(",
    "Err(",
    "mssql-tds",
];

/// What of the library's internals `text` shows: function names such as
/// `FooW failed`, hex statuses, Rust wrappers and type names.
pub(super) fn leaks(text: &str) -> Vec<String> {
    let mut found: Vec<String> = INTERNALS
        .iter()
        .filter(|pattern| text.contains(*pattern))
        .map(|pattern| pattern.to_string())
        .collect();
    let bytes = text.as_bytes();
    for (at, _) in text.match_indices("W failed") {
        if at > 0 && bytes[at - 1].is_ascii_alphabetic() {
            found.push("a function name ending in W failed".to_string());
        }
    }
    found
}

/// Whether an I/O error's text names the library's internals, as [`leaks`]
/// finds them, or carries a hex code (`0x` and four or more hex digits). The
/// hex rule is not part of [`leaks`], which also reads whole reports, where
/// the driver's own wording elsewhere has `Error code 0x...`.
fn carries_internals(text: &str) -> bool {
    !leaks(text).is_empty()
        || text.match_indices("0x").any(|(at, _)| {
            (at == 0 || !text.as_bytes()[at - 1].is_ascii_alphanumeric())
                && text[at + 2..]
                    .chars()
                    .take_while(char::is_ascii_hexdigit)
                    .count()
                    >= 4
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tls_error(text: &str) -> Error {
        Error::TlsHandshakeError {
            source: text.into(),
            expected_host: "127.0.0.1".to_string(),
        }
    }

    /// The library's own LocalDB I/O errors are worded plainly, with no
    /// function name or hex code; other text that names such internals gets a
    /// generic sentence; the operating system's own words stay as they are.
    #[test]
    fn the_librarys_own_io_errors_are_in_plain_words() {
        let io = |text: &str| Error::Io(std::io::Error::other(text.to_string()));
        for (raw, expected) in [
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C50107",
                "the LocalDB instance does not exist; check the instance name",
            ),
            (
                "LocalDBGetInstanceInfo failed for instance 'typo' with error code: 0x89C50116",
                "LocalDB is not installed on this computer",
            ),
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C5010A",
                "SQL Server failed to start for the LocalDB instance; see the Windows \
                 Application event log",
            ),
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C50118",
                "the automatic LocalDB instance could not be created; see the Windows \
                 Application event log",
            ),
            // A status the called functions do not return is not mapped.
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C5010D",
                "the LocalDB instance could not be started",
            ),
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C5FFFF",
                "the LocalDB instance could not be started",
            ),
            (
                "LocalDBGetInstanceInfo failed for instance 'typo' with error code: 0x89C50106",
                "the LocalDB instance's information could not be read",
            ),
            (
                "Failed to load sqluserinstance.dll from 'C:\\x\\sqluserinstance.dll'. Error: \
                 The specified module could not be found. (0x8007007E)",
                "LocalDB could not be loaded on this computer",
            ),
            (
                "LocalDB registry key not found. LocalDB may not be installed.",
                "LocalDB could not be loaded on this computer",
            ),
            (
                "LocalDBStartInstance function not found in sqluserinstance.dll",
                "LocalDB could not be loaded on this computer",
            ),
            (
                "QueryContextAttributesW(UNIQUE_BINDINGS) returned an empty buffer",
                "an input or output operation failed",
            ),
            (
                "something failed with 0x80070005 inside",
                "an input or output operation failed",
            ),
        ] {
            assert!(carries_internals(raw) || expected.starts_with("LocalDB could"));
            let text = error_text(&io(raw));
            assert_eq!(text.render("en-US"), expected, "{raw}");
            assert!(!text.is_literal(), "{raw}");
            assert!(leaks(&text.render("en-US")).is_empty(), "{raw}");
            assert!(!carries_internals(&text.render("en-US")), "{raw}");
        }
        assert!(!leaks("LocalDBStartInstance failed with error code: 0x89C50107").is_empty());
        // The status's name, for the record's code, only for a mapped one.
        for (raw, name) in [
            (
                "IO error: LocalDBStartInstance failed for instance 'x' with error code: 0x89C50107",
                Some("LOCALDB_ERROR_UNKNOWN_INSTANCE"),
            ),
            (
                "LocalDBGetInstanceInfo failed for instance 'x' with error code: 0x89C50116",
                Some("LOCALDB_ERROR_NOT_INSTALLED"),
            ),
            (
                "LocalDBStartInstance failed for instance 'x' with error code: 0x89C5FFFF",
                None,
            ),
            ("refused with error code: 0x89C50107", None),
        ] {
            assert_eq!(localdb_status_name(raw), name, "{raw}");
        }
        // Every mapped status is documented, distinct, and in plain words.
        let mut seen = std::collections::HashSet::new();
        for status in &LOCALDB_STATUSES {
            assert!(seen.insert((status.code, status.id)), "{}", status.name);
            assert!(status.name.starts_with("LOCALDB_ERROR_"), "{}", status.name);
            assert!(!carries_internals(status.english), "{}", status.english);
            let raw = format!(
                "LocalDBStartInstance failed for instance 'x' with error code: 0x{:08X}",
                status.code
            );
            assert_eq!(os_words(&raw).render("en-US"), status.english);
        }
        // A stage's text is worded the same way; one that names internals but
        // is not the library's LocalDB text gives the phase's name.
        assert_eq!(
            phase_words(Stage::Login, "LocalDBStartInstance failed for instance 'x'")
                .render("en-US"),
            "the LocalDB instance could not be started"
        );
        // The operating system's words, by number and by kind, stay.
        for number in [2, 5, if cfg!(windows) { 10061 } else { 111 }] {
            let io = std::io::Error::from_raw_os_error(number);
            let expected = os_text(&io.to_string());
            let text = error_text(&Error::Io(io));
            assert!(text.is_literal(), "{number}");
            assert_eq!(text.render("en-US"), expected, "{number}");
            assert!(!expected.is_empty() && !carries_internals(&expected));
        }
        let kind = error_text(&Error::Io(std::io::Error::from(
            std::io::ErrorKind::NotFound,
        )));
        assert!(
            kind.is_literal() && !carries_internals(&kind.render("en-US")),
            "{kind}"
        );
    }

    /// The instance name is the user's: whatever it holds, the status is the
    /// one that ends the text, and a text without one has none.
    #[test]
    fn a_localdb_status_is_read_from_the_end_of_the_text() {
        let unknown = "the LocalDB instance does not exist; check the instance name";
        let invalid = "the LocalDB instance name contains invalid characters or is too long";
        let not_installed = "LocalDB is not installed on this computer";
        for function in ["LocalDBStartInstance", "LocalDBGetInstanceInfo"] {
            let generic = if function == "LocalDBStartInstance" {
                "the LocalDB instance could not be started"
            } else {
                "the LocalDB instance's information could not be read"
            };
            for (name, status, sentence, code) in [
                // The name holds the marker and another mapped status.
                (
                    "error code: 0x89C50107",
                    "89C5011B",
                    invalid,
                    Some("LOCALDB_ERROR_INVALID_INSTANCE_NAME"),
                ),
                // The name holds the whole suffix, with a mapped status.
                (
                    "x with error code: 0x89C50107",
                    "89C50116",
                    not_installed,
                    Some("LOCALDB_ERROR_NOT_INSTALLED"),
                ),
                // The trailing status is not mapped: the name's is not used.
                ("x with error code: 0x89C50107", "89C5FFFF", generic, None),
                // The name is only a hex number, the status a mapped one.
                (
                    "0x89C50107",
                    "89C50116",
                    not_installed,
                    Some("LOCALDB_ERROR_NOT_INSTALLED"),
                ),
                // The trailing status is the mapped one.
                (
                    "typo",
                    "89C50107",
                    unknown,
                    Some("LOCALDB_ERROR_UNKNOWN_INSTANCE"),
                ),
            ] {
                let raw =
                    format!("{function} failed for instance '{name}' with error code: 0x{status}");
                let text = os_words(&raw);
                assert_eq!(text.render("en-US"), sentence, "{raw}");
                assert_eq!(localdb_status_name(&raw), code, "{raw}");
                assert!(leaks(&text.render("en-US")).is_empty(), "{raw}");
            }
            // No trailing status (or not eight digits): none is read.
            for raw in [
                format!("{function} failed for instance 'a with error code: 0x89C50107'"),
                format!("{function} failed for instance 'a' with error code: 0x89C501"),
                format!("{function} failed for instance 'a' with error code: 0x89C50107 more"),
                format!("{function} failed for instance 'a' with error code: 0x"),
            ] {
                assert_eq!(localdb_status_name(&raw), None, "{raw}");
                assert_eq!(os_words(&raw).render("en-US"), generic, "{raw}");
            }
        }
    }

    /// A reason's category is the inverse of reading a reason from a text:
    /// the category a text names gives a reason of that category, and every
    /// macOS status's reason has the category its text is read under.
    #[test]
    fn a_reasons_category_is_the_inverse_of_reading_it_from_text() {
        for (text, category) in [
            ("certificate has expired", "expired"),
            ("SEC_E_UNTRUSTED_ROOT", "trustChain"),
            ("SEC_E_WRONG_PRINCIPAL", "hostnameMismatch"),
            ("unsupported protocol", "protocol"),
            ("SEC_E_ALGORITHM_MISMATCH", "cipher"),
            ("peer closed connection", "reset"),
        ] {
            let reason = TlsReason::of_text(text).unwrap();
            assert_eq!(reason.category(), Some(category), "{text}");
        }
        for status in &APPLE_TLS_STATUSES {
            assert_eq!(TlsReason::of_text(status.message), Some(status.reason));
            assert_eq!(
                TlsReason::of_text(status.message).and_then(TlsReason::category),
                status.reason.category(),
                "{}",
                status.name
            );
            assert!(status.reason.category().is_some(), "{}", status.name);
        }
        // The typed errors give the category of their reason; a certificate
        // file error has none, whatever its path says.
        for (error, category) in [
            (Error::CertificateExpired, Some("expired")),
            (Error::CertificateMismatch, Some("trustChain")),
            (Error::NoServerCertificate, Some("trustChain")),
            (
                Error::CertificateNotFound {
                    path: "self-signed certificate.pem".into(),
                },
                None,
            ),
            (
                Error::InvalidCertificateFormat {
                    path: "not trusted.pem".into(),
                },
                None,
            ),
        ] {
            assert_eq!(
                TlsReason::of(&error).and_then(TlsReason::category),
                category,
                "{error}"
            );
        }
        assert_eq!(TlsReason::CertificateFileNotFound.category(), None);
        assert_eq!(TlsReason::CertificateFileInvalid.category(), None);
        // A certificate valid for too long is reported under `trustChain`.
        assert_eq!(TlsReason::ValidityTooLong.category(), Some("trustChain"));
    }

    #[test]
    fn wrappers_are_stripped_from_the_operating_systems_words() {
        for (raw, expected) in [
            (
                "An existing connection was forcibly closed by the remote host. (os error 10054)",
                "An existing connection was forcibly closed by the remote host.",
            ),
            (
                "IO error: No such host is known. (os error 11001)",
                "No such host is known.",
            ),
            ("refused", "refused"),
            ("odd (os error x)", "odd (os error x)"),
        ] {
            assert_eq!(strip_rust_wrappers(raw), expected, "{raw}");
        }
    }

    /// A phase the client recorded with the library's text only is worded
    /// plainly, never with the platform's function names or hex statuses.
    #[test]
    fn a_failed_phase_is_in_plain_words() {
        let raw = "TLS handshake failed for '127.0.0.1': InitializeSecurityContextW failed: \
                   SEC_E_UNTRUSTED_ROOT (status=0x80090325)";
        let words = phase_words(Stage::Tls, raw);
        assert_eq!(
            words.render("en-US"),
            "the server's certificate chain was issued by an authority that is not trusted \
             (SEC_E_UNTRUSTED_ROOT)"
        );
        assert_eq!(
            phase_words(Stage::Tls, "something odd inside Some(x)").render("en-US"),
            "the TLS handshake failed"
        );
        assert_eq!(
            phase_words(Stage::Login, "IO error: refused (os error 10061)").render("en-US"),
            "refused"
        );
        let login = phase_words(Stage::Login, "Err(InitializeSecurityContextW failed)");
        assert_eq!(login.render("en-US"), Stage::Login.title_english());
        assert!(!login.is_literal());
    }

    #[test]
    fn a_symbolic_status_is_found_without_its_function_or_hex_value() {
        assert_eq!(
            symbolic_status(
                "TLS handshake failed for '127.0.0.1': InitializeSecurityContextW failed: \
                 SEC_E_UNTRUSTED_ROOT (status=0x80090325)"
            )
            .as_deref(),
            Some("SEC_E_UNTRUSTED_ROOT")
        );
        assert_eq!(symbolic_status("certificate verify failed"), None);
        assert_eq!(symbolic_status("SEC_E_"), None);
        // macOS: the status's name from Security.framework's message or code,
        // after the Windows names, and none for a number that is not one.
        assert_eq!(
            symbolic_status("TLS handshake failed for 'h': Invalid certificate chain").as_deref(),
            Some("errSSLXCertChainInvalid")
        );
        assert_eq!(
            symbolic_status("error code -9812.").as_deref(),
            Some("errSSLUnknownRootCert")
        );
        assert_eq!(
            symbolic_status("SEC_E_UNTRUSTED_ROOT invalid certificate chain").as_deref(),
            Some("SEC_E_UNTRUSTED_ROOT")
        );
        assert_eq!(symbolic_status("error code -98120"), None);
        // The certificate macOS turns down for its validity period (CI text).
        assert_eq!(
            symbolic_status(
                "TLS handshake failed for '127.0.0.1': The validity period in the certificate \
                 exceeds the maximum allowed."
            )
            .as_deref(),
            Some("errSecCertificateValidityPeriodTooLong")
        );
        assert_eq!(
            symbolic_status("error code -67901").as_deref(),
            Some("errSecCertificateValidityPeriodTooLong")
        );
        // The number is read from the last marker, whole.
        assert_eq!(
            symbolic_status("host 'error code -9807': error code -9806"),
            None
        );
        assert_eq!(symbolic_status("error code -98071"), None);
        assert_eq!(
            TlsReason::of_text("chain had an expired cert").and_then(TlsReason::category),
            Some("expired")
        );
        // Every status is distinct and its message is lower case.
        let mut seen = std::collections::HashSet::new();
        for status in &APPLE_TLS_STATUSES {
            assert!(seen.insert(status.code), "{}", status.name);
            assert_eq!(status.message, status.message.to_ascii_lowercase());
            assert!(status.name.starts_with("errSS") || status.name.starts_with("errSec"));
            assert!(
                ["trustChain", "expired", "hostnameMismatch"]
                    .contains(&status.reason.category().unwrap())
            );
        }
    }

    /// Every reason a TLS failure can have is one plain sentence of its own,
    /// reached from the typed error or the category read from the text.
    #[test]
    fn every_tls_reason_is_a_plain_sentence_reached_from_its_error() {
        let ids: Vec<_> = TlsReason::ALL.iter().map(|r| r.text().id).collect();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), unique.len(), "{ids:?}");
        for reason in TlsReason::ALL {
            let sentence = reason.text().render("en-US");
            assert!(sentence.starts_with("the "), "{sentence}");
            assert!(!sentence.ends_with('.'), "{sentence}");
            assert!(leaks(&sentence).is_empty(), "{sentence}");
        }
        let path = std::path::PathBuf::from("server.pem");
        for (error, reason) in [
            (Error::CertificateExpired, TlsReason::CertificateExpired),
            (
                Error::CertificateMismatch,
                TlsReason::PinnedCertificateDiffers,
            ),
            (Error::NoServerCertificate, TlsReason::NoCertificate),
            (
                Error::CertificateNotFound { path: path.clone() },
                TlsReason::CertificateFileNotFound,
            ),
            (
                Error::InvalidCertificateFormat { path },
                TlsReason::CertificateFileInvalid,
            ),
            (tls_error("SEC_E_CERT_EXPIRED"), TlsReason::OutsideValidity),
            (tls_error("SEC_E_UNTRUSTED_ROOT"), TlsReason::UntrustedChain),
            // macOS rejects a certificate valid for longer than it allows.
            (
                tls_error(
                    "TLS handshake failed for '127.0.0.1': The validity period in the \
                     certificate exceeds the maximum allowed.",
                ),
                TlsReason::ValidityTooLong,
            ),
            (tls_error("error code -67901"), TlsReason::ValidityTooLong),
            (tls_error("SEC_E_WRONG_PRINCIPAL"), TlsReason::NameMismatch),
            (tls_error("unsupported protocol"), TlsReason::Protocol),
            (tls_error("SEC_E_ALGORITHM_MISMATCH"), TlsReason::Cipher),
            (
                tls_error("peer closed connection"),
                TlsReason::ConnectionEnded,
            ),
        ] {
            assert_eq!(TlsReason::of(&error), Some(reason), "{error}");
        }
        assert_eq!(TlsReason::of(&tls_error("something odd")), None);
    }

    #[test]
    fn a_tls_finding_starts_with_the_plain_statement_and_names_the_status_last() {
        let finding = tls_finding(&tls_error(
            "InitializeSecurityContextW failed: SEC_E_UNTRUSTED_ROOT (status=0x80090325)",
        ));
        assert_eq!(
            finding.render("en-US"),
            "The TLS handshake failed: the server's certificate chain was issued by an \
             authority that is not trusted (SEC_E_UNTRUSTED_ROOT)."
        );
        assert_eq!(
            tls_finding(&Error::CertificateExpired).render("en-US"),
            "The TLS handshake failed: the server's certificate has expired."
        );
        // No reason, with and without a status.
        assert_eq!(
            tls_finding(&tls_error("something odd")).render("en-US"),
            "The TLS handshake failed."
        );
        assert_eq!(
            tls_finding(&tls_error(
                "InitializeSecurityContextW failed: SEC_E_INTERNAL_ERROR"
            ))
            .render("en-US"),
            "The TLS handshake failed (SEC_E_INTERNAL_ERROR)."
        );
        for category in [
            "expired",
            "trustChain",
            "hostnameMismatch",
            "protocol",
            "cipher",
            "reset",
        ] {
            let phrase = tls_row_phrase(category, None).unwrap().render("en-US");
            assert!(!phrase.is_empty() && leaks(&phrase).is_empty(), "{phrase}");
            assert!(
                !phrase.contains("trustChain") && !phrase.contains("hostnameMismatch"),
                "{phrase}"
            );
        }
        assert!(tls_row_phrase("other", None).is_none());
        // A typed failure the `trustChain` category also covers has its own
        // phrase, and is not called an untrusted chain.
        for (error, phrase) in [
            (
                Error::CertificateMismatch,
                "certificate differs from the certificate file",
            ),
            (
                Error::NoServerCertificate,
                "no server certificate presented",
            ),
        ] {
            let reason = tls_row_reason(&error);
            assert!(reason.is_some(), "{error}");
            assert_eq!(
                tls_row_phrase("trustChain", reason)
                    .unwrap()
                    .render("en-US"),
                phrase
            );
        }
        assert_eq!(tls_row_reason(&tls_error("SEC_E_UNTRUSTED_ROOT")), None);
        assert_eq!(
            tls_row_phrase("trustChain", None).unwrap().render("en-US"),
            "untrusted certificate chain"
        );
    }

    /// The text of an error that names the user's certificate file is input,
    /// not evidence: `reason_and_status`, `tls_status` and `TlsReason::of`
    /// read none of it, so a path or an OS text that holds a status or a
    /// phrase gives no status and no reason. A typed file error has its own
    /// reason; a file I/O error, which the classifier reaches only through the
    /// TLS phase, has none.
    #[test]
    fn the_text_of_a_certificate_file_error_is_never_read() {
        for needle in [
            "SEC_E_UNTRUSTED_ROOT",
            "error code -9807",
            "invalid certificate chain",
            "self-signed certificate",
            "status=0x80090325",
            "certificate verify failed",
        ] {
            let path = std::path::PathBuf::from(format!("/certs/{needle}.pem"));
            for (error, reason) in [
                (
                    Error::CertificateNotFound { path: path.clone() },
                    Some(TlsReason::CertificateFileNotFound),
                ),
                (
                    Error::InvalidCertificateFormat { path: path.clone() },
                    Some(TlsReason::CertificateFileInvalid),
                ),
                (
                    Error::CertificateFileIoError {
                        path: path.clone(),
                        error: format!("{needle} (os error 5)"),
                    },
                    None,
                ),
            ] {
                assert_eq!(reason_and_status(&error), (reason, None), "{error}");
                assert_eq!(tls_status(&error), None, "{error}");
                assert_eq!(TlsReason::of(&error), reason, "{error}");
                assert!(names_a_path(&error), "{error}");
            }
        }
        // A text that is not a path is still read.
        let error = tls_error("SEC_E_UNTRUSTED_ROOT");
        assert!(!names_a_path(&error));
        assert_eq!(
            reason_and_status(&error),
            (
                Some(TlsReason::UntrustedChain),
                Some("SEC_E_UNTRUSTED_ROOT".to_string())
            )
        );
    }

    /// A certificate file that could not be read says so, with the operating
    /// system's reason and neither Rust's wrappers nor the path.
    #[test]
    fn an_unreadable_certificate_file_says_why() {
        let error = Error::CertificateFileIoError {
            path: std::path::PathBuf::from("C:\\certs\\server.pem"),
            error: "IO error: Access is denied. (os error 5)".to_string(),
        };
        let text = error_text(&error);
        assert_eq!(
            text.render("en-US"),
            "the server certificate file that was given could not be read: Access is denied"
        );
        assert!(!text.is_literal() && text.quotes_outside_text());
        assert!(leaks(&text.render("en-US")).is_empty(), "{text}");
        assert!(!text.render("en-US").contains("server.pem"));
        // The other certificate file errors keep their wording.
        let path = std::path::PathBuf::from("server.pem");
        assert_eq!(
            TlsReason::of(&Error::CertificateNotFound { path: path.clone() }),
            Some(TlsReason::CertificateFileNotFound)
        );
        assert_eq!(
            error_text(&Error::InvalidCertificateFormat { path }).render("en-US"),
            TlsReason::CertificateFileInvalid.text().render("en-US")
        );
    }

    /// A client failure is worded from its type, never from the library's
    /// text; the operating system's own words stay, without Rust's wrappers.
    #[test]
    fn a_client_failure_is_in_plain_words() {
        use mssql_tds::error::TimeoutErrorType;
        let io = std::io::Error::from_raw_os_error(if cfg!(windows) { 10054 } else { 104 });
        let os = error_text(&Error::Io(io));
        assert!(os.is_literal());
        assert!(leaks(&os.render("en-US")).is_empty(), "{os}");
        assert!(!os.render("en-US").is_empty());
        for (error, expected) in [
            (
                Error::TimeoutError(TimeoutErrorType::String("deadline has elapsed".into())),
                "the operation did not finish within the time limit",
            ),
            (
                Error::ConnectionClosed("Some(unexpected EOF)".into()),
                "the connection was closed before the operation finished",
            ),
            (
                Error::ConnectionError("Err(refused)".into()),
                "the connection could not be established",
            ),
            (
                Error::ProtocolError("Error::Odd".into()),
                "the server's response was not what the client expected",
            ),
            (
                Error::UsageError("Some(x)".into()),
                "the check could not be completed",
            ),
            (
                Error::Security(SecurityError::InvalidToken),
                "the server's security token was not valid",
            ),
            (
                Error::Security(SecurityError::InternalError("gss_init_sec_context".into())),
                "integrated authentication failed inside the client",
            ),
        ] {
            let text = error_text(&error);
            assert!(!text.is_literal(), "{error}");
            assert_eq!(text.render("en-US"), expected, "{error}");
        }
        // SQL Server's own message is its words.
        let server = Error::SqlServerError {
            diagnostics: mssql_tds::error::SqlServerDiagnostics::new(
                vec![mssql_tds::error::SqlErrorInfo {
                    message: "Login failed for user 'sa'.".to_string(),
                    number: 18456,
                    ..Default::default()
                }],
                vec![],
            ),
        };
        assert!(error_text(&server).is_literal());
    }

    #[test]
    fn every_security_failure_is_in_plain_words() {
        for error in [
            SecurityError::LoadLibraryFailed("secur32.dll".into()),
            SecurityError::AcquireCredentialsFailed {
                code: 0x8009_030E,
                message: "AcquireCredentialsHandleW failed (status=0x8009030E)".into(),
            },
            SecurityError::InitContextFailed {
                code: 0x8009_0325,
                message: "InitializeSecurityContextW failed".into(),
            },
            SecurityError::InvalidToken,
            SecurityError::TargetUnknown("MSSQLSvc/x".into()),
            SecurityError::InvalidSpnFormat("x".into()),
            SecurityError::Timeout,
            SecurityError::CredentialsExpired,
            SecurityError::NoCredentials,
            SecurityError::AuthenticationDenied("x".into()),
            SecurityError::NotSupported("x".into()),
            SecurityError::InternalError("gss_init_sec_context".into()),
        ] {
            let text = security_text(&error).render("en-US");
            assert!(
                !text.is_empty() && leaks(&text).is_empty(),
                "{error}: {text}"
            );
            assert!(!text.contains("0x"), "{error}: {text}");
        }
    }
}
