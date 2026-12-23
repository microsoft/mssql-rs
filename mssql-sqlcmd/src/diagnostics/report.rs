// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Renders a diagnose [`Report`] as text, for people, or as one JSON document,
//! for scripts and tools. Both carry the same information: the requested depth,
//! the deepest phase evaluated, the execution status, the diagnostic outcome
//! and what its exit code means, every check (with why it was skipped), the
//! findings, the specialist domain, the error chain and the limitations.
//!
//! Both follow the locale (`mssql_sqlcmd_set_locale`, or the environment):
//! sqlcmd's own prose (labels, exit meaning, check details, findings, skip
//! reasons, the specialist note, limitations) is rendered in it. The JSON
//! document's keys and values tools match on (ids, names, codes, statuses,
//! exit codes, the contract version) are the same in every locale, as are
//! texts sqlcmd does not own: SQL Server's, the operating system's and the
//! client's messages as received, and the driver's wording.
//!
//! Output is for review before sharing; it is never share-safe. Both reports
//! begin with [`SHARING_WARNING`], in their locale. Server, instance
//! and host names and addresses are shown as they are; database and user names
//! (the login a message names and the user's own account too) are replaced with
//! labels (see [`super::redact`]) unless local detail is
//! requested. Free text that sqlcmd cannot classify is flagged for review.
//!
//! ```text
//! Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.
//!
//! sqlcmd diagnose: tcp:db01,1433
//! Depth: Session validation (default); SqlPassword login user-1; encrypt mandatory; server certificate trusted (-C)
//! Database and user names are shown as labels (database-1, user-1); --local-detail shows them.
//!
//!   Check                 Result          Time  Details
//!   Connection input      PASSED         <1 ms  tcp, host db01, port 1433
//!   Name resolution       PASSED          9 ms  db01: 10.0.0.1, 10.0.0.2
//!   Instance resolution   N/A                   not a named instance
//!   TCP connect           PASSED          2 ms  port 1433: 10.0.0.1 connected, 10.0.0.2 refused
//!   Connection attempt    PASSED        160 ms  pre-login <1 ms, TLS 13 ms, login 136 ms; encryption mandatory
//!   Session validation    PASSED          3 ms  sqlServer (engine edition 3)
//!
//! Outcome:   passed (exit code 0: every check at the requested depth passed)
//! Execution: completed; deepest phase evaluated: Session validation
//! Server:    SQL Server 17.0.4085 (DB01), database database-1, encrypted
//! ```

use std::fmt::Write;

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use super::redact::{self, Category, Redactor};
use super::stages::{Stage, Step};
use super::target::Protocol;
use super::{
    CertificateValidity, Check, Coverage, Depth, Finding, LocalizedText, Report, SettingOrigin,
    SettingSources, Skip,
};
use crate::formatter::contract::{
    ConnectionView, DATABASE_ERRORS, ErrorCategory, LOGIN_NAMING_ERRORS, SqlcmdView,
    is_informational, trust_server_certificate,
};
use crate::formatter::json::{to_json_string, utc_timestamp};
use crate::i18n;

pub use crate::formatter::contract::CONTRACT_VERSION;

/// The canonical (en-US) warning that begins every report, text and JSON
/// (`sharingWarning`), with or without local detail; each report carries
/// its locale's rendering of it (`diagnose.sharing.warning`).
pub const SHARING_WARNING: &str = "Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.";

/// The operating system family.
fn os_family() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    }
}

/// The operating system's name and version, when it can be read.
#[cfg(windows)]
fn os_version(_locale: &str) -> Option<String> {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    // SAFETY: OSVERSIONINFOW is plain data; RtlGetVersion fills the structure
    // whose size field is set, and does not keep the pointer.
    let info = unsafe {
        let mut info: OSVERSIONINFOW = std::mem::zeroed();
        info.dwOSVersionInfoSize = u32::try_from(std::mem::size_of::<OSVERSIONINFOW>()).ok()?;
        (RtlGetVersion(&mut info) == 0).then_some(info)?
    };
    Some(format!(
        "Windows {}.{}.{}",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
    ))
}

#[cfg(target_os = "linux")]
fn os_version(locale: &str) -> Option<String> {
    let release = std::fs::read_to_string("/etc/os-release").ok();
    let name = release.as_deref().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("PRETTY_NAME="))
            .map(|value| value.trim().trim_matches('"').to_string())
    });
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|k| k.trim().to_string());
    linux_os_text(name, kernel, locale)
}

/// The Linux distribution and kernel release, worded in `locale`.
#[cfg(any(target_os = "linux", test))]
fn linux_os_text(name: Option<String>, kernel: Option<String>, locale: &str) -> Option<String> {
    match (name, kernel) {
        (Some(name), Some(kernel)) => Some(tr(
            locale,
            "diagnose.client.os_kernel",
            &[("os", &name), ("kernel", &kernel)],
        )),
        (Some(name), None) => Some(name),
        (None, Some(kernel)) => Some(tr(
            locale,
            "diagnose.client.linux_kernel",
            &[("kernel", &kernel)],
        )),
        (None, None) => None,
    }
}

#[cfg(target_os = "macos")]
fn os_version(_locale: &str) -> Option<String> {
    let mut buffer = [0u8; 64];
    let mut length = buffer.len();
    // SAFETY: the name is NUL-terminated, and `length` is the buffer's size.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let version = std::ffi::CStr::from_bytes_until_nul(&buffer[..length.min(buffer.len())])
        .ok()?
        .to_str()
        .ok()?;
    Some(format!("macOS {version}"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn os_version(_locale: &str) -> Option<String> {
    None
}

/// The words of the report that come from outside sqlcmd or quote what does:
/// the errors and findings.
fn free_texts(report: &Report) -> Vec<String> {
    let mut texts = Vec::new();
    for error in &report.errors {
        texts.push(error.message.render("en-US"));
        texts.extend(error.text.as_ref().map(|text| text.render("en-US")));
        texts.extend(error.printed.clone());
    }
    texts.extend(report.findings.iter().map(|f| f.text.render("en-US")));
    texts
}

/// The logins that SQL Server's login failures name: the quoted name of an
/// error whose number or SQLSTATE says its text names the login, whatever the
/// server's language, and any `for user '...'` or `for login '...'` in
/// English. A name that identifies nobody is not one (see [`names_nobody`]).
fn login_names(report: &Report, texts: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    for error in &report.errors {
        let login_failure = error
            .number
            .into_iter()
            .chain(error.native_error.and_then(|n| u32::try_from(n).ok()))
            .any(|number| LOGIN_NAMING_ERRORS.contains(&number))
            || error.sql_state.as_deref() == Some("28000");
        if login_failure {
            names.extend(redact::quoted_names(&error.message.render("en-US")));
            names.extend(
                error
                    .text
                    .iter()
                    .flat_map(|text| redact::quoted_names(&text.render("en-US"))),
            );
        } else if error.sql_state.as_deref() == Some("FA004") {
            // The driver's `Failed to authenticate the user '…'` quotes the
            // user first and the authentication method second.
            names.extend(
                redact::quoted_names(&error.message.render("en-US"))
                    .into_iter()
                    .take(1),
            );
            names.extend(error.text.iter().flat_map(|text| {
                redact::quoted_names(&text.render("en-US"))
                    .into_iter()
                    .take(1)
            }));
        }
    }
    for text in texts {
        names.extend(redact::logins_in(text));
    }
    names.retain(|name| !names_nobody(name));
    names
}

/// A name SQL Server reports for a login that is no one's account: the
/// anonymous logon and other `NT AUTHORITY\…` principals, a null name and the
/// placeholder for a principal a token identifies. They are often the clue to
/// the failure, and say nothing about the user, so they are shown as they are.
fn names_nobody(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("(null)")
        || name.eq_ignore_ascii_case("<token-identified principal>")
        || name
            .get(..r"NT AUTHORITY\".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"NT AUTHORITY\"))
}

/// A redactor that has seen every identifier of the report, in a fixed order,
/// so text and JSON give each value the same label.
fn redactor(report: &Report) -> Redactor {
    let mut r = Redactor::new(report.request.local_detail);
    r.name(Category::Server, &report.request.server);
    if let Some(target) = &report.target {
        r.name(Category::Host, &target.host);
        if let Some(instance) = &target.instance {
            r.name(Category::Instance, instance);
        }
    }
    if let Some(database) = &report.request.database {
        r.name(Category::Database, database);
    }
    if let Some(name) = &report.request.host_name_in_certificate {
        r.name(Category::Host, name);
    }
    if let Some(name) = &report.request.workstation_name {
        r.name(Category::Host, name);
    }
    if let Some(spn) = &report.request.server_spn {
        r.name(Category::Spn, spn);
    }
    if let Some(file) = &report.request.attach_db_file {
        r.name(Category::File, file);
    }
    if let Some(file) = &report.request.server_certificate {
        r.name(Category::File, file);
    }
    if let Some(partner) = &report.request.failover_partner {
        r.name(Category::Server, partner);
    }
    if let Some(user) = report.request.authentication.user() {
        r.name(Category::User, user);
    }
    // The login a message names, and the user's own account, which a message
    // can quote without the request ever naming it (an integrated login).
    // Nothing is looked up with local detail, which shows every name, or when
    // there is no text to find one in.
    let texts = free_texts(report);
    for name in login_names(report, &texts) {
        r.name(Category::User, &name);
    }
    if !report.request.local_detail && !texts.is_empty() {
        let with_upn = texts.iter().any(|text| text.contains('@'));
        for name in super::identity::account_names(with_upn) {
            if name.contains(['\\', '@']) {
                if texts.iter().any(|text| redact::mentions(text, &name)) {
                    r.name(Category::User, &name);
                }
            } else if texts
                .iter()
                .any(|text| redact::mentions_as_name(text, &name))
            {
                r.account_name(&name);
            }
        }
    }
    for check in &report.checks {
        for field in &check.fields {
            if let Some(category) = field.category {
                r.name(category, &field.value);
            }
        }
        for attempt in &check.attempts {
            r.name(Category::Address, &attempt.address.to_string());
        }
    }
    if let Some(server) = &report.server {
        if let Some(name) = &server.name {
            r.name(Category::Server, name);
        }
        r.name(Category::Database, &server.database);
    }
    r
}

fn tr(locale: &str, id: &str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    i18n::tr_for_locale(locale, id, args)
}

fn status_label(coverage: Coverage, locale: &str) -> String {
    tr(
        locale,
        match coverage {
            Coverage::Passed => "diagnose.status.passed",
            Coverage::Diagnosed => "diagnose.status.diagnosed",
            Coverage::Classified => "diagnose.status.classified",
            Coverage::Inconclusive => "diagnose.status.inconclusive",
            Coverage::Skipped => "diagnose.status.skipped",
            Coverage::NotApplicable => "diagnose.status.not_applicable",
        },
        &[],
    )
}

fn skip_text(skip: &Skip, locale: &str) -> String {
    match skip {
        Skip::BlockedBy(check) => tr(
            locale,
            "diagnose.skip.blocked_by",
            &[("check", &check.title_in(locale))],
        ),
        Skip::PortRequired => tr(
            locale,
            "diagnose.skip.blocked_by_no_browser_port",
            &[(
                "check",
                &super::CheckId::InstanceResolution.title_in(locale),
            )],
        ),
        Skip::NotApplicable(why) => why.render(locale),
        Skip::Canceled => tr(locale, "diagnose.skip.canceled", &[]),
        Skip::NotSupported(why) => why.render(locale),
    }
}

fn skip_reason(skip: &Skip) -> &'static str {
    match skip {
        Skip::BlockedBy(_) => "blockedByPrerequisite",
        Skip::PortRequired => "explicitPortRequired",
        Skip::NotApplicable(_) => "notApplicable",
        Skip::Canceled => "canceled",
        Skip::NotSupported(_) => "notSupported",
    }
}

/// A duration for the text report. Work that took under a millisecond reads
/// as `<1 ms` rather than `0 ms`, which looks like it did not run.
fn ms_text(ms: u64, locale: &str) -> String {
    if ms == 0 {
        tr(locale, "diagnose.time.less_than_one_ms", &[])
    } else {
        tr(locale, "diagnose.time.ms", &[("ms", &ms)])
    }
}

/// A phase's status: one with no result (the attempt ended while it was in
/// progress) failed only when it is the check's `failedPhase`, the one that
/// ran out of time; otherwise it was abandoned.
fn phase_status(phase: &Step, failed_phase: Option<&str>) -> &'static str {
    match phase.ok {
        Some(true) => "passed",
        Some(false) => "failed",
        None if failed_phase == Some(phase.stage.name()) => "failed",
        None => "abandoned",
    }
}

fn phases_text<'a>(
    phases: impl IntoIterator<Item = &'a Step>,
    failed_phase: Option<&str>,
    locale: &str,
) -> String {
    phases
        .into_iter()
        .map(|p| {
            let stage = p.stage.detail_title_in(locale);
            let duration = ms_text(p.duration_ms, locale);
            let id = match phase_status(p, failed_phase) {
                "passed" => "diagnose.detail.phase",
                "failed" => "diagnose.detail.phase_failed",
                _ => "diagnose.detail.phase_abandoned",
            };
            tr(locale, id, &[("stage", &stage), ("duration", &duration)])
        })
        .collect::<Vec<_>>()
        .join(&tr(locale, "diagnose.list.separator", &[]))
}

fn render(text: &LocalizedText, locale: &str, r: &mut Redactor) -> String {
    r.text(&text.render(locale))
}

fn ends_sentence(text: &str) -> bool {
    text.ends_with(['.', '!', '?'])
}

/// Whether the text ends with a URL (a last token that starts with
/// `http://` or `https://`): a period after it would join the link.
fn ends_with_url(text: &str) -> bool {
    text.trim_end()
        .rsplit(char::is_whitespace)
        .next()
        .is_some_and(|token| token.starts_with("http://") || token.starts_with("https://"))
}

/// A line sqlcmd printed for a driver error, which appends a period to the
/// driver's text: one period, none after a text that already ends a sentence
/// or a URL, no whitespace before it, and without the driver's name, as
/// sqlcmd's own connection prints it (`Sqlcmd: Error: <text>`).
fn printed_line(line: &str) -> String {
    let line = line.trim_end();
    let line = match line
        .strip_prefix("Sqlcmd: Error: ")
        .and_then(|rest| rest.split_once(" : "))
    {
        Some((_driver, text)) => format!("Sqlcmd: Error: {}", text.trim_start()),
        None => line.to_string(),
    };
    let Some(body) = line.strip_suffix('.') else {
        return line;
    };
    let body = body.trim_end();
    if ends_sentence(body) || ends_with_url(body) {
        body.to_string()
    } else {
        format!("{body}.")
    }
}

/// An error line for driver text sqlcmd does not print itself: the catalog's
/// line ends the sentence with a period, which the text may already have, or
/// which would join a URL the text ends with.
fn error_line(locale: &str, text: &str) -> String {
    let text = text.trim();
    let client: &dyn std::fmt::Display = &super::driver_text::CLIENT;
    match text.strip_suffix('.') {
        Some(body) if ends_with_url(body) => tr(
            locale,
            "diagnose.errors.sqlcmd_line_ended",
            &[("client", client), ("text", &body.trim_end())],
        ),
        Some(body) => tr(
            locale,
            "diagnose.errors.sqlcmd_line",
            &[("client", client), ("text", &body.trim_end())],
        ),
        None if ends_sentence(text) || ends_with_url(text) => tr(
            locale,
            "diagnose.errors.sqlcmd_line_ended",
            &[("client", client), ("text", &text)],
        ),
        None => tr(
            locale,
            "diagnose.errors.sqlcmd_line",
            &[("client", client), ("text", &text)],
        ),
    }
}

/// A finding that quotes the driver's failure ends in one period, after the
/// driver's text without trailing whitespace, and none after a URL.
fn finding_line(finding: &Finding, text: String) -> String {
    let text = text.trim_end();
    match finding.text.id {
        Some(
            "diagnose.finding.connection_to_server_failed"
            | "diagnose.finding.driver_connection_failed_unnamed",
        ) if !ends_sentence(text) && !ends_with_url(text) => format!("{text}."),
        _ => text.to_string(),
    }
}

/// The report's outcome in words, not as the JSON document's token.
fn outcome_text(outcome: super::DiagnosticOutcome, locale: &str) -> String {
    use super::DiagnosticOutcome as O;
    tr(
        locale,
        match outcome {
            O::Passed => "diagnose.outcome.passed",
            O::IssueDetected => "diagnose.outcome.issue_detected",
            O::Inconclusive => "diagnose.outcome.inconclusive",
            O::NotEvaluated => "diagnose.outcome.not_evaluated",
        },
        &[],
    )
}

fn execution_text(status: super::ExecutionStatus, locale: &str) -> String {
    use super::ExecutionStatus as E;
    tr(
        locale,
        match status {
            E::Completed => "diagnose.execution.completed",
            E::Partial => "diagnose.execution.partial",
            E::Canceled => "diagnose.execution.canceled",
            E::Failed => "diagnose.execution.failed",
            E::InvalidInvocation => "diagnose.execution.invalid_invocation",
        },
        &[],
    )
}

fn auth_outcome_text(outcome: super::AuthOutcome, locale: &str) -> String {
    use super::AuthOutcome as A;
    tr(
        locale,
        match outcome {
            A::Succeeded => "diagnose.login.succeeded",
            A::Failed => "diagnose.login.failed",
            A::NotEvaluated => "diagnose.login.not_evaluated",
        },
        &[],
    )
}

/// Each specialist area of the JSON document, with the catalog message that
/// names it in the text report.
const DOMAIN_NAMES: [(&str, &str); 13] = [
    (
        "security.authentication.sql",
        "diagnose.domain.sql_authentication",
    ),
    (
        "security.authentication.windows",
        "diagnose.domain.windows_authentication",
    ),
    (
        "security.authentication.kerberos",
        "diagnose.domain.kerberos",
    ),
    (
        "security.authentication.entra",
        "diagnose.domain.entra_authentication",
    ),
    ("security.tlsCertificate", "diagnose.domain.tls_certificate"),
    ("connectivity.network", "diagnose.domain.network"),
    (
        "connectivity.nameResolution",
        "diagnose.domain.name_resolution",
    ),
    (
        "connectivity.instanceResolution",
        "diagnose.domain.instance_resolution",
    ),
    ("client.driver", "diagnose.domain.driver"),
    ("client.platform", "diagnose.domain.client_platform"),
    (
        "client.inputConfiguration",
        "diagnose.domain.input_settings",
    ),
    ("target.sqlServer", "diagnose.domain.sql_server"),
    ("undetermined", "diagnose.domain.undetermined"),
];

fn domain_text(domain: &str, locale: &str) -> String {
    match DOMAIN_NAMES.iter().find(|(name, _)| *name == domain) {
        Some((_, id)) => tr(locale, id, &[]),
        None => domain.to_string(),
    }
}

/// The specialist area in words, with the areas it could be when it is not
/// determined.
fn specialist_text(domain: &super::Domain, locale: &str) -> String {
    let mut text = tr(
        locale,
        "diagnose.specialist.line",
        &[("domain", &domain_text(domain.primary, locale))],
    );
    if !domain.candidates.is_empty() {
        let candidates: Vec<String> = domain
            .candidates
            .iter()
            .map(|candidate| domain_text(candidate, locale))
            .collect();
        text.push_str(&tr(
            locale,
            "diagnose.specialist.could_be_suffix",
            &[(
                "candidates",
                &candidates.join(&tr(locale, "diagnose.list.separator", &[])),
            )],
        ));
    }
    text
}

/// The session's encryption: from the mode pre-login negotiated when the
/// connection attempt recorded it, since an unencrypted session after login
/// can mean only the login was encrypted or nothing was.
fn encrypted_text(report: &Report, encrypted: bool, locale: &str) -> String {
    if encrypted {
        return tr(locale, "diagnose.server.encrypted", &[]);
    }
    let negotiated = report
        .checks
        .iter()
        .find(|c| c.id == super::CheckId::ConnectionAttempt)
        .and_then(|c| c.field("encryption"));
    let id = match negotiated {
        Some("off") => "diagnose.server.not_encrypted",
        Some("loginOnly") => "diagnose.server.login_only_encrypted",
        _ => "diagnose.server.not_encrypted_after_login",
    };
    tr(locale, id, &[])
}

fn certificate_trusted_text(locale: &str, dsn: Option<&str>) -> String {
    match dsn {
        Some(dsn) => tr(
            locale,
            "diagnose.depth.certificate_trusted_dsn",
            &[("dsn", &dsn)],
        ),
        None => tr(locale, "diagnose.depth.certificate_trusted", &[]),
    }
}

fn certificate_trust_ignored_strict_text(locale: &str, dsn: Option<&str>) -> String {
    match dsn {
        Some(dsn) => tr(
            locale,
            "diagnose.depth.certificate_trust_ignored_strict_dsn",
            &[("dsn", &dsn)],
        ),
        None => tr(
            locale,
            "diagnose.depth.certificate_trust_ignored_strict",
            &[],
        ),
    }
}

fn certificate_name_text(locale: &str, name: &str, dsn: Option<&str>) -> String {
    match dsn {
        Some(dsn) => tr(
            locale,
            "diagnose.depth.certificate_name_dsn",
            &[("name", &name), ("dsn", &dsn)],
        ),
        None => tr(
            locale,
            "diagnose.depth.certificate_name",
            &[("name", &name)],
        ),
    }
}

fn field_label(locale: &str, id: &str) -> String {
    tr(locale, id, &[])
}

fn table_widths(report: &Report, locale: &str) -> (usize, usize, usize) {
    let check = report
        .checks
        .iter()
        .map(|check| display_width(&check.id.title_in(locale)))
        .chain([display_width(&field_label(locale, "diagnose.table.check"))])
        .max()
        .unwrap_or(20)
        .max(20);
    let result = report
        .checks
        .iter()
        .map(|check| display_width(&status_label(check.coverage, locale)))
        .chain([display_width(&field_label(locale, "diagnose.table.result"))])
        .max()
        .unwrap_or(12)
        .max(12);
    let time = report
        .checks
        .iter()
        .filter_map(|check| check.duration_ms)
        .map(|ms| display_width(&ms_text(ms, locale)))
        .chain([display_width(&field_label(locale, "diagnose.table.time"))])
        .max()
        .unwrap_or(8)
        .max(8);
    (check, result, time)
}

/// The summary labels (outcome, execution, login, server): each is padded
/// to the widest of them in the report's locale, so their values line up.
const SUMMARY_LABELS: [&str; 4] = [
    "diagnose.outcome.label",
    "diagnose.execution.label",
    "diagnose.login.label",
    "diagnose.server.label",
];

fn summary_label_width(locale: &str) -> usize {
    widest(SUMMARY_LABELS.iter().map(|id| tr(locale, id, &[])))
}

/// The display width of the widest of `labels`.
fn widest(labels: impl IntoIterator<Item = String>) -> usize {
    labels
        .into_iter()
        .map(|label| display_width(&label))
        .max()
        .unwrap_or(0)
}

fn pad_right(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(display_width(text)))
    )
}

fn pad_left(text: &str, width: usize) -> String {
    format!(
        "{}{}",
        " ".repeat(width.saturating_sub(display_width(text))),
        text
    )
}

/// Terminal columns `text` takes: East Asian wide characters count two,
/// combining marks none, per Unicode (`unicode-width`), so labels line up in
/// every locale the catalog ships, Japanese, Korean and Chinese included.
fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn settings_text(sources: &SettingSources, locale: &str) -> Option<String> {
    if sources.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut add = |label_id: &str, origin: &Option<SettingOrigin>| {
        if let Some(origin) = origin {
            let label = tr(locale, label_id, &[]);
            match origin.source {
                super::SettingSource::Default => parts.push(tr(
                    locale,
                    "diagnose.settings.item.default",
                    &[("setting", &label)],
                )),
                super::SettingSource::Dsn => parts.push(tr(
                    locale,
                    "diagnose.settings.item.dsn",
                    &[("setting", &label), ("dsn", &origin.text_name())],
                )),
                super::SettingSource::CommandLine | super::SettingSource::Environment => parts
                    .push(tr(
                        locale,
                        "diagnose.settings.item.source",
                        &[("setting", &label), ("source", &origin.text_name())],
                    )),
            }
        }
    };
    add("diagnose.settings.server", &sources.server);
    add("diagnose.settings.login", &sources.user);
    add("diagnose.settings.authentication", &sources.authentication);
    add("diagnose.settings.database", &sources.database);
    add("diagnose.settings.encrypt", &sources.encrypt);
    add(
        "diagnose.settings.certificate_trust",
        &sources.trust_server_certificate,
    );
    add(
        "diagnose.settings.certificate_name",
        &sources.host_name_in_certificate,
    );
    add("diagnose.settings.time_limit", &sources.login_timeout);
    add(
        "diagnose.settings.application_intent",
        &sources.application_intent,
    );
    add(
        "diagnose.settings.multi_subnet_failover",
        &sources.multi_subnet_failover,
    );
    add("diagnose.settings.packet_size", &sources.packet_size);
    add(
        "diagnose.settings.dedicated_admin",
        &sources.dedicated_admin,
    );
    add("diagnose.settings.workstation", &sources.workstation_name);
    add("diagnose.settings.server_spn", &sources.server_spn);
    add("diagnose.settings.attach_db_file", &sources.attach_db_file);
    add(
        "diagnose.settings.server_certificate",
        &sources.server_certificate,
    );
    add(
        "diagnose.settings.failover_partner",
        &sources.failover_partner,
    );
    add(
        "diagnose.settings.ip_address_preference",
        &sources.ip_address_preference,
    );
    add(
        "diagnose.settings.transparent_network_ip_resolution",
        &sources.transparent_network_ip_resolution,
    );
    Some(parts.join(&tr(locale, "diagnose.list.separator", &[])))
}

/// What a check found, in a few words, for the text report.
/// `protocol` is the target's: what instance resolution looks up.
fn check_text(check: &Check, protocol: Option<Protocol>, r: &mut Redactor, locale: &str) -> String {
    if let Some(skip) = &check.skip {
        // A check that stopped part way shows the phases it went through.
        if check.subphases.is_empty() {
            return skip_text(skip, locale);
        }
        return tr(
            locale,
            "diagnose.detail.phases_then_skip",
            &[
                ("phases", &phases_text(&check.subphases, None, locale)),
                ("skip", &skip_text(skip, locale)),
            ],
        );
    }
    let field = |key: &str| check.field(key).unwrap_or_default().to_string();
    let named = |r: &mut Redactor, key: &str| {
        check
            .fields
            .iter()
            .filter(|f| f.key == key)
            .map(|f| match f.category {
                Some(category) => r.name(category, &f.value),
                None => f.value.clone(),
            })
            .collect::<Vec<_>>()
    };
    match check.id {
        super::CheckId::ConnectionInput => {
            if let Some(error) = check.field("error") {
                return error.to_string();
            }
            let mut parts = vec![field("protocol")];
            parts.push(tr(
                locale,
                "diagnose.detail.host",
                &[("host", &named(r, "host").join(""))],
            ));
            let instance = named(r, "instance");
            if !instance.is_empty() {
                parts.push(tr(
                    locale,
                    "diagnose.detail.instance",
                    &[("instance", &instance.join(""))],
                ));
            }
            if let Some(port) = check.field("port") {
                parts.push(tr(locale, "diagnose.detail.port", &[("port", &port)]));
            }
            let database = named(r, "database");
            if !database.is_empty() {
                parts.push(tr(
                    locale,
                    "diagnose.detail.database",
                    &[("database", &database.join(""))],
                ));
            }
            parts.join(&tr(locale, "diagnose.list.separator", &[]))
        }
        super::CheckId::NameResolution => {
            let host = named(r, "host").join("");
            let addresses = named(r, "addresses");
            if addresses.is_empty() {
                format!("{host}: {}", field("result"))
            } else {
                format!(
                    "{host}: {}",
                    addresses.join(&tr(locale, "diagnose.list.separator", &[]))
                )
            }
        }
        // An instance name too long for a SQL Server Browser request: none
        // was sent, for the DAC port or the instance's endpoints.
        super::CheckId::InstanceResolution
            if check.field("result") == Some("instanceNameTooLong") =>
        {
            tr(
                locale,
                "diagnose.detail.instance_name_too_long",
                &[
                    ("host", &named(r, "host").join("")),
                    ("instance", &named(r, "instance").join("")),
                ],
            )
        }
        // The Browser's DAC request: a dedicated administrator connection's
        // port, for a named instance or (without one) the default instance.
        super::CheckId::InstanceResolution if check.field(super::BROWSER_REQUEST).is_some() => {
            let host = named(r, "host").join("");
            let instance = named(r, "instance").join("");
            let server = if instance.is_empty() {
                host
            } else {
                format!("{host}\\{instance}")
            };
            match check.field("port") {
                Some(port) => tr(
                    locale,
                    "diagnose.detail.dac_port",
                    &[("server", &server), ("port", &port)],
                ),
                None => tr(
                    locale,
                    "diagnose.detail.no_dac_port",
                    &[("server", &server)],
                ),
            }
        }
        super::CheckId::InstanceResolution => {
            let pipe_text = |r: &mut Redactor| {
                tr(
                    locale,
                    "diagnose.detail.instance_pipe",
                    &[
                        ("host", &named(r, "host").join("")),
                        ("instance", &named(r, "instance").join("")),
                        ("pipe", &named(r, "pipe").join("")),
                    ],
                )
            };
            // A pipe target (np:) is diagnosed on its pipe, not on a TCP
            // port the Browser also listed.
            let pipe_target = protocol == Some(Protocol::NamedPipe);
            match check.field("port") {
                _ if pipe_target && check.field("pipe").is_some() => pipe_text(r),
                Some(port) => tr(
                    locale,
                    "diagnose.detail.instance_port",
                    &[
                        ("host", &named(r, "host").join("")),
                        ("instance", &named(r, "instance").join("")),
                        ("port", &port),
                    ],
                ),
                None if check.field("pipe").is_some() => pipe_text(r),
                None if check.field(super::REQUIRES) == Some(super::REQUIRES_EXPLICIT_PORT) => tr(
                    locale,
                    "diagnose.detail.instance_no_port_explicit",
                    &[
                        ("host", &named(r, "host").join("")),
                        ("instance", &named(r, "instance").join("")),
                    ],
                ),
                // A pipe instance (np:) asks the Browser for its pipe.
                None => tr(
                    locale,
                    if protocol.is_none_or(Protocol::uses_tcp) {
                        "diagnose.detail.instance_no_port"
                    } else {
                        "diagnose.detail.instance_no_pipe"
                    },
                    &[
                        ("host", &named(r, "host").join("")),
                        ("instance", &named(r, "instance").join("")),
                    ],
                ),
            }
        }
        super::CheckId::TcpConnect => {
            // A pipe that did not open is reported on its own transport.
            if let Some(transport) = check.field("transport") {
                let pipe = named(r, "pipe").join("");
                let what = if pipe.is_empty() {
                    transport.to_string()
                } else {
                    format!("{transport} {pipe}")
                };
                return format!("{what}: {}", field("result"));
            }
            if check.attempts.is_empty()
                && let Some(result) = check.field("result")
            {
                // No port known (a named instance whose port SQL Server
                // Browser would have given): the instance names the target.
                if check.field("port").is_none() && check.field("instance").is_some() {
                    return format!(
                        "{}\\{}: {result}",
                        named(r, "host").join(""),
                        named(r, "instance").join("")
                    );
                }
                return tr(
                    locale,
                    "diagnose.detail.port_attempts",
                    &[("port", &field("port")), ("attempts", &result)],
                );
            }
            let attempts: Vec<String> = check
                .attempts
                .iter()
                .map(|a| {
                    let os = a.os_error.map_or(String::new(), |e| format!(" ({e})"));
                    format!(
                        "{} {}{os}",
                        r.name(Category::Address, &a.address.to_string()),
                        a.result.name()
                    )
                })
                .collect();
            tr(
                locale,
                "diagnose.detail.port_attempts",
                &[
                    ("port", &field("port")),
                    (
                        "attempts",
                        &attempts.join(&tr(locale, "diagnose.list.separator", &[])),
                    ),
                ],
            )
        }
        super::CheckId::ConnectionAttempt => {
            // Each detail is a message of its own, joined with the locale's
            // separator, so none depends on another one leading it.
            let mut parts = Vec::new();
            let all_phases = || phases_text(&check.subphases, check.field("failedPhase"), locale);
            // When diagnose's own attempt, made for evidence after sqlcmd's
            // own connection failed, gave the phases, they read as an
            // ordinary row's, whatever its outcome (the Limitations say whose
            // they are). A connected one shows its pre-login and TLS times
            // as a connected driver's; its login time is in the JSON.
            let phases = if check.field("diagnosticClient") == Some("connected") {
                let handshake = phases_text(
                    check
                        .subphases
                        .iter()
                        .filter(|s| matches!(s.stage, Stage::Prelogin | Stage::Tls)),
                    None,
                    locale,
                );
                if handshake.is_empty() {
                    all_phases()
                } else {
                    handshake
                }
            } else {
                all_phases()
            };
            if !phases.is_empty() {
                parts.push(phases);
            }
            if let Some(transport) = check.field("transport") {
                let pipe = named(r, "pipe");
                parts.push(if pipe.is_empty() {
                    tr(
                        locale,
                        "diagnose.detail.transport",
                        &[("transport", &transport)],
                    )
                } else {
                    tr(
                        locale,
                        "diagnose.detail.transport_pipe",
                        &[("transport", &transport), ("pipe", &pipe.join(""))],
                    )
                });
            }
            if check.field("redirected") == Some("true") {
                parts.push(match named(r, "redirectTarget").first() {
                    Some(target) => tr(
                        locale,
                        "diagnose.detail.redirected_to",
                        &[("target", target)],
                    ),
                    None => tr(locale, "diagnose.detail.redirected", &[]),
                });
            }
            if let Some(encryption) = check.field("encryption") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.encryption",
                    &[("encryption", &encryption)],
                ));
            }
            if let Some(validity) = check.field("certificateValidity") {
                let date = |key: &str| super::date_of(check.field(key).unwrap_or_default());
                parts.push(match validity {
                    v if v == CertificateValidity::Expired.name() => tr(
                        locale,
                        "diagnose.detail.certificate_expired",
                        &[("date", &date("certificateNotAfter"))],
                    ),
                    v if v == CertificateValidity::NotYetValid.name() => tr(
                        locale,
                        "diagnose.detail.certificate_not_yet_valid",
                        &[("date", &date("certificateNotBefore"))],
                    ),
                    _ => tr(
                        locale,
                        "diagnose.detail.certificate_valid",
                        &[
                            ("date", &date("certificateNotAfter")),
                            ("days", &field("certificateExpiresInDays")),
                        ],
                    ),
                });
            }
            if let Some(matches) = check.field("certificateNameMatches") {
                let name = named(r, "certificateExpectedName").join("");
                parts.push(tr(
                    locale,
                    if matches == "true" {
                        "diagnose.detail.certificate_names"
                    } else {
                        "diagnose.detail.certificate_does_not_name"
                    },
                    &[("name", &name)],
                ));
            }
            // Whether trust was actually checked: `-C` and login-only
            // encryption accept a certificate without validating it.
            for (field, validated, not_validated) in [
                (
                    "certificateChainValidated",
                    "diagnose.detail.certificate_chain_validated",
                    "diagnose.detail.certificate_chain_not_validated",
                ),
                (
                    "certificateNameValidated",
                    "diagnose.detail.certificate_name_validated",
                    "diagnose.detail.certificate_name_not_validated",
                ),
            ] {
                if let Some(value) = check.field(field) {
                    parts.push(tr(
                        locale,
                        if value == "true" {
                            validated
                        } else {
                            not_validated
                        },
                        &[],
                    ));
                }
            }
            if check.field("certificatePinned") == Some("true") {
                parts.push(tr(locale, "diagnose.detail.certificate_pinned", &[]));
            }
            let subject = named(r, "certificateSubject");
            if !subject.is_empty() {
                parts.push(tr(
                    locale,
                    "diagnose.detail.certificate_subject",
                    &[("subject", &subject.join(""))],
                ));
            }
            let alternative_names = named(r, "certificateSan");
            if !alternative_names.is_empty() {
                parts.push(tr(
                    locale,
                    "diagnose.detail.certificate_alternative_names",
                    &[("names", &alternative_names.join(""))],
                ));
            }
            if let Some(tls) = check.field("tlsFailure") {
                parts.push(
                    match super::plain::tls_row_phrase(tls, check.field(super::TLS_ROW_REASON)) {
                        Some(phrase) => tr(
                            locale,
                            "diagnose.detail.tls_failure_plain",
                            &[("reason", &phrase.render(locale))],
                        ),
                        None => tr(locale, "diagnose.detail.tls_failure_unspecified", &[]),
                    },
                );
            }
            let spn = named(r, "spn");
            if !spn.is_empty() {
                let id = match check.field("spnSource") {
                    Some(super::SPN_DERIVED) => "diagnose.detail.spn_derived",
                    Some(super::SPN_DIAGNOSTIC_CLIENT) => "diagnose.detail.spn_diagnostic_client",
                    Some(super::SPN_SERVER_SPN) => "diagnose.detail.spn_server_spn",
                    _ => "diagnose.detail.spn",
                };
                parts.push(tr(locale, id, &[("spn", &spn.join(""))]));
            }
            if let Some(package) = check.field("securityPackage") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.security_package",
                    &[("package", &package)],
                ));
            }
            if let Some(negotiated) = check.field("negotiatedPackage") {
                parts.push(tr(
                    locale,
                    if check.field("negotiationComplete") == Some("true") {
                        "diagnose.detail.negotiated_package"
                    } else {
                        "diagnose.detail.negotiated_package_incomplete"
                    },
                    &[("package", &negotiated)],
                ));
            }
            if check.field("retriedWithoutSpn") == Some("true") {
                parts.push(tr(locale, "diagnose.detail.retried_without_spn", &[]));
            }
            if let Some(cache) = check.field("kerberosTicketCache") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.ticket_cache",
                    &[("state", &cache)],
                ));
            }
            if let Some(kind) = check.field("kerberosCacheType") {
                let id = if check.field("kerberosCredentialsSource") == Some("KRB5CCNAME") {
                    "diagnose.detail.kerberos_cache_named"
                } else {
                    "diagnose.detail.kerberos_cache"
                };
                parts.push(tr(locale, id, &[("type", &kind)]));
            }
            // The credentials' states and logon type in plain words; the JSON
            // report keeps the values themselves.
            let words = |key: &str, value: &str| {
                super::kerberos::value_words(key, value)
                    .map_or_else(|| value.to_string(), |words| words.render(locale))
            };
            if let (Some(kind), Some(package)) =
                (check.field("logonType"), check.field("logonPackage"))
            {
                let kind = words("logonType", kind);
                let account = named(r, "logonAccount");
                parts.push(if account.is_empty() {
                    tr(
                        locale,
                        "diagnose.detail.logon_session_no_account",
                        &[("type", &kind), ("package", &package)],
                    )
                } else {
                    tr(
                        locale,
                        "diagnose.detail.logon_session",
                        &[
                            ("type", &kind),
                            ("package", &package),
                            ("account", &account.join("")),
                        ],
                    )
                });
            }
            if let Some(state) = check.field("ticketGrantingTicket") {
                let state = words("ticketGrantingTicket", state);
                let principal = named(r, "kerberosPrincipal");
                parts.push(if principal.is_empty() {
                    tr(locale, "diagnose.detail.tgt_state", &[("state", &state)])
                } else {
                    tr(
                        locale,
                        "diagnose.detail.tgt_state_for",
                        &[("state", &state), ("principal", &principal.join(""))],
                    )
                });
            }
            if let Some(end) = check.field("tgtEndTime") {
                let expired = check.field("ticketGrantingTicket") == Some("expired");
                parts.push(
                    match (
                        check.field("tgtEncryptionType"),
                        check.field("tgtSessionKeyType"),
                    ) {
                        (Some(encryption), Some(session)) => tr(
                            locale,
                            if expired {
                                "diagnose.detail.tgt_ended_encryption"
                            } else {
                                "diagnose.detail.tgt_until_encryption"
                            },
                            &[
                                ("end", &end),
                                ("encryption", &encryption),
                                ("session", &session),
                            ],
                        ),
                        _ => tr(
                            locale,
                            if expired {
                                "diagnose.detail.tgt_ended"
                            } else {
                                "diagnose.detail.tgt_until"
                            },
                            &[("end", &end)],
                        ),
                    },
                );
            }
            if let Some(state) = check.field("serviceTicket") {
                parts.push(
                    match (
                        check.field("serviceTicketEncryptionType"),
                        check.field("serviceTicketSessionKeyType"),
                        check.field("serviceTicketKeyVersion"),
                    ) {
                        (Some(encryption), Some(session), Some(version)) => tr(
                            locale,
                            "diagnose.detail.service_ticket_encryption_version",
                            &[
                                ("encryption", &encryption),
                                ("version", &version),
                                ("session", &session),
                            ],
                        ),
                        (Some(encryption), Some(session), None) => tr(
                            locale,
                            "diagnose.detail.service_ticket_encryption",
                            &[("encryption", &encryption), ("session", &session)],
                        ),
                        _ => tr(
                            locale,
                            "diagnose.detail.service_ticket",
                            &[("state", &words("serviceTicket", state))],
                        ),
                    },
                );
            }
            if let Some(state) = check.field("spnLookup") {
                let scope = check.field("spnLookupScope").unwrap_or_default();
                let accounts = named(r, "spnAccounts");
                let kind = check.field("spnAccountType").unwrap_or_default();
                let types = named(r, "spnAccountEncryptionTypes");
                let separator = tr(locale, "diagnose.list.separator", &[]);
                let found = |id| {
                    tr(
                        locale,
                        id,
                        &[
                            ("scope", &scope),
                            ("account", &accounts.join("")),
                            ("type", &kind),
                            ("types", &types.join(&separator)),
                        ],
                    )
                };
                parts.push(match state {
                    "notFound" => tr(
                        locale,
                        "diagnose.detail.spn_lookup_not_found",
                        &[("scope", &scope)],
                    ),
                    "found" if types == ["notSet"] => {
                        found("diagnose.detail.spn_lookup_found_unset")
                    }
                    "found" if !types.is_empty() => {
                        found("diagnose.detail.spn_lookup_found_encryption")
                    }
                    "found" => found("diagnose.detail.spn_lookup_found"),
                    "multiple" => tr(
                        locale,
                        "diagnose.detail.spn_lookup_multiple",
                        &[("scope", &scope), ("accounts", &accounts.join(&separator))],
                    ),
                    _ => tr(locale, "diagnose.detail.spn_lookup", &[("state", &state)]),
                });
                let searched = named(r, "spnSearched");
                if !searched.is_empty() {
                    parts.push(tr(
                        locale,
                        "diagnose.detail.spn_searched",
                        &[("spn", &searched.join(""))],
                    ));
                }
            }
            parts.join(&tr(locale, "diagnose.list.semicolon_separator", &[]))
        }
        super::CheckId::SessionValidation => {
            let mut parts = Vec::new();
            // A failed query: what the session had done, and how its
            // connection was lost.
            if check.coverage.failed() {
                if check.field("loginCompleted") == Some("true") {
                    parts.push(tr(locale, "diagnose.detail.login_completed", &[]));
                }
                if let Some(operation) = check.field("lastSuccessfulOperation") {
                    parts.push(tr(
                        locale,
                        "diagnose.detail.last_successful_operation",
                        &[("operation", &operation)],
                    ));
                }
                if let Some(retries) = check.field("retries") {
                    parts.push(tr(
                        locale,
                        "diagnose.detail.retries",
                        &[("retries", &retries)],
                    ));
                }
                if let Some(loss) = check.field("transportLoss") {
                    parts.push(match check.field("osError") {
                        Some(code) => tr(
                            locale,
                            "diagnose.detail.transport_loss_os",
                            &[("loss", &loss), ("code", &code)],
                        ),
                        None => tr(locale, "diagnose.detail.transport_loss", &[("loss", &loss)]),
                    });
                }
            }
            if let Some(target) = check.field("targetType") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.target_engine",
                    &[
                        ("target", &target),
                        ("edition", &check.field("engineEdition").unwrap_or("?")),
                    ],
                ));
            }
            if let Some(scheme) = check.field("authScheme") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.auth_scheme",
                    &[("scheme", &scheme)],
                ));
            }
            // The offset is stored only beyond what Kerberos tolerates.
            if let Some(offset) = check.field("clockOffsetMs") {
                parts.push(tr(
                    locale,
                    "diagnose.detail.clock_offset",
                    &[("offset", &offset)],
                ));
            }
            parts.join(&tr(locale, "diagnose.list.semicolon_separator", &[]))
        }
    }
}

/// The report as text, each line ending in `\n`.
pub fn text(report: &Report) -> String {
    text_in(report, i18n::locale())
}

pub fn text_in(report: &Report, locale: &str) -> String {
    let mut r = redactor(report);
    let request = &report.request;
    let mut out = String::new();
    let _ = writeln!(out, "{}\n", tr(locale, "diagnose.sharing.warning", &[]));

    if report.execution_status == super::ExecutionStatus::InvalidInvocation {
        let _ = writeln!(
            out,
            "{}",
            tr(locale, "diagnose.header.invalid_request", &[])
        );
        out.push('\n');
    } else {
        // A data source (-D) that was not found leaves no server to name: the
        // header names the data source instead.
        let header = match &request.dsn {
            Some(dsn) if request.server.is_empty() => {
                tr(locale, "diagnose.header.dsn", &[("dsn", &dsn.name)])
            }
            _ => tr(
                locale,
                "diagnose.header.server",
                &[("server", &r.name(Category::Server, &request.server))],
            ),
        };
        let _ = writeln!(out, "{header}");
        let depth = request.depth.title_in(locale);
        let default_suffix = if request.depth_selected {
            String::new()
        } else {
            tr(locale, "diagnose.depth.default_suffix", &[])
        };
        // The user name goes inside the sentence, so a translation can place it.
        let mut depth_line = match request
            .authentication
            .user()
            .filter(|user| !user.is_empty())
        {
            Some(user) => tr(
                locale,
                "diagnose.depth.line_with_user",
                &[
                    ("depth", &depth),
                    ("default", &default_suffix),
                    ("auth", &request.authentication.name()),
                    ("user", &r.name(Category::User, user)),
                ],
            ),
            // Integrated, an access token, or a login with no name (as with -D
            // and neither -U nor -E).
            None => tr(
                locale,
                "diagnose.depth.line",
                &[
                    ("depth", &depth),
                    ("default", &default_suffix),
                    ("auth", &request.authentication.name()),
                ],
            ),
        };
        let encrypt = tr(
            locale,
            "diagnose.depth.encrypt_suffix",
            &[("encrypt", &request.encrypt.name())],
        );
        depth_line.push_str(&encrypt);
        if let Some(database) = &request.database {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.database_suffix",
                &[("database", &r.name(Category::Database, database))],
            ));
        }
        if request.trust_server_certificate {
            let dsn = request.sources.dsn_name(|s| &s.trust_server_certificate);
            depth_line.push_str(&if request.encrypt == super::Encrypt::Strict {
                certificate_trust_ignored_strict_text(locale, dsn.as_deref())
            } else {
                certificate_trusted_text(locale, dsn.as_deref())
            });
        }
        if let Some(name) = &request.host_name_in_certificate {
            depth_line.push_str(&certificate_name_text(
                locale,
                &r.name(Category::Host, name),
                request
                    .sources
                    .dsn_name(|s| &s.host_name_in_certificate)
                    .as_deref(),
            ));
        }
        if request.application_intent == super::ApplicationIntent::ReadOnly {
            depth_line.push_str(&tr(locale, "diagnose.depth.read_only_intent", &[]));
        }
        if request.multi_subnet_failover {
            depth_line.push_str(&tr(locale, "diagnose.depth.multi_subnet_failover", &[]));
        }
        if let Some(bytes) = request.packet_size {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.packet_size",
                &[("bytes", &bytes)],
            ));
        }
        if request.dedicated_admin_effective() {
            depth_line.push_str(&tr(locale, "diagnose.depth.dedicated_admin", &[]));
        }
        if let Some(name) = &request.workstation_name {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.workstation",
                &[("name", &r.name(Category::Host, name))],
            ));
        }
        if let Some(spn) = &request.server_spn {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.server_spn",
                &[("spn", &r.name(Category::Spn, spn))],
            ));
        }
        if let Some(file) = &request.attach_db_file {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.attach_db_file",
                &[("file", &r.name(Category::File, file))],
            ));
        }
        if let Some(file) = &request.server_certificate {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.server_certificate",
                &[("file", &r.name(Category::File, file))],
            ));
        }
        if let Some(partner) = &request.failover_partner {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.failover_partner",
                &[("name", &r.name(Category::Server, partner))],
            ));
        }
        if request.ip_address_preference != super::IpAddressPreference::Default {
            depth_line.push_str(&tr(
                locale,
                "diagnose.depth.ip_address_preference",
                &[("preference", &request.ip_address_preference.name())],
            ));
        }
        match request.transparent_network_ip_resolution {
            Some(true) => depth_line.push_str(&tr(locale, "diagnose.depth.tnir_enabled", &[])),
            Some(false) => depth_line.push_str(&tr(locale, "diagnose.depth.tnir_disabled", &[])),
            None => {}
        }
        let _ = writeln!(out, "{depth_line}");
        let mut client = tr(
            locale,
            "diagnose.client.line",
            &[(
                "client",
                &os_version(locale).unwrap_or_else(|| os_family().to_string()),
            )],
        );
        if let Some(version) = &report.sqlcmd_version {
            client.push_str(&tr(
                locale,
                "diagnose.client.sqlcmd_version",
                &[("version", version)],
            ));
        }
        let _ = writeln!(out, "{client}");
        // The line says how database and user names are shown: only when the
        // run has one.
        if r.has_names() {
            let _ = writeln!(
                out,
                "{}",
                if r.reveals() {
                    tr(locale, "diagnose.sharing.local_detail", &[])
                } else {
                    tr(locale, "diagnose.sharing.labels", &[])
                }
            );
        }
        let _ = writeln!(out);

        if !report.checks.is_empty() {
            let (check_width, result_width, time_width) = table_widths(report, locale);
            let _ = writeln!(
                out,
                "  {}  {}  {}  {}",
                pad_right(&field_label(locale, "diagnose.table.check"), check_width),
                pad_right(&field_label(locale, "diagnose.table.result"), result_width),
                pad_left(&field_label(locale, "diagnose.table.time"), time_width),
                field_label(locale, "diagnose.table.details")
            );
            for check in &report.checks {
                let duration = check
                    .duration_ms
                    .map_or(String::new(), |ms| ms_text(ms, locale));
                let detail = check_text(
                    check,
                    report.target.as_ref().map(|t| t.protocol),
                    &mut r,
                    locale,
                );
                let line = format!(
                    "  {}  {}  {}  {detail}",
                    pad_right(&check.id.title_in(locale), check_width),
                    pad_right(&status_label(check.coverage, locale), result_width),
                    pad_left(&duration, time_width)
                );
                let _ = writeln!(out, "{}", line.trim_end());
                // Where each resolved setting came from, under the details.
                if check.id == super::CheckId::ConnectionInput
                    && let Some(settings) = settings_text(&request.sources, locale)
                {
                    let indent = check_width + result_width + time_width + 8;
                    let _ = writeln!(out, "{:indent$}{settings}", "");
                }
            }
        }
        if !report.checks.is_empty() {
            out.push('\n');
        }
    }

    let category = report.exit_category();
    // The summary labels are translated apart from their lines: their values
    // line up after the widest label, whatever the locale.
    let label_width = summary_label_width(locale);
    let label = |id: &str| pad_right(&tr(locale, id, &[]), label_width);
    let _ = writeln!(
        out,
        "{} {}",
        label("diagnose.outcome.label"),
        tr(
            locale,
            "diagnose.outcome.line",
            &[
                ("outcome", &outcome_text(report.outcome, locale)),
                ("code", &category.code()),
                ("meaning", &category.meaning_in(locale)),
            ],
        )
    );
    let deepest = report.deepest_phase_evaluated().map_or_else(
        || tr(locale, "diagnose.none", &[]),
        |depth| depth.title_in(locale),
    );
    let _ = writeln!(
        out,
        "{} {}",
        label("diagnose.execution.label"),
        tr(
            locale,
            "diagnose.execution.line",
            &[
                (
                    "execution",
                    &format!(
                        "{}{}",
                        execution_text(report.execution_status, locale),
                        tr(
                            locale,
                            "diagnose.execution.duration",
                            &[("ms", &report.duration_ms)]
                        )
                    ),
                ),
                ("depth", &deepest),
            ],
        )
    );
    if let Some(auth) = report.authentication {
        // The method is named as the data source or JSON names it.
        let _ = writeln!(
            out,
            "{} {}",
            label("diagnose.login.label"),
            tr(
                locale,
                "diagnose.login.line",
                &[
                    ("method", &request.authentication.name()),
                    ("outcome", &auth_outcome_text(auth, locale)),
                ],
            )
        );
    }
    if let Some(server) = &report.server {
        // The product name is not translated.
        let _ = write!(
            out,
            "{}",
            server.target_type().map_or_else(
                // Not known: sqlcmd's own driver does not say.
                || label("diagnose.server.label").to_string() + " SQL Server",
                |t| format!("{} {t}", label("diagnose.server.label")),
            )
        );
        if let Some(version) = &server.version {
            let _ = write!(out, " {version}");
        }
        if let Some(name) = &server.name {
            let _ = write!(out, " ({})", r.name(Category::Server, name));
        }
        // The database is named only when the evidence has it.
        let has_database = !server.database.is_empty();
        let database = r.name(Category::Database, &server.database);
        let _ = write!(
            out,
            "{}",
            match (server.encrypted, has_database) {
                (Some(encrypted), true) => tr(
                    locale,
                    "diagnose.server.detail_suffix",
                    &[
                        ("database", &database),
                        ("encryption", &encrypted_text(report, encrypted, locale)),
                    ],
                ),
                (Some(encrypted), false) => tr(
                    locale,
                    "diagnose.comma_value",
                    &[("value", &encrypted_text(report, encrypted, locale))],
                ),
                // Not known: sqlcmd's own driver does not say.
                (None, true) => tr(
                    locale,
                    "diagnose.server.database_suffix",
                    &[("database", &database)],
                ),
                (None, false) => String::new(),
            }
        );
        out.push('\n');
    }

    if !report.findings.is_empty() {
        let _ = writeln!(out, "\n{}", tr(locale, "diagnose.findings.header", &[]));
        for finding in &report.findings {
            let _ = writeln!(
                out,
                "  [{}] {}",
                finding.certainty.name(),
                finding_line(finding, render(&finding.text, locale, &mut r))
            );
        }
        // With errors printed, the note follows them; it covers these
        // findings too. Superseded errors, and the driver's records sqlcmd
        // does not print, are in the JSON report only.
        let none_printed = !errors_printed(report);
        if none_printed && quotes_messages(report) {
            let _ = writeln!(
                out,
                "\n{}",
                tr(locale, "diagnose.review_findings_before_sharing", &[])
            );
        }
    }
    if let Some(domain) = &report.domain {
        let _ = write!(out, "\n{}", specialist_text(domain, locale));
        if !domain.diagnosed {
            let _ = write!(
                out,
                "{}",
                tr(
                    locale,
                    "diagnose.specialist.explanation_suffix",
                    &[("note", &tr(locale, "diagnose.specialist.note", &[]))]
                )
            );
        }
        out.push('\n');
    }
    if let Some(guide) = report.tracing_guide {
        let _ = writeln!(
            out,
            "{}",
            tr(locale, "diagnose.tracing_guide", &[("url", &guide)])
        );
    }
    // As a normal sqlcmd run prints each error, when the driver has a wording
    // for the event. A transport the client moved past is in the JSON report
    // only; each line once, wherever it repeats (the JSON keeps every record).
    // Without a line to print, no heading either.
    let mut lines: Vec<String> = Vec::new();
    for error in report.errors.iter().filter(|e| !e.superseded) {
        let line = if let Some(printed) = &error.printed {
            format!("  {}", r.text(&printed_line(printed)))
        } else if error.source == "driver" {
            // A record sqlcmd itself does not print.
            continue;
        } else if let Some(text) = &error.text {
            let text = render(text, locale, &mut r);
            format!("  {}", error_line(locale, &text))
        } else {
            let mut ids = Vec::new();
            if let Some(number) = error.number {
                ids.push(tr(
                    locale,
                    "diagnose.error_id.sql_error",
                    &[("number", &number)],
                ));
            }
            if let (Some(state), Some(class)) = (error.state, error.class) {
                ids.push(tr(
                    locale,
                    "diagnose.error_id.state_class",
                    &[("state", &state), ("class", &class)],
                ));
            }
            if let Some(os) = error.os_error {
                ids.push(tr(
                    locale,
                    "diagnose.error_id.system_error",
                    &[("number", &os)],
                ));
            }
            // A TLS record's code is the status its reason line already names.
            if let Some(code) = &error.code
                && error.source != "tls"
            {
                ids.push(code.clone());
            }
            // A security package's or the LSA's status, as its documentation
            // writes it.
            if let (Some(status), "sspi" | "gssapi" | "kerberos" | "lsa") =
                (error.native_error, error.source)
            {
                ids.push(format!("0x{:08X}", status as u32));
            }
            let ids = if ids.is_empty() {
                String::new()
            } else {
                format!(
                    " [{}]",
                    ids.join(&tr(locale, "diagnose.list.semicolon_separator", &[]))
                )
            };
            // The text report has plain words, and the operating system's
            // without Rust's wrappers.
            let shown = super::plain::strip_rust_wrappers(&render(&error.message, locale, &mut r));
            format!("  {}{ids}: {}", error.source, shown.trim_end())
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    if !lines.is_empty() {
        let _ = writeln!(out, "\n{}", tr(locale, "diagnose.errors.heading", &[]));
        for line in &lines {
            let _ = writeln!(out, "{line}");
        }
        let _ = writeln!(
            out,
            "\n{}",
            tr(locale, "diagnose.review_errors_before_sharing", &[])
        );
    }
    let observations = report.out_of_scope_observations();
    if !observations.is_empty() {
        let _ = writeln!(out, "\n{}", tr(locale, "diagnose.observations.header", &[]));
        for observation in &observations {
            let _ = writeln!(
                out,
                "  [{}] {}",
                observation.id,
                render(&observation.summary, locale, &mut r)
            );
            for field in &observation.evidence {
                let value = r.text(&field.value);
                let detail = match field.key {
                    "loginCompleted" => tr(locale, "diagnose.detail.login_completed", &[]),
                    "lastSuccessfulOperation" => tr(
                        locale,
                        "diagnose.detail.last_successful_operation",
                        &[("operation", &value)],
                    ),
                    "retries" => tr(locale, "diagnose.detail.retries", &[("retries", &value)]),
                    "transportLoss" => tr(
                        locale,
                        "diagnose.detail.transport_loss",
                        &[("loss", &value)],
                    ),
                    "osError" => tr(locale, "diagnose.error_id.os_error", &[("number", &value)]),
                    _ => continue,
                };
                let _ = writeln!(out, "    {detail}");
            }
            let _ = writeln!(
                out,
                "    {}",
                specialist_text(&observation.specialist_domain, locale)
            );
            let _ = writeln!(out, "    {}", render(&observation.handoff, locale, &mut r));
        }
    }
    if !report.limitations.is_empty() {
        let _ = writeln!(out, "\n{}", tr(locale, "diagnose.limitations.header", &[]));
        for limitation in &report.limitations {
            let _ = writeln!(out, "  - {}", r.text(&limitation.render(locale)));
        }
    }
    out
}

/// How deep a check, a finding or an error sits: the report, its array, then
/// the entry. Each is written on one line.
const ONE_LINE_DEPTH: usize = 3;

/// The report as one JSON document, ending in `\n`, its prose in the current
/// locale. sqlcmd's version is the report's [`Report::sqlcmd_version`].
pub fn json(report: &Report) -> Result<String, serde_json::Error> {
    json_in(report, i18n::locale())
}

/// [`json`] with its prose in `locale`. Keys, ids, names, codes and
/// statuses are the same in every locale.
pub fn json_in(report: &Report, locale: &str) -> Result<String, serde_json::Error> {
    let version = report.sqlcmd_version.as_deref().unwrap_or_default();
    let mut r = redactor(report);
    let request = &report.request;
    let local_detail = r.reveals();
    let user = request
        .authentication
        .user()
        .map(|user| r.name(Category::User, user));
    let category = report.exit_category();
    let observations = report.out_of_scope_observations();
    // What the connection was made with, and what became of it. A session
    // that was established reports what it found; otherwise what was asked
    // for stands in.
    let server = r.name(Category::Server, &request.server);
    let database = report
        .server
        .as_ref()
        .map(|server| server.database.as_str())
        .filter(|database| !database.is_empty())
        .or(request.database.as_deref())
        .map(|database| r.name(Category::Database, database));
    // The connection time and the other facts of a session are the session's
    // own: without one (a login that was accepted but whose database could not
    // be opened, say) there are none, whatever became of the login.
    let session = report.server.as_ref();
    let connection = ConnectionView {
        server: Some(&server),
        database: database.as_deref(),
        authentication: Some(request.authentication.name()),
        user: user.as_deref(),
        encrypt: session.and_then(|server| server.encrypted),
        encrypt_mode: Some(request.encrypt.name()),
        // Strict encryption validates the certificate whatever -C or the DSN
        // asked, so trust is reported only where it is in effect.
        trust_server_certificate: trust_server_certificate(
            Some(request.encrypt.name()),
            Some(request.trust_server_certificate),
        ),
        server_version: session.and_then(|server| server.version.as_deref()),
        connect_ms: session.and_then(|server| server.connect_ms),
        target_type: session.and_then(super::ServerInfo::target_type),
        extras: DiagnoseConnection {
            server_name: session
                .and_then(|server| server.name.as_deref())
                .map(|name| r.name(Category::Server, name)),
            authentication_outcome: report.authentication.map(super::AuthOutcome::name),
            host_name_in_certificate: request
                .host_name_in_certificate
                .as_deref()
                .map(|name| r.name(Category::Host, name)),
            application_intent: (request.application_intent != super::ApplicationIntent::ReadWrite)
                .then(|| request.application_intent.name()),
            multi_subnet_failover: request.multi_subnet_failover,
            packet_size: request.packet_size,
            dedicated_admin_connection: request.dedicated_admin_effective(),
            workstation_name: request
                .workstation_name
                .as_deref()
                .map(|name| r.name(Category::Host, name)),
            server_spn: request
                .server_spn
                .as_deref()
                .map(|spn| r.name(Category::Spn, spn)),
            attach_db_file: request
                .attach_db_file
                .as_deref()
                .map(|file| r.name(Category::File, file)),
            server_certificate: request
                .server_certificate
                .as_deref()
                .map(|file| r.name(Category::File, file)),
            failover_partner: request
                .failover_partner
                .as_deref()
                .map(|partner| r.name(Category::Server, partner)),
            ip_address_preference: (request.ip_address_preference
                != super::IpAddressPreference::Default)
                .then(|| request.ip_address_preference.name()),
            transparent_network_ip_resolution: request
                .transparent_network_ip_resolution
                .map(|enabled| if enabled { "enabled" } else { "disabled" }),
        },
    };
    let document = ReportView {
        contract_version: CONTRACT_VERSION,
        command: "diagnose",
        sqlcmd: SqlcmdView::new(version),
        connection,
        start_time: utc_timestamp(report.start_unix_ms),
        duration_ms: report.duration_ms,
        execution_status: report.execution_status.name(),
        diagnostic_outcome: report.outcome.name(),
        exit_code: category.code(),
        exit_category: ExitCategoryView {
            name: category.name(),
            meaning: category.meaning_in(locale),
        },
        specialist_domain: report.domain.as_ref().map(|domain| DomainView {
            primary: domain.primary,
            candidates: &domain.candidates,
            note: (!domain.diagnosed).then(|| tr(locale, "diagnose.specialist.note", &[])),
        }),
        sharing_warning: tr(locale, "diagnose.sharing.warning", &[]),
        // Free text can hold names sqlcmd cannot recognize: flagged for
        // review, with or without local detail, in the text report's words.
        review_before_sharing: review_notes_json(report, locale),
        requested_depth: request.depth.name(),
        requested_depth_is_default: !request.depth_selected,
        client: ClientView {
            os: os_family(),
            os_version: os_version(locale),
        },
        local_detail,
        deepest_phase_evaluated: report.deepest_phase_evaluated().map(Depth::name),
        tracing_guide: report.tracing_guide,
        output: output_elements(report, &observations, &mut r, locale),
    };
    to_json_string(&document, ONE_LINE_DEPTH)
}

/// Everything the run produced, grouped by kind: every check first, in the
/// order they ran (one timeline of phases), then every error in the order it
/// occurred (each names its check), then the findings, the limitations and the
/// out-of-scope observations, each in the order it was recorded.
fn output_elements<'a>(
    report: &'a Report,
    observations: &'a [super::OutOfScopeObservation],
    r: &mut Redactor,
    locale: &str,
) -> Vec<OutputView<'a>> {
    let request = &report.request;
    let mut output = Vec::new();
    // SQL Server accepted the login but could not open the database: the 18456
    // that comes with the 4060 is the same failure, not a refused login, so
    // the chain's diagnosis (`authenticationOutcome` succeeded) decides over
    // what each record says alone.
    let login_accepted = report.authentication == Some(super::AuthOutcome::Succeeded)
        && report
            .errors
            .iter()
            .any(|error| error.number.is_some_and(|n| DATABASE_ERRORS.contains(&n)));

    for check in &report.checks {
        output.push(OutputView::Check(Box::new(CheckView::new(
            check,
            &request.sources,
            r,
            locale,
        ))));
    }
    for error in &report.errors {
        output.push(OutputView::Error(ErrorView::new(
            report,
            error,
            login_accepted,
            r,
            locale,
        )));
    }
    // An invalid request's reason is the error's: it is not also a finding.
    let findings = if report.execution_status == super::ExecutionStatus::InvalidInvocation {
        &[][..]
    } else {
        &report.findings[..]
    };
    for finding in findings {
        output.push(OutputView::Finding(FindingView::new(finding, r, locale)));
    }
    for limitation in &report.limitations {
        output.push(OutputView::Limitation(LimitationView {
            text: r.text(&limitation.render(locale)),
        }));
    }
    for observation in observations {
        output.push(OutputView::Observation(ObservationView::new(
            observation,
            r,
            locale,
        )));
    }
    output
}

/// The message of an invalid-invocation line as sqlcmd printed it
/// (`Sqlcmd: Error: diagnose : --depth 'x' is not a depth`), without its
/// labels: the two it starts with, which the locale words (short, without a
/// colon of their own), and the command's name. A line that does not start
/// that way is returned as it is.
fn invocation_message(line: &str) -> &str {
    let label = |text: &str| -> Option<usize> {
        let at = text.find(": ")?;
        let name = &text[..at];
        (!name.is_empty() && name.split_whitespace().count() <= 2).then_some(at + 2)
    };
    let line = line.trim();
    let Some(first) = label(line) else {
        return line;
    };
    let Some(second) = label(&line[first..]) else {
        return line;
    };
    let message = line[first + second..].trim_start();
    message.strip_prefix("diagnose : ").unwrap_or(message)
}

/// The class of an error record, for a consumer that cannot read its text, in
/// the order [`ErrorCategory`] describes: stage 1, what its SQL Server number
/// and SQLSTATE say of it; stage 2, where it arose (the time limit that ran
/// out, a transport that was lost, the security library that refused, the
/// check it belongs to); and none for an error of sqlcmd's own about the
/// input.
fn error_category(
    error: &super::ErrorRecord,
    authentication_failed: bool,
) -> Option<ErrorCategory> {
    // A message that only informs (the `Changed database context…` of a
    // login) is not an error, so it has no class.
    if is_informational(error.sql_state.as_deref(), error.class.map(i64::from)) {
        return None;
    }
    let number = error
        .number
        .map(i64::from)
        .or(error.native_error.map(i64::from));
    ErrorCategory::from_identifiers(number, error.sql_state.as_deref()).or_else(|| {
        // An address not tried is a timeout only when the time limit was
        // spent on the earlier ones; a local failure can end the attempt too.
        if error.time_limit_spent || error.code.as_deref() == Some("timedOut") {
            return Some(ErrorCategory::Timeout);
        }
        // A link that was lost, whichever check was using it.
        if error.source == "client" && error.code.as_deref() == Some("connectionClosed") {
            return Some(ErrorCategory::Connection);
        }
        match (error.source, error.check) {
            // What diagnose reads for itself (the ticket cache, the directory
            // search) is evidence, not the server refusing the login.
            ("lsa" | "ldap", _) => None,
            // The security library's own failure is the login's only when the
            // login failed: an unreadable ticket cache can sit next to one
            // that worked.
            ("sspi" | "gssapi" | "kerberos", _) => {
                authentication_failed.then_some(ErrorCategory::Authentication)
            }
            (_, super::CheckId::ConnectionInput) => None,
            (_, super::CheckId::SessionValidation) if error.source != "os" => {
                Some(ErrorCategory::Query)
            }
            _ => Some(ErrorCategory::Connection),
        }
    })
}

/// Whether the text report prints any error: not a superseded one, nor a
/// driver record sqlcmd itself does not print.
fn errors_printed(report: &Report) -> bool {
    report
        .errors
        .iter()
        .any(|e| !e.superseded && (e.source != "driver" || e.printed.is_some()))
}

/// The sentence asking to review free text before sharing that the JSON
/// document carries: the errors' when it holds any error, superseded or not,
/// since it keeps and shows their text, which covers the findings too; the
/// findings' own, when no error is kept and one finding quotes a message.
fn review_notes_json(report: &Report, locale: &str) -> Vec<String> {
    if !report.errors.is_empty() {
        vec![tr(locale, "diagnose.review_errors_before_sharing", &[])]
    } else if quotes_messages(report) {
        vec![tr(locale, "diagnose.review_findings_before_sharing", &[])]
    } else {
        Vec::new()
    }
}

/// Whether a finding quotes a message from outside sqlcmd.
fn quotes_messages(report: &Report) -> bool {
    report.findings.iter().any(|f| f.quotes_message)
}

// The report as serde writes it: field order is the contract's order, and
// optional fields are left out when absent (fields that are always present
// but may be unknown are `null`). The header begins as the query output's
// does (see `formatter::contract`), and everything the run produced follows
// in `output`.

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportView<'a> {
    contract_version: &'static str,
    /// The document's identifier, first after the version.
    command: &'static str,
    sqlcmd: SqlcmdView<'a>,
    connection: ConnectionView<'a, DiagnoseConnection>,
    start_time: String,
    duration_ms: u64,
    execution_status: &'static str,
    diagnostic_outcome: &'static str,
    exit_code: i32,
    exit_category: ExitCategoryView,
    #[serde(skip_serializing_if = "Option::is_none")]
    specialist_domain: Option<DomainView<'a>>,
    sharing_warning: String,
    review_before_sharing: Vec<String>,
    requested_depth: &'static str,
    requested_depth_is_default: bool,
    client: ClientView,
    /// Whether database and user names are shown as they are.
    local_detail: bool,
    deepest_phase_evaluated: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracing_guide: Option<&'static str>,
    output: Vec<OutputView<'a>>,
}

/// What diagnose adds to the shared `connection` object: the name the server
/// reported for itself, what became of the login, and the connection options
/// of the request.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnoseConnection {
    #[serde(skip_serializing_if = "Option::is_none")]
    server_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    authentication_outcome: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_name_in_certificate: Option<String>,
    /// The connection options below are left out at their defaults, so a
    /// request without them reports as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    application_intent: Option<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    multi_subnet_failover: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    packet_size: Option<u16>,
    #[serde(skip_serializing_if = "is_false")]
    dedicated_admin_connection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    workstation_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_spn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attach_db_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_certificate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failover_partner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ip_address_preference: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transparent_network_ip_resolution: Option<&'static str>,
}

/// One `output` element, tagged with its `type`.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum OutputView<'a> {
    Check(Box<CheckView>),
    Error(ErrorView<'a>),
    Finding(FindingView),
    Limitation(LimitationView),
    Observation(ObservationView<'a>),
}

#[derive(Serialize)]
struct LimitationView {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SourcesView {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    authentication: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypt: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust_server_certificate: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_name_in_certificate: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    login_timeout: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    application_intent: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multi_subnet_failover: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    packet_size: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dedicated_admin_connection: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workstation_name: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_spn: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attach_db_file: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_certificate: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failover_partner: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ip_address_preference: Option<SettingSourceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transparent_network_ip_resolution: Option<SettingSourceView>,
}

impl SourcesView {
    fn new(sources: &SettingSources) -> Self {
        let view = |origin: &Option<SettingOrigin>| origin.as_ref().map(SettingSourceView::new);
        Self {
            server: sources.server.as_ref().map(SettingSourceView::new),
            database: sources.database.as_ref().map(SettingSourceView::new),
            user: sources.user.as_ref().map(SettingSourceView::new),
            authentication: sources.authentication.as_ref().map(SettingSourceView::new),
            encrypt: sources.encrypt.as_ref().map(SettingSourceView::new),
            trust_server_certificate: sources
                .trust_server_certificate
                .as_ref()
                .map(SettingSourceView::new),
            host_name_in_certificate: sources
                .host_name_in_certificate
                .as_ref()
                .map(SettingSourceView::new),
            login_timeout: sources.login_timeout.as_ref().map(SettingSourceView::new),
            application_intent: view(&sources.application_intent),
            multi_subnet_failover: view(&sources.multi_subnet_failover),
            packet_size: view(&sources.packet_size),
            dedicated_admin_connection: view(&sources.dedicated_admin),
            workstation_name: view(&sources.workstation_name),
            server_spn: view(&sources.server_spn),
            attach_db_file: view(&sources.attach_db_file),
            server_certificate: view(&sources.server_certificate),
            failover_partner: view(&sources.failover_partner),
            ip_address_preference: view(&sources.ip_address_preference),
            transparent_network_ip_resolution: view(&sources.transparent_network_ip_resolution),
        }
    }

    fn non_empty(self) -> Option<Self> {
        (!self.is_empty()).then_some(self)
    }

    fn is_empty(&self) -> bool {
        self.server.is_none()
            && self.database.is_none()
            && self.user.is_none()
            && self.authentication.is_none()
            && self.encrypt.is_none()
            && self.trust_server_certificate.is_none()
            && self.host_name_in_certificate.is_none()
            && self.login_timeout.is_none()
            && self.application_intent.is_none()
            && self.multi_subnet_failover.is_none()
            && self.packet_size.is_none()
            && self.dedicated_admin_connection.is_none()
            && self.workstation_name.is_none()
            && self.server_spn.is_none()
            && self.attach_db_file.is_none()
            && self.server_certificate.is_none()
            && self.failover_partner.is_none()
            && self.ip_address_preference.is_none()
            && self.transparent_network_ip_resolution.is_none()
    }
}

#[derive(Serialize)]
struct SettingSourceView {
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl SettingSourceView {
    fn new(origin: &SettingOrigin) -> Self {
        Self {
            source: origin.source.name(),
            name: origin.name.clone(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientView {
    os: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_version: Option<String>,
}

#[derive(Serialize)]
struct ExitCategoryView {
    name: &'static str,
    meaning: String,
}

#[derive(Serialize)]
struct FindingView {
    certainty: &'static str,
    check: &'static str,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ObservationView<'a> {
    id: &'static str,
    status: &'static str,
    check: &'static str,
    text: String,
    evidence: std::collections::BTreeMap<&'static str, String>,
    specialist_domain: DomainView<'a>,
    handoff: String,
}

#[derive(Serialize)]
struct DomainView<'a> {
    primary: &'static str,
    candidates: &'a [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorView<'a> {
    source: &'static str,
    /// The check the error arose in; none for an error before any check ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_error: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_error: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
    /// The ODBC SQLSTATE, for a record of sqlcmd's own driver connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_state: Option<&'a str>,
    /// The stable class of the error: `connection`, `authentication`, `query`,
    /// `cancellation`, `timeout` or `unsupportedOperation`.
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'static str>,
    /// The words of the error, as the query output's `error` elements have
    /// them.
    text: String,
    /// The line sqlcmd printed for the event, as sqlcmd's own connection
    /// prints it, when it printed one and it differs from `text`; none for an
    /// error that sqlcmd did not print.
    #[serde(skip_serializing_if = "Option::is_none")]
    printed_text: Option<String>,
    /// From a transport the client then moved past; a normal run does not
    /// print it.
    #[serde(skip_serializing_if = "is_false")]
    superseded: bool,
    #[serde(skip_serializing_if = "is_false")]
    from_message_text: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl<'a> ErrorView<'a> {
    /// `login_accepted`: SQL Server accepted the login and could not open the
    /// database, so a refusal that comes with that error is not about the
    /// credentials.
    fn new(
        report: &'a Report,
        error: &'a super::ErrorRecord,
        login_accepted: bool,
        r: &mut Redactor,
        locale: &str,
    ) -> Self {
        let message = render(&error.message, locale, r);
        // The words of the error, as the user would read them (`text`); and
        // the line sqlcmd printed for it, when it printed one: a driver record
        // of sqlcmd's own connection, or sqlcmd's complaint about the
        // invocation, whose `Sqlcmd: Error:` label is not part of `text`.
        let (text, printed_text) = if error.code.as_deref() == Some("invalidInvocation") {
            let clean = invocation_message(&message).to_string();
            let line = message.trim().to_string();
            (clean, Some(line))
        } else {
            (
                message.trim().to_string(),
                error
                    .printed
                    .as_deref()
                    .map(|line| r.text(&printed_line(line))),
            )
        };
        let authentication_failed = report.authentication == Some(super::AuthOutcome::Failed);
        let category = error_category(error, authentication_failed)
            .map(|category| {
                if login_accepted {
                    category.when_login_accepted()
                } else {
                    category
                }
            })
            .map(ErrorCategory::name);
        Self {
            source: error.source,
            // No check, when the run ended before it ran one.
            check: report
                .checks
                .iter()
                .any(|check| check.id == error.check)
                .then(|| error.check.name()),
            number: error.number,
            native_error: error.native_error,
            state: error.state,
            class: error.class,
            os_error: error.os_error,
            code: error.code.as_deref(),
            sql_state: error.sql_state.as_deref(),
            category,
            printed_text: printed_text.filter(|printed| *printed != text),
            text,
            superseded: error.superseded,
            from_message_text: error.from_message_text,
        }
    }
}

impl FindingView {
    fn new(finding: &Finding, r: &mut Redactor, locale: &str) -> Self {
        Self {
            certainty: finding.certainty.name(),
            check: finding.check.name(),
            text: render(&finding.text, locale, r),
        }
    }
}

impl<'a> ObservationView<'a> {
    fn new(observation: &'a super::OutOfScopeObservation, r: &mut Redactor, locale: &str) -> Self {
        Self {
            id: observation.id,
            status: "outOfScope",
            check: observation.check.name(),
            text: render(&observation.summary, locale, r),
            evidence: observation
                .evidence
                .iter()
                .map(|field| (field.key, field.value.clone()))
                .collect(),
            specialist_domain: DomainView {
                primary: observation.specialist_domain.primary,
                candidates: &observation.specialist_domain.candidates,
                note: Some(tr(locale, "diagnose.specialist.note", &[])),
            },
            handoff: render(&observation.handoff, locale, r),
        }
    }
}

/// One check. Its own fields (`protocol`, `host`, `port`, `addresses`, ...)
/// vary by check, so the entry is written by hand, in this order: the check,
/// its depth and status, its duration, why it was skipped, its fields, where
/// its settings came from (connection input), then its connection attempts and
/// handshake phases.
struct CheckView {
    check: &'static str,
    depth: &'static str,
    status: &'static str,
    duration_ms: Option<u64>,
    deadline_ms: Option<u64>,
    skip: Option<SkipView>,
    fields: Vec<(&'static str, FieldValue)>,
    sources: Option<SourcesView>,
    attempts: Vec<AttemptView>,
    phases: Vec<PhaseView>,
}

enum SkipView {
    BlockedBy(&'static str),
    /// Skipped for want of a port only the user can give: blocked by the
    /// check that asks for it.
    PortRequired {
        blocked_by: &'static str,
        detail: String,
    },
    Other {
        reason: &'static str,
        detail: String,
    },
}

/// A check's field: a list for `addresses`, `spnAccounts` and
/// `spnAccountEncryptionTypes`, a number for `port`,
/// `engineEdition`, `clockOffsetMs`, `retries`, `osError` and
/// `serviceTicketKeyVersion` when the value is one, a boolean for
/// `loginCompleted`, `negotiationComplete` and `retriedWithoutSpn`,
/// otherwise text.
#[derive(Serialize)]
#[serde(untagged)]
enum FieldValue {
    List(Vec<String>),
    Number(i64),
    Flag(bool),
    Text(String),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AttemptView {
    address: String,
    port: u16,
    result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_error: Option<i32>,
    duration_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PhaseView {
    phase: &'static str,
    status: &'static str,
    duration_ms: u64,
}

impl CheckView {
    fn new(check: &Check, sources: &SettingSources, r: &mut Redactor, locale: &str) -> Self {
        // A key can repeat (one `addresses` field per address); its values
        // are gathered under the first occurrence.
        let mut fields: Vec<(&'static str, FieldValue)> = Vec::new();
        for field in &check.fields {
            // Row-only: the text report's phrase, not part of the contract.
            if field.key == super::TLS_ROW_REASON {
                continue;
            }
            if fields.iter().any(|(key, _)| *key == field.key) {
                continue;
            }
            let values: Vec<String> = check
                .fields
                .iter()
                .filter(|f| f.key == field.key)
                .map(|f| match f.category {
                    Some(category) => r.name(category, &f.value),
                    None => f.value.clone(),
                })
                .collect();
            let value = if matches!(
                field.key,
                "addresses" | "spnAccounts" | "spnAccountEncryptionTypes"
            ) {
                FieldValue::List(values)
            } else if let (true, Ok(flag)) = (
                matches!(
                    field.key,
                    "loginCompleted"
                        | "negotiationComplete"
                        | "retriedWithoutSpn"
                        | "certificateNameMatches"
                        | "certificateChainValidated"
                        | "certificateNameValidated"
                        | "certificatePinned"
                ),
                values[0].parse::<bool>(),
            ) {
                FieldValue::Flag(flag)
            } else if let (true, Ok(number)) = (
                matches!(
                    field.key,
                    "port"
                        | "engineEdition"
                        | "clockOffsetMs"
                        | "retries"
                        | "osError"
                        | "certificateExpiresInDays"
                        | "serviceTicketKeyVersion"
                ),
                values[0].parse::<i64>(),
            ) {
                FieldValue::Number(number)
            } else {
                FieldValue::Text(values[0].clone())
            };
            fields.push((field.key, value));
        }
        Self {
            check: check.id.name(),
            depth: check.id.depth().name(),
            status: check.coverage.name(),
            duration_ms: check.duration_ms,
            deadline_ms: check.deadline_ms,
            skip: check.skip.as_ref().map(|skip| match skip {
                Skip::BlockedBy(by) => SkipView::BlockedBy(by.name()),
                Skip::PortRequired => SkipView::PortRequired {
                    blocked_by: super::CheckId::InstanceResolution.name(),
                    detail: skip_text(&Skip::PortRequired, locale),
                },
                skip => SkipView::Other {
                    reason: skip_reason(skip),
                    detail: skip_text(skip, locale),
                },
            }),
            fields,
            sources: (check.id == super::CheckId::ConnectionInput)
                .then(|| SourcesView::new(sources))
                .and_then(SourcesView::non_empty),
            attempts: check
                .attempts
                .iter()
                .map(|attempt| AttemptView {
                    address: r.name(Category::Address, &attempt.address.to_string()),
                    port: attempt.port,
                    result: attempt.result.name(),
                    os_error: attempt.os_error,
                    duration_ms: attempt.duration_ms,
                })
                .collect(),
            phases: check
                .subphases
                .iter()
                .map(|phase| PhaseView {
                    phase: phase.stage.name(),
                    status: phase_status(phase, check.field("failedPhase")),
                    duration_ms: phase.duration_ms,
                })
                .collect(),
        }
    }
}

impl Serialize for CheckView {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("check", self.check)?;
        map.serialize_entry("depth", self.depth)?;
        map.serialize_entry("status", self.status)?;
        if let Some(ms) = self.duration_ms {
            map.serialize_entry("durationMs", &ms)?;
        }
        if let Some(ms) = self.deadline_ms {
            map.serialize_entry("deadlineMs", &ms)?;
        }
        match &self.skip {
            Some(SkipView::BlockedBy(by)) => {
                map.serialize_entry("reason", "blockedByPrerequisite")?;
                map.serialize_entry("blockedBy", by)?;
            }
            Some(SkipView::PortRequired { blocked_by, detail }) => {
                map.serialize_entry("reason", skip_reason(&Skip::PortRequired))?;
                map.serialize_entry("blockedBy", blocked_by)?;
                map.serialize_entry("detail", detail)?;
            }
            Some(SkipView::Other { reason, detail }) => {
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("detail", detail)?;
            }
            None => {}
        }
        for (key, value) in &self.fields {
            map.serialize_entry(key, value)?;
        }
        if let Some(sources) = &self.sources {
            map.serialize_entry("sources", sources)?;
        }
        if !self.attempts.is_empty() {
            map.serialize_entry("attempts", &self.attempts)?;
        }
        if !self.phases.is_empty() {
            map.serialize_entry("phases", &self.phases)?;
        }
        map.end()
    }
}

/// The `output` elements of one `type` in a report document, in order, as a
/// JSON array: what the tests read in place of the lists a report once had.
#[cfg(test)]
pub(crate) fn elements(document: &serde_json::Value, kind: &str) -> serde_json::Value {
    serde_json::Value::Array(
        document["output"]
            .as_array()
            .map(|output| {
                output
                    .iter()
                    .filter(|element| element["type"] == kind)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::stages::Stage;
    use super::super::target::{Protocol, Target};
    use super::super::{
        AuthOutcome, Certainty, CheckId, DiagnosticOutcome, Domain, ErrorRecord, ExecutionStatus,
        Field, Finding, ServerInfo, TcpAttempt, TcpResult,
    };
    use super::*;
    use std::time::Instant;

    fn check(id: CheckId, coverage: Coverage, ms: u64, fields: Vec<Field>) -> Check {
        Check {
            id,
            coverage,
            duration_ms: Some(ms),
            deadline_ms: None,
            fields,
            attempts: Vec::new(),
            subphases: Vec::new(),
            skip: None,
            domain: None,
        }
    }

    fn phase(stage: Stage, ms: u64) -> Step {
        let now = Instant::now();
        Step {
            stage,
            ok: Some(true),
            duration_ms: ms,
            details: Vec::new(),
            started: now,
            ended: now,
        }
    }

    /// With no phase timings, a detail starts with its first item as the
    /// locale renders it, not with a separator stripped in English: each item
    /// is a message of its own, joined with the locale's separator.
    #[test]
    fn a_detail_without_phase_timings_starts_with_its_first_item() {
        let attempt = check(
            CheckId::ConnectionAttempt,
            Coverage::Inconclusive,
            1,
            vec![
                Field::plain("transport", "namedPipe"),
                Field::plain("kerberosTicketCache", "notApplicable"),
            ],
        );
        let skewed = check(
            CheckId::SessionValidation,
            Coverage::Passed,
            1,
            vec![Field::plain("clockOffsetMs", "400000")],
        );
        for locale in ["en-US", "qps-ploc"] {
            let separator = tr(locale, "diagnose.list.semicolon_separator", &[]);
            let mut r = Redactor::new(false);
            assert_eq!(
                check_text(&attempt, None, &mut r, locale),
                [
                    tr(
                        locale,
                        "diagnose.detail.transport",
                        &[("transport", &"namedPipe")]
                    ),
                    tr(
                        locale,
                        "diagnose.detail.ticket_cache",
                        &[("state", &"notApplicable")]
                    ),
                ]
                .join(&separator),
                "{locale}"
            );
            assert_eq!(
                check_text(&skewed, None, &mut r, locale),
                tr(
                    locale,
                    "diagnose.detail.clock_offset",
                    &[("offset", &"400000")]
                ),
                "{locale}"
            );
        }
        let mut r = Redactor::new(false);
        assert_eq!(
            check_text(&attempt, None, &mut r, "en-US"),
            "over namedPipe; ticket cache notApplicable"
        );
    }
    #[test]
    fn transport_recurrence_is_separate_from_required_checks_and_outcomes() {
        let mut report = passing_report();
        report.checks.push(check(
            CheckId::SessionValidation,
            Coverage::Inconclusive,
            2,
            vec![
                Field::plain("loginCompleted", "true"),
                Field::plain("lastSuccessfulOperation", "login"),
                Field::plain("transportLoss", "connectionReset"),
                Field::plain("retries", "0"),
                Field::plain("osError", "10054"),
            ],
        ));
        let outcome = report.outcome;
        let category = report.exit_category();
        let observations = report.out_of_scope_observations();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].check, CheckId::SessionValidation);
        let document: serde_json::Value =
            serde_json::from_str(&json_in(&report, "en-US").unwrap()).unwrap();
        let observation = &elements(&document, "observation")[0];
        assert_eq!(observation["status"], "outOfScope");
        assert_eq!(observation["evidence"]["osError"], "10054");
        assert_eq!(observation["specialistDomain"]["primary"], "undetermined");
        assert!(
            observation["handoff"]
                .as_str()
                .unwrap()
                .contains("both sides")
        );
        assert!(elements(&document, "check").as_array().unwrap().iter().any(
            |entry| entry["check"] == "sessionValidation" && entry["status"] == "inconclusive"
        ));
        // Observations come last, after the limitations: they are not
        // findings, and do not move the outcome.
        let kinds: Vec<&str> = document["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|element| element["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds.last(), Some(&"observation"));
        assert_eq!(kinds[kinds.len() - 2], "limitation");
        assert_eq!(document["diagnosticOutcome"], outcome.name());
        let text = text_in(&report, "en-US");
        assert!(text.contains("Out-of-scope observations"));
        assert!(text.contains("does not establish whether the loss recurs"));
        assert_eq!(report.outcome, outcome);
        assert_eq!(report.exit_category(), category);
        report.checks.pop();
        assert!(report.out_of_scope_observations().is_empty());
        let without: serde_json::Value =
            serde_json::from_str(&json_in(&report, "en-US").unwrap()).unwrap();
        assert!(
            elements(&without, "observation")
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_json_report_omits_what_the_specification_does_not_ask_for() {
        let value: serde_json::Value =
            serde_json::from_str(&json_in(&passing_report(), "en-US").unwrap()).unwrap();
        assert!(value.get("coverageMatrixVersion").is_none());
        assert!(value["client"].get("connectionClient").is_none());
        // The lists of the earlier shape are gone: everything is in `output`.
        for key in [
            "checks",
            "errors",
            "findings",
            "limitations",
            "outOfScopeObservations",
            "target",
            "login",
        ] {
            assert!(value.get(key).is_none(), "{key} in {value:#}");
        }
    }

    #[test]
    fn the_client_line_names_the_sqlcmd_version_when_known() {
        let mut report = passing_report();
        assert!(!text_in(&report, "en-US").contains("; sqlcmd "));
        report.sqlcmd_version = Some("18.7.0002.1".to_string());
        let text = text_in(&report, "en-US");
        let client = text.lines().find(|l| l.starts_with("Client:")).unwrap();
        assert!(client.ends_with("; sqlcmd 18.7.0002.1"), "{client}");
        // The text names no driver, and no JSON field carries its name.
        assert!(
            !client.contains("driver") && !client.contains("ODBC"),
            "{client}"
        );
        let value: serde_json::Value =
            serde_json::from_str(&json_in(&report, "en-US").unwrap()).unwrap();
        assert!(
            elements(&value, "check")
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c.get("driver").is_none()),
            "{value:#}"
        );
        // The JSON takes the same version from the report, and names the
        // platform as the query output does.
        let value: serde_json::Value =
            serde_json::from_str(&json_in(&report, "en-US").unwrap()).unwrap();
        assert_eq!(
            value["sqlcmd"],
            serde_json::json!({ "version": "18.7.0002.1", "platform": crate::formatter::contract::PLATFORM })
        );
    }

    /// Whether trust was checked is part of the connection attempt's text, as
    /// of its JSON: `-C` accepts a certificate without validating it.
    #[test]
    fn the_text_states_whether_the_certificate_was_validated_and_pinned() {
        let attempt = |chain: &str, name: &str, pinned: &str| {
            let mut r = Redactor::new(false);
            let check = check(
                CheckId::ConnectionAttempt,
                Coverage::Passed,
                1,
                vec![
                    Field::plain("certificateValidity", "valid"),
                    Field::plain("certificateNotAfter", "2056-11-25T21:33:51.000Z"),
                    Field::plain("certificateExpiresInDays", "10"),
                    Field::plain("certificateChainValidated", chain),
                    Field::plain("certificateNameValidated", name),
                    Field::plain("certificatePinned", pinned),
                ],
            );
            check_text(&check, None, &mut r, "en-US")
        };
        let trusted_without_checking = attempt("false", "false", "false");
        assert!(trusted_without_checking.contains("certificate chain not validated"));
        assert!(trusted_without_checking.contains("certificate name not validated"));
        assert!(!trusted_without_checking.contains("pinned"));
        let validated = attempt("true", "true", "false");
        assert!(validated.contains("certificate chain validated"));
        assert!(validated.contains("certificate name validated"));
        assert!(attempt("false", "false", "true").contains("certificate pinned to a file"));
    }

    #[test]
    fn a_certificate_validity_has_one_name_in_the_field_and_the_text() {
        use crate::diagnostics::{CertificateValidity, date_of};
        assert_eq!(CertificateValidity::at(5, 1, 9), CertificateValidity::Valid);
        assert_eq!(
            CertificateValidity::at(0, 1, 9),
            CertificateValidity::NotYetValid
        );
        assert_eq!(
            CertificateValidity::at(10, 1, 9),
            CertificateValidity::Expired
        );
        assert_eq!(date_of("2056-11-25T21:33:51.000Z"), "2056-11-25");
        assert_eq!(date_of("short"), "short");
    }

    fn passing_report() -> Report {
        let mut request =
            crate::diagnostics::tests::request("tcp:db01,1433", Depth::SessionValidation);
        request.depth_selected = false;
        let mut tcp = check(
            CheckId::TcpConnect,
            Coverage::Passed,
            2,
            vec![Field::plain("port", "1433")],
        );
        tcp.attempts = vec![
            TcpAttempt {
                address: "10.0.0.1".parse().unwrap(),
                port: 1433,
                result: TcpResult::Connected,
                os_error: None,
                duration_ms: 1,
            },
            TcpAttempt {
                address: "::1".parse().unwrap(),
                port: 1433,
                result: TcpResult::Refused,
                os_error: Some(10061),
                duration_ms: 1,
            },
        ];
        let mut attempt = check(
            CheckId::ConnectionAttempt,
            Coverage::Passed,
            150,
            vec![Field::plain("encryption", "mandatory")],
        );
        attempt.subphases = vec![
            phase(Stage::Prelogin, 1),
            phase(Stage::Tls, 12),
            phase(Stage::Login, 130),
        ];
        Report {
            sqlcmd_version: None,
            request,
            start_unix_ms: 1_791_000_000_123,
            duration_ms: 170,
            target: Some(Target {
                protocol: Protocol::Tcp,
                host: "db01".to_string(),
                instance: None,
                port: Some(1433),
            }),
            checks: vec![
                check(
                    CheckId::ConnectionInput,
                    Coverage::Passed,
                    0,
                    vec![
                        Field::plain("protocol", "tcp"),
                        Field::identifier("host", "db01", Category::Host),
                        Field::plain("port", "1433"),
                    ],
                ),
                check(
                    CheckId::NameResolution,
                    Coverage::Passed,
                    9,
                    vec![
                        Field::identifier("host", "db01", Category::Host),
                        Field::plain("result", "resolved"),
                        Field::identifier("addresses", "10.0.0.1", Category::Address),
                        Field::identifier("addresses", "::1", Category::Address),
                    ],
                ),
                Check {
                    duration_ms: None,
                    ..Check::skipped(
                        CheckId::InstanceResolution,
                        Skip::not_applicable(
                            "diagnose.skip.not_named_instance",
                            "not a named instance",
                            vec![],
                        ),
                    )
                },
                tcp,
                attempt,
                check(
                    CheckId::SessionValidation,
                    Coverage::Passed,
                    3,
                    vec![
                        Field::plain("engineEdition", "3"),
                        Field::plain("targetType", "sqlServer"),
                    ],
                ),
            ],
            findings: Vec::new(),
            errors: Vec::new(),
            authentication: Some(AuthOutcome::Succeeded),
            server: Some(ServerInfo {
                name: Some("DB01".to_string()),
                version: Some("17.0.4085".to_string()),
                database: "master".to_string(),
                encrypted: Some(true),
                engine_edition: Some(3),
                connect_ms: Some(140),
            }),
            domain: None,
            tracing_guide: None,
            execution_status: ExecutionStatus::Completed,
            outcome: DiagnosticOutcome::Passed,
            limitations: vec!["A limitation.".to_string().into()],
        }
    }

    fn failing_report() -> Report {
        let mut report = passing_report();
        report.checks.truncate(4);
        report.checks[3].coverage = Coverage::Diagnosed;
        report.checks[3].attempts[0].result = TcpResult::Refused;
        report.checks[3].attempts[0].os_error = Some(10061);
        report.checks.push(Check::skipped(
            CheckId::ConnectionAttempt,
            Skip::BlockedBy(CheckId::TcpConnect),
        ));
        report.authentication = None;
        report.server = None;
        report.outcome = DiagnosticOutcome::IssueDetected;
        report.domain = Some(Domain {
            primary: "undetermined",
            candidates: vec!["connectivity.network", "target.sqlServer"],
            diagnosed: false,
        });
        report.findings = vec![Finding {
            certainty: Certainty::Confirmed,
            check: CheckId::TcpConnect,
            text: LocalizedText::new(
                "diagnose.finding.no_address_accepted_tcp",
                "No address accepted a TCP connection on port 1433: 10.0.0.1 refused, ::1 refused.",
                vec![
                    ("port", "1433".to_string()),
                    ("summary", "10.0.0.1 refused, ::1 refused".to_string()),
                ],
            ),
            quotes_message: false,
        }];
        let mut error = ErrorRecord::new(
            "os",
            CheckId::TcpConnect,
            "10.0.0.1:1433: connection refused by db01",
        );
        error.os_error = Some(10061);
        error.code = Some("refused".to_string());
        report.errors = vec![error];
        report
    }

    fn qps_passing_report() -> Report {
        let mut report = passing_report();
        // The protocol order's transport, so its catalog-routed suffix renders.
        if let Some(attempt) = report
            .checks
            .iter_mut()
            .find(|c| c.id == CheckId::ConnectionAttempt)
        {
            attempt.fields.push(Field::plain("transport", "namedPipe"));
            attempt.fields.push(Field::identifier(
                "pipe",
                r"\\db01\pipe\sql\query",
                Category::Pipe,
            ));
        }
        report.limitations = vec![LocalizedText::new(
            "diagnose.limitation.mssql_tds",
            "This connection attempt is diagnose's own, made separately from the connection sqlcmd makes for a query. It reports its pre-login, TLS and login phases, but TLS and login behavior can differ from a query run.",
            vec![],
        )];
        report
    }

    fn qps_failing_report() -> Report {
        let mut report = failing_report();
        report.limitations = Vec::new();
        let mut session = Check::new(CheckId::SessionValidation, Coverage::Inconclusive);
        session.fields = vec![
            Field::plain("loginCompleted", "true"),
            Field::plain("lastSuccessfulOperation", "login"),
            Field::plain("retries", "0"),
            Field::plain("transportLoss", "reset"),
            Field::plain("osError", "10054"),
        ];
        report.checks.push(session);
        report
    }

    fn assert_pseudo_localized(rendered: &str) {
        for plain in [
            "Diagnostic output may contain",
            "sqlcmd diagnose",
            "Depth:",
            "Database and user names",
            "Check",
            "Result",
            "Details",
            "Connection input",
            "Name resolution",
            "not a named instance",
            "Outcome:",
            "Execution:",
            "Login:",
            "Server:",
            "Findings:",
            "Specialist area:",
            "specialistDomain:",
            "lastSuccessfulOperation:",
            "Errors:",
            "Review error messages",
            "Limitations:",
            "The connection attempt",
            "No address accepted",
            "; over ",
        ] {
            assert!(!rendered.contains(plain), "{plain} survived in {rendered}");
        }
    }

    #[test]
    fn display_width_counts_cjk_and_combining_marks_for_padding() {
        assert_eq!(display_width("检查"), 4);
        assert_eq!(display_width("e\u{0301}"), 1);
        assert_eq!(display_width("ש\u{05B0}"), 1);
        assert_eq!(display_width("ن\u{064E}"), 1);
        assert_eq!(display_width("\u{303F}"), 1);
        // Thai vowel/tone marks and more Arabic marks are zero width; Hebrew
        // sof pasuq (U+05C3) is punctuation and takes a column.
        assert_eq!(display_width("ก\u{0E31}"), 1);
        assert_eq!(display_width("ก\u{0E48}"), 1);
        assert_eq!(display_width("ب\u{0610}"), 1);
        assert_eq!(display_width("\u{05C3}"), 1);
        assert_eq!(pad_right("检查", 6), "检查  ");
        assert_eq!(display_width(&pad_right("检查", 6)), 6);
        let line = format!("{}|{}|", pad_right("检查", 6), pad_right("Result", 6));
        assert_eq!(line, "检查  |Result|");
    }

    /// The summary labels are translated apart from their values and padded
    /// in code to the widest of them, so the values line up in any locale;
    /// in en-US the lines are unchanged.
    #[test]
    fn summary_labels_are_padded_to_the_widest_label() {
        assert_eq!(summary_label_width("en-US"), "Execution:".len());
        let english = text_in(&passing_report(), "en-US");
        for line in [
            "Outcome:   passed (exit code 0",
            "Execution: completed in 170 ms; deepest phase evaluated",
            "Login:     SqlPassword: succeeded",
            "Server:    sqlServer",
        ] {
            assert!(english.contains(line), "{line} in {english}");
        }

        // Long and short labels, and double-width ones: every value starts
        // one column after the widest label.
        for labels in [
            [
                "Ergebnis:",
                "Ausführung der Prüfung:",
                "Anmeldung:",
                "Server:",
            ],
            ["結果:", "実行:", "ログイン:", "サーバー:"],
        ] {
            let width = widest(labels.iter().map(|label| label.to_string()));
            for label in labels {
                let line = format!("{} value", pad_right(label, width));
                let value_at = display_width(&line[..line.find("value").unwrap()]);
                assert_eq!(value_at, width + 1, "{line}");
            }
        }

        // Rendered: the four values start at one column in the pseudo-locale,
        // whose labels have other widths than the English ones.
        let pseudo = text_in(&passing_report(), "qps-ploc");
        let columns: Vec<usize> = pseudo
            .lines()
            .filter(|line| {
                ["Öûtçömë:", "Ëxëçûtïöñ:", "Lögïñ:", "Šërvër:"]
                    .iter()
                    .any(|label| line.starts_with(&format!("[!!! {label}")))
            })
            .map(|line| {
                let label_end = line.find(" !!!]").unwrap() + " !!!]".len();
                let value_at =
                    label_end + line[label_end..].len() - line[label_end..].trim_start().len();
                display_width(&line[..value_at])
            })
            .collect();
        assert_eq!(columns.len(), 4, "{pseudo}");
        assert!(
            columns.iter().all(|c| *c == columns[0]),
            "{columns:?}\n{pseudo}"
        );
    }

    #[test]
    fn text_lists_every_check_and_the_outcome() {
        let report = passing_report();
        let full = text(&report);
        // The client line names this machine's operating system.
        let client = full
            .lines()
            .find(|line| line.starts_with("Client: "))
            .unwrap_or_default();
        assert!(!client.contains("time limit"), "{full}");
        let text = full.replacen(&format!("{client}\n"), "", 1);
        let expected = "\
Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.

sqlcmd diagnose: tcp:db01,1433
Depth: Session validation (default); SqlPassword login user-1; encrypt mandatory; server certificate trusted (-C)
Database and user names are shown as labels (database-1, user-1); --local-detail shows them.

  Check                 Result            Time  Details
  Connection input      PASSED           <1 ms  tcp, host db01, port 1433
  Name resolution       PASSED            9 ms  db01: 10.0.0.1, ::1
  Instance resolution   N/A                     not a named instance
  TCP connect           PASSED            2 ms  port 1433: 10.0.0.1 connected, ::1 refused (10061)
  Connection attempt    PASSED          150 ms  pre-login 1 ms, TLS 12 ms, login 130 ms; encryption mandatory
  Session validation    PASSED            3 ms  sqlServer (engine edition 3)

Outcome:   passed (exit code 0: every check at the requested depth passed)
Execution: completed in 170 ms; deepest phase evaluated: Session validation
Login:     SqlPassword: succeeded
Server:    sqlServer 17.0.4085 (DB01), database database-1, encrypted

Limitations:
  - A limitation.
";
        assert_eq!(text, expected);
        let server = full
            .lines()
            .find(|line| line.starts_with("Server:"))
            .unwrap();
        assert!(!server.contains("packet size"), "{server}");
    }

    /// With only superseded errors, nothing follows the findings to carry the
    /// review note, so the findings carry it.
    #[test]
    fn findings_keep_their_review_note_when_every_error_is_superseded() {
        let mut report = passing_report();
        report.findings.push(Finding {
            certainty: Certainty::Informational,
            check: CheckId::ConnectionAttempt,
            text: "Shared memory to this computer did not open (gone).".into(),
            quotes_message: true,
        });
        let mut moved_past =
            super::super::ErrorRecord::new("os", CheckId::ConnectionAttempt, "gone");
        moved_past.superseded = true;
        report.errors = vec![moved_past];
        let rendered = text(&report);
        assert!(!rendered.contains("Errors:"), "{rendered}");
        assert!(
            rendered.contains("Review findings before sharing"),
            "{rendered}"
        );
        // The JSON keeps the superseded errors and shows their text, so it
        // carries the errors' note, which the text does not print.
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(
            value["reviewBeforeSharing"],
            serde_json::json!([ERRORS_NOTE])
        );
    }

    /// The JSON's errors note covers every error it keeps, superseded or a
    /// driver record sqlcmd does not print, whose text it shows; the text
    /// prints its notes by what it prints. With no error at all the JSON
    /// has the findings' note when a finding quotes a message, else none.
    #[test]
    fn the_json_review_notes_cover_every_error_it_keeps() {
        let quoting = || Finding {
            certainty: Certainty::Informational,
            check: CheckId::ConnectionAttempt,
            text: "The driver said: gone.".into(),
            quotes_message: true,
        };
        let notes = |report: &Report| -> Vec<String> {
            let value: serde_json::Value = serde_json::from_str(&json(report).unwrap()).unwrap();
            serde_json::from_value(value["reviewBeforeSharing"].clone()).unwrap()
        };
        let printed_in_text = |report: &Report| {
            let rendered = text(report);
            (
                rendered
                    .matches("Review error messages before sharing")
                    .count(),
                rendered.matches("Review findings before sharing").count(),
            )
        };

        // (a) A printed error and a quoting finding: the errors' note only,
        // in the JSON and in the text.
        let mut report = passing_report();
        report.findings.push(quoting());
        report.errors = vec![super::super::ErrorRecord::new(
            "os",
            CheckId::ConnectionAttempt,
            "gone",
        )];
        assert_eq!(notes(&report), [ERRORS_NOTE]);
        assert_eq!(printed_in_text(&report), (1, 0));

        // (b) A driver record sqlcmd does not print, and a superseded error:
        // the text prints none, so its quoting finding carries the findings'
        // note; the JSON keeps and shows both errors.
        let driver = super::super::ErrorRecord::new("driver", CheckId::ConnectionAttempt, "x");
        assert!(driver.printed.is_none());
        let mut superseded = super::super::ErrorRecord::new("os", CheckId::TcpConnect, "gone");
        superseded.superseded = true;
        report.errors = vec![driver, superseded];
        assert_eq!(notes(&report), [ERRORS_NOTE]);
        assert_eq!(printed_in_text(&report), (0, 1));

        // (c) The same errors without a quoting finding.
        report.findings[0].quotes_message = false;
        assert_eq!(notes(&report), [ERRORS_NOTE]);
        assert_eq!(printed_in_text(&report), (0, 0));

        // (d) No error and a quoting finding: the findings' note.
        report.errors.clear();
        report.findings[0].quotes_message = true;
        assert_eq!(notes(&report), [FINDINGS_NOTE]);
        assert_eq!(printed_in_text(&report), (0, 1));

        // (e) No error and no quoting finding: none.
        report.findings[0].quotes_message = false;
        assert!(notes(&report).is_empty());
        assert_eq!(printed_in_text(&report), (0, 0));
    }

    /// Errors of a transport the client moved past are in the JSON report
    /// only: when they are all there is, the text has no error heading.
    #[test]
    fn text_has_no_error_heading_when_every_error_is_superseded() {
        let mut report = passing_report();
        let mut moved_past =
            super::super::ErrorRecord::new("os", CheckId::NameResolution, "No such host is known");
        moved_past.superseded = true;
        report.errors = vec![moved_past];
        let only_superseded = text(&report);
        assert!(!only_superseded.contains("Errors:"), "{only_superseded}");
        assert!(
            !only_superseded.contains("Review error messages before sharing"),
            "{only_superseded}"
        );
        let document = json(&report).unwrap();
        assert!(document.contains("No such host is known"), "{document}");

        let mut current =
            super::super::ErrorRecord::new("os", CheckId::TcpConnect, "it was not opened");
        current.code = Some("failed".to_string());
        report.errors.push(current.clone());
        report.errors.push(current);
        let with_current = text(&report);
        assert_eq!(with_current.matches("Errors:").count(), 1, "{with_current}");
        assert_eq!(
            with_current.matches("it was not opened").count(),
            1,
            "{with_current}"
        );
        assert!(
            !with_current.contains("No such host is known"),
            "{with_current}"
        );
    }

    #[test]
    fn text_explains_a_failure_and_shows_the_endpoint() {
        let text = text(&failing_report());
        assert!(
            text.contains(
                "  Connection attempt    SKIPPED                 blocked by TCP connect\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "Outcome:   issue detected (exit code 1: the diagnosis identified an issue)\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("; deepest phase evaluated: Network reachability\n"),
            "{text}"
        );
        assert!(text.contains("[confirmed] No address accepted a TCP connection on port 1433: 10.0.0.1 refused, ::1 refused."), "{text}");
        assert!(
            text.contains(
                "Specialist area: not determined (could be: network, SQL Server) - the area for a support handoff, not a confirmed cause.\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "  os [system error 10061; refused]: 10.0.0.1:1433: connection refused by db01\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("Review error messages before sharing"),
            "{text}"
        );
        assert!(text.contains("SqlPassword login user-1;"), "{text}");
        for secret in ["secret-password", " sa;", "'sa'"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    /// Every report begins with the warning, text and JSON, with or without
    /// local detail, valid or not.
    #[test]
    fn every_report_begins_with_the_sharing_warning() {
        let mut invalid = crate::diagnostics::tests::request("db01", Depth::SessionValidation);
        invalid.invalid = Some("-Q cannot be used".to_string());
        let invalid = crate::diagnostics::run(invalid);
        for mut report in [passing_report(), failing_report(), invalid] {
            for local_detail in [false, true] {
                report.request.local_detail = local_detail;
                let text = text(&report);
                assert!(
                    text.starts_with(&format!("{SHARING_WARNING}\n\nsqlcmd diagnose: ")),
                    "{text}"
                );
                let json = json(&report).unwrap();
                let value: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert_eq!(value["sharingWarning"], SHARING_WARNING, "{json}");
                assert_eq!(value["localDetail"], local_detail, "{json}");
                assert!(value.get("shareSafe").is_none(), "{json}");
                // Top level: after the header the query output shares, and
                // before the output.
                let at = |key: &str| json.find(&format!("\n  \"{key}\": ")).unwrap();
                assert!(at("exitCode") < at("sharingWarning"), "{json}");
                assert!(at("sharingWarning") < at("output"), "{json}");
                assert!(at("client") < at("localDetail"), "{json}");
                for rendered in [&text, &json] {
                    assert!(
                        !rendered.to_lowercase().contains("share-safe"),
                        "{rendered}"
                    );
                }
            }
        }
    }

    #[test]
    fn local_detail_shows_database_and_user_names() {
        let mut report = passing_report();
        report.request.database = Some("sales".to_string());
        if let Some(server) = &mut report.server {
            server.database = "sales".to_string();
        }
        let default = text(&report);
        assert!(
            default.contains("SqlPassword login user-1; encrypt mandatory; database database-1;"),
            "{default}"
        );
        assert!(
            default.contains("(DB01), database database-1, encrypted"),
            "{default}"
        );
        let json_default = json(&report).unwrap();
        assert!(
            json_default.contains("\"database\": \"database-1\""),
            "{json_default}"
        );
        assert!(
            json_default.contains("\"user\": \"user-1\""),
            "{json_default}"
        );
        for rendered in [&default, &json_default] {
            assert!(!rendered.contains("sales"), "{rendered}");
            // The endpoint is shown as it is.
            assert!(rendered.contains("10.0.0.1"), "{rendered}");
        }

        report.request.local_detail = true;
        let text = text(&report);
        assert!(
            text.contains("Local detail: database and user names are shown as they are.\n"),
            "{text}"
        );
        assert!(
            text.contains("SqlPassword login sa; encrypt mandatory; database sales;"),
            "{text}"
        );
        assert!(text.contains("(DB01), database sales, encrypted"), "{text}");
        let json = json(&report).unwrap();
        assert!(json.contains("\"localDetail\": true"), "{json}");
        assert!(json.contains("\"server\": \"tcp:db01,1433\""), "{json}");
        assert!(json.contains("\"database\": \"sales\""), "{json}");
        assert!(json.contains("\"user\": \"sa\""), "{json}");
        for rendered in [&text, &json] {
            assert!(!rendered.contains("secret-password"), "{rendered}");
        }
        // Error text still needs review with local detail.
        let value: serde_json::Value =
            serde_json::from_str(&super::json(&failing_report_with_local_detail()).unwrap())
                .unwrap();
        assert_eq!(
            value["reviewBeforeSharing"],
            serde_json::json!([ERRORS_NOTE])
        );
    }

    const ERRORS_NOTE: &str =
        "Review error messages before sharing: they may hold names sqlcmd cannot recognize.";
    const FINDINGS_NOTE: &str =
        "Review findings before sharing: they may hold names sqlcmd cannot recognize.";

    fn failing_report_with_local_detail() -> Report {
        let mut report = failing_report();
        report.request.local_detail = true;
        report
    }

    #[test]
    fn json_carries_the_specification_fields() {
        let json = json(&passing_report()).unwrap();
        for expected in [
            "\"contractVersion\": \"1.0\"",
            "\"command\": \"diagnose\"",
            "\"sharingWarning\": \"Diagnostic output may contain unobfuscated server names, host names, and IP addresses. Review the output before sharing it.\"",
            "\"localDetail\": false",
            "\"requestedDepth\": \"sessionValidation\"",
            "\"deepestPhaseEvaluated\": \"sessionValidation\"",
            "\"server\": \"tcp:db01,1433\"",
            "\"authentication\": \"SqlPassword\"",
            "\"encrypt\": true",
            "\"encryptMode\": \"mandatory\"",
            "\"trustServerCertificate\": true",
            "\"serverVersion\": \"17.0.4085\"",
            "\"connectMs\": 140",
            "\"serverName\": \"DB01\"",
            "\"user\": \"user-1\"",
            "\"authenticationOutcome\": \"succeeded\"",
            "\"executionStatus\": \"completed\"",
            "\"diagnosticOutcome\": \"passed\"",
            "\"exitCode\": 0",
            "{ \"type\": \"check\", \"check\": \"connectionInput\", \"depth\": \"connectionInput\", \"status\": \"passed\", \"durationMs\": 0, \"protocol\": \"tcp\", \"host\": \"db01\", \"port\": 1433 }",
            "\"addresses\": [\"10.0.0.1\", \"::1\"]",
            "{ \"type\": \"check\", \"check\": \"instanceResolution\", \"depth\": \"endpointResolution\", \"status\": \"notApplicable\", \"reason\": \"notApplicable\", \"detail\": \"not a named instance\" }",
            "{ \"address\": \"::1\", \"port\": 1433, \"result\": \"refused\", \"osError\": 10061, \"durationMs\": 1 }",
            "\"phases\": [{ \"phase\": \"prelogin\", \"status\": \"passed\", \"durationMs\": 1 }",
            "\"engineEdition\": 3",
            "\"targetType\": \"sqlServer\"",
            "{ \"type\": \"limitation\", \"text\": \"A limitation.\" }",
            "\"reviewBeforeSharing\": []",
        ] {
            assert!(json.contains(expected), "missing {expected} in {json}");
        }
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value["connection"].get("packetSize").is_none(), "{json}");
        assert_eq!(
            value["exitCategory"],
            serde_json::json!({
                "name": "passed",
                "meaning": "every check at the requested depth passed"
            })
        );
        // The header the query output has, in its order; diagnose's own
        // fields follow it, and everything the run produced is in `output`.
        let keys = [
            "contractVersion",
            "command",
            "sqlcmd",
            "connection",
            "startTime",
            "durationMs",
            "executionStatus",
            "diagnosticOutcome",
            "exitCode",
            "exitCategory",
            "sharingWarning",
            "output",
        ];
        let positions: Vec<usize> = keys
            .iter()
            .map(|key| json.find(&format!("\n  \"{key}\": ")).expect(key))
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{json}");
        assert!(value.get("server").is_none(), "{json}");
        assert_eq!(value["connection"]["targetType"], "sqlServer");
    }

    /// A check skipped for want of a named instance's port names instance
    /// resolution, which asks for it, as what blocked it.
    #[test]
    fn a_skip_for_an_explicit_port_names_instance_resolution() {
        let mut report = passing_report();
        report.checks.push(Check::skipped(
            CheckId::ConnectionAttempt,
            Skip::PortRequired,
        ));
        assert!(
            text(&report).contains(
                "  Connection attempt    SKIPPED                 blocked by Instance resolution: SQL Server Browser gave no usable port for the named instance; give an explicit host,port\n"
            ),
            "{}",
            text(&report)
        );
        let json = json(&report).unwrap();
        assert!(
            json.contains("{ \"type\": \"check\", \"check\": \"connectionAttempt\", \"depth\": \"connectionAttempt\", \"status\": \"skipped\", \"reason\": \"explicitPortRequired\", \"blockedBy\": \"instanceResolution\", \"detail\": \"blocked by Instance resolution: SQL Server Browser gave no usable port for the named instance; give an explicit host,port\" }"),
            "{json}"
        );
    }

    #[test]
    fn json_reports_a_skip_with_what_blocked_it() {
        let json = json(&failing_report()).unwrap();
        assert!(
            json.contains("{ \"type\": \"check\", \"check\": \"connectionAttempt\", \"depth\": \"connectionAttempt\", \"status\": \"skipped\", \"reason\": \"blockedByPrerequisite\", \"blockedBy\": \"tcpConnect\" }"),
            "{json}"
        );
        assert!(
            json.contains("\"diagnosticOutcome\": \"issueDetected\""),
            "{json}"
        );
        assert!(json.contains("{ \"type\": \"error\", \"source\": \"os\", \"check\": \"tcpConnect\", \"osError\": 10061, \"code\": \"refused\", \"category\": \"connection\", \"text\": \"10.0.0.1:1433: connection refused by db01\" }"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["specialistDomain"],
            serde_json::json!({
                "primary": "undetermined",
                "candidates": ["connectivity.network", "target.sqlServer"],
                "note": "the area for a support handoff, not a confirmed cause."
            })
        );
        // Its finding is sqlcmd's own sentence, with labels: only the errors.
        assert_eq!(
            value["reviewBeforeSharing"],
            serde_json::json!([ERRORS_NOTE])
        );
    }

    /// A session unencrypted after login is described by the mode pre-login
    /// negotiated: `-No` with no encryption is not called login-encrypted.
    #[test]
    fn an_unencrypted_session_says_what_was_negotiated() {
        let mut report = passing_report();
        report.server.as_mut().unwrap().encrypted = Some(false);
        for (negotiated, expected) in [
            (Some("off"), ", not encrypted"),
            (Some("loginOnly"), ", only the login encrypted"),
            (None, ", not encrypted after login"),
        ] {
            let attempt = report
                .checks
                .iter_mut()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            attempt.fields.retain(|f| f.key != "encryption");
            if let Some(mode) = negotiated {
                attempt.fields.push(Field::plain("encryption", mode));
            }
            let text = text(&report);
            let server = text.lines().find(|l| l.starts_with("Server:")).unwrap();
            assert!(server.ends_with(expected), "{negotiated:?}: {server}");
        }
    }

    /// Encryption that is not known (sqlcmd's own driver does not say) is not
    /// reported, in text or JSON.
    #[test]
    fn an_unknown_encryption_is_not_reported() {
        let mut report = passing_report();
        report.server.as_mut().unwrap().encrypted = None;
        let text = text(&report);
        let server = text.lines().find(|l| l.starts_with("Server:")).unwrap();
        assert!(server.ends_with("(DB01), database database-1"), "{server}");
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert!(value["connection"].get("encrypt").is_none(), "{value:#}");
    }

    /// sqlcmd's own connection failed and diagnose's own check ran for
    /// evidence: its phases read as an ordinary row's, with no wrapper,
    /// whatever its outcome; a connected one shows no login time (which stays
    /// in the JSON), and one without phases shows nothing.
    #[test]
    fn the_diagnostic_clients_times_read_as_an_ordinary_row_whatever_its_outcome() {
        for (outcome, phases, expected, absent) in [
            ("connected", true, "pre-login 1 ms, TLS 12 ms", "own check"),
            (
                "failed",
                true,
                "pre-login 1 ms, TLS 12 ms FAILED",
                "own check",
            ),
            ("failed", false, "", "own check"),
        ] {
            let mut report = passing_report();
            let attempt = report
                .checks
                .iter_mut()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            if !phases {
                attempt.subphases.clear();
            }
            if outcome == "failed" && phases {
                attempt.subphases.retain(|s| s.stage != Stage::Login);
                for step in &mut attempt.subphases {
                    if step.stage == Stage::Tls {
                        step.ok = Some(false);
                    }
                }
                attempt.fields.push(Field::plain("failedPhase", "tls"));
                attempt
                    .fields
                    .push(Field::plain("tlsFailure", "trustChain"));
            }
            attempt
                .fields
                .push(Field::plain("diagnosticClient", outcome));
            let rendered = text(&report);
            let line = rendered
                .lines()
                .find(|l| l.starts_with("  Connection attempt"))
                .unwrap();
            assert!(line.contains(expected), "{line}");
            assert!(!line.contains(absent), "{line}");
            if outcome == "failed" && phases {
                assert!(
                    line.contains("; TLS failure: untrusted certificate chain"),
                    "{line}"
                );
            }
            if !phases {
                // No wrapper and no bare "failed": the findings and the
                // Errors list tell the failure.
                assert!(
                    !line.contains("failed") && !line.contains("pre-login"),
                    "{line}"
                );
            }
            if outcome == "connected" {
                assert!(!line.contains("login 130"), "{line}");
                let value: serde_json::Value =
                    serde_json::from_str(&json(&report).unwrap()).unwrap();
                let checks = elements(&value, "check");
                let stages: Vec<&str> = checks
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["check"] == "connectionAttempt")
                    .unwrap()["phases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["phase"].as_str().unwrap())
                    .collect();
                assert_eq!(stages, ["prelogin", "tls", "login"], "{value:#}");
            }
        }
    }

    /// A finding that quotes an outside message is flagged even without
    /// errors (shared memory set aside before TCP connected), in text and
    /// JSON alike; one of sqlcmd's own sentences is not.
    #[test]
    fn a_finding_quoting_a_message_is_flagged_for_review_on_its_own() {
        let mut report = passing_report();
        report.findings = vec![Finding {
            certainty: Certainty::Informational,
            check: CheckId::ConnectionAttempt,
            text: LocalizedText::literal(
                "Shared memory to this computer did not open (pipe busy).",
            ),
            quotes_message: true,
        }];
        assert!(report.errors.is_empty());
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(
            value["reviewBeforeSharing"],
            serde_json::json!([FINDINGS_NOTE])
        );
        assert!(text(&report).contains("Review findings before sharing"));

        report.findings[0].quotes_message = false;
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(value["reviewBeforeSharing"], serde_json::json!([]));
        assert!(!text(&report).contains("Review findings"));

        report.request.local_detail = true;
        report.findings[0].quotes_message = true;
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(
            value["reviewBeforeSharing"],
            serde_json::json!([FINDINGS_NOTE]),
            "local detail does not make free text safe"
        );
        assert!(text(&report).contains("Review findings before sharing"));
    }

    #[test]
    fn a_diagnosed_specialist_area_is_not_called_unconfirmed() {
        let mut report = failing_report();
        report.domain = Some(Domain {
            primary: "security.authentication.sql",
            candidates: Vec::new(),
            diagnosed: true,
        });
        let text = text(&report);
        assert!(
            text.contains("\nSpecialist area: SQL authentication\n"),
            "{text}"
        );
        assert!(!text.contains("not a confirmed cause"), "{text}");
        let json = json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["specialistDomain"],
            serde_json::json!({ "primary": "security.authentication.sql", "candidates": [] })
        );
    }

    #[test]
    fn json_says_whether_the_depth_was_the_default() {
        let mut report = passing_report();
        for selected in [false, true] {
            report.request.depth_selected = selected;
            let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
            assert_eq!(value["requestedDepthIsDefault"], !selected);
            assert_eq!(text(&report).contains("(default)"), !selected);
        }
    }

    /// A login failure as `finish` leaves it: the record carries the text a
    /// normal sqlcmd run prints.
    fn login_failed_report() -> Report {
        let mut report = failing_report();
        let mut error = ErrorRecord::new(
            "sqlServer",
            CheckId::ConnectionAttempt,
            "Login failed for user 'sa'.",
        );
        error.number = Some(18456);
        error.text = Some(error.message.clone());
        report.errors = vec![error];
        report
    }

    #[test]
    fn an_error_with_driver_text_prints_as_a_normal_sqlcmd_run_does() {
        let shared = text(&login_failed_report());
        assert!(
            shared
                .contains("\n  Sqlcmd: Error: sqlcmd diagnose : Login failed for user 'user-1'.\n"),
            "{shared}"
        );
        assert!(!shared.contains("'sa'"), "{shared}");

        let mut report = login_failed_report();
        report.request.local_detail = true;
        let local = text(&report);
        assert!(
            local.contains("\n  Sqlcmd: Error: sqlcmd diagnose : Login failed for user 'sa'.\n"),
            "{local}"
        );

        let json = json(&login_failed_report()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            elements(&value, "error")[0]["text"],
            "Login failed for user 'user-1'."
        );
        // The message and what sqlcmd prints are one `text` when they agree.
        assert!(
            elements(&value, "error")[0].get("message").is_none()
                && elements(&value, "error")[0].get("printedText").is_none(),
            "{value}"
        );
        // The login failure is classified: by its number and SQLSTATE here.
        assert_eq!(elements(&value, "error")[0]["category"], "authentication");
    }

    /// Every string anywhere in a JSON value.
    fn strings(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) => out.push(text.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
            serde_json::Value::Object(map) => map.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }

    /// An integrated login that SQL Server refused, as `finish` leaves it: the
    /// message names the login, which is not the request's `-U`.
    fn integrated_login_failed_report(login: &str) -> Report {
        let mut report = failing_report();
        report.request.authentication = crate::diagnostics::Authentication::Integrated;
        let mut error = ErrorRecord::new(
            "driver",
            CheckId::ConnectionAttempt,
            format!("Login failed for user '{login}'."),
        );
        error.number = Some(18456);
        error.sql_state = Some("28000".to_string());
        error.text = Some(error.message.clone());
        error.printed = Some(format!(
            "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login failed for user '{login}'."
        ));
        report.errors = vec![error];
        report.findings = vec![Finding {
            certainty: Certainty::Confirmed,
            check: CheckId::ConnectionAttempt,
            text: LocalizedText::literal(format!("The server refused {login}.")),
            quotes_message: true,
        }];
        report
    }

    #[test]
    fn the_login_a_failure_names_is_a_label_in_text_and_json() {
        let login = "CONTOSO\\alice";
        let report = integrated_login_failed_report(login);

        let text = text(&report);
        assert!(!text.contains(login), "{text}");
        assert!(text.contains("Login failed for user 'user-1'."), "{text}");
        assert!(text.contains("The server refused user-1."), "{text}");
        assert!(
            text.contains("Database and user names are shown as labels"),
            "{text}"
        );

        let document: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let mut all = Vec::new();
        strings(&document, &mut all);
        assert!(all.iter().all(|s| !s.contains(login)), "{all:#?}");
        assert!(
            all.iter().any(|s| s == "Login failed for user 'user-1'."),
            "{all:#?}"
        );
        assert!(
            all.iter().any(|s| s == "The server refused user-1."),
            "{all:#?}"
        );
    }

    #[test]
    fn the_login_a_localized_failure_names_is_labelled_by_its_error_number() {
        let mut report = integrated_login_failed_report("CONTOSO\\alice");
        let message =
            LocalizedText::literal("Fehler bei der Anmeldung für Benutzer 'CONTOSO\\alice'.");
        report.errors[0].message = message.clone();
        report.errors[0].text = Some(message);
        report.errors[0].printed = None;
        report.errors[0].source = "sqlServer";
        let text = text(&report);
        assert!(!text.contains("CONTOSO"), "{text}");
        assert!(text.contains("für Benutzer 'user-1'."), "{text}");
    }

    #[test]
    fn a_korean_login_failure_is_labelled_in_text_and_json() {
        let login = "CONTOSO\\alice";
        let message = format!("사용자 '{login}'에 대한 로그인이 실패했습니다.");
        let mut report = integrated_login_failed_report(login);
        report.errors[0].message = LocalizedText::literal(message.clone());
        report.errors[0].text = Some(report.errors[0].message.clone());
        report.errors[0].printed = Some(format!(
            "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : {message}"
        ));
        report.errors[0].source = "sqlServer";

        let text = text(&report);
        assert!(!text.contains(login), "{text}");
        assert!(text.contains("사용자 'user-1'에 대한 로그인이"), "{text}");

        let document: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let mut all = Vec::new();
        strings(&document, &mut all);
        assert!(all.iter().all(|s| !s.contains(login)), "{all:#?}");
        assert!(
            all.iter()
                .any(|s| s == "사용자 'user-1'에 대한 로그인이 실패했습니다."),
            "{all:#?}"
        );
    }

    #[test]
    fn local_detail_shows_the_login_a_failure_names() {
        let login = "CONTOSO\\alice";
        let mut report = integrated_login_failed_report(login);
        report.request.local_detail = true;

        let text = text(&report);
        assert!(
            text.contains(&format!("Login failed for user '{login}'.")),
            "{text}"
        );
        let document: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let mut all = Vec::new();
        strings(&document, &mut all);
        assert!(
            all.iter()
                .any(|s| s == &format!("Login failed for user '{login}'.")),
            "{all:#?}"
        );
    }

    /// A localized server's other login errors name the login too (a logon
    /// trigger that failed, 17892), and a login that the driver could not
    /// authenticate (FA004) quotes the user first, then the method.
    #[test]
    fn every_error_that_names_a_login_labels_it_whatever_the_language() {
        let login = "CONTOSO\\alice";
        for number in [17892, 18401, 18451, 18461, 18462, 18471] {
            let mut report = integrated_login_failed_report("CONTOSO\\bob");
            let message = LocalizedText::literal(format!("Anmeldung für '{login}' abgelehnt."));
            report.errors[0].number = Some(number);
            report.errors[0].sql_state = Some("42000".to_string());
            report.errors[0].message = message.clone();
            report.errors[0].text = Some(message);
            report.errors[0].printed = None;
            report.errors[0].source = "sqlServer";
            let text = text(&report);
            assert!(!text.contains(login), "{number}: {text}");
        }

        let mut report = integrated_login_failed_report("CONTOSO\\bob");
        let message = LocalizedText::literal(format!(
            "Failed to authenticate the user '{login}' in Active Directory (Authentication='ActiveDirectoryPassword')."
        ));
        report.errors[0].number = None;
        report.errors[0].sql_state = Some("FA004".to_string());
        report.errors[0].message = message.clone();
        report.errors[0].text = Some(message);
        report.errors[0].printed = None;
        report.errors[0].source = "sqlServer";
        let text = text(&report);
        assert!(!text.contains(login), "{text}");
        assert!(text.contains("ActiveDirectoryPassword"), "{text}");
    }

    /// A login that names nobody (the anonymous logon, a null name, a token's
    /// principal) is often the clue, and says nothing about the user: it stays.
    #[test]
    fn a_login_that_names_nobody_is_not_labelled() {
        for name in [
            "NT AUTHORITY\\ANONYMOUS LOGON",
            "nt authority\\system",
            "(null)",
            "<token-identified principal>",
        ] {
            let mut report = integrated_login_failed_report("CONTOSO\\alice");
            let message = LocalizedText::literal(format!("Login failed for user '{name}'."));
            report.errors[0].message = message.clone();
            report.errors[0].text = Some(message);
            report.errors[0].printed = None;
            report.errors[0].source = "sqlServer";
            let text = text(&report);
            assert!(
                text.contains(&format!("Login failed for user '{name}'.")),
                "{name}: {text}"
            );
        }
    }

    /// An account whose name is an ordinary word (`user`, `admin`) is labelled
    /// where a message quotes it as a name, not in every sentence that has the
    /// word.
    #[test]
    fn an_account_named_like_a_word_is_labelled_only_as_a_name() {
        let mut r = Redactor::new(false);
        r.name(Category::User, "sa");
        r.account_name("user");
        assert_eq!(
            r.text("Login failed for user 'sa'."),
            "Login failed for user 'user-1'."
        );
        assert_eq!(
            r.text("Login failed for user 'user'."),
            "Login failed for user 'user-2'."
        );
        assert_eq!(
            r.text("The user user@DOMAIN could not sign in."),
            "The user user-2@DOMAIN could not sign in."
        );
        assert_eq!(
            r.text("With -A sqlcmd puts user: before the server"),
            "With -A sqlcmd puts user: before the server"
        );
    }

    /// A bare account name counts as mentioned only where it stands as a name.
    #[test]
    fn a_bare_name_is_mentioned_only_in_a_name_position() {
        assert!(redact::mentions_as_name("for 'user'", "user"));
        assert!(redact::mentions_as_name("DOMAIN\\user", "user"));
        assert!(!redact::mentions_as_name("the user was here", "user"));
        assert!(redact::mentions("the user was here", "user"));
    }

    /// The current accounts name is a label wherever a message quotes it, in
    /// each form a message can
    /// quote, whether or not the request names it.
    #[test]
    fn the_current_accounts_name_is_a_label_wherever_a_message_quotes_it() {
        let accounts = crate::diagnostics::identity::account_names(true);
        if accounts.is_empty() {
            return;
        }
        let mut report = failing_report();
        report.request.authentication = crate::diagnostics::Authentication::Integrated;
        let quoted = accounts
            .iter()
            .map(|account| format!("'{account}'"))
            .collect::<Vec<_>>()
            .join(" or ");
        report.errors = vec![ErrorRecord::new(
            "sspi",
            CheckId::ConnectionAttempt,
            format!("The security package refused {quoted} for this server."),
        )];

        let text = text(&report);
        let document: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let mut all = Vec::new();
        strings(&document, &mut all);
        for account in &accounts {
            assert!(!text.contains(account.as_str()), "{account}: {text}");
            assert!(
                all.iter().all(|s| !s.contains(account.as_str())),
                "{account}: {all:#?}"
            );
        }

        report.request.local_detail = true;
        let local = super::text(&report);
        assert!(local.contains(&quoted), "{local}");
    }

    #[test]
    fn an_account_no_message_quotes_gets_no_label() {
        let mut report = failing_report();
        report.request.authentication = crate::diagnostics::Authentication::Integrated;
        let text = text(&report);
        assert!(
            !text.contains("Database and user names are shown as labels"),
            "{text}"
        );
    }

    /// The header's `connection` and `sqlcmd` objects are one definition for
    /// both documents: diagnose's begin with the fields the query output has,
    /// in its order, and only then add its own.
    #[test]
    fn diagnose_and_query_output_share_the_connection_and_sqlcmd_objects() {
        use crate::formatter::json::{Connection, JsonDocument, RunEnd};
        let keys = |json: &str, object: &str| -> Vec<String> {
            json.split(&format!("\n  \"{object}\": {{\n"))
                .nth(1)
                .unwrap()
                .split("\n  }")
                .next()
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("    \""))
                .filter_map(|line| line.split('"').next())
                .map(str::to_string)
                .collect()
        };
        let mut query = JsonDocument::new();
        query.connected(Some("17.0.4085".to_string()));
        let query = query
            .render(
                "18.7",
                &Connection {
                    server: Some("tcp:db01,1433".to_string()),
                    database: Some("master".to_string()),
                    authentication: Some("SqlPassword".to_string()),
                    encrypt: Some(true),
                    encrypt_mode: Some("mandatory".to_string()),
                    trust_server_certificate: Some(true),
                    user: Some("app".to_string()),
                },
                0,
                RunEnd::Finished,
            )
            .unwrap();
        let mut report = passing_report();
        report.sqlcmd_version = Some("18.7".to_string());
        let diagnose = json(&report).unwrap();

        let shared = keys(&query, "connection");
        assert_eq!(
            shared,
            [
                "server",
                "database",
                "authentication",
                "user",
                "encrypt",
                "encryptMode",
                "trustServerCertificate",
                "serverVersion",
                "connectMs"
            ]
        );
        let diagnose_keys = keys(&diagnose, "connection");
        assert_eq!(diagnose_keys[..shared.len()], shared[..], "{diagnose}");
        assert_eq!(keys(&diagnose, "sqlcmd"), keys(&query, "sqlcmd"));
        assert_eq!(keys(&diagnose, "sqlcmd"), ["version", "platform"]);

        // The same names mean the same thing: encrypt is whether the session
        // was encrypted, the mode and the trust setting what was asked for.
        let (query, diagnose): (serde_json::Value, serde_json::Value) = (
            serde_json::from_str(&query).unwrap(),
            serde_json::from_str(&diagnose).unwrap(),
        );
        for key in ["server", "authentication", "encrypt", "encryptMode"] {
            assert_eq!(
                query["connection"][key], diagnose["connection"][key],
                "{key}"
            );
        }
        // A database name and a user are labels in diagnose unless local
        // detail is asked.
        assert_eq!(diagnose["connection"]["database"], "database-1");
        assert_eq!(query["connection"]["user"], "app");
        assert_eq!(diagnose["connection"]["user"], "user-1");
    }

    /// The document is identified first, then the shared header follows; what
    /// the session found about the server is in `connection`, with no `server`
    /// object of its own.
    #[test]
    fn the_command_follows_the_version_and_the_target_type_is_in_the_connection() {
        let json = json(&passing_report()).unwrap();
        let at = |key: &str| json.find(&format!("\n  \"{key}\":")).unwrap();
        let order = [
            "contractVersion",
            "command",
            "sqlcmd",
            "connection",
            "startTime",
            "durationMs",
            "executionStatus",
            "diagnosticOutcome",
            "exitCode",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{pair:?}: {json}");
        }
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.get("server").is_none(), "{value:#}");
        assert_eq!(value["connection"]["targetType"], "sqlServer", "{value:#}");
        assert!(value["connection"].get("serverVersion").is_some());
    }

    /// An error is the words of the error, trimmed; one that arose before any
    /// check ran names none.
    #[test]
    fn error_text_is_trimmed_and_an_invalid_request_names_no_check() {
        let mut report = failing_report();
        report.errors[0].message = " Driver's SQLSetConnectAttr failed ".into();
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(
            elements(&value, "error")[0]["text"],
            "Driver's SQLSetConnectAttr failed"
        );

        let mut request = crate::diagnostics::tests::request("db01", Depth::SessionValidation);
        request.invalid =
            Some("Sqlcmd: Error: diagnose : --depth 'bogus' is not a depth.".to_string());
        let value: serde_json::Value =
            serde_json::from_str(&json(&crate::diagnostics::run(request)).unwrap()).unwrap();
        let output = value["output"].as_array().unwrap();
        assert_eq!(output.len(), 1, "{value:#}");
        assert_eq!(output[0]["type"], "error");
        assert_eq!(output[0]["text"], "--depth 'bogus' is not a depth.");
        assert_eq!(
            output[0]["printedText"],
            "Sqlcmd: Error: diagnose : --depth 'bogus' is not a depth."
        );
        assert!(output[0].get("check").is_none(), "{value:#}");
    }

    /// A session that was never established says no more than what was asked
    /// for: no `encrypt`, no server version, no connect time.
    #[test]
    fn a_connection_that_was_not_made_reports_only_what_was_asked_for() {
        let value: serde_json::Value =
            serde_json::from_str(&json(&failing_report()).unwrap()).unwrap();
        let connection = value["connection"].as_object().unwrap();
        for key in ["encrypt", "serverVersion", "connectMs"] {
            assert!(!connection.contains_key(key), "{key}: {value:#}");
        }
        assert_eq!(value["connection"]["encryptMode"], "mandatory");
        assert_eq!(value["connection"]["trustServerCertificate"], true);
        assert_eq!(value["connection"]["authentication"], "SqlPassword");
        assert!(value.get("server").is_none(), "{value:#}");
    }

    /// Strict encryption (`-Ns`) validates the certificate whatever `-C` asked,
    /// so the connection does not report the certificate as trusted; the other
    /// modes report the setting.
    #[test]
    fn strict_encryption_reports_the_certificate_as_not_trusted() {
        for (encrypt, trust, reported) in [
            (crate::diagnostics::Encrypt::Strict, true, false),
            (crate::diagnostics::Encrypt::Strict, false, false),
            (crate::diagnostics::Encrypt::Mandatory, true, true),
            (crate::diagnostics::Encrypt::Mandatory, false, false),
            (crate::diagnostics::Encrypt::Optional, true, true),
        ] {
            let mut report = failing_report();
            report.request.encrypt = encrypt;
            report.request.trust_server_certificate = trust;
            let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
            assert_eq!(
                value["connection"]["trustServerCertificate"], reported,
                "{encrypt:?} {trust}"
            );
        }
    }

    #[test]
    fn the_same_driver_text_from_two_addresses_prints_once() {
        let mut report = failing_report();
        let refused = |address: &str| {
            let mut error = ErrorRecord::new(
                "os",
                CheckId::TcpConnect,
                format!("{address}:1433: refused"),
            );
            error.code = Some("refused".to_string());
            error.text = Some("TCP Provider: refused.".into());
            error
        };
        report.errors = vec![refused("10.0.0.1"), refused("::1")];
        let text = text(&report);
        assert_eq!(
            text.matches("Sqlcmd: Error: sqlcmd diagnose : TCP Provider: refused.")
                .count(),
            1,
            "{text}"
        );
        // JSON keeps both records: each address is evidence.
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error").as_array().map(Vec::len), Some(2));
    }

    /// The same line is printed once wherever it repeats, not only when the
    /// repeats are next to each other; the JSON keeps every record.
    #[test]
    fn interleaved_duplicate_error_lines_print_once() {
        let mut report = failing_report();
        let failed = |address: &str, code: &str, text: &str| {
            let mut error =
                ErrorRecord::new("os", CheckId::TcpConnect, format!("{address}:1433: {code}"));
            error.code = Some(code.to_string());
            error.text = Some(text.into());
            error
        };
        report.errors = vec![
            failed("10.0.0.1", "refused", "TCP Provider: refused."),
            failed("10.0.0.2", "hostUnreachable", "TCP Provider: unreachable."),
            failed("10.0.0.3", "refused", "TCP Provider: refused."),
        ];
        let text = text(&report);
        for line in [
            "Sqlcmd: Error: sqlcmd diagnose : TCP Provider: refused.",
            "Sqlcmd: Error: sqlcmd diagnose : TCP Provider: unreachable.",
        ] {
            assert_eq!(text.matches(line).count(), 1, "{line}: {text}");
        }
        assert!(
            text.find("refused.").unwrap() < text.find("unreachable.").unwrap(),
            "first-seen order: {text}"
        );
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error").as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn a_driver_record_prints_as_sqlcmd_prints_it() {
        let mut report = failing_report();
        let mut printed = ErrorRecord::new(
            "driver",
            CheckId::ConnectionAttempt,
            "Login failed for user 'sa'.",
        );
        printed.number = Some(18456);
        printed.sql_state = Some("28000".to_string());
        printed.printed = Some(
            "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login failed for user 'sa'.."
                .to_string(),
        );
        let mut silent = ErrorRecord::new(
            "driver",
            CheckId::ConnectionAttempt,
            "Changed database context",
        );
        silent.number = Some(5701);
        report.errors = vec![printed, silent];
        let text = text(&report);
        assert!(
            text.contains("\n  Sqlcmd: Error: Login failed for user 'user-1'.\n"),
            "{text}"
        );
        assert!(!text.contains("Changed database context"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error")[0]["sqlState"], "28000");
        // The line the connection printed is `printedText`, as the text report
        // shows it (redacted the same way); `text` is the words alone. A
        // record it did not print has none.
        assert_eq!(
            elements(&value, "error")[0]["text"],
            "Login failed for user 'user-1'."
        );
        assert_eq!(
            elements(&value, "error")[0]["printedText"],
            "Sqlcmd: Error: Login failed for user 'user-1'."
        );
        assert!(elements(&value, "error")[1].get("printedText").is_none());
        assert_eq!(elements(&value, "error")[1]["number"], 5701);
    }

    /// Lines of sqlcmd's own connection carry no driver name; lines of
    /// diagnose's own checks are tagged, as what is not sqlcmd's own
    /// connection; a server's `Msg` header line is left as it is.
    #[test]
    fn error_lines_tell_sqlcmds_connection_from_diagnoses_own_checks() {
        let mut report = failing_report();
        let mut own = ErrorRecord::new(
            "driver",
            CheckId::ConnectionAttempt,
            "Login failed for user 'sa'.",
        );
        own.printed = Some(
            "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login failed for user 'sa'.."
                .to_string(),
        );
        let mut check = ErrorRecord::new("os", CheckId::TcpConnect, "10.0.0.1:1433: refused");
        check.text = Some("TCP Provider: refused.".into());
        report.errors = vec![own, check];
        let rendered = text(&report);
        let own_line = "\n  Sqlcmd: Error: Login failed for user 'user-1'.\n";
        let check_line = "\n  Sqlcmd: Error: sqlcmd diagnose : TCP Provider: refused.\n";
        assert!(rendered.contains(own_line), "{rendered}");
        assert!(rendered.contains(check_line), "{rendered}");
        assert!(!rendered.contains("ODBC"), "{rendered}");
        assert!(rendered.find(own_line) < rendered.find(check_line));
        // JSON keeps each record's source, in the order the errors occurred
        // (not the checks' order).
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error")[0]["source"], "driver");
        assert_eq!(elements(&value, "error")[1]["source"], "os");

        let server_line = "Msg 4060, Level 11, State 1, Server db01 : Cannot open database.";
        assert_eq!(printed_line(server_line), server_line);
    }

    /// No period joins a URL a message ends with, so the link can be copied
    /// as it is: not in the Errors list, whether sqlcmd's line or the
    /// catalog's, nor in the finding that quotes the driver. Other texts end
    /// in one period; the JSON texts are as they came.
    #[test]
    fn no_period_is_added_after_a_url() {
        let url = "https://go.microsoft.com/fwlink/?linkid=2226722";
        let encryption = format!(
            "Client unable to establish connection. For solutions related to encryption \
             errors, see {url}"
        );
        // sqlcmd's own connection prints its period after the driver's text.
        let driver =
            format!("Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : {encryption}.");
        assert_eq!(
            printed_line(&driver),
            format!("Sqlcmd: Error: {encryption}")
        );
        assert_eq!(
            printed_line(
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login timeout expired."
            ),
            "Sqlcmd: Error: Login timeout expired."
        );
        assert_eq!(
            printed_line("Sqlcmd: Error: Driver : Login failed for user 'sa'.."),
            "Sqlcmd: Error: Login failed for user 'sa'."
        );
        for text in [encryption.clone(), format!("{encryption}.")] {
            assert_eq!(
                error_line("en-US", &text),
                format!("Sqlcmd: Error: sqlcmd diagnose : {encryption}")
            );
        }
        assert_eq!(
            error_line("en-US", "TCP Provider: refused"),
            "Sqlcmd: Error: sqlcmd diagnose : TCP Provider: refused."
        );
        assert_eq!(
            error_line("en-US", "TCP Provider: refused."),
            "Sqlcmd: Error: sqlcmd diagnose : TCP Provider: refused."
        );
        let finding = |text: &str| Finding {
            certainty: Certainty::Confirmed,
            check: CheckId::ConnectionAttempt,
            text: LocalizedText::new(
                "diagnose.finding.connection_to_server_failed",
                format!("sqlcmd's connection to the server failed: {text}"),
                vec![("error", text.to_string())],
            ),
            quotes_message: true,
        };
        let line = |text: &str| {
            let finding = finding(text);
            let rendered = finding.text.render("en-US");
            finding_line(&finding, rendered)
        };
        assert_eq!(
            line(&encryption),
            format!("sqlcmd's connection to the server failed: {encryption}")
        );
        assert_eq!(
            line("Login timeout expired"),
            "sqlcmd's connection to the server failed: Login timeout expired."
        );
        assert_eq!(
            line("Login timeout expired."),
            "sqlcmd's connection to the server failed: Login timeout expired."
        );

        // The JSON keeps the record's text as it came.
        let mut report = failing_report();
        let mut record = ErrorRecord::new("driver", CheckId::ConnectionAttempt, encryption.clone());
        record.printed = Some(driver);
        report.errors = vec![record];
        let rendered = text(&report);
        assert!(
            rendered.contains(&format!("\n  Sqlcmd: Error: {encryption}\n")),
            "{rendered}"
        );
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error")[0]["text"], encryption.as_str());
    }

    #[test]
    fn a_superseded_error_is_kept_in_json_and_not_printed() {
        let mut report = failing_report();
        report.errors[0].superseded = true;
        let mut pipe = ErrorRecord::new("os", CheckId::ConnectionAttempt, "pipe not found");
        pipe.os_error = Some(53);
        pipe.text =
            Some("Named Pipes Provider: Could not open a connection to SQL Server [53]. ".into());
        report.errors.push(pipe);
        let text = text(&report);
        assert!(!text.contains("connection refused by"), "{text}");
        assert!(
            text.contains("  Sqlcmd: Error: sqlcmd diagnose : Named Pipes Provider: Could not open a connection to SQL Server [53].\n"),
            "{text}"
        );
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        assert_eq!(elements(&value, "error")[0]["superseded"], true);
        // What a normal run prints differs from the message here, but it is a
        // line the connection never printed (no captured line), so there is
        // no `printedText`; the message is the one `text`.
        let pipe = &elements(&value, "error")[1];
        assert_eq!(pipe["text"], "pipe not found");
        assert!(pipe.get("printedText").is_none(), "{value}");
        assert!(
            elements(&value, "error")[1].get("superseded").is_none(),
            "{value}"
        );
    }

    #[test]
    fn an_error_line_ends_in_one_period_and_has_no_stray_whitespace() {
        // The driver's text, as sqlcmd prints it: a period appended after a
        // text that already has one, or after its trailing newline.
        for (printed, expected) in [
            (
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login failed for user 'sa'..",
                "Sqlcmd: Error: Login failed for user 'sa'.",
            ),
            (
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : The token supplied to the function is invalid\n.",
                "Sqlcmd: Error: The token supplied to the function is invalid.",
            ),
            (
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server :  Driver's SQLSetConnectAttr failed..",
                "Sqlcmd: Error: Driver's SQLSetConnectAttr failed.",
            ),
            (
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login timeout expired.",
                "Sqlcmd: Error: Login timeout expired.",
            ),
        ] {
            assert_eq!(printed_line(printed), expected);
        }

        // Driver text without a printed line: the catalog's line adds the
        // period only where the text has no sentence end.
        for (given, expected) in [
            (
                "Login failed",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed.",
            ),
            (
                "Login failed.",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed.",
            ),
            (
                "Login failed.\n",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed.",
            ),
            (
                "Login failed\n",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed.",
            ),
            (
                "  Login failed. ",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed.",
            ),
            (
                "Login failed!",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed!",
            ),
            (
                "Login failed?\n",
                "Sqlcmd: Error: sqlcmd diagnose : Login failed?",
            ),
        ] {
            assert_eq!(error_line("en-US", given), expected, "{given:?}");
        }

        // A finding that quotes the driver's failure ends in one period, and
        // the text report trims its trailing newline.
        let finding = |error: &str| {
            let english = format!("sqlcmd's own connection failed: {error}");
            Finding {
                certainty: Certainty::Confirmed,
                check: CheckId::ConnectionAttempt,
                text: LocalizedText::new(
                    "diagnose.finding.driver_connection_failed_unnamed",
                    english,
                    vec![("error", error.to_string())],
                ),
                quotes_message: true,
            }
        };
        for (error, expected) in [
            ("It failed.", "sqlcmd's own connection failed: It failed."),
            ("It failed\n", "sqlcmd's own connection failed: It failed."),
            ("It failed!", "sqlcmd's own connection failed: It failed!"),
        ] {
            let finding = finding(error);
            let rendered = finding.text.render("en-US");
            assert_eq!(finding_line(&finding, rendered), expected, "{error:?}");
        }
    }

    /// The review note stands on its own line after the list, not indented
    /// like an entry of it.
    #[test]
    fn the_review_note_is_not_indented_like_an_error() {
        let rendered = text(&login_failed_report());
        assert!(
            rendered.contains(
                "\n  Sqlcmd: Error: sqlcmd diagnose : Login failed for user 'user-1'.\n\
                 \nReview error messages before sharing: they may hold names sqlcmd cannot recognize.\n"
            ),
            "{rendered}"
        );

        let mut report = passing_report();
        report.findings.push(Finding {
            certainty: Certainty::Informational,
            check: CheckId::ConnectionAttempt,
            text: "The driver said: gone.".into(),
            quotes_message: true,
        });
        let rendered = text(&report);
        assert!(
            rendered.contains(
                "\n  [informational] The driver said: gone.\n\
                 \nReview findings before sharing: they may hold names sqlcmd cannot recognize.\n"
            ),
            "{rendered}"
        );
    }

    /// No raw contract token reaches the text report: each outcome, execution
    /// status and login result is worded from the catalog.
    #[test]
    fn outcome_execution_and_login_values_are_worded_from_the_catalog() {
        use super::super::{AuthOutcome, DiagnosticOutcome, ExecutionStatus};
        let plain = |word: &str, token: &str| {
            assert!(!word.is_empty() && word != "diagnose.none", "{token}");
            if token.chars().any(char::is_uppercase) {
                assert_ne!(word, token);
            }
        };
        for outcome in [
            DiagnosticOutcome::Passed,
            DiagnosticOutcome::IssueDetected,
            DiagnosticOutcome::Inconclusive,
            DiagnosticOutcome::NotEvaluated,
        ] {
            plain(&outcome_text(outcome, "en-US"), outcome.name());
        }
        for status in [
            ExecutionStatus::Completed,
            ExecutionStatus::Partial,
            ExecutionStatus::Canceled,
            ExecutionStatus::Failed,
            ExecutionStatus::InvalidInvocation,
        ] {
            plain(&execution_text(status, "en-US"), status.name());
        }
        for outcome in [
            AuthOutcome::Succeeded,
            AuthOutcome::Failed,
            AuthOutcome::NotEvaluated,
        ] {
            plain(&auth_outcome_text(outcome, "en-US"), outcome.name());
        }
        assert_eq!(
            outcome_text(DiagnosticOutcome::IssueDetected, "en-US"),
            "issue detected"
        );
        assert_eq!(
            auth_outcome_text(AuthOutcome::NotEvaluated, "en-US"),
            "not evaluated"
        );
    }

    /// Every specialist area the code names has words in the catalog, so the
    /// text report never prints a raw area id.
    #[test]
    fn every_specialist_area_has_words_in_the_catalog() {
        let sources = [
            include_str!("../diagnostics.rs"),
            include_str!("kerberos.rs"),
        ];
        let mut found = Vec::new();
        for source in sources {
            for literal in source.split('"') {
                let is_area = ["security.", "connectivity.", "client.", "target."]
                    .iter()
                    .any(|prefix| literal.starts_with(prefix))
                    && literal
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.');
                if is_area && !found.contains(&literal) {
                    found.push(literal);
                }
            }
        }
        assert!(found.len() >= 10, "{found:?}");
        for area in found.iter().copied().chain(["undetermined"]) {
            let words = domain_text(area, "en-US");
            assert_ne!(words, area, "no words for {area}");
        }
        for (area, _) in DOMAIN_NAMES {
            assert_ne!(domain_text(area, "en-US"), area);
        }
        let domain = Domain {
            primary: "undetermined",
            candidates: vec!["client.driver", "connectivity.network", "target.sqlServer"],
            diagnosed: false,
        };
        assert_eq!(
            specialist_text(&domain, "en-US"),
            "Specialist area: not determined (could be: driver, network, SQL Server)"
        );
    }

    /// The line about how database and user names are shown is printed only
    /// when the run has one to show.
    #[test]
    fn the_names_line_is_printed_only_when_there_is_a_name() {
        let mut report = passing_report();
        report.request.authentication = super::super::Authentication::Integrated;
        report.request.database = None;
        report.server = None;
        for local_detail in [false, true] {
            report.request.local_detail = local_detail;
            let rendered = text(&report);
            assert!(!rendered.contains("shown as labels"), "{rendered}");
            assert!(!rendered.contains("shown as they are"), "{rendered}");
            assert!(!rendered.contains("--local-detail"), "{rendered}");
            assert!(rendered.contains("\n\n  Check "), "{rendered}");
            assert!(
                json(&report)
                    .unwrap()
                    .contains(&format!("\"localDetail\": {local_detail}"))
            );
        }

        report.request.database = Some("sales".to_string());
        for (local_detail, line) in [
            (false, "shown as labels (database-1, user-1)"),
            (
                true,
                "Local detail: database and user names are shown as they are.",
            ),
        ] {
            report.request.local_detail = local_detail;
            let rendered = text(&report);
            assert!(rendered.contains(line), "{rendered}");
        }
    }

    #[test]
    fn the_connection_attempt_names_a_transport_the_protocol_order_reached() {
        let mut report = passing_report();
        {
            let attempt = report
                .checks
                .iter_mut()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            attempt.fields.push(Field::plain("transport", "namedPipe"));
            attempt.fields.push(Field::identifier(
                "pipe",
                r"\\db01\pipe\sql\query",
                Category::Pipe,
            ));
        }
        let shared = text(&report);
        assert!(
            shared.contains(r"; over namedPipe \\db01\pipe\sql\query"),
            "the pipe is shown as it is: {shared}"
        );
        report.request.local_detail = true;
        let local = text(&report);
        assert!(
            local.contains(r"; over namedPipe \\db01\pipe\sql\query"),
            "{local}"
        );
        report
            .checks
            .iter_mut()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap()
            .subphases
            .clear();
        report.request.local_detail = false;
        let no_phase = text(&report);
        let line = no_phase
            .lines()
            .find(|line| line.contains("Connection attempt"))
            .unwrap();
        assert!(
            line.contains(r"  over namedPipe \\db01\pipe\sql\query"),
            "{line}\n{no_phase}"
        );
        assert!(!line.contains("  ; "), "{line}\n{no_phase}");

        // Both suffixes are catalog messages: translated, the transport and
        // pipe kept as they are.
        for with_pipe in [true, false] {
            let attempt = report
                .checks
                .iter_mut()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            if !with_pipe {
                attempt.fields.retain(|f| f.key != "pipe");
            }
            let pseudo = text_in(&report, "qps-ploc");
            let line = pseudo
                .lines()
                .find(|line| line.contains("namedPipe"))
                .unwrap_or_else(|| panic!("{pseudo}"));
            assert!(!line.contains("over namedPipe"), "{line}");
            assert!(line.contains("[!!!"), "{line}");
            assert_eq!(line.contains(r"\\db01\pipe\sql\query"), with_pipe, "{line}");
        }
    }

    #[test]
    fn an_error_without_driver_text_keeps_its_identifiers() {
        let text = text(&failing_report());
        assert!(
            text.contains(
                "  os [system error 10061; refused]: 10.0.0.1:1433: connection refused by db01"
            ),
            "{text}"
        );
        let value: serde_json::Value =
            serde_json::from_str(&json(&failing_report()).unwrap()).unwrap();
        let errors = elements(&value, "error");
        assert_eq!(
            errors[0]["text"],
            "10.0.0.1:1433: connection refused by db01"
        );
        assert!(errors[0].get("printedText").is_none(), "{value}");
        assert!(errors[0].get("message").is_none(), "{value}");
    }

    #[test]
    fn json_writes_each_check_finding_and_error_on_one_line() {
        let json = json(&failing_report()).unwrap();
        assert!(
            json.contains(
                "\n  \"output\": [\n    { \"type\": \"check\", \"check\": \"connectionInput\""
            ),
            "{json}"
        );
        assert!(
            json.contains("\n    { \"type\": \"finding\", \"certainty\": \"confirmed\""),
            "{json}"
        );
        assert!(
            json.contains("\n    { \"type\": \"error\", \"source\": \"os\""),
            "{json}"
        );
        // Grouped by kind: the checks, then the errors, then the findings.
        let at = |needle: &str| json.find(needle).expect(needle);
        assert!(
            at("\"type\": \"check\", \"check\": \"connectionAttempt\"") < at("\"type\": \"error\"")
                && at("\"type\": \"error\"") < at("\"type\": \"finding\""),
            "{json}"
        );
        assert!(json.contains("\"exitCategory\": {\n    \"name\""), "{json}");
    }

    /// Everything the run produced is in `output`, grouped by kind: the checks
    /// in the order they ran, then the errors, the findings, the limitations
    /// and the observations, each errors and findings entry naming its check.
    #[test]
    fn the_output_is_grouped_by_kind() {
        let value: serde_json::Value =
            serde_json::from_str(&json(&failing_report()).unwrap()).unwrap();
        let sequence: Vec<String> = value["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|element| {
                let kind = element["type"].as_str().unwrap();
                match element.get("check").and_then(serde_json::Value::as_str) {
                    Some(check) => format!("{kind}:{check}"),
                    None => kind.to_string(),
                }
            })
            .collect();
        assert_eq!(
            sequence,
            [
                "check:connectionInput",
                "check:nameResolution",
                "check:instanceResolution",
                "check:tcpConnect",
                "check:connectionAttempt",
                "error:tcpConnect",
                "finding:tcpConnect",
                "limitation",
            ],
            "{value:#}"
        );
        // The names of the types are English contract values in every locale.
        let pseudo: serde_json::Value =
            serde_json::from_str(&json_in(&failing_report(), "qps-ploc").unwrap()).unwrap();
        let kinds = |document: &serde_json::Value| -> Vec<String> {
            document["output"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element| element["type"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(kinds(&pseudo), kinds(&value));
    }

    /// Errors keep the order they occurred in, whichever check each names; one
    /// that names a check not in the report names none.
    #[test]
    fn errors_keep_their_order_and_their_check() {
        let mut report = failing_report();
        report.errors.insert(
            0,
            ErrorRecord::new(
                "sqlcmd",
                CheckId::SessionValidation,
                "the session was not opened",
            ),
        );
        report.errors.push(ErrorRecord::new(
            "driver",
            CheckId::ConnectionAttempt,
            "the attempt failed",
        ));
        report
            .checks
            .push(Check::skipped(CheckId::ConnectionAttempt, Skip::Canceled));
        let value: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let errors = elements(&value, "error");
        let listed: Vec<(Option<&str>, &str)> = errors
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["check"].as_str(), e["text"].as_str().unwrap_or_default()))
            .collect();
        assert_eq!(
            listed,
            [
                (None, "the session was not opened"),
                (
                    Some("tcpConnect"),
                    "10.0.0.1:1433: connection refused by db01"
                ),
                (Some("connectionAttempt"), "the attempt failed"),
            ]
        );
    }

    /// An error has a stable class where one can be told, by the stage that
    /// decides it (see [`ErrorCategory`]): stage 1, its SQL Server number or
    /// SQLSTATE; stage 2, where it arose (the time limit that ran out, the
    /// link that was lost, the security library that refused, the check); and
    /// stage 3, none.
    #[test]
    fn a_diagnose_error_has_a_stable_category() {
        let category_of =
            |error: &ErrorRecord| error_category(error, true).map(ErrorCategory::name);
        // Stage 1: identifiers.
        let mut login = ErrorRecord::new("driver", CheckId::ConnectionAttempt, "Login failed.");
        login.number = Some(18456);
        login.sql_state = Some("28000".to_string());
        assert_eq!(category_of(&login), Some("authentication"));
        let mut timeout = ErrorRecord::new("driver", CheckId::ConnectionAttempt, "");
        timeout.sql_state = Some("HYT00".to_string());
        assert_eq!(category_of(&timeout), Some("timeout"));
        // Stage 2: context.
        let mut tcp = ErrorRecord::new("os", CheckId::TcpConnect, "");
        tcp.code = Some("timedOut".to_string());
        assert_eq!(category_of(&tcp), Some("timeout"));
        // An address not tried is a timeout when the time limit was spent on
        // the earlier ones, and no timeout after a local failure.
        let mut spent = ErrorRecord::new("os", CheckId::TcpConnect, "");
        spent.code = Some("notAttempted".to_string());
        spent.time_limit_spent = true;
        assert_eq!(category_of(&spent), Some("timeout"));
        let mut local = ErrorRecord::new("os", CheckId::TcpConnect, "");
        local.code = Some("notAttempted".to_string());
        assert_eq!(category_of(&local), Some("connection"));
        // A lost link is the connection's, in whichever check it was lost.
        for check in [CheckId::ConnectionAttempt, CheckId::SessionValidation] {
            let mut lost = ErrorRecord::new("client", check, "");
            lost.code = Some("connectionClosed".to_string());
            assert_eq!(category_of(&lost), Some("connection"), "{check:?}");
        }
        let refused = ErrorRecord::new("os", CheckId::TcpConnect, "");
        assert_eq!(category_of(&refused), Some("connection"));
        let browser = ErrorRecord::new("sqlBrowser", CheckId::InstanceResolution, "");
        assert_eq!(category_of(&browser), Some("connection"));
        let kerberos = ErrorRecord::new("kerberos", CheckId::ConnectionAttempt, "");
        assert_eq!(category_of(&kerberos), Some("authentication"));
        // What diagnose reads for itself is evidence, never a refused login;
        // the security library's failure is the login's only when it failed.
        for source in ["lsa", "ldap"] {
            let evidence = ErrorRecord::new(source, CheckId::ConnectionAttempt, "");
            assert_eq!(category_of(&evidence), None, "{source}");
        }
        for source in ["sspi", "gssapi", "kerberos"] {
            let record = ErrorRecord::new(source, CheckId::ConnectionAttempt, "");
            assert_eq!(error_category(&record, false), None, "{source}");
        }
        // A message that only informs has no class, whatever its source.
        let mut changed = ErrorRecord::new("driver", CheckId::ConnectionAttempt, "");
        changed.number = Some(5701);
        changed.class = Some(10);
        changed.sql_state = Some("01000".to_string());
        assert_eq!(category_of(&changed), None);
        let session = ErrorRecord::new("sqlServer", CheckId::SessionValidation, "");
        assert_eq!(category_of(&session), Some("query"));
        // Stage 3: none.
        let input = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, "");
        assert_eq!(category_of(&input), None);
    }

    #[test]
    fn qps_ploc_routes_text_report_prose_through_catalog() {
        let passing = text_in(&qps_passing_report(), "qps-ploc");
        assert_pseudo_localized(&passing);
        assert!(
            passing.contains("[!!!") && passing.contains("!!!]"),
            "{passing}"
        );

        // The login's user label sits inside the translated sentence.
        let depth = passing
            .lines()
            .find(|line| line.contains("user-1"))
            .unwrap_or_default();
        assert!(
            depth.contains("user-1 !!!]") && !depth.contains("!!!] user-1"),
            "{depth}"
        );

        let failing = text_in(&qps_failing_report(), "qps-ploc");
        assert_pseudo_localized(&failing);
        assert!(
            failing.starts_with("[!!!"),
            "the localized warning comes first: {failing}"
        );
        assert!(
            !failing.contains("issueDetected") && !failing.contains("connectivity.network"),
            "outcome and areas are in words, which are localized: {failing}"
        );
    }

    #[test]
    fn the_catalog_carries_the_canonical_warning() {
        assert_eq!(
            tr("en-US", "diagnose.sharing.warning", &[]),
            SHARING_WARNING
        );
    }

    /// The JSON document's prose with its localized values left out: what
    /// must be the same in every locale.
    fn without_prose(mut value: serde_json::Value) -> serde_json::Value {
        let blank = |v: &mut serde_json::Value| *v = serde_json::Value::Null;
        blank(&mut value["sharingWarning"]);
        blank(&mut value["exitCategory"]["meaning"]);
        if value["client"].get("osVersion").is_some() {
            blank(&mut value["client"]["osVersion"]);
        }
        if value["specialistDomain"].get("note").is_some() {
            blank(&mut value["specialistDomain"]["note"]);
        }
        for element in value["output"].as_array_mut().unwrap() {
            let kind = element["type"].as_str().map(str::to_string);
            match kind.as_deref() {
                Some("check") if element.get("detail").is_some() => blank(&mut element["detail"]),
                Some("finding" | "limitation") => blank(&mut element["text"]),
                Some("observation") => {
                    blank(&mut element["text"]);
                    blank(&mut element["handoff"]);
                    blank(&mut element["specialistDomain"]["note"]);
                }
                _ => {}
            }
        }
        for note in value["reviewBeforeSharing"].as_array_mut().unwrap() {
            blank(note);
        }
        value
    }

    /// The JSON document's prose follows the locale, as the text report's
    /// does; its keys, ids, names, codes and statuses, and the texts sqlcmd
    /// does not own, are the same in every locale.
    #[test]
    fn json_prose_follows_the_locale_and_its_contract_values_do_not() {
        for report in [qps_passing_report(), qps_failing_report()] {
            let english_json = json(&report).unwrap();
            assert_eq!(english_json, json_in(&report, "en-US").unwrap());
            let english: serde_json::Value = serde_json::from_str(&english_json).unwrap();
            assert_eq!(english["sharingWarning"], SHARING_WARNING);
            assert!(!english_json.contains("[!!!"), "{english_json}");
            assert_eq!(
                english["exitCategory"]["meaning"],
                report.exit_category().meaning_in("en-US")
            );
            for finding in &report.findings {
                assert!(
                    elements(&english, "finding")
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|f| f["text"] == finding.text.render("en-US")),
                    "{english_json}"
                );
            }

            let pseudo_json = json_in(&report, "qps-ploc").unwrap();
            assert!(i18n::set_locale("qps-ploc"));
            let current = json(&report);
            assert!(i18n::set_locale("en-US"));
            assert_eq!(current.unwrap(), pseudo_json);
            let pseudo: serde_json::Value = serde_json::from_str(&pseudo_json).unwrap();
            let localized = |v: &serde_json::Value| {
                let text = v.as_str().unwrap_or_default();
                text.starts_with("[!!!") && text.ends_with("!!!]")
            };
            assert!(localized(&pseudo["sharingWarning"]), "{pseudo_json}");
            assert!(
                localized(&pseudo["exitCategory"]["meaning"]),
                "{pseudo_json}"
            );
            let pseudo_checks = elements(&pseudo, "check");
            let details: Vec<&serde_json::Value> = pseudo_checks
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c.get("detail"))
                .collect();
            assert!(!details.is_empty(), "{pseudo_json}");
            assert!(details.into_iter().all(localized), "{pseudo_json}");
            for kind in ["finding", "limitation"] {
                let entries = elements(&pseudo, kind);
                assert_eq!(
                    entries.as_array().unwrap().len(),
                    elements(&english, kind).as_array().unwrap().len()
                );
                for entry in entries.as_array().unwrap() {
                    assert!(localized(&entry["text"]), "{kind}: {pseudo_json}");
                }
            }
            let notes = pseudo["reviewBeforeSharing"].as_array().unwrap();
            assert_eq!(
                notes.len(),
                english["reviewBeforeSharing"].as_array().unwrap().len()
            );
            assert!(notes.iter().all(localized), "{pseudo_json}");
            if let Some(note) = pseudo["specialistDomain"].get("note") {
                assert!(localized(note), "{pseudo_json}");
            }
            for observation in elements(&pseudo, "observation").as_array().unwrap() {
                for prose in [
                    &observation["text"],
                    &observation["handoff"],
                    &observation["specialistDomain"]["note"],
                ] {
                    assert!(localized(prose), "{pseudo_json}");
                }
            }
            assert_eq!(without_prose(pseudo), without_prose(english));
        }
        let failing: serde_json::Value =
            serde_json::from_str(&json_in(&qps_failing_report(), "qps-ploc").unwrap()).unwrap();
        assert!(!elements(&failing, "finding").as_array().unwrap().is_empty());
        assert_eq!(
            elements(&failing, "error")[0]["text"],
            "10.0.0.1:1433: connection refused by db01"
        );
    }
    #[test]
    fn linux_client_wording_comes_from_the_catalog() {
        let name = || Some("Ubuntu 22.04.4 LTS".to_string());
        let kernel = || Some("5.15.0-1".to_string());
        assert_eq!(
            linux_os_text(name(), kernel(), "en-US").as_deref(),
            Some("Ubuntu 22.04.4 LTS; kernel 5.15.0-1")
        );
        assert_eq!(
            linux_os_text(None, kernel(), "en-US").as_deref(),
            Some("Linux kernel 5.15.0-1")
        );
        assert_eq!(
            linux_os_text(name(), kernel(), "qps-ploc").as_deref(),
            Some("[!!! Ubuntu 22.04.4 LTS; kërñël 5.15.0-1 !!!]")
        );
        assert_eq!(
            linux_os_text(None, kernel(), "qps-ploc").as_deref(),
            Some("[!!! Lïñûx kërñël 5.15.0-1 !!!]")
        );
        // The distribution's own name is passed through as it is.
        assert_eq!(
            linux_os_text(name(), None, "qps-ploc").as_deref(),
            Some("Ubuntu 22.04.4 LTS")
        );
        assert_eq!(linux_os_text(None, None, "qps-ploc"), None);
    }

    #[test]
    fn an_invalid_request_reports_why() {
        let mut request = crate::diagnostics::tests::request("db01", Depth::SessionValidation);
        request.invalid = Some("-Q cannot be used: diagnose runs no queries of yours".to_string());
        let report = crate::diagnostics::run(request);
        let text = text(&report);
        assert!(
            text.starts_with(&format!(
                "{SHARING_WARNING}\n\nsqlcmd diagnose: the request is invalid; nothing ran.\n"
            )),
            "{text}"
        );
        assert!(
            text.contains("exit code 6: the request was invalid; nothing ran"),
            "{text}"
        );
        let json = json(&report).unwrap();
        assert!(
            json.contains("\"executionStatus\": \"invalidInvocation\""),
            "{json}"
        );
        assert!(
            json.contains("\"diagnosticOutcome\": \"notEvaluated\""),
            "{json}"
        );
        assert!(
            json.contains(
                "{ \"type\": \"error\", \"source\": \"sqlcmd\", \"code\": \"invalidInvocation\""
            ),
            "{json}"
        );
        assert!(!json.contains("\"type\": \"check\""), "{json}");
    }

    #[test]
    fn the_password_never_appears() {
        for report in [passing_report(), failing_report()] {
            for rendered in [text(&report), json(&report).unwrap()] {
                assert!(!rendered.contains("secret-password"), "{rendered}");
            }
        }
    }

    /// `-F` names the endpoint, like the host: shown as it is.
    #[test]
    fn the_certificate_name_is_shown_like_the_host() {
        let mut report = passing_report();
        report.request.host_name_in_certificate = Some("db01.contoso.com".to_string());
        for local_detail in [false, true] {
            report.request.local_detail = local_detail;
            let text = text(&report);
            assert!(
                text.contains("; certificate name db01.contoso.com (-F)"),
                "{text}"
            );
            let json = json(&report).unwrap();
            assert!(
                json.contains("\"hostNameInCertificate\": \"db01.contoso.com\""),
                "{json}"
            );
        }
    }

    #[test]
    fn json_carries_deadlines_and_the_client() {
        let mut report = passing_report();
        for check in &mut report.checks {
            if check.id == CheckId::TcpConnect {
                check.deadline_ms = Some(8000);
            }
        }
        let json = json(&report).unwrap();
        assert!(
            json.contains("\"status\": \"passed\", \"durationMs\": 2, \"deadlineMs\": 8000,"),
            "{json}"
        );
        assert!(
            json.contains("\"check\": \"connectionInput\", \"depth\": \"connectionInput\", \"status\": \"passed\", \"durationMs\": 0, \"protocol\""),
            "a check without a time limit has no deadline: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        if cfg!(any(windows, target_os = "linux", target_os = "macos")) {
            assert!(value["client"]["osVersion"].is_string(), "{json}");
        }
        assert!(value.get("tracingGuide").is_none(), "{json}");
    }

    /// The SPN names the endpoint: shown as it is.
    #[test]
    fn kerberos_evidence_shows_the_spn() {
        let mut report = passing_report();
        for check in &mut report.checks {
            if check.id == CheckId::ConnectionAttempt {
                check.fields.push(Field::identifier(
                    "spn",
                    "MSSQLSvc/db01.contoso.com:1433",
                    Category::Spn,
                ));
                check
                    .fields
                    .push(Field::plain("kerberosTicketCache", "notFound"));
            }
        }
        let text = text(&report);
        assert!(
            text.contains("; SPN MSSQLSvc/db01.contoso.com:1433; ticket cache notFound"),
            "{text}"
        );
        let json = json(&report).unwrap();
        assert!(
            json.contains(
                "\"spn\": \"MSSQLSvc/db01.contoso.com:1433\", \"kerberosTicketCache\": \"notFound\""
            ),
            "{json}"
        );
    }

    /// The SPN's source, the package asked for and the one negotiated are
    /// shown; whether the negotiation completed and the retry without an SPN
    /// are booleans in JSON; the server's scheme is the session's.
    #[test]
    fn the_security_context_evidence_is_shown() {
        let mut report = passing_report();
        for check in &mut report.checks {
            match check.id {
                CheckId::ConnectionAttempt => {
                    check.fields.push(Field::identifier(
                        "spn",
                        "MSSQLSvc/db01.contoso.com:1433",
                        Category::Spn,
                    ));
                    for (key, value) in [
                        ("spnSource", "derived"),
                        ("securityPackage", "Negotiate"),
                        ("negotiatedPackage", "NTLM"),
                        ("negotiationComplete", "false"),
                        ("retriedWithoutSpn", "true"),
                    ] {
                        check.fields.push(Field::plain(key, value));
                    }
                }
                CheckId::SessionValidation => {
                    check.fields.push(Field::plain("authScheme", "NTLM"));
                }
                _ => {}
            }
        }
        let text = text(&report);
        assert!(
            text.contains(
                "; SPN MSSQLSvc/db01.contoso.com:1433 (derived); security package Negotiate; \
                 negotiated NTLM (incomplete); retried without an SPN"
            ),
            "{text}"
        );
        assert!(text.contains("authentication scheme NTLM"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let checks = elements(&json, "check");
        let attempt = checks
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "connectionAttempt")
            .unwrap();
        assert_eq!(attempt["spnSource"], "derived");
        assert_eq!(attempt["negotiationComplete"], false);
        assert_eq!(attempt["retriedWithoutSpn"], true);
    }

    /// The credentials read are shown as the client read them: a cache's
    /// type, the ticket-granting ticket's state, principal (a label), end and
    /// encryption types, and the service ticket with its key version; a
    /// Windows logon session's type, package and account (a label).
    #[test]
    fn the_kerberos_credentials_read_are_shown() {
        let mut report = passing_report();
        for check in &mut report.checks {
            if check.id == CheckId::ConnectionAttempt {
                for (key, value) in [
                    ("kerberosTicketCache", "found"),
                    ("kerberosCredentialsSource", "KRB5CCNAME"),
                    ("kerberosCacheType", "KCM"),
                    ("ticketGrantingTicket", "expired"),
                ] {
                    check.fields.push(Field::plain(key, value));
                }
                check.fields.push(Field::identifier(
                    "kerberosPrincipal",
                    "alice@CONTOSO.COM",
                    Category::User,
                ));
                for (key, value) in [
                    ("tgtEndTime", "2026-11-20T08:15:00Z"),
                    ("tgtEncryptionType", "aes256-cts-hmac-sha1-96"),
                    ("tgtSessionKeyType", "aes128-cts-hmac-sha1-96"),
                    ("serviceTicket", "found"),
                    ("serviceTicketEncryptionType", "rc4-hmac"),
                    ("serviceTicketSessionKeyType", "aes256-cts-hmac-sha1-96"),
                    ("serviceTicketKeyVersion", "3"),
                ] {
                    check.fields.push(Field::plain(key, value));
                }
            }
        }
        let shown = text(&report);
        for part in [
            "; ticket cache found; credentials cache KCM named by KRB5CCNAME; ticket-granting \
             ticket expired for user-",
            "; ticket-granting ticket ended 2026-11-20T08:15:00Z, aes256-cts-hmac-sha1-96 with \
             session key aes128-cts-hmac-sha1-96; service ticket found, rc4-hmac (key version 3) \
             with session key aes256-cts-hmac-sha1-96",
        ] {
            assert!(shown.contains(part), "{shown}");
        }
        assert!(!shown.contains("alice"), "{shown}");
        let json: serde_json::Value = serde_json::from_str(&json(&report).unwrap()).unwrap();
        let checks = elements(&json, "check");
        let attempt = checks
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "connectionAttempt")
            .unwrap();
        assert!(
            attempt["kerberosPrincipal"]
                .as_str()
                .is_some_and(|label| label.starts_with("user-")),
            "{attempt}"
        );
        assert_eq!(attempt["serviceTicketKeyVersion"], 3);

        let mut windows = passing_report();
        for check in &mut windows.checks {
            if check.id == CheckId::ConnectionAttempt {
                for (key, value) in [
                    ("kerberosTicketCache", "notApplicable"),
                    ("kerberosCredentialsSource", "logonSession"),
                    ("logonType", "interactive"),
                    ("logonPackage", "Kerberos"),
                ] {
                    check.fields.push(Field::plain(key, value));
                }
                check.fields.push(Field::identifier(
                    "logonAccount",
                    r"CONTOSO\alice",
                    Category::User,
                ));
                check
                    .fields
                    .push(Field::plain("ticketGrantingTicket", "absent"));
                check.fields.push(Field::plain("serviceTicket", "notFound"));
            }
        }
        let shown = text(&windows);
        for part in [
            "; ticket cache notApplicable; interactive logon through Kerberos as user-",
            "; ticket-granting ticket not found; service ticket not found",
        ] {
            assert!(shown.contains(part), "{shown}");
        }

        // The text report says each state and logon type in plain words; the
        // JSON report keeps the values.
        let mut tokens = passing_report();
        for check in &mut tokens.checks {
            if check.id == CheckId::ConnectionAttempt {
                for (key, value) in [
                    ("kerberosCredentialsSource", "logonSession"),
                    ("logonType", "newCredentials"),
                    ("logonPackage", "Negotiate"),
                    ("ticketGrantingTicket", "notYetValid"),
                ] {
                    check.fields.push(Field::plain(key, value));
                }
            }
        }
        let shown = text(&tokens);
        assert!(
            shown.contains(
                "; new credentials logon through Negotiate; ticket-granting ticket not yet valid"
            ),
            "{shown}"
        );
        for token in ["newCredentials", "notYetValid"] {
            assert!(!shown.contains(token), "{shown}");
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&super::json(&tokens).unwrap()).unwrap();
        let checks = elements(&parsed, "check");
        let attempt = checks
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "connectionAttempt")
            .unwrap();
        assert_eq!(attempt["logonType"], "newCredentials");
        assert_eq!(attempt["ticketGrantingTicket"], "notYetValid");
    }

    /// A security package's status is shown in hex, as its documentation
    /// writes it, next to its name.
    #[test]
    fn a_security_status_is_shown_in_hex() {
        let mut report = failing_report();
        let mut error =
            ErrorRecord::new("kerberos", CheckId::ConnectionAttempt, "Server not found");
        error.code = Some("KRB5KDC_ERR_S_PRINCIPAL_UNKNOWN".to_string());
        error.native_error = Some(-1_765_328_377);
        report.errors = vec![error];
        let text = text(&report);
        assert!(
            text.contains(
                "kerberos [KRB5KDC_ERR_S_PRINCIPAL_UNKNOWN; 0x96C73A07]: Server not found"
            ),
            "{text}"
        );
    }

    #[test]
    fn an_inconclusive_attempt_points_to_driver_tracing() {
        let mut report = failing_report();
        report.tracing_guide = Some(crate::diagnostics::TRACING_GUIDE);
        let text = text(&report);
        assert!(
            text.contains(
                "Driver tracing can show more than these checks; see https://go.microsoft.com/fwlink/?LinkId=2386408\n"
            ),
            "{text}"
        );
        let json = json(&report).unwrap();
        assert!(
            json.contains("\"tracingGuide\": \"https://go.microsoft.com/fwlink/?LinkId=2386408\""),
            "{json}"
        );
    }
}
