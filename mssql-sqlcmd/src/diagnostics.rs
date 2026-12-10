// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd diagnose`: checks, from the bottom up, that a connection to SQL
//! Server can be made, and reports where and why it fails.
//!
//! [`run`] follows the diagnostic depths of the sqlcmd specification, each
//! including the ones before it:
//!
//! | Depth | Checks |
//! |---|---|
//! | Connection input | parse the server given to `-S` ([`target`]) and read a `-G -P` access token file ([`entra`]), which can be on a network share; no name resolution, SQL Server Browser query or connection |
//! | Endpoint resolution | the client resolves the host name, and asks SQL Server Browser for a named instance's port; it stops there |
//! | Network reachability | the client also opens its transport (a TCP connection to the first address that accepts, and to every address after it, or a pipe); it stops there |
//! | Connection attempt | the client also logs in, with its pre-login, TLS and login phases |
//! | Session validation | a minimal query on the new session (the engine edition and the server's clock) |
//!
//! Session validation, the deepest, is the default. Checks run best effort: a
//! failed check skips only the checks that need its result, each skipped check
//! names what blocked it, and every resolved address is tried. Each check
//! reports a coverage state (`passed`, `diagnosed`, `classified`,
//! `inconclusive`, `skipped`, `notApplicable`), its duration on a monotonic
//! clock, its time limit, and what it found. The [`Report`] adds the findings (confirmed,
//! suspected, informational), the ordered error chain with its stable
//! identifiers, the specialist domain for a handoff, the execution status, the
//! diagnostic outcome and the exit code. [`report`] renders it as text or JSON,
//! for review before sharing: database and user names become labels unless
//! local detail is requested ([`redact`]).
//!
//! sqlcmd makes no network call of its own, other than reading an access token
//! file that is on a network share. `mssql-tds` makes one connection attempt,
//! as a normal run does (its name resolution, SQL Server Browser lookup,
//! protocol order, TCP connects or pipe, TLS and login), through its
//! diagnostic entry point, which stops where the depth asks and also connects
//! to the addresses after the one it uses. Its connect-stage spans
//! ([`stages`]) are the evidence: the checks are read from them and from how
//! the attempt ended. When the caller supplies its own driver connection
//! ([`driver`]), the connection attempt and session validation are made
//! through it and decide the result, as sqlcmd connects for a query: the
//! diagnostic connection then stops once its transport is open, and logs in
//! only to add evidence where the driver's errors leave the cause open. When
//! the driver connects, one more connection goes only as far as the TLS
//! handshake, never logging in, to read the server's certificate. The
//! password is used to log in and is never part of the report.

pub mod driver;
pub mod driver_text;
pub mod entra;
mod kerberos;
mod plain;
pub mod redact;
pub mod report;
pub mod stages;
pub mod target;

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mssql_tds::connection::client_context::{
    ClientContext, IPAddressPreference as TdsIpAddressPreference, TdsAuthenticationMethod,
    TransportContext,
};
use mssql_tds::connection::connect_stage;
use mssql_tds::connection::tds_client::{ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::{
    DiagnosticStop, TdsConnectionProvider,
};
use mssql_tds::core::{EncryptionOptions, EncryptionSetting, Version};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::error::Error;
use mssql_tds::message::login_options::ApplicationIntent as LoginApplicationIntent;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;

use crate::i18n;
use crate::server_info::RawServerInfo;
use redact::Category;
use stages::{ConnectStagesOnly, Stage, StageRecorder, Step};
use target::{Protocol, Target};

/// How to log in. Its `Debug` output never shows the password.
#[derive(Clone, PartialEq, Eq)]
pub enum Authentication {
    /// SQL Server authentication (`-U`/`-P`).
    SqlPassword { user: String, password: String },
    /// Windows authentication, or Kerberos off Windows (`-E`).
    Integrated,
    /// Microsoft Entra password authentication (`-G` with `-U`).
    EntraPassword { user: String, password: String },
    /// A Microsoft Entra access token that sqlcmd reads from `file`, the `-P`
    /// value (`-G -P` without `-U`).
    EntraAccessToken { file: String },
    /// Microsoft Entra integrated authentication (`-G` without `-U` or `-P`,
    /// `ActiveDirectoryIntegrated`): Microsoft Entra when the server's
    /// pre-login answer requires it on an encrypted connection, Windows
    /// authentication (Kerberos off Windows) otherwise, as the ODBC driver
    /// decides.
    EntraIntegrated,
    /// A login method from outside the ones above, named by the data source's
    /// `Authentication` keyword (e.g. `ActiveDirectoryMsi`). sqlcmd's ODBC
    /// driver logs in with it; diagnose does not evaluate it, makes no login
    /// of its own with it and assumes nothing about a login or password.
    Other { name: String },
}

fn own_connection_succeeded_skip() -> Skip {
    Skip::not_applicable(
        "diagnose.skip.own_connection_succeeded",
        "diagnose's preliminary checks did not prevent sqlcmd's own connection \
         from succeeding; its transport was not exposed",
        vec![],
    )
}

impl std::fmt::Debug for Authentication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Authentication::SqlPassword { user, .. } => f
                .debug_struct("SqlPassword")
                .field("user", user)
                .finish_non_exhaustive(),
            Authentication::Integrated => f.write_str("Integrated"),
            Authentication::EntraPassword { user, .. } => f
                .debug_struct("EntraPassword")
                .field("user", user)
                .finish_non_exhaustive(),
            Authentication::EntraAccessToken { .. } => {
                f.debug_struct("EntraAccessToken").finish_non_exhaustive()
            }
            Authentication::EntraIntegrated => f.write_str("EntraIntegrated"),
            Authentication::Other { name } => f.debug_struct("Other").field("name", name).finish(),
        }
    }
}
impl Authentication {
    /// The method's name, as the `--format json` document names it.
    pub fn name(&self) -> &str {
        match self {
            Authentication::SqlPassword { .. } => "SqlPassword",
            Authentication::Integrated => "Integrated",
            Authentication::EntraPassword { .. } => "ActiveDirectoryPassword",
            Authentication::EntraAccessToken { .. } => "ActiveDirectoryAccessToken",
            Authentication::EntraIntegrated => "ActiveDirectoryIntegrated",
            Authentication::Other { name } => name,
        }
    }

    /// The login name the method logs in with, when it has one.
    pub fn user(&self) -> Option<&str> {
        match self {
            Authentication::SqlPassword { user, .. }
            | Authentication::EntraPassword { user, .. } => Some(user),
            _ => None,
        }
    }

    /// Whether this is Microsoft Entra authentication (`-G`).
    pub fn is_entra(&self) -> bool {
        matches!(
            self,
            Authentication::EntraPassword { .. }
                | Authentication::EntraAccessToken { .. }
                | Authentication::EntraIntegrated
        )
    }

    /// Forgets the password, which is only for logging in.
    fn forget_password(&mut self) {
        if let Authentication::SqlPassword { password, .. }
        | Authentication::EntraPassword { password, .. } = self
        {
            *password = String::new();
        }
    }
}

/// How an `ActiveDirectoryIntegrated` login authenticated, as the ODBC driver
/// decides it from the server's pre-login answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntegratedChoice {
    /// Microsoft Entra: the server required it on an encrypted connection.
    Entra,
    /// Windows authentication (SSPI), Kerberos off Windows.
    Sspi,
}

impl IntegratedChoice {
    /// As the report's `authenticationUsed` names it.
    fn name(self) -> &'static str {
        match self {
            IntegratedChoice::Entra => "entra",
            IntegratedChoice::Sspi if cfg!(windows) => "windows",
            IntegratedChoice::Sspi => "kerberos",
        }
    }

    /// The choice a login stage of the diagnostic client recorded, when it
    /// made one.
    fn recorded(step: &Step) -> Option<Self> {
        match step.detail(connect_stage::AUTHENTICATION)? {
            connect_stage::AUTHENTICATION_ENTRA => Some(IntegratedChoice::Entra),
            connect_stage::AUTHENTICATION_SSPI => Some(IntegratedChoice::Sspi),
            _ => None,
        }
    }
}

const ENTRA_DOMAIN: &str = "security.authentication.entra";
const INTEGRATED_DOMAIN: &str = if cfg!(windows) {
    "security.authentication.windows"
} else {
    "security.authentication.kerberos"
};

/// The areas a login failure of `authentication` can be in: one, unless an
/// `ActiveDirectoryIntegrated` login's `choice` between Microsoft Entra and
/// SSPI is not known.
fn authentication_domains(
    authentication: &Authentication,
    choice: Option<IntegratedChoice>,
) -> &'static [&'static str] {
    match (authentication, choice) {
        (Authentication::SqlPassword { .. }, _) => &["security.authentication.sql"],
        (Authentication::Integrated, _)
        | (Authentication::EntraIntegrated, Some(IntegratedChoice::Sspi)) => &[INTEGRATED_DOMAIN],
        (Authentication::EntraPassword { .. } | Authentication::EntraAccessToken { .. }, _)
        | (Authentication::EntraIntegrated, Some(IntegratedChoice::Entra)) => &[ENTRA_DOMAIN],
        (Authentication::EntraIntegrated, None) => &[ENTRA_DOMAIN, INTEGRATED_DOMAIN],
        // Not modeled: the login can fail in the driver or at the server.
        (Authentication::Other { .. }, _) => &["client.driver", "target.sqlServer"],
    }
}

/// The area `domains` name: the one, or undetermined between them.
fn domain_of(domains: &[&'static str]) -> Domain {
    match *domains {
        [one] => Domain::specific(one),
        _ => Domain::undetermined(domains),
    }
}

/// Whether a login of `authentication` authenticates with SSPI (Kerberos off
/// Windows): `-E`, or an `ActiveDirectoryIntegrated` login whose `choice` was
/// SSPI.
fn uses_sspi(authentication: &Authentication, choice: Option<IntegratedChoice>) -> bool {
    match authentication {
        Authentication::Integrated => true,
        Authentication::EntraIntegrated => choice == Some(IntegratedChoice::Sspi),
        _ => false,
    }
}

/// Encryption, as sqlcmd's `-N` sets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encrypt {
    /// `-No`: encrypt the login, and the rest only if the server requires it.
    Optional,
    /// `-N`/`-Nm`, sqlcmd's default: encrypt everything after pre-login.
    Mandatory,
    /// `-Ns`: TDS 8.0, encrypt everything, pre-login included.
    Strict,
}

impl Encrypt {
    pub fn name(self) -> &'static str {
        match self {
            Encrypt::Optional => "optional",
            Encrypt::Mandatory => "mandatory",
            Encrypt::Strict => "strict",
        }
    }
}

/// The application intent, as sqlcmd's `-K` sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApplicationIntent {
    /// sqlcmd's default.
    #[default]
    ReadWrite,
    /// `-K ReadOnly`.
    ReadOnly,
}

impl ApplicationIntent {
    pub fn name(self) -> &'static str {
        match self {
            ApplicationIntent::ReadWrite => "readWrite",
            ApplicationIntent::ReadOnly => "readOnly",
        }
    }
}

/// The order the driver tries a host's IPv4 and IPv6 addresses in, as the
/// data source's `IpAddressPreference` sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpAddressPreference {
    /// Not given: the driver's default, IPv4 first.
    #[default]
    Default,
    IPv4First,
    IPv6First,
    UsePlatformDefault,
}

impl IpAddressPreference {
    pub fn name(self) -> &'static str {
        match self {
            IpAddressPreference::Default => "default",
            IpAddressPreference::IPv4First => "IPv4First",
            IpAddressPreference::IPv6First => "IPv6First",
            IpAddressPreference::UsePlatformDefault => "UsePlatformDefault",
        }
    }
}

/// Where a resolved connection setting came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingSource {
    CommandLine,
    Environment,
    /// The ODBC data source (DSN) that `-D` makes `-S` name (Linux and macOS).
    Dsn,
    Default,
}

impl SettingSource {
    pub fn name(self) -> &'static str {
        match self {
            SettingSource::CommandLine => "commandLine",
            SettingSource::Environment => "environment",
            SettingSource::Dsn => "dsn",
            SettingSource::Default => "default",
        }
    }
}

/// The source for one resolved connection setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingOrigin {
    pub source: SettingSource,
    pub name: Option<String>,
}

impl SettingOrigin {
    pub fn command_line(name: impl Into<String>) -> Self {
        Self {
            source: SettingSource::CommandLine,
            name: Some(name.into()),
        }
    }

    pub fn environment(name: impl Into<String>) -> Self {
        Self {
            source: SettingSource::Environment,
            name: Some(name.into()),
        }
    }

    pub fn default_source() -> Self {
        Self {
            source: SettingSource::Default,
            name: None,
        }
    }

    /// A setting the data source `name` (`-D`) supplied.
    pub fn dsn(name: impl Into<String>) -> Self {
        Self {
            source: SettingSource::Dsn,
            name: Some(name.into()),
        }
    }

    pub fn text_name(&self) -> &str {
        self.name.as_deref().unwrap_or("default")
    }
}

/// Sources for resolved connection settings. Fields left as `None` are not
/// reported, so older callers that do not know about sources keep their output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingSources {
    pub server: Option<SettingOrigin>,
    pub database: Option<SettingOrigin>,
    pub user: Option<SettingOrigin>,
    pub authentication: Option<SettingOrigin>,
    pub encrypt: Option<SettingOrigin>,
    pub trust_server_certificate: Option<SettingOrigin>,
    pub host_name_in_certificate: Option<SettingOrigin>,
    pub login_timeout: Option<SettingOrigin>,
    pub application_intent: Option<SettingOrigin>,
    pub multi_subnet_failover: Option<SettingOrigin>,
    pub packet_size: Option<SettingOrigin>,
    pub dedicated_admin: Option<SettingOrigin>,
    pub workstation_name: Option<SettingOrigin>,
    pub server_spn: Option<SettingOrigin>,
    pub attach_db_file: Option<SettingOrigin>,
    pub server_certificate: Option<SettingOrigin>,
    pub failover_partner: Option<SettingOrigin>,
    pub ip_address_preference: Option<SettingOrigin>,
    pub transparent_network_ip_resolution: Option<SettingOrigin>,
}

impl SettingSources {
    /// The data source (`-D`) that supplied the setting `field` picks, when one
    /// did.
    pub fn dsn_name(&self, field: impl Fn(&Self) -> &Option<SettingOrigin>) -> Option<String> {
        match field(self) {
            Some(SettingOrigin {
                source: SettingSource::Dsn,
                name: Some(name),
            }) => Some(name.clone()),
            _ => None,
        }
    }

    pub fn is_empty(&self) -> bool {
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
            && self.dedicated_admin.is_none()
            && self.workstation_name.is_none()
            && self.server_spn.is_none()
            && self.attach_db_file.is_none()
            && self.server_certificate.is_none()
            && self.failover_partner.is_none()
            && self.ip_address_preference.is_none()
            && self.transparent_network_ip_resolution.is_none()
    }
}

/// The ODBC data source (DSN) that `-D` makes `-S` name, as native sqlcmd
/// resolved it from the user and system `odbc.ini` (Linux and macOS; sqlcmd on
/// Windows treats `-D` as obsolete).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dsn {
    /// The data source name given to `-S`.
    pub name: String,
    pub status: DsnStatus,
}

/// What native sqlcmd found for the data source given with `-D`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsnStatus {
    /// Found: the settings it supplied carry [`SettingSource::Dsn`].
    Found,
    /// No data source of that name, with a driver, in the user or system
    /// `odbc.ini`: the driver manager cannot load a driver for it.
    NotFound,
    /// Found, but it names no server: as the driver does then, the data
    /// source name is the server (the request's `server`, from the default).
    NoServer,
}

/// How far the diagnosis goes. Each depth includes the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    ConnectionInput,
    EndpointResolution,
    NetworkReachability,
    ConnectionAttempt,
    SessionValidation,
}

impl Depth {
    pub const ALL: [Depth; 5] = [
        Depth::ConnectionInput,
        Depth::EndpointResolution,
        Depth::NetworkReachability,
        Depth::ConnectionAttempt,
        Depth::SessionValidation,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Depth::ConnectionInput => "connectionInput",
            Depth::EndpointResolution => "endpointResolution",
            Depth::NetworkReachability => "networkReachability",
            Depth::ConnectionAttempt => "connectionAttempt",
            Depth::SessionValidation => "sessionValidation",
        }
    }

    pub fn title_in(self, locale: &str) -> String {
        i18n::tr_for_locale(
            locale,
            match self {
                Depth::ConnectionInput => "diagnose.depth.connection_input",
                Depth::EndpointResolution => "diagnose.depth.endpoint_resolution",
                Depth::NetworkReachability => "diagnose.depth.network_reachability",
                Depth::ConnectionAttempt => "diagnose.depth.connection_attempt",
                Depth::SessionValidation => "diagnose.depth.session_validation",
            },
            &[],
        )
    }
}

/// What to check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The server as given to `-S`.
    pub server: String,
    pub database: Option<String>,
    pub authentication: Authentication,
    pub encrypt: Encrypt,
    /// `-C`: accept the server's certificate without validating it.
    pub trust_server_certificate: bool,
    /// `-F`: the name the server's certificate must carry.
    pub host_name_in_certificate: Option<String>,
    /// `-l`, in seconds. 0 uses sqlcmd's default of 8.
    pub login_timeout_seconds: u32,
    /// The deepest checks to run.
    pub depth: Depth,
    /// Whether the user chose the depth (otherwise it is the default).
    pub depth_selected: bool,
    /// Show database and user names as they are, instead of labels.
    pub local_detail: bool,
    /// Why the request is invalid, when sqlcmd rejected it: nothing runs.
    pub invalid: Option<String>,
    /// Where resolved non-secret connection settings came from.
    pub sources: SettingSources,
    /// The data source `-D` names, when it was given. When it was found,
    /// `server` is the server it names; otherwise `server` is empty.
    pub dsn: Option<Dsn>,
    /// sqlcmd's own driver connection: when given, it makes the connection
    /// attempt and session validation, and mssql-tds only adds evidence.
    pub driver: Option<driver::DriverHook>,
    /// `-K`: the application intent.
    pub application_intent: ApplicationIntent,
    /// `-M`: MultiSubnetFailover, which connects to every address of the
    /// server at once, over TCP only.
    pub multi_subnet_failover: bool,
    /// `-a`, in bytes; `None` for the client's default.
    pub packet_size: Option<u16>,
    /// `-A`: a dedicated administrator connection. sqlcmd puts `admin:`
    /// before the server, unless a data source (`-D`) names it.
    pub dedicated_admin: bool,
    /// `-H`: the workstation name sent at login; `None` for this computer's.
    pub workstation_name: Option<String>,
    /// The data source's `ServerSPN`: the SPN to use for Kerberos.
    pub server_spn: Option<String>,
    /// The data source's `AttachDBFileName`: a database file to attach.
    pub attach_db_file: Option<String>,
    /// `-J` or the data source's `ServerCertificate`: a file holding the
    /// certificate the server must present.
    pub server_certificate: Option<String>,
    /// The data source's `Failover_Partner`: shown, but the diagnostic client
    /// does not fail over to it.
    pub failover_partner: Option<String>,
    /// The data source's `IpAddressPreference`.
    pub ip_address_preference: IpAddressPreference,
    /// The data source's `TransparentNetworkIPResolution` (`Some(true)` for
    /// `Enabled`): shown, but the diagnostic client does not model it.
    pub transparent_network_ip_resolution: Option<bool>,
    /// The data source sets `ClientCertificate` (mutual TLS), which the
    /// diagnostic client does not support: it makes no TLS handshake of its
    /// own. Only whether it is set: its value can carry the private key's
    /// password and is never given. The source is the data source, `dsn`.
    pub client_certificate_set: bool,
}

impl Request {
    /// Whether the diagnostic client may log in: not with a login method it
    /// does not model, nor where it would need a TLS handshake with a client
    /// certificate it does not support. Then only sqlcmd's own driver
    /// connection evaluates the login.
    fn logs_in_itself(&self) -> bool {
        !matches!(self.authentication, Authentication::Other { .. }) && !self.client_certificate_set
    }

    fn dedicated_admin_effective(&self) -> bool {
        self.dedicated_admin && self.dsn.is_none()
    }

    /// The server as sqlcmd gives it to its driver: with `-A`, `admin:`
    /// before it, unless a data source (`-D`) names the server, which sqlcmd
    /// then does not change.
    fn driver_server(&self) -> String {
        let server = self.server.trim();
        if self.dedicated_admin_effective() {
            format!("admin:{server}")
        } else {
            server.to_string()
        }
    }

    /// The outer bound around the connection attempt: the client's own time
    /// limits, which are whole seconds, and the connects to the other
    /// addresses that follow them.
    fn attempt_bound(&self) -> Duration {
        self.timeout() * 2 + Duration::from_secs(1)
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(match self.login_timeout_seconds {
            0 => 8,
            seconds => seconds,
        }))
    }

    fn timeout_ms(&self) -> u64 {
        u64::try_from(self.timeout().as_millis()).unwrap_or(u64::MAX)
    }
}

/// A server certificate that expires within this many days is mentioned.
const CERTIFICATE_EXPIRY_WARNING_DAYS: i64 = 30;

/// Whether a server certificate is valid at a moment, by this computer's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CertificateValidity {
    Valid,
    Expired,
    NotYetValid,
}

impl CertificateValidity {
    fn at(now: i64, not_before: i64, not_after: i64) -> Self {
        if now < not_before {
            Self::NotYetValid
        } else if now > not_after {
            Self::Expired
        } else {
            Self::Valid
        }
    }

    /// The name in the `certificateValidity` field.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Expired => "expired",
            Self::NotYetValid => "notYetValid",
        }
    }
}

/// The date (`2056-11-25`) of a UTC timestamp (`2056-11-25T21:33:51.000Z`).
pub(crate) fn date_of(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

/// The check field that carries the reason of a TLS failure for the
/// text report's row (see [`plain::tls_row_reason`]); the JSON leaves it out.
const TLS_ROW_REASON: &str = "tlsRowReason";

/// The fields of the diagnostic client's own attempt that are shown on the
/// check of sqlcmd's driver after the driver failed, in the order shown. A
/// field `connection_attempt`, `redirect_evidence` or `certificate_evidence`
/// produces is dropped on that path unless it is named here.
const DRIVER_EVIDENCE_FIELDS: [&str; 19] = [
    "failedPhase",
    "tlsFailure",
    TLS_ROW_REASON,
    "fedAuthRequired",
    "redirected",
    "redirectTarget",
    "redirects",
    "redirectTcp",
    "certificateSubject",
    "certificateSan",
    "certificateNotBefore",
    "certificateNotAfter",
    "certificateValidity",
    "certificateExpiresInDays",
    "certificateExpectedName",
    "certificateNameMatches",
    "certificateChainValidated",
    "certificateNameValidated",
    "certificatePinned",
];

/// The link to driver-tracing guidance for `sqlcmd diagnose`, given when the
/// client's own evidence cannot explain a failure. It is a Microsoft FWLink so
/// its target can change without a new release.
pub const TRACING_GUIDE: &str = "https://go.microsoft.com/fwlink/?LinkId=2386408";

/// How long SQL Server Browser's lookup, resolving the server's name
/// included, has to answer. `-l` does not shorten it: the client applies its
/// login time limit only after the lookup.
const BROWSER_TIMEOUT_MS: u64 = 2000;

/// The port the client connects a dedicated administrator connection to.
const DAC_PORT: u16 = 1434;

/// The list separator of `locale` (`, ` in English).
fn list_separator(locale: &str) -> String {
    i18n::tr_for_locale(locale, "diagnose.list.separator", &[])
}

/// An error about one address: `{address}:{port}: {message}`.
fn address_message(address: &str, port: u16, message: &LocalizedText) -> LocalizedText {
    LocalizedText::new_with_args(
        "diagnose.error.tcp_address_port",
        format!("{address}:{port}: {}", message.render("en-US")),
        vec![
            LocalizedArg::text("address", address.to_string()),
            LocalizedArg::text("port", port.to_string()),
            LocalizedArg::localized_text("message", message),
        ],
    )
}

/// Why the TCP checks do not apply, when the client used a pipe.
fn not_tcp_skip() -> Skip {
    Skip::not_applicable(
        "diagnose.skip.not_tcp",
        "the connection does not use TCP",
        vec![],
    )
}

/// Why the TCP checks do not apply, when the client used shared memory
/// without a protocol prefix.
fn shared_memory_first_skip() -> Skip {
    Skip::not_applicable(
        "diagnose.skip.shared_memory_first",
        "without a protocol prefix sqlcmd connects to this computer over shared memory first",
        vec![],
    )
}

/// Why the TCP checks do not apply, when TCP did not connect and the pipe
/// the protocol order moved to opened.
fn not_on_the_path_skip() -> Skip {
    Skip::not_applicable(
        "diagnose.skip.not_on_the_path",
        "sqlcmd's connection did not use TCP",
        vec![],
    )
}

/// Why the TCP checks do not apply, when sqlcmd's own driver connected over
/// another transport.
fn own_connection_not_tcp_skip() -> Skip {
    Skip::not_applicable(
        "diagnose.skip.own_connection_not_tcp",
        "sqlcmd's own connection did not use TCP",
        vec![],
    )
}

/// Kerberos rejects tickets whose clock differs from the server's by more than
/// this, by default.
const KERBEROS_CLOCK_TOLERANCE_MS: i64 = 5 * 60 * 1000;

/// `spnSource` of an SPN a client recorded requesting at login.
const SPN_REQUESTED: &str = "requested";
/// `spnSource` of an SPN diagnose derived from the endpoint, as the
/// diagnostic client would, without a login that requested it.
const SPN_DERIVED: &str = "derived";
/// `spnSource`, on the check of sqlcmd's own driver connection, of the SPN
/// the diagnostic client requested in the login it made for evidence.
const SPN_DIAGNOSTIC_CLIENT: &str = "diagnosticClient";
/// `spnSource`, on the check of sqlcmd's own driver connection, of the given
/// `ServerSPN`, which the driver is given too.
const SPN_SERVER_SPN: &str = "serverSpn";

/// A check of the connection path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckId {
    ConnectionInput,
    NameResolution,
    InstanceResolution,
    TcpConnect,
    ConnectionAttempt,
    SessionValidation,
}

impl CheckId {
    const ORDER: [CheckId; 6] = [
        CheckId::ConnectionInput,
        CheckId::NameResolution,
        CheckId::InstanceResolution,
        CheckId::TcpConnect,
        CheckId::ConnectionAttempt,
        CheckId::SessionValidation,
    ];

    pub fn name(self) -> &'static str {
        match self {
            CheckId::ConnectionInput => "connectionInput",
            CheckId::NameResolution => "nameResolution",
            CheckId::InstanceResolution => "instanceResolution",
            CheckId::TcpConnect => "tcpConnect",
            CheckId::ConnectionAttempt => "connectionAttempt",
            CheckId::SessionValidation => "sessionValidation",
        }
    }

    pub fn title_in(self, locale: &str) -> String {
        i18n::tr_for_locale(
            locale,
            match self {
                CheckId::ConnectionInput => "diagnose.check.connection_input",
                CheckId::NameResolution => "diagnose.check.name_resolution",
                CheckId::InstanceResolution => "diagnose.check.instance_resolution",
                CheckId::TcpConnect => "diagnose.check.tcp_connect",
                CheckId::ConnectionAttempt => "diagnose.check.connection_attempt",
                CheckId::SessionValidation => "diagnose.check.session_validation",
            },
            &[],
        )
    }

    /// The depth the check belongs to.
    pub fn depth(self) -> Depth {
        match self {
            CheckId::ConnectionInput => Depth::ConnectionInput,
            CheckId::NameResolution | CheckId::InstanceResolution => Depth::EndpointResolution,
            CheckId::TcpConnect => Depth::NetworkReachability,
            CheckId::ConnectionAttempt => Depth::ConnectionAttempt,
            CheckId::SessionValidation => Depth::SessionValidation,
        }
    }
}

/// A catalog-backed human string with named display arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalizedText {
    id: Option<&'static str>,
    english: String,
    args: Vec<LocalizedArg>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalizedArg {
    name: &'static str,
    value: LocalizedValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalizedValue {
    Text(String),
    Message {
        id: &'static str,
        english: String,
        args: Vec<LocalizedArg>,
    },
    Joined {
        values: Vec<String>,
        separator_id: &'static str,
    },
}

impl LocalizedArg {
    fn text(name: &'static str, value: String) -> Self {
        Self {
            name,
            value: LocalizedValue::Text(value),
        }
    }

    fn message(name: &'static str, id: &'static str, english: &'static str) -> Self {
        Self::message_with_args(name, id, english, Vec::new())
    }

    fn message_with_args(
        name: &'static str,
        id: &'static str,
        english: impl Into<String>,
        args: Vec<LocalizedArg>,
    ) -> Self {
        Self {
            name,
            value: LocalizedValue::Message {
                id,
                english: english.into(),
                args,
            },
        }
    }

    fn joined(name: &'static str, values: Vec<String>, separator_id: &'static str) -> Self {
        Self {
            name,
            value: LocalizedValue::Joined {
                values,
                separator_id,
            },
        }
    }

    fn localized_text(name: &'static str, text: &LocalizedText) -> Self {
        match text.id {
            Some(id) => Self::message_with_args(name, id, text.render("en-US"), text.args.clone()),
            None => Self::text(name, text.render("en-US")),
        }
    }

    fn render(&self, locale: &str) -> String {
        match &self.value {
            LocalizedValue::Text(value) => value.clone(),
            LocalizedValue::Message { id, english, args } => {
                let rendered = LocalizedText::render_catalog_message(id, args, locale);
                debug_assert_eq!(
                    LocalizedText::render_catalog_message(id, args, "en-US"),
                    english.as_str(),
                    "inline English for {id} has drifted from the en-US catalog"
                );
                rendered
            }
            LocalizedValue::Joined {
                values,
                separator_id,
            } => {
                let separator = i18n::tr_for_locale(locale, separator_id, &[]);
                values.join(&separator)
            }
        }
    }
}

impl LocalizedText {
    pub fn new(
        id: &'static str,
        english: impl Into<String>,
        args: Vec<(&'static str, String)>,
    ) -> Self {
        Self::new_with_args(
            id,
            english,
            args.into_iter()
                .map(|(name, value)| LocalizedArg::text(name, value))
                .collect(),
        )
    }

    fn new_with_args(
        id: &'static str,
        english: impl Into<String>,
        args: Vec<LocalizedArg>,
    ) -> Self {
        let english = english.into();
        debug_assert_eq!(
            Self::render_catalog_message(id, &args, "en-US"),
            english,
            "inline English for {id} has drifted from the en-US catalog"
        );
        Self {
            id: Some(id),
            english,
            args,
        }
    }

    pub fn literal(text: impl Into<String>) -> Self {
        Self {
            id: None,
            english: text.into(),
            args: Vec::new(),
        }
    }

    /// Text as it came, from outside sqlcmd's catalog.
    fn is_literal(&self) -> bool {
        self.id.is_none()
    }

    /// Text that is, or quotes in its own sentence, words from outside
    /// sqlcmd (the operating system's), which may hold names sqlcmd cannot
    /// recognize.
    fn quotes_outside_text(&self) -> bool {
        self.is_literal() || self.id == Some(plain::CERTIFICATE_FILE_UNREADABLE)
    }

    pub fn render(&self, locale: &str) -> String {
        let Some(id) = self.id else {
            return self.english.clone();
        };
        Self::render_catalog_message(id, &self.args, locale)
    }

    pub fn contains(&self, needle: &str) -> bool {
        self.render("en-US").contains(needle)
    }

    fn render_catalog_message(id: &str, args: &[LocalizedArg], locale: &str) -> String {
        let rendered_args: Vec<String> = args.iter().map(|arg| arg.render(locale)).collect();
        let args: Vec<(&str, &dyn std::fmt::Display)> = args
            .iter()
            .zip(&rendered_args)
            .map(|(arg, value)| (arg.name, value as &dyn std::fmt::Display))
            .collect();
        i18n::tr_for_locale(locale, id, &args)
    }
}

impl std::fmt::Display for LocalizedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render("en-US"))
    }
}

impl From<String> for LocalizedText {
    fn from(value: String) -> Self {
        Self::literal(value)
    }
}

impl From<&str> for LocalizedText {
    fn from(value: &str) -> Self {
        Self::literal(value)
    }
}

impl From<&target::ParseError> for LocalizedText {
    fn from(error: &target::ParseError) -> Self {
        let args: Vec<LocalizedArg> = error
            .message_args()
            .into_iter()
            .map(|(name, value)| LocalizedArg::text(name, value))
            .collect();
        let english = LocalizedText::render_catalog_message(error.message_id(), &args, "en-US");
        LocalizedText::new_with_args(error.message_id(), english, args)
    }
}

/// How conclusively a check ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// The check ran and its phase works.
    Passed,
    /// The check failed, and stable evidence identifies the failure.
    Diagnosed,
    /// The check failed, and the failure was classified from weaker evidence
    /// (e.g. error text).
    Classified,
    /// The check could not establish whether its phase works.
    Inconclusive,
    /// The check did not run; [`Check::skip`] says why.
    Skipped,
    /// The check does not apply to this target.
    NotApplicable,
}

impl Coverage {
    pub fn name(self) -> &'static str {
        match self {
            Coverage::Passed => "passed",
            Coverage::Diagnosed => "diagnosed",
            Coverage::Classified => "classified",
            Coverage::Inconclusive => "inconclusive",
            Coverage::Skipped => "skipped",
            Coverage::NotApplicable => "notApplicable",
        }
    }

    fn failed(self) -> bool {
        matches!(
            self,
            Coverage::Diagnosed | Coverage::Classified | Coverage::Inconclusive
        )
    }
}

/// Why a check did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// An earlier check whose result it needs did not succeed.
    BlockedBy(CheckId),
    /// A named instance has no confirmed port: SQL Server Browser gave none.
    /// Instance resolution blocks the check, and asks for an explicit
    /// `host,port` ([REQUIRES_EXPLICIT_PORT]).
    PortRequired,
    /// Why the check does not apply.
    NotApplicable(LocalizedText),
    /// The diagnosis was canceled before the check finished.
    Canceled,
    /// sqlcmd diagnose cannot complete the check yet: it lacks what the check
    /// needs, which the text names. The execution is partial.
    NotSupported(LocalizedText),
}

/// The field of a check that names what the user must give before the checks
/// it blocks can run.
pub(crate) const REQUIRES: &str = "requires";
/// [REQUIRES] on instance resolution when SQL Server Browser gave a named
/// instance no usable port: an explicit `host,port`.
pub(crate) const REQUIRES_EXPLICIT_PORT: &str = "explicitPort";
/// The field of instance resolution that names the request SQL Server Browser
/// was sent when it was not the instance request: `dac`, for a dedicated
/// administrator connection's port. Without an `instance` field it is a
/// default instance's, asked once port 1434 did not connect.
pub(crate) const BROWSER_REQUEST: &str = "browserRequest";

impl Skip {
    fn not_applicable(
        id: &'static str,
        english: &'static str,
        args: Vec<(&'static str, String)>,
    ) -> Self {
        Self::NotApplicable(LocalizedText::new(id, english, args))
    }
}

/// A value a check found, with the kind of identifier it is, if it is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub key: &'static str,
    pub value: String,
    pub category: Option<Category>,
}

impl Field {
    fn plain(key: &'static str, value: impl Into<String>) -> Self {
        Self {
            key,
            value: value.into(),
            category: None,
        }
    }

    fn identifier(key: &'static str, value: impl Into<String>, category: Category) -> Self {
        Self {
            key,
            value: value.into(),
            category: Some(category),
        }
    }
}

/// What a TCP connect to one address came to, as the operating system
/// reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpResult {
    Connected,
    Refused,
    TimedOut,
    HostUnreachable,
    NetworkUnreachable,
    Reset,
    Failed,
    /// Not tried: the attempt ended (its time limit spent on earlier
    /// addresses, or a failure that stopped it) before this one.
    NotAttempted,
}

impl TcpResult {
    pub fn name(self) -> &'static str {
        match self {
            TcpResult::Connected => "connected",
            TcpResult::Refused => "refused",
            TcpResult::TimedOut => "timedOut",
            TcpResult::HostUnreachable => "hostUnreachable",
            TcpResult::NetworkUnreachable => "networkUnreachable",
            TcpResult::Reset => "reset",
            TcpResult::Failed => "failed",
            TcpResult::NotAttempted => "notAttempted",
        }
    }

    fn from_io(error: &std::io::Error) -> Self {
        Self::from_fields(
            Some(format!("{:?}", error.kind()).as_str()),
            error.raw_os_error(),
        )
    }

    /// The result from a failed connect's error kind (as `Debug` names it)
    /// and operating-system code, as the client's TCP stage records them.
    fn from_fields(kind: Option<&str>, os_error: Option<i32>) -> Self {
        match kind {
            Some("ConnectionRefused") => TcpResult::Refused,
            Some("TimedOut") => TcpResult::TimedOut,
            Some("HostUnreachable") => TcpResult::HostUnreachable,
            Some("NetworkUnreachable") => TcpResult::NetworkUnreachable,
            Some("ConnectionReset") => TcpResult::Reset,
            _ => os_error.map_or(TcpResult::Failed, tcp_result_from_code),
        }
    }
}

/// The connect result for an operating-system error code the error kind did
/// not name. The numbers differ by platform (61 is a refusal on macOS but
/// ENODATA on Linux), so each platform matches only its own.
fn tcp_result_from_code(code: i32) -> TcpResult {
    // (refused, timed out, host unreachable, network unreachable)
    let (refused, timed_out, host, network) = if cfg!(windows) {
        (10061, 10060, 10065, 10051)
    } else if cfg!(target_os = "macos") {
        (61, 60, 65, 51)
    } else {
        (111, 110, 113, 101)
    };
    match code {
        c if c == refused => TcpResult::Refused,
        c if c == timed_out => TcpResult::TimedOut,
        c if c == host => TcpResult::HostUnreachable,
        c if c == network => TcpResult::NetworkUnreachable,
        _ => TcpResult::Failed,
    }
}

/// How an established session's connection was lost, as the failed
/// operation's error shows it. It names how the connection ended, not who
/// ended it: SQL Server, a device in between or the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportLoss {
    /// The connection ended without an error: a read found its end.
    Closed,
    /// The connection was reset (WinSock 10054, `ECONNRESET`).
    Reset,
    /// The connection was aborted (WinSock 10053, `ECONNABORTED`).
    Aborted,
    /// A write found the connection gone (`EPIPE`, a broken pipe).
    BrokenPipe,
    /// Any other loss of the connection.
    CommunicationFailure,
}

impl TransportLoss {
    pub fn name(self) -> &'static str {
        match self {
            TransportLoss::Closed => "closed",
            TransportLoss::Reset => "reset",
            TransportLoss::Aborted => "aborted",
            TransportLoss::BrokenPipe => "brokenPipe",
            TransportLoss::CommunicationFailure => "communicationFailure",
        }
    }

    fn from_kind(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::UnexpectedEof => TransportLoss::Closed,
            std::io::ErrorKind::ConnectionReset => TransportLoss::Reset,
            std::io::ErrorKind::ConnectionAborted => TransportLoss::Aborted,
            std::io::ErrorKind::BrokenPipe => TransportLoss::BrokenPipe,
            _ => TransportLoss::CommunicationFailure,
        }
    }

    /// The loss for an operating-system code the error kind did not name;
    /// each platform matches only its own numbers.
    fn from_code(code: i32) -> Self {
        // (reset, aborted, broken pipe)
        let (reset, aborted, broken_pipe) = if cfg!(windows) {
            (10054, 10053, 109)
        } else if cfg!(target_os = "macos") {
            (54, 53, 32)
        } else {
            (104, 103, 32)
        };
        match code {
            c if c == reset => TransportLoss::Reset,
            c if c == aborted => TransportLoss::Aborted,
            c if c == broken_pipe => TransportLoss::BrokenPipe,
            _ => TransportLoss::CommunicationFailure,
        }
    }

    /// The loss an I/O error shows, with its operating-system code. A wrapper
    /// (a TLS stream's, for one) can hold the original error inside: each
    /// one is read, outermost first, so the original cause is kept.
    fn from_io(error: &std::io::Error) -> (Self, Option<i32>) {
        let mut chain = vec![error];
        while let Some(inner) = chain
            .last()
            .and_then(|e| e.get_ref())
            .and_then(|e| e.downcast_ref::<std::io::Error>())
        {
            chain.push(inner);
        }
        let os_error = chain.iter().find_map(|e| e.raw_os_error());
        let loss = chain
            .iter()
            .map(|e| Self::from_kind(e.kind()))
            .find(|loss| *loss != TransportLoss::CommunicationFailure)
            .or_else(|| os_error.map(Self::from_code))
            .unwrap_or(TransportLoss::CommunicationFailure);
        (loss, os_error)
    }

    /// The loss a session operation's `error` shows, with its operating
    /// system's code; `None` when the error is not a lost connection (SQL
    /// Server's own error, a time limit, a protocol error). The diagnostic
    /// client makes no retry (`connect_retry_count` is 0, which also turns
    /// off its session recovery), so the error is the first one.
    fn from_error(error: &Error) -> Option<(Self, Option<i32>)> {
        match error {
            Error::Io(io) => Some(Self::from_io(io)),
            // A read that found the connection's end.
            Error::ConnectionClosed(_) => Some((TransportLoss::Closed, None)),
            _ => None,
        }
    }
}
/// One TCP connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TcpAttempt {
    /// The address, with its IPv6 scope when it has one (`fe80::1%12`).
    pub address: String,
    pub port: u16,
    pub result: TcpResult,
    pub os_error: Option<i32>,
    pub duration_ms: u64,
}

/// One check as it ran.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub id: CheckId,
    pub coverage: Coverage,
    pub duration_ms: Option<u64>,
    /// How long the check was allowed to take, when it had a time limit.
    pub deadline_ms: Option<u64>,
    pub fields: Vec<Field>,
    /// TCP connect: one per address.
    pub attempts: Vec<TcpAttempt>,
    /// Connection attempt: its pre-login, TLS and login phases.
    pub subphases: Vec<Step>,
    pub skip: Option<Skip>,
    /// The handoff area when the check failed.
    pub domain: Option<Domain>,
}

impl Check {
    fn new(id: CheckId, coverage: Coverage) -> Self {
        Self {
            id,
            coverage,
            duration_ms: None,
            deadline_ms: None,
            fields: Vec::new(),
            attempts: Vec::new(),
            subphases: Vec::new(),
            skip: None,
            domain: None,
        }
    }

    fn skipped(id: CheckId, skip: Skip) -> Self {
        let coverage = match skip {
            Skip::NotApplicable(_) => Coverage::NotApplicable,
            _ => Coverage::Skipped,
        };
        Self {
            skip: Some(skip),
            ..Self::new(id, coverage)
        }
    }

    pub fn field(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.key == key)
            .map(|f| f.value.as_str())
    }
}

/// How certain a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Certainty {
    /// What was observed.
    Confirmed,
    /// A likely cause the evidence suggests but does not establish.
    Suspected,
    /// Context.
    Informational,
}

impl Certainty {
    pub fn name(self) -> &'static str {
        match self {
            Certainty::Confirmed => "confirmed",
            Certainty::Suspected => "suspected",
            Certainty::Informational => "informational",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub certainty: Certainty,
    pub check: CheckId,
    pub text: LocalizedText,
    /// The text quotes a message from outside sqlcmd (the operating system,
    /// the TLS library, the client), which may hold names sqlcmd cannot
    /// recognize and so cannot label.
    pub quotes_message: bool,
}

/// One error of the ordered error chain, with the identifiers it came with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorRecord {
    /// `sqlcmd`, `os`, `sqlBrowser`, `tls`, `sqlServer` or `client`.
    pub source: &'static str,
    pub check: CheckId,
    /// SQL Server's error number.
    pub number: Option<u32>,
    /// ODBC's signed native error code, including non-SQL Server failures.
    pub native_error: Option<i32>,
    pub state: Option<u8>,
    pub class: Option<i32>,
    /// The operating system's error code.
    pub os_error: Option<i32>,
    /// A stable symbolic identifier, e.g. `refused` or `invalidPort`.
    pub code: Option<String>,
    /// The words both reports show: plain, without the client library's or the
    /// platform's function names, hex statuses and Rust wrappers. The
    /// operating system's and the server's own words are kept as they are.
    pub message: LocalizedText,
    /// The client library's own text for a TLS failure, kept only to read the
    /// driver's wording from (see [`driver_text`]); no report shows it.
    pub library_text: Option<String>,
    /// What a normal sqlcmd run prints for the same event, in the ODBC
    /// driver's wording (see [`driver_text`]); `None` when it has no equivalent.
    pub text: Option<LocalizedText>,
    /// The ODBC SQLSTATE, for a record of sqlcmd's own driver connection.
    pub sql_state: Option<String>,
    /// The line sqlcmd prints for a record of its own driver connection,
    /// printed as it is.
    pub printed: Option<String>,
    /// From a transport sqlcmd then moved past, without a protocol prefix
    /// (TCP before named pipes): kept as evidence, but a normal run, which
    /// reports only the last transport's errors, would not print it.
    pub superseded: bool,
    /// The classification relied on the message text: lower confidence.
    pub from_message_text: bool,
}

impl ErrorRecord {
    fn new(source: &'static str, check: CheckId, message: impl Into<String>) -> Self {
        Self {
            source,
            check,
            number: None,
            native_error: None,
            state: None,
            class: None,
            os_error: None,
            code: None,
            message: LocalizedText::literal(message.into()),
            library_text: None,
            text: None,
            sql_state: None,
            printed: None,
            superseded: false,
            from_message_text: false,
        }
    }
}

/// The technical area for a support handoff; not a confirmed root cause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Domain {
    /// The most specific area the evidence supports, or `undetermined`.
    pub primary: &'static str,
    /// Possible areas when the primary is `undetermined`.
    pub candidates: Vec<&'static str>,
    /// The failed check that named it was diagnosed: its evidence is
    /// definite, so the report does not call the area unconfirmed.
    pub diagnosed: bool,
}

impl Domain {
    fn specific(primary: &'static str) -> Self {
        Self {
            primary,
            candidates: Vec::new(),
            diagnosed: false,
        }
    }

    fn undetermined(candidates: &[&'static str]) -> Self {
        Self {
            primary: "undetermined",
            candidates: candidates.to_vec(),
            diagnosed: false,
        }
    }
}

/// The outcome of the selected login method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthOutcome {
    Succeeded,
    Failed,
    NotEvaluated,
}

impl AuthOutcome {
    pub fn name(self) -> &'static str {
        match self {
            AuthOutcome::Succeeded => "succeeded",
            AuthOutcome::Failed => "failed",
            AuthOutcome::NotEvaluated => "notEvaluated",
        }
    }
}

/// What the server reported about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// The instance name the server gave itself (`@@SERVERNAME`).
    pub name: Option<String>,
    /// e.g. `17.0.4085`.
    pub version: Option<String>,
    pub database: String,
    /// Whether everything after login stays encrypted.
    /// `None` when it is not known (sqlcmd's own driver does not say).
    pub encrypted: Option<bool>,
    /// From session validation: `SERVERPROPERTY('EngineEdition')`.
    pub engine_edition: Option<i32>,
}

impl ServerInfo {
    /// The kind of target, from the engine edition (`SERVERPROPERTY('EngineEdition')`).
    /// Edition 11 is either Azure Synapse serverless SQL pool or Microsoft
    /// Fabric, which the edition alone cannot tell apart; an edition this
    /// version does not know is `unknown`, not guessed.
    pub fn target_type(&self) -> Option<&'static str> {
        self.engine_edition.map(|edition| match edition {
            1..=4 => "sqlServer",
            5 => "azureSqlDatabase",
            6 => "azureSynapseAnalytics",
            8 => "azureSqlManagedInstance",
            9 => "azureSqlEdge",
            11 => "azureSynapseServerlessOrFabric",
            12 => "fabricSqlDatabase",
            _ => "unknown",
        })
    }
}

/// Whether sqlcmd carried out the diagnosis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Completed,
    Partial,
    Canceled,
    Failed,
    InvalidInvocation,
}

impl ExecutionStatus {
    pub fn name(self) -> &'static str {
        match self {
            ExecutionStatus::Completed => "completed",
            ExecutionStatus::Partial => "partial",
            ExecutionStatus::Canceled => "canceled",
            ExecutionStatus::Failed => "failed",
            ExecutionStatus::InvalidInvocation => "invalidInvocation",
        }
    }
}

/// What the diagnosis found about the connection, at the requested depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticOutcome {
    Passed,
    IssueDetected,
    Inconclusive,
    NotEvaluated,
}

impl DiagnosticOutcome {
    pub fn name(self) -> &'static str {
        match self {
            DiagnosticOutcome::Passed => "passed",
            DiagnosticOutcome::IssueDetected => "issueDetected",
            DiagnosticOutcome::Inconclusive => "inconclusive",
            DiagnosticOutcome::NotEvaluated => "notEvaluated",
        }
    }
}

/// The process exit category, in the specification's precedence. Each has its
/// own exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCategory {
    Passed,
    IssueDetected,
    Inconclusive,
    Partial,
    Canceled,
    Failed,
    InvalidInvocation,
}

impl ExitCategory {
    pub fn code(self) -> i32 {
        match self {
            ExitCategory::Passed => 0,
            ExitCategory::IssueDetected => 1,
            ExitCategory::Inconclusive => 2,
            ExitCategory::Partial => 3,
            ExitCategory::Canceled => 4,
            ExitCategory::Failed => 5,
            ExitCategory::InvalidInvocation => 6,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ExitCategory::Passed => "passed",
            ExitCategory::IssueDetected => "issueDetected",
            ExitCategory::Inconclusive => "inconclusive",
            ExitCategory::Partial => "partial",
            ExitCategory::Canceled => "canceled",
            ExitCategory::Failed => "failed",
            ExitCategory::InvalidInvocation => "invalidInvocation",
        }
    }

    pub fn meaning_in(self, locale: &str) -> String {
        i18n::tr_for_locale(
            locale,
            match self {
                ExitCategory::Passed => "diagnose.exit.passed",
                ExitCategory::IssueDetected => "diagnose.exit.issue_detected",
                ExitCategory::Inconclusive => "diagnose.exit.inconclusive",
                ExitCategory::Partial => "diagnose.exit.partial",
                ExitCategory::Canceled => "diagnose.exit.canceled",
                ExitCategory::Failed => "diagnose.exit.failed",
                ExitCategory::InvalidInvocation => "diagnose.exit.invalid_invocation",
            },
            &[],
        )
    }
}

/// Evidence for specialist analysis, separate from required diagnostic checks.
#[derive(Clone, Debug, PartialEq)]
pub struct OutOfScopeObservation {
    pub id: &'static str,
    pub check: CheckId,
    pub evidence: Vec<Field>,
    pub specialist_domain: Domain,
    pub summary: LocalizedText,
    pub handoff: LocalizedText,
}

/// The outcome of [`run`].
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The request diagnosed, without its password.
    pub request: Request,
    pub start_unix_ms: u64,
    pub duration_ms: u64,
    pub target: Option<Target>,
    pub checks: Vec<Check>,
    pub findings: Vec<Finding>,
    pub errors: Vec<ErrorRecord>,
    pub authentication: Option<AuthOutcome>,
    pub server: Option<ServerInfo>,
    pub domain: Option<Domain>,
    /// Where to read about driver tracing, when the client's own evidence ran
    /// out (see [`TRACING_GUIDE`]).
    pub tracing_guide: Option<&'static str>,
    pub execution_status: ExecutionStatus,
    pub outcome: DiagnosticOutcome,
    pub limitations: Vec<LocalizedText>,
    /// sqlcmd's own version, for the Client line; set by the caller.
    pub sqlcmd_version: Option<String>,
}

impl Report {
    /// Specialist follow-up is separate from required checks and aggregation.
    pub fn out_of_scope_observations(&self) -> Vec<OutOfScopeObservation> {
        self.checks
            .iter()
            .filter(|check| {
                check.id == CheckId::SessionValidation && check.field("transportLoss").is_some()
            })
            .map(|check| OutOfScopeObservation {
                id: "sessionTransportRecurrence",
                check: check.id,
                evidence: check
                    .fields
                    .iter()
                    .filter(|field| {
                        matches!(
                            field.key,
                            "loginCompleted"
                                | "lastSuccessfulOperation"
                                | "retries"
                                | "transportLoss"
                                | "osError"
                        )
                    })
                    .cloned()
                    .collect(),
                specialist_domain: Domain::undetermined(&[
                    "connectivity.network",
                    "target.sqlServer",
                ]),
                summary: LocalizedText::new(
                    "diagnose.observation.transport_recurrence",
                    "A connection loss was observed during session validation. This single attempt \
                     does not establish whether the loss recurs or what caused it.",
                    vec![],
                ),
                handoff: LocalizedText::new(
                    "diagnose.observation.transport_handoff",
                    "For recurrence and source analysis, use specialist network and SQL Server \
                     tracing. Correlate evidence from both sides; do not infer a cause from this \
                     report alone.",
                    vec![],
                ),
            })
            .collect()
    }

    /// The deepest depth at which a check ran (or was found not to apply).
    pub fn deepest_phase_evaluated(&self) -> Option<Depth> {
        self.checks
            .iter()
            .filter(|c| c.coverage != Coverage::Skipped)
            .map(|c| c.id.depth())
            .max()
    }

    pub fn exit_category(&self) -> ExitCategory {
        match self.execution_status {
            ExecutionStatus::InvalidInvocation => ExitCategory::InvalidInvocation,
            ExecutionStatus::Failed => ExitCategory::Failed,
            ExecutionStatus::Canceled => ExitCategory::Canceled,
            ExecutionStatus::Partial => ExitCategory::Partial,
            ExecutionStatus::Completed => match self.outcome {
                DiagnosticOutcome::IssueDetected => ExitCategory::IssueDetected,
                DiagnosticOutcome::Inconclusive | DiagnosticOutcome::NotEvaluated => {
                    ExitCategory::Inconclusive
                }
                DiagnosticOutcome::Passed => ExitCategory::Passed,
            },
        }
    }

    /// sqlcmd's exit code for this outcome.
    pub fn exit_code(&self) -> i32 {
        self.exit_category().code()
    }
}

/// The diagnosis state, one word so it changes atomically: bit 0 a cancel,
/// bit 1 a run in progress, the other bits the run's number. A cancel is
/// kept only while a run is in progress, and a run starts and ends with none,
/// so no cancel is cleared once the run has started, and none is carried
/// into the next run (the number keeps a late one from landing on it).
static STATE: AtomicU64 = AtomicU64::new(0);
const CANCEL_REQUESTED: u64 = 0b01;
const IN_PROGRESS: u64 = 0b10;

/// Held by [`run`]: diagnoses run one at a time.
pub(crate) static RUNNING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Cancels the diagnosis [`run`] is running, from any thread (a console or
/// signal handler included: it only updates an atomic). The checks that
/// finished are kept, the others are skipped, and the report says it was
/// canceled. With no diagnosis running it does nothing.
pub fn cancel() {
    cancel_seen(STATE.load(Ordering::SeqCst));
}

/// Cancels the run that was in progress when `seen` was read, if it still
/// is: a cancel never lands on a later run. True when it was canceled.
fn cancel_seen(seen: u64) -> bool {
    let mut state = seen;
    while state & IN_PROGRESS != 0 && state >> 2 == seen >> 2 {
        match STATE.compare_exchange_weak(
            state,
            state | CANCEL_REQUESTED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return true,
            Err(now) => state = now,
        }
    }
    false
}

/// Marks a run in progress, with a new number and no cancel. Called with
/// [`RUNNING`] held.
fn begin_run() {
    let number = (STATE.load(Ordering::SeqCst) >> 2).wrapping_add(1);
    STATE.store((number << 2) | IN_PROGRESS, Ordering::SeqCst);
}

/// Ends the run in progress, and with it any cancel. Called with [`RUNNING`]
/// held.
fn end_run() {
    let number = STATE.load(Ordering::SeqCst) >> 2;
    STATE.store(number << 2, Ordering::SeqCst);
}

fn cancel_requested() -> bool {
    STATE.load(Ordering::SeqCst) & CANCEL_REQUESTED != 0
}

/// Runs the diagnosis `request` describes and reports it. Blocks until every
/// check at the requested depth has run or been skipped, or [`cancel`] is
/// called. Diagnoses run one at a time (a second call waits for the first).
pub fn run(request: Request) -> Report {
    // One diagnosis at a time, so a run never ends or receives another's cancel.
    let _only = RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct InProgress;
    impl Drop for InProgress {
        fn drop(&mut self) {
            end_run();
        }
    }
    begin_run();
    let _in_progress = InProgress;
    run_until(request, &cancel_requested)
}

/// [`run`], canceled once `canceled` returns true.
fn run_until(request: Request, canceled: &dyn Fn() -> bool) -> Report {
    run_until_on(request, canceled, cfg!(windows))
}

/// [`run_until`], parsing the server as the client does on Windows
/// (`windows`) or elsewhere, so tests check either platform's.
fn run_until_on(request: Request, canceled: &dyn Fn() -> bool, windows: bool) -> Report {
    run_prepared(request, canceled, |diagnosis| diagnosis.windows = windows)
}

/// [`run_until`], with the diagnosis `prepare`d first.
fn run_prepared(
    request: Request,
    canceled: &dyn Fn() -> bool,
    prepare: impl FnOnce(&mut Diagnosis),
) -> Report {
    let start_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let start = Instant::now();
    let mut diagnosis = Diagnosis::new(request);
    prepare(&mut diagnosis);

    if let Some(reason) = diagnosis.request.invalid.clone() {
        diagnosis.finding(
            Certainty::Confirmed,
            CheckId::ConnectionInput,
            reason.clone(),
        );
        let mut record = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, reason);
        record.code = Some("invalidInvocation".to_string());
        diagnosis.errors.push(record);
        diagnosis.status = ExecutionStatus::InvalidInvocation;
    } else {
        let subscriber = tracing_subscriber::registry()
            .with(diagnosis.recorder.clone().with_filter(ConnectStagesOnly));
        tracing::subscriber::with_default(subscriber, || {
            // One thread: every span mssql-tds opens is seen by the subscriber
            // set on it.
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => block_on_and_leave(runtime, async {
                    // The cancel first: one already received is not lost to
                    // a check that finishes at once.
                    let stopped = tokio::select! {
                        biased;
                        () = wait_until(canceled) => true,
                        () = diagnosis.execute() => false,
                    };
                    if stopped || canceled() {
                        diagnosis.canceled().await;
                    }
                }),
                Err(error) => {
                    diagnosis.status = ExecutionStatus::Failed;
                    let words = plain::os_text(&error.to_string());
                    diagnosis.limitation_text(LocalizedText::new(
                        "diagnose.limitation.async_runtime",
                        format!("The diagnosis could not start its async runtime: {words}."),
                        vec![("error", words)],
                    ));
                }
            }
        });
    }
    diagnosis.finish(
        start_unix_ms,
        u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
    )
}

/// Runs `future` to completion, then shuts `runtime` down without waiting
/// for blocking work still in progress: a name lookup or pipe wait the
/// operating system has not answered keeps going on its own thread, so a
/// canceled or timed-out diagnosis returns at once.
fn block_on_and_leave<F: std::future::Future>(
    runtime: tokio::runtime::Runtime,
    future: F,
) -> F::Output {
    let output = runtime.block_on(future);
    runtime.shutdown_background();
    output
}
/// Returns once `canceled` returns true, checking it every 50 ms.
async fn wait_until(canceled: &dyn Fn() -> bool) {
    while !canceled() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// The state of one diagnosis while it runs.
struct Diagnosis {
    request: Request,
    /// Whether Connection input parses as the client does on Windows, which
    /// alone takes LocalDB, named pipes and shared memory: this platform's,
    /// and either in tests.
    windows: bool,
    /// How the client's Kerberos ticket cache is looked for: None on
    /// Windows, which keeps tickets in the logon session; tests set either.
    ticket_cache: Option<fn() -> (&'static str, String)>,
    /// The SSPI/GSSAPI context the diagnostic client logs in with: None for
    /// the platform's; tests set their own.
    security_context_provider:
        Option<std::sync::Arc<dyn mssql_tds::security::SecurityContextProvider>>,
    recorder: StageRecorder,
    target: Option<Target>,
    checks: Vec<Check>,
    findings: Vec<Finding>,
    errors: Vec<ErrorRecord>,
    authentication: Option<AuthOutcome>,
    server: Option<ServerInfo>,
    /// The SPN the client requested with integrated authentication, as it
    /// recorded it.
    spn: Option<String>,
    /// Where [`spn`](Self::spn) came from: `requested`, as a client recorded
    /// requesting it at login, or `derived` from the endpoint by diagnose.
    spn_source: &'static str,
    /// Whether the login's endpoint is this computer in a way Kerberos does
    /// not apply to (shared memory, or loopback over TCP), decided with the
    /// connection attempt: no SPN, ticket cache or KDC is then involved.
    local_endpoint: bool,
    /// How the login's endpoint is classified as local or not (see
    /// [`classify_endpoint`]); tests, whose mock servers are on the loopback,
    /// set their own.
    endpoint_classifier: EndpointClassifier,
    /// What the diagnostic client's security context reported at login.
    login_security: Option<kerberos::LoginSecurity>,
    /// The transport the run ended on, for wording its errors: the last one
    /// the connection attempt used (a pipe the protocol order reached without
    /// a prefix, or TCP after a routing redirect), or the pipe that did not
    /// open below that depth. `None` follows the target's own protocol.
    transport: Option<Protocol>,
    /// sqlcmd's own words, from the catalog, for the error the connection
    /// attempt ended on when sqlcmd made it: its outer bound ran out.
    own_failure: Option<LocalizedText>,
    /// The access token connection input read from the `-P` file
    /// ([`Authentication::EntraAccessToken`]).
    access_token: Option<entra::AccessToken>,
    /// Whether the server asked for a Microsoft Entra token that a credential
    /// provider would acquire, which diagnose does not.
    token_request: entra::TokenRequest,
    /// How an `ActiveDirectoryIntegrated` login authenticated
    /// ([`Authentication::EntraIntegrated`]), once the evidence shows it.
    integrated_choice: Option<IntegratedChoice>,
    limitations: Vec<LocalizedText>,
    status: ExecutionStatus,
    /// The server the diagnostic client connects to: as sqlcmd gives it to
    /// its driver ([`Request::driver_server`]), and with `-M`, which connects
    /// over TCP only, `tcp:` before a server given without a prefix. Set by
    /// connection input.
    client_server: String,
    /// Whether the server certificate file could not be read in time, is not a
    /// regular file or directory, or is larger than
    /// [`MAX_SERVER_CERTIFICATE_FILE`], so the diagnostic client is not given
    /// it.
    server_certificate_unusable: bool,
}

/// The largest server certificate file given to the diagnostic client: the
/// client reads the whole file on the thread that runs the attempt.
const MAX_SERVER_CERTIFICATE_FILE: u64 = 1 << 20;

/// Why the server certificate file is not given to the diagnostic client.
enum CertificateFileUnusable {
    /// The file did not answer within the time limit.
    TimedOut,
    /// A pipe, device or socket, which may block.
    NotRegular,
    /// Larger than [`MAX_SERVER_CERTIFICATE_FILE`] bytes.
    TooLarge,
}

fn millis(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What the client's connection attempt came to.
enum Ended {
    Connected,
    /// It stopped where the depth asked it to.
    Stopped,
    Failed(Error),
    /// The run was canceled before it ended: the stages it left unfinished
    /// were abandoned, which is not a failure.
    Canceled,
}

impl Ended {
    /// Whether a time limit ended it: a stage it abandoned then ran out of
    /// time.
    fn timed_out(&self) -> bool {
        matches!(self, Ended::Failed(Error::TimeoutError(_)))
    }

    fn canceled(&self) -> bool {
        matches!(self, Ended::Canceled)
    }
}

/// One transport the client tried, from its connect stages: TCP (the host's
/// name resolution and its connects) or a pipe.
struct Transport<'a> {
    dns: Option<&'a Step>,
    tcp: Vec<&'a Step>,
    pipe: Option<&'a Step>,
}

impl Transport<'_> {
    fn is_tcp(&self) -> bool {
        self.pipe.is_none()
    }

    fn opened(&self) -> bool {
        match self.pipe {
            Some(pipe) => pipe.ok == Some(true),
            None => self.tcp.iter().any(|t| t.ok == Some(true)),
        }
    }

    fn started(&self) -> Option<Instant> {
        self.dns
            .or(self.pipe)
            .or_else(|| self.tcp.first().copied())
            .map(|s| s.started)
    }

    /// The transport, as the target names transports.
    fn protocol(&self) -> Protocol {
        match self.pipe {
            None => Protocol::Tcp,
            Some(pipe) => match pipe.detail(connect_stage::KIND) {
                Some(connect_stage::KIND_SHARED_MEMORY) => Protocol::SharedMemory,
                Some(connect_stage::KIND_LOCALDB) => Protocol::LocalDb,
                _ => Protocol::NamedPipe,
            },
        }
    }
}

/// The transports the stages show, in the order they were tried. `steps`
/// are in the order they started; the connects to the addresses after the
/// one used start after it, and belong to its TCP path.
fn transports<'a>(steps: &[&'a Step]) -> Vec<Transport<'a>> {
    let mut list: Vec<Transport<'a>> = Vec::new();
    for &step in steps {
        match step.stage {
            Stage::Dns => list.push(Transport {
                dns: Some(step),
                tcp: Vec::new(),
                pipe: None,
            }),
            Stage::Tcp => match list.last_mut() {
                Some(transport) if transport.is_tcp() => transport.tcp.push(step),
                _ => list.push(Transport {
                    dns: None,
                    tcp: vec![step],
                    pipe: None,
                }),
            },
            Stage::Pipe => list.push(Transport {
                dns: None,
                tcp: Vec::new(),
                pipe: Some(step),
            }),
            _ => {}
        }
    }
    list
}

/// What a failed instance lookup says about the name: the Browser's host did
/// not resolve.
fn lookup_name_failure(lookup: &Step) -> bool {
    lookup.failed()
        && (matches!(
            lookup.detail(connect_stage::RESULT),
            Some("nameResolutionFailed" | "noAddresses")
        ) || resolver_timed_out(lookup))
}

/// A Browser lookup whose resolving the server used up its time limit, so
/// SQL Server Browser was never asked: `timedOut` before any address (a
/// Browser that does not answer is `noAnswer`).
fn resolver_timed_out(lookup: &Step) -> bool {
    lookup.failed()
        && lookup.detail(connect_stage::RESULT) == Some("timedOut")
        && lookup.detail(connect_stage::ADDRESSES).is_none()
}

/// A Browser lookup that never got the server's addresses: its resolving
/// failed or timed out, or the attempt's time limit dropped it while it was
/// still resolving (the lookup records the addresses as soon as it has them,
/// before it asks SQL Server Browser).
fn lookup_unresolved(lookup: &Step, timed_out: bool) -> bool {
    lookup_name_failure(lookup)
        || (lookup.abandoned() && timed_out && lookup.detail(connect_stage::ADDRESSES).is_none())
}

/// The addresses a stage lists, without repeats.
fn listed_addresses(step: &Step) -> Vec<String> {
    let mut addresses: Vec<String> = Vec::new();
    for address in step
        .detail(connect_stage::ADDRESSES)
        .unwrap_or_default()
        .split(", ")
        .filter(|a| !a.is_empty())
    {
        if !addresses.iter().any(|a| a == address) {
            addresses.push(address.to_string());
        }
    }
    addresses
}

impl Diagnosis {
    fn new(request: Request) -> Self {
        Self {
            request,
            windows: cfg!(windows),
            ticket_cache: (!cfg!(windows)).then_some(kerberos_ticket_cache as fn() -> _),
            security_context_provider: None,
            recorder: StageRecorder::new(),
            target: None,
            checks: Vec::new(),
            findings: Vec::new(),
            errors: Vec::new(),
            authentication: None,
            server: None,
            spn: None,
            spn_source: SPN_REQUESTED,
            local_endpoint: false,
            endpoint_classifier: classify_endpoint,
            login_security: None,
            transport: None,
            own_failure: None,
            access_token: None,
            token_request: entra::TokenRequest::default(),
            integrated_choice: None,
            limitations: Vec::new(),
            status: ExecutionStatus::Completed,
            client_server: String::new(),
            server_certificate_unusable: false,
        }
    }

    /// The words for `error` in both reports: sqlcmd's own, from the
    /// catalog, when it is the time limit sqlcmd itself found ran out (see
    /// [`own_timeout`]); else plain words from its type (see [`plain`]), with
    /// the operating system's and the server's messages as they are. The
    /// client library's own text is never reported.
    fn failure_text(&self, error: &Error) -> LocalizedText {
        match &self.own_failure {
            Some(text)
                if matches!(error, Error::TimeoutError(_))
                    && error.to_string() == own_timeout(text).to_string() =>
            {
                text.clone()
            }
            _ => plain::error_text(error),
        }
    }

    /// How the connection attempt ended, from its result within the outer
    /// bound ([`bounded`]): the client it connected, if any, and why it ended.
    /// A bound that expired fails the attempt with sqlcmd's own timeout,
    /// whose catalog words it keeps (see [`Diagnosis::failure_text`]).
    fn attempt_ended<C>(
        &mut self,
        attempt: Result<Result<Option<C>, Error>, BoundExpired>,
    ) -> (Option<C>, Ended) {
        match attempt {
            Ok(Ok(Some(client))) => (Some(client), Ended::Connected),
            Ok(Ok(None)) => (None, Ended::Stopped),
            Ok(Err(error)) => (None, Ended::Failed(error)),
            Err(expired) => {
                let text = expired.text();
                let error = own_timeout(&text);
                self.own_failure = Some(text);
                (None, Ended::Failed(error))
            }
        }
    }

    /// The run was canceled: the stages the client finished before the
    /// cancel still give their checks, and every check at the requested
    /// depth that did not finish is skipped as canceled.
    async fn canceled(&mut self) {
        let steps = self.recorder.steps();
        self.canceled_after(steps).await;
    }

    /// [Diagnosis::canceled], with the stages the client recorded before
    /// the cancel.
    async fn canceled_after(&mut self, steps: Vec<Step>) {
        self.status = ExecutionStatus::Canceled;
        self.observe_so_far(steps).await;
        // The cancel decides the status: replaying the stages (a local
        // failure makes a run partial) does not downgrade it.
        self.status = ExecutionStatus::Canceled;
        for id in CheckId::ORDER {
            if self.wants(id.depth()) && !self.checks.iter().any(|c| c.id == id) {
                self.checks.push(Check::skipped(id, Skip::Canceled));
            }
        }
        // A check skipped only because one the cancel cut short did not
        // finish was canceled too.
        let canceled: Vec<CheckId> = self
            .checks
            .iter()
            .filter(|c| c.skip == Some(Skip::Canceled))
            .map(|c| c.id)
            .collect();
        for check in &mut self.checks {
            if let Some(Skip::BlockedBy(by)) = check.skip
                && canceled.contains(&by)
            {
                check.skip = Some(Skip::Canceled);
            }
        }
    }

    /// Reads the checks from the stages the client recorded before a cancel,
    /// when the connection attempt had started and no check past the
    /// connection input was made from it yet.
    async fn observe_so_far(&mut self, steps: Vec<Step>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if !self.wants(Depth::EndpointResolution)
            || self.checks.iter().any(|c| c.id != CheckId::ConnectionInput)
        {
            return;
        }
        if steps.is_empty() {
            return;
        }
        Box::pin(self.observe(&target, steps, &Ended::Canceled, 0, None, None)).await;
    }

    fn wants(&self, depth: Depth) -> bool {
        self.request.depth >= depth
    }

    fn finding(&mut self, certainty: Certainty, check: CheckId, text: impl Into<LocalizedText>) {
        self.findings.push(Finding {
            certainty,
            check,
            text: text.into(),
            quotes_message: false,
        });
    }

    /// A finding whose text quotes a message from outside sqlcmd.
    fn quoting_finding(
        &mut self,
        certainty: Certainty,
        check: CheckId,
        text: impl Into<LocalizedText>,
    ) {
        self.finding(certainty, check, text);
        if let Some(finding) = self.findings.last_mut() {
            finding.quotes_message = true;
        }
    }

    /// A finding whose text quotes `quoted`: a message from outside sqlcmd
    /// as it is, or sqlcmd's own words from the catalog, which it does not
    /// flag.
    fn finding_quoting(
        &mut self,
        certainty: Certainty,
        check: CheckId,
        text: LocalizedText,
        quoted: &LocalizedText,
    ) {
        if quoted.quotes_outside_text() {
            self.quoting_finding(certainty, check, text);
        } else {
            self.finding(certainty, check, text);
        }
    }

    /// A finding for a classified failure, flagged for review when
    /// `quotes_error` (see [`Classified::quotes_error`]).
    fn classified_finding(
        &mut self,
        certainty: Certainty,
        check: CheckId,
        finding: LocalizedText,
        quotes_error: bool,
    ) {
        if quotes_error {
            self.quoting_finding(certainty, check, finding);
        } else {
            self.finding(certainty, check, finding);
        }
    }

    fn limitation_text(&mut self, text: LocalizedText) {
        if !self.limitations.contains(&text) {
            self.limitations.push(text);
        }
    }

    /// Skips every check after `after`, up to the requested depth, that has
    /// not run yet.
    fn skip_rest(&mut self, after: CheckId, skip: &Skip) {
        let position = CheckId::ORDER
            .iter()
            .position(|id| *id == after)
            .unwrap_or(0);
        for id in &CheckId::ORDER[position + 1..] {
            if self.wants(id.depth()) && !self.checks.iter().any(|c| c.id == *id) {
                self.checks.push(Check::skipped(*id, skip.clone()));
            }
        }
    }

    /// What the diagnostic client does not do for a login method it does not
    /// model (`Authentication::Other`) or a client certificate (mutual TLS)
    /// the data source sets, said once the checks that would have used it are
    /// asked for. Neither value other than the method's name is ever given:
    /// a certificate's value can carry its private key's password.
    fn unmodeled_login_limitations(&mut self) {
        if let Authentication::Other { name } = &self.request.authentication
            && self.wants(Depth::ConnectionAttempt)
        {
            let method = name.clone();
            let tail = "sqlcmd's own connection attempt shows whether it works.";
            self.limitation_text(match self.request.sources.dsn_name(|s| &s.authentication) {
                Some(dsn) => LocalizedText::new(
                    "diagnose.limitation.authentication_not_evaluated",
                    format!(
                        "The data source {dsn} sets Authentication={method}. diagnose does not test this login method itself: {tail}"
                    ),
                    vec![("dsn", dsn), ("method", method)],
                ),
                None => LocalizedText::new(
                    "diagnose.limitation.authentication_not_evaluated_unsourced",
                    format!("The login method is {method}. diagnose does not test it itself: {tail}"),
                    vec![("method", method)],
                ),
            });
        }
        if self.request.client_certificate_set {
            let strict = self.request.encrypt == Encrypt::Strict;
            if self.wants(Depth::ConnectionAttempt)
                || (strict && self.wants(Depth::NetworkReachability))
            {
                let dsn = self
                    .request
                    .dsn
                    .as_ref()
                    .map(|dsn| dsn.name.clone())
                    .unwrap_or_default();
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.client_certificate",
                    format!(
                        "The data source {dsn} sets ClientCertificate. diagnose cannot present a client certificate, so it did not run its own TLS check and shows no server certificate details or TLS timing; sqlcmd's own connection attempt shows whether the connection works."
                    ),
                    vec![("dsn", dsn)],
                ));
            }
            // With strict encryption (TDS 8.0) opening the transport includes
            // the handshake.
            if strict && self.wants(Depth::NetworkReachability) {
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.client_certificate_strict_transport",
                    "With strict encryption (-Ns) the connection starts with the TLS handshake, so diagnose's network checks made one without the client certificate. No certificate details are shown from it, and a failure there does not mean sqlcmd's own connection fails.",
                    vec![],
                ));
            }
        }
    }

    /// The connection attempt when sqlcmd's own driver made none and the
    /// diagnostic client cannot log in (see `Request::logs_in_itself`): the
    /// login is not evaluated, and the execution is partial.
    fn login_not_evaluated(&mut self) {
        self.checks.push(Check::skipped(
            CheckId::ConnectionAttempt,
            Skip::NotSupported(LocalizedText::new(
                "diagnose.skip.login_not_evaluated",
                "diagnose cannot test this login method or these data source settings itself; only sqlcmd's own connection attempt checks them.",
                vec![],
            )),
        ));
        self.authentication = Some(AuthOutcome::NotEvaluated);
        self.status = ExecutionStatus::Partial;
        self.skip_rest(
            CheckId::ConnectionAttempt,
            &Skip::BlockedBy(CheckId::ConnectionAttempt),
        );
    }

    /// The client makes one connection attempt, as a normal run does, and
    /// the checks are read from the stages it went through: sqlcmd resolves
    /// nothing and connects to nothing itself. The depth sets where the
    /// attempt stops.
    async fn execute(&mut self) {
        let Some(target) = self.connection_input().await else {
            return;
        };
        if !self.wants(Depth::EndpointResolution) {
            return;
        }
        // sqlcmd's own driver connection, which decides the connection attempt.
        let driver = self
            .request
            .driver
            .clone()
            .filter(|_| self.wants(Depth::ConnectionAttempt));
        let stop_after = match self.request.depth {
            Depth::ConnectionInput | Depth::EndpointResolution => Some(DiagnosticStop::Resolution),
            Depth::NetworkReachability => Some(DiagnosticStop::Transport),
            // sqlcmd's own driver makes the connection attempt: the
            // diagnostic connection gives the network evidence, without
            // logging in.
            _ if driver.is_some() => Some(DiagnosticStop::Transport),
            // The diagnostic client cannot log in with this request (see
            // `Request::logs_in_itself`): it only opens the transport.
            _ if !self.request.logs_in_itself() => Some(DiagnosticStop::Transport),
            Depth::ConnectionAttempt | Depth::SessionValidation => None,
        };
        self.unmodeled_login_limitations();
        if self.request.multi_subnet_failover && self.wants(Depth::NetworkReachability) {
            self.multi_subnet_failover_limitation(driver.is_some());
        }
        // Settings the driver honors that the diagnostic client does not model.
        if self.request.failover_partner.is_some() {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.failover_partner",
                "The data source sets Failover_Partner. diagnose's own checks do not fail over to a partner server, and sqlcmd's own connection on Linux and macOS, where a data source is read, does not support database mirroring, so the evidence is of the principal server only.",
                vec![],
            ));
        }
        if self.request.transparent_network_ip_resolution == Some(true) {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.transparent_network_ip_resolution",
                "The data source enables TransparentNetworkIPResolution. sqlcmd's own connection honors it; diagnose's own checks do not model it and try the server's addresses their own way.",
                vec![],
            ));
        }
        let mut context = self.client_context();
        // Only an attempt that logs in sends the token; one that stops before
        // the login leaves it for the evidence login after sqlcmd's own driver.
        if stop_after.is_none() {
            self.hand_over_access_token(&mut context);
        }
        let server = self.client_server.clone();
        let started = Instant::now();
        let attempt = bounded(
            self.request.attempt_bound(),
            self.request.timeout().as_secs(),
            // Boxed: the client's connect future is large.
            Box::pin(TdsConnectionProvider::new().diagnose_client(context, &server, stop_after)),
        )
        .await;
        let attempt_ms = millis(started);
        let (client, ended) = self.attempt_ended(attempt);
        let steps = self.recorder.steps();
        Box::pin(self.observe(&target, steps, &ended, attempt_ms, client.as_ref(), driver)).await;
        match client {
            Some(mut client) => {
                if self.wants(Depth::SessionValidation) {
                    self.session_validation(&mut client).await;
                }
                let _ = client.close_connection().await;
            }
            None => self.skip_rest(
                CheckId::ConnectionAttempt,
                &Skip::BlockedBy(CheckId::ConnectionAttempt),
            ),
        }
    }

    /// Reads the checks from the stages the attempt went through (`steps`)
    /// and how it `ended`. `attempt_ms` is how long it took; `client` is the
    /// connection when it logged in.
    async fn observe(
        &mut self,
        target: &Target,
        mut steps: Vec<Step>,
        ended: &Ended,
        attempt_ms: u64,
        client: Option<&TdsClient>,
        driver: Option<driver::DriverHook>,
    ) {
        steps.sort_by_key(|s| s.started);
        let timed_out = ended.timed_out();
        // After a routing redirect the client connected again where it was
        // sent: the checks before the attempt are of the target's connection.
        let redirect_at = steps
            .iter()
            .filter(|s| is_redirected_login(s))
            .map(|s| s.ended)
            .min();
        let all: Vec<&Step> = steps.iter().collect();
        let before: Vec<&Step> = all
            .iter()
            .copied()
            .filter(|s| redirect_at.is_none_or(|at| s.started < at))
            .collect();
        let groups = transports(&before);
        let lookup = before
            .iter()
            .copied()
            .find(|s| s.stage == Stage::InstanceLookup);

        if groups.is_empty()
            && lookup.is_none()
            && let Ended::Failed(error) = ended
        {
            let findings = self.findings.len();
            let errors = self.errors.len();
            self.failed_before_any_stage(target, error, attempt_ms);
            if let Some(driver) = driver {
                self.findings.truncate(findings);
                for record in &mut self.errors[errors..] {
                    record.superseded = true;
                }
                self.prepare_driver_checks();
                Box::pin(self.driver_attempt(driver, target, None, &[])).await;
            }
            return;
        }

        // Transports tried before SQL Server Browser was asked were moved
        // past: shared memory first, without a prefix, or a default
        // instance's dedicated administrator connection on port 1434, after
        // which the client asks for its DAC port. When nothing was tried
        // after that DAC lookup, port 1434 is the TCP path, unless the
        // Browser gave another port, which the attempt then ended before.
        let before_lookup = lookup.map_or(0, |l| {
            groups
                .iter()
                .take_while(|g| g.started().is_some_and(|s| s < l.started))
                .count()
        });
        let other_dac_port = lookup.is_some_and(|l| {
            l.ok == Some(true)
                && l.detail(connect_stage::PORT)
                    .and_then(|p| p.parse::<u16>().ok())
                    != Some(DAC_PORT)
        });
        let looked_up_after = if target.protocol == Protocol::Admin
            && before_lookup == groups.len()
            && !other_dac_port
        {
            0
        } else {
            before_lookup
        };
        // A default instance's DAC lookup that failed: the client reports
        // that failure (SNI's error 43), not port 1434's, and it blocks the
        // checks after it.
        let dac_replaced = target.protocol == Protocol::Admin
            && target.instance.is_none()
            && lookup.is_some_and(|l| l.ok != Some(true));
        // The transport the attempt ended on, and the TCP path it tried (the
        // last one), which a later transport may have replaced.
        let primary_at = (groups.len() > looked_up_after).then(|| groups.len() - 1);
        let primary = primary_at.map(|i| &groups[i]);
        let tcp_at = groups[looked_up_after..]
            .iter()
            .rposition(Transport::is_tcp)
            .map(|i| i + looked_up_after);
        let tcp = tcp_at.map(|i| &groups[i]);
        let tcp_superseded = tcp_at.is_some_and(|i| Some(i) != primary_at);
        // Port 1434's resolver failed (its name did not resolve, or the
        // client went on with addresses its DNS cache kept), and the DAC
        // lookup, which resolves without that cache, then resolved the name:
        // name resolution is the lookup's, port 1434's failure kept,
        // superseded. Without addresses no TCP path is left; cached ones were
        // connected to, and are still checked. But a name that gave no
        // address is the failure the client reports when SQL Server Browser
        // gave 1434 again (SNI's error 42), and name resolution still reports
        // it, as it does when the lookup could not resolve the name either.
        // Another port moved past port 1434 (`dac_default_port_moved_past`).
        let superseded_dns = tcp.and_then(|t| t.dns).filter(|dns| {
            target.protocol == Protocol::Admin
                && target.instance.is_none()
                && !other_dac_port
                && lookup.is_some_and(|l| l.detail(connect_stage::ADDRESSES).is_some())
                && resolver_failed(dns)
                && (dac_replaced || !dns.failed())
        });
        let tcp = tcp.filter(|_| !superseded_dns.is_some_and(Step::failed));
        // Without any stage the client was about to open a pipe (shared
        // memory first, without a prefix) when it stopped.
        let first_pipe = match groups.first() {
            Some(first) if !first.is_tcp() => Some(first.protocol()),
            Some(_) => None,
            None if lookup.is_none() => expected_pipe(target, self.windows),
            None => None,
        };
        let not_tcp = (tcp.is_none() && lookup.is_none()).then(|| {
            if first_pipe == Some(Protocol::SharedMemory) && target.protocol == Protocol::Default {
                shared_memory_first_skip()
            } else {
                not_tcp_skip()
            }
        });

        self.moved_past(
            target,
            &groups,
            primary_at,
            &all,
            lookup
                .filter(|l| l.ok == Some(true))
                .and_then(|l| l.detail(connect_stage::PIPE_PATH)),
        );
        if let Some(dns) = superseded_dns {
            self.superseded_resolver_failure(dns);
        }
        let pipe_used = primary.and_then(|g| g.pipe).filter(|p| p.ok == Some(true));
        // A pipe the protocol order moved to opened: the TCP path it moved
        // past is not the connection's, so what failed there does not count.
        let off_the_path = tcp_superseded && pipe_used.is_some();
        let (status, limitations) = (self.status, self.limitations.len());
        let name_failed = self.name_resolution(
            target,
            tcp.filter(|_| superseded_dns.is_none()),
            lookup,
            not_tcp.clone(),
            timed_out,
            tcp_superseded,
        );
        // Without a prefix the client tries a local named instance over
        // shared memory before it asks SQL Server Browser, and a stop after
        // resolution comes before either: the instance was not looked up.
        let not_looked_up = groups.is_empty()
            && lookup.is_none()
            && matches!(ended, Ended::Stopped)
            && target.instance.is_some()
            && target.protocol == Protocol::Default
            && first_pipe == Some(Protocol::SharedMemory);
        let lookup_blocks = if not_looked_up {
            self.instance_not_looked_up(target);
            None
        } else {
            self.instance_resolution(target, lookup, tcp.is_some(), not_tcp.clone(), timed_out)
        };
        // SQL Server Browser answered, and nothing was tried after it: the
        // attempt ended (its time limit spent on the lookup, say) before the
        // transport the answer pointed to, the TCP port or the pipe the
        // client opens next.
        let answered = lookup.filter(|l| l.ok == Some(true));
        let lookup_port = answered.and_then(|l| l.detail(connect_stage::PORT));
        let lookup_pipe = answered.and_then(|l| l.detail(connect_stage::PIPE_PATH));
        let unreached = if tcp.is_some() || groups.len() != looked_up_after || answered.is_none() {
            None
        } else if let Some(port) = lookup_port.filter(|_| target.protocol.uses_tcp()) {
            Some(Unreached::Tcp(port))
        } else {
            lookup_pipe
                .filter(|_| {
                    self.windows
                        && matches!(target.protocol, Protocol::NamedPipe | Protocol::Default)
                })
                .map(|pipe| Unreached::Pipe(pipe.to_string()))
        };
        let tcp_blocks = if self.wants(Depth::NetworkReachability) {
            let blocked = lookup_blocks
                .clone()
                .or_else(|| name_failed.then_some(Skip::BlockedBy(CheckId::NameResolution)));
            let pipe_failed = primary.filter(|g| !g.is_tcp() && !g.opened());
            match (tcp, blocked, pipe_failed, &unreached) {
                (None, None, _, Some(unreached)) => {
                    self.transport_not_reached(unreached, ended, attempt_ms)
                }
                // At the connection attempt's depth, that check reports it.
                (None, None, Some(pipe), _) if !self.wants(Depth::ConnectionAttempt) => {
                    self.pipe_not_opened(pipe, ended)
                }
                // The protocol order moved past a failed TCP path to a pipe
                // that did not open either: the pipe's failure is the
                // connection's. The TCP path's checks are not on its path,
                // their errors kept as superseded evidence, at every depth.
                // Below the connection attempt the pipe's failure is carried
                // here; at it, that check reports it.
                (tcp, blocked, Some(pipe), _) if tcp_superseded => {
                    let blocks = self.tcp_connect(
                        target,
                        tcp,
                        blocked,
                        not_tcp,
                        tcp_superseded,
                        ended.canceled(),
                    );
                    self.not_on_the_path(&not_on_the_path_skip());
                    self.status = status;
                    self.limitations.truncate(limitations);
                    if self.wants(Depth::ConnectionAttempt) {
                        blocks
                    } else {
                        self.checks.retain(|c| c.id != CheckId::TcpConnect);
                        self.pipe_not_opened(pipe, ended)
                    }
                }
                (tcp, blocked, _, _) => self.tcp_connect(
                    target,
                    tcp,
                    blocked,
                    not_tcp,
                    tcp_superseded || dac_replaced,
                    ended.canceled(),
                ),
            }
        } else {
            None
        };
        if off_the_path {
            self.not_on_the_path(&not_on_the_path_skip());
            self.status = status;
            self.limitations.truncate(limitations);
        }

        if !self.wants(Depth::ConnectionAttempt) {
            return;
        }
        // The attempt never got a transport to the target: the check that
        // failed blocks it. After port 1434, a default instance's DAC lookup
        // that failed is that check.
        let blocked = match primary {
            _ if dac_replaced => lookup_blocks.or(tcp_blocks),
            Some(group) if group.is_tcp() && !group.opened() && redirect_at.is_none() => {
                Some(if group.dns.is_some_and(|d| d.ok != Some(true)) {
                    Skip::BlockedBy(CheckId::NameResolution)
                } else {
                    tcp_blocks.unwrap_or(Skip::BlockedBy(CheckId::TcpConnect))
                })
            }
            None => lookup_blocks.or(tcp_blocks),
            _ => None,
        };
        // Preliminary client failures cannot replace the actual driver's result.
        if let Some(skip) = blocked.filter(|_| driver.is_none()) {
            self.checks
                .push(Check::skipped(CheckId::ConnectionAttempt, skip.clone()));
            self.skip_rest(CheckId::ConnectionAttempt, &skip);
            return;
        }
        if ended.canceled() {
            // The cancel cut the attempt short: its phases did not fail.
            self.checks
                .push(Check::skipped(CheckId::ConnectionAttempt, Skip::Canceled));
            return;
        }
        if let Some(driver) = driver {
            let endpoint = match (ended, primary) {
                (Ended::Stopped, Some(group)) => spn_endpoint(target, group),
                _ => None,
            };
            Box::pin(self.driver_attempt(driver, target, endpoint, &all)).await;
            // What the preliminary attempt saw of the certificate, which a
            // Strict handshake in its transport records even when it fails
            // there: added to the driver's check, whose result stays the
            // result.
            // Not when sqlcmd connected over a pipe or shared memory: the TCP
            // path is not its path, and what was found on it does not count.
            if let Some(index) = self
                .checks
                .iter()
                .position(|c| c.id == CheckId::ConnectionAttempt)
                .filter(|&i| on_the_tcp_path(self.checks[i].field("transport"), &all))
            {
                self.certificate_from_steps(index, &all);
            }
            return;
        }
        if !self.request.logs_in_itself() {
            // A pipe or shared memory that did not open (or timed out) is
            // the connection attempt's failure, which that check reports as
            // it does for any request; nothing is sent to log in or to
            // handshake, as the attempt stopped at the transport.
            let pipe_failed = primary.is_some_and(|g| !g.is_tcp() && !g.opened());
            if !pipe_failed {
                self.login_not_evaluated();
                return;
            }
        }
        let all_groups = transports(&all);
        self.connection_attempt(
            target,
            &all,
            all_groups.last(),
            redirect_at.is_some(),
            ended,
            attempt_ms,
            client,
        )
        .await;
    }

    /// The connection attempt check from the stages of a connection that
    /// logged in, or tried to.
    async fn attempt_from_steps(
        &mut self,
        target: &Target,
        mut steps: Vec<Step>,
        ended: &Ended,
        attempt_ms: u64,
        client: Option<&TdsClient>,
    ) {
        steps.sort_by_key(|s| s.started);
        let redirected = steps.iter().any(is_redirected_login);
        let all: Vec<&Step> = steps.iter().collect();
        let all_groups = transports(&all);
        self.connection_attempt(
            target,
            &all,
            all_groups.last(),
            redirected,
            ended,
            attempt_ms,
            client,
        )
        .await;
    }

    /// The attempt failed before any connect stage (resolving a LocalDB
    /// instance, say): the failure is the connection attempt's or, below
    /// that depth, the deepest check's.
    fn failed_before_any_stage(&mut self, target: &Target, error: &Error, attempt_ms: u64) {
        let network = [
            CheckId::NameResolution,
            CheckId::InstanceResolution,
            CheckId::TcpConnect,
        ];
        let carrier = if self.wants(Depth::ConnectionAttempt) {
            CheckId::ConnectionAttempt
        } else {
            network
                .iter()
                .rev()
                .copied()
                .find(|id| self.wants(id.depth()))
                .unwrap_or(CheckId::NameResolution)
        };
        for id in network {
            if id == carrier || !self.wants(id.depth()) {
                continue;
            }
            self.checks.push(if target.protocol.uses_tcp() {
                Check::skipped(id, Skip::BlockedBy(carrier))
            } else {
                Check::skipped(id, not_tcp_skip())
            });
        }
        let text = self.failure_text(error);
        let classified = classify_connection_error(
            error,
            &text,
            None,
            &self.request.authentication,
            self.integrated_choice,
        );
        let mut check = Check::new(carrier, classified.coverage);
        check.duration_ms = Some(attempt_ms);
        check.deadline_ms = Some(self.request.timeout_ms());
        // The target as given: no transport was reached, so nothing was
        // tried on it.
        match carrier {
            CheckId::TcpConnect if target.protocol.uses_tcp() => {
                match (target.port, &target.instance) {
                    (Some(port), _) => check.fields.push(Field::plain("port", port.to_string())),
                    (None, None) => check.fields.push(Field::plain(
                        "port",
                        if target.protocol == Protocol::Admin {
                            DAC_PORT
                        } else {
                            1433
                        }
                        .to_string(),
                    )),
                    // A named instance's port would have come from SQL
                    // Server Browser, which was not reached: it is unknown,
                    // and never guessed.
                    (None, Some(instance)) => {
                        check.fields.push(Field::identifier(
                            "host",
                            target.resolvable_host().into_owned(),
                            Category::Host,
                        ));
                        check.fields.push(Field::identifier(
                            "instance",
                            instance.clone(),
                            Category::Instance,
                        ));
                    }
                }
                check
                    .fields
                    .push(Field::plain("result", TcpResult::NotAttempted.name()));
            }
            CheckId::TcpConnect => {
                check
                    .fields
                    .push(Field::plain("transport", target.protocol.name()));
                check
                    .fields
                    .push(Field::plain("result", TcpResult::NotAttempted.name()));
            }
            CheckId::NameResolution | CheckId::InstanceResolution => {
                check.fields.push(Field::identifier(
                    "host",
                    target.resolvable_host().into_owned(),
                    Category::Host,
                ));
                if let Some(instance) = &target.instance {
                    check.fields.push(Field::identifier(
                        "instance",
                        instance.clone(),
                        Category::Instance,
                    ));
                }
                check.fields.push(Field::plain("result", "failed"));
            }
            // The connection attempt reports the attempt's failure itself.
            _ => {}
        }
        check.domain = Some(classified.domain);
        self.checks.push(check);
        if carrier == CheckId::ConnectionAttempt {
            self.authentication = Some(classified.auth);
        }
        self.classified_finding(
            Certainty::Confirmed,
            carrier,
            classified.finding,
            classified.quotes_error,
        );
        self.errors
            .extend(classified.errors.into_iter().map(|mut record| {
                record.check = carrier;
                record
            }));
        self.skip_rest(carrier, &Skip::BlockedBy(carrier));
    }

    /// Name resolution, from the TCP path's `dns` stage or, before it, the
    /// instance lookup's. True when it failed.
    fn name_resolution(
        &mut self,
        target: &Target,
        tcp: Option<&Transport>,
        lookup: Option<&Step>,
        not_tcp: Option<Skip>,
        timed_out: bool,
        superseded: bool,
    ) -> bool {
        let id = CheckId::NameResolution;
        let from_lookup = lookup.filter(|l| {
            l.detail(connect_stage::ADDRESSES).is_some() || lookup_unresolved(l, timed_out)
        });
        let Some(step) = tcp.and_then(|t| t.dns).or(from_lookup) else {
            if lookup.is_some_and(Step::abandoned) && !timed_out {
                // A cancel cut short the lookup that resolves the name.
                self.checks.push(Check::skipped(id, Skip::Canceled));
                return false;
            }
            let skip = not_tcp.unwrap_or_else(|| {
                Skip::not_applicable(
                    "diagnose.skip.no_name_resolved",
                    "the client did not resolve a name",
                    vec![],
                )
            });
            self.checks.push(Check::skipped(id, skip));
            return false;
        };
        let host = step
            .detail(connect_stage::HOST)
            .or_else(|| step.detail(connect_stage::SERVER))
            .map_or_else(|| target.resolvable_host().into_owned(), str::to_string);
        let mut check = Check::new(id, Coverage::Passed);
        check
            .fields
            .push(Field::identifier("host", host.clone(), Category::Host));
        // Resolving for the Browser lookup has the lookup's time limit, as
        // instance resolution does, whatever `-l` is; the client's own
        // resolving has `-l`, and so does a lookup `-l` dropped while it was
        // still resolving.
        let in_lookup = step.stage == Stage::InstanceLookup;
        let dropped_resolving = step.abandoned() && step.detail(connect_stage::ADDRESSES).is_none();
        let deadline_ms = if in_lookup && !dropped_resolving {
            BROWSER_TIMEOUT_MS
        } else {
            self.request.timeout_ms()
        };
        let addresses = listed_addresses(step);
        // The resolver failed and the client went on with addresses cached
        // from an earlier resolution: name resolution failed, while the TCP
        // connect is still checked with those addresses.
        let from_cache = step.stage == Stage::Dns
            && step.detail(connect_stage::SOURCE) == Some(connect_stage::SOURCE_FALLBACK_CACHE);
        if !addresses.is_empty() && !from_cache {
            let literal = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok();
            if literal {
                check.duration_ms = Some(0);
                check.fields.push(Field::plain("result", "addressLiteral"));
            } else {
                check.deadline_ms = Some(deadline_ms);
                // Within an instance lookup, resolving is not timed apart.
                check.duration_ms = (step.stage == Stage::Dns).then_some(step.duration_ms);
                check.fields.push(Field::plain("result", "resolved"));
            }
            for address in addresses {
                check
                    .fields
                    .push(Field::identifier("addresses", address, Category::Address));
            }
            self.checks.push(check);
            return false;
        }
        if step.abandoned() && !timed_out {
            self.checks.push(Check::skipped(id, Skip::Canceled));
            return true;
        }
        let resolver_timeout = step.stage == Stage::InstanceLookup && resolver_timed_out(step);
        check.deadline_ms = Some(deadline_ms);
        check.duration_ms = Some(step.duration_ms);
        let error_text = step.detail(connect_stage::ERROR);
        let (code, from_text, message) = if step.abandoned() {
            (
                "timedOut",
                false,
                LocalizedText::new(
                    "diagnose.error.no_answer_seconds",
                    format!("no answer within {} s", self.request.timeout().as_secs()),
                    vec![("seconds", self.request.timeout().as_secs().to_string())],
                ),
            )
        } else if resolver_timeout {
            (
                "timedOut",
                false,
                error_text.map_or_else(
                    || {
                        LocalizedText::new(
                            "diagnose.error.no_answer_ms",
                            format!("no answer within {deadline_ms} ms"),
                            vec![("ms", deadline_ms.to_string())],
                        )
                    },
                    |text| plain::os_words(text.trim_end_matches('.')),
                ),
            )
        } else {
            resolver_failure(step)
        };
        check.fields.push(Field::plain("result", code));
        if from_cache {
            check
                .fields
                .push(Field::plain("source", connect_stage::SOURCE_FALLBACK_CACHE));
            for address in &addresses {
                check.fields.push(Field::identifier(
                    "addresses",
                    address.clone(),
                    Category::Address,
                ));
            }
        }
        // Read from the resolver's message, not its code: weaker evidence.
        check.coverage = match code {
            "notFound" | "noAddresses" if from_text => Coverage::Classified,
            "notFound" | "noAddresses" => Coverage::Diagnosed,
            _ => Coverage::Inconclusive,
        };
        check.domain = Some(if check.coverage != Coverage::Inconclusive {
            Domain::specific("connectivity.nameResolution")
        } else {
            Domain::undetermined(&["connectivity.nameResolution", "connectivity.network"])
        });
        self.checks.push(check);
        self.quoting_finding(
            Certainty::Confirmed,
            id,
            LocalizedText::new_with_args(
                "diagnose.finding.name_resolution_failed",
                format!(
                    "Name resolution for {host} failed ({code}): {}.",
                    message.render("en-US")
                ),
                vec![
                    LocalizedArg::text("host", host.clone()),
                    LocalizedArg::text("code", code.to_string()),
                    LocalizedArg::localized_text("message", &message),
                ],
            ),
        );
        let mut record = ErrorRecord::new("os", id, "");
        record.message = message;
        record.os_error = step.os_error();
        record.code = Some(code.to_string());
        record.from_message_text = from_text;
        record.superseded = superseded;
        self.errors.push(record);
        if from_cache {
            self.finding(
                Certainty::Informational,
                id,
                LocalizedText::new(
                    "diagnose.finding.name_from_fallback_cache",
                    format!(
                        "The client went on with addresses for {host} cached from an earlier resolution; the TCP connect is checked with them."
                    ),
                    vec![("host", host.clone())],
                ),
            );
        }
        if from_text {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.dns_result_from_text",
                "This platform does not expose the resolver's result code; the name-resolution \
                 result was classified from the resolver's message.",
                vec![],
            ));
        }
        // The cached addresses are still connected to: nothing is blocked.
        !from_cache
    }

    /// A local named instance without a protocol prefix, at a depth that
    /// stops after resolution: the client would try shared memory first and
    /// ask SQL Server Browser only if that failed, so the instance was not
    /// looked up and nothing about it is known.
    fn instance_not_looked_up(&mut self, target: &Target) {
        let id = CheckId::InstanceResolution;
        let mut check = Check::new(id, Coverage::Inconclusive);
        check.fields.push(Field::identifier(
            "host",
            target.resolvable_host().into_owned(),
            Category::Host,
        ));
        check.fields.push(Field::identifier(
            "instance",
            target.instance.clone().unwrap_or_default(),
            Category::Instance,
        ));
        check.fields.push(Field::plain("result", "notLookedUp"));
        check.domain = Some(Domain::undetermined(&["connectivity.instanceResolution"]));
        self.checks.push(check);
        self.finding(
            Certainty::Informational,
            id,
            LocalizedText::new(
                "diagnose.finding.instance_not_looked_up",
                "Without a protocol prefix sqlcmd connects to a local named instance over shared \
                 memory first and asks SQL Server Browser only if that fails; this depth opens no \
                 connection, so the instance was not looked up. Run the default depth, or use \
                 tcp:host\\instance to check the SQL Server Browser lookup.",
                vec![],
            ),
        );
    }

    /// Instance resolution, from the `instance_lookup` stage. What it blocks
    /// when it gave no endpoint.
    fn instance_resolution(
        &mut self,
        target: &Target,
        lookup: Option<&Step>,
        over_tcp: bool,
        not_tcp: Option<Skip>,
        timed_out: bool,
    ) -> Option<Skip> {
        let id = CheckId::InstanceResolution;
        let Some(step) = lookup else {
            let skip = match not_tcp {
                Some(skip) if !over_tcp => skip,
                _ if target.protocol == Protocol::Admin => Skip::not_applicable(
                    "diagnose.skip.admin_port_1434",
                    "the dedicated administrator connection uses port 1434",
                    vec![],
                ),
                _ if target.instance.is_some() && target.port.is_some() => {
                    Skip::not_applicable("diagnose.skip.port_given", "a port was given", vec![])
                }
                _ => Skip::not_applicable(
                    "diagnose.skip.not_named_instance",
                    "not a named instance",
                    vec![],
                ),
            };
            self.checks.push(Check::skipped(id, skip));
            return None;
        };
        let host = step
            .detail(connect_stage::SERVER)
            .map_or_else(|| target.resolvable_host().into_owned(), str::to_string);
        let instance = step
            .detail(connect_stage::INSTANCE)
            .map(str::to_string)
            .or_else(|| target.instance.clone())
            .unwrap_or_default();
        // The Browser's DAC request, for a dedicated administrator
        // connection's port. A default instance's asks for `MSSQLServer`,
        // once port 1434 did not connect: the check names no instance.
        let dac = step.detail(connect_stage::REQUEST) == Some(connect_stage::REQUEST_DAC);
        let default_dac = dac && target.instance.is_none();
        let mut check = Check::new(id, Coverage::Passed);
        check.deadline_ms = Some(BROWSER_TIMEOUT_MS);
        check.duration_ms = Some(step.duration_ms);
        check
            .fields
            .push(Field::identifier("host", host.clone(), Category::Host));
        if !default_dac {
            check.fields.push(Field::identifier(
                "instance",
                instance.clone(),
                Category::Instance,
            ));
        }
        if dac {
            check
                .fields
                .push(Field::plain(BROWSER_REQUEST, connect_stage::REQUEST_DAC));
        }
        // An explicit transport needs its own endpoint from the answer: a TCP
        // port for `tcp:`, a pipe for `np:`. The client never falls back to
        // the instance's standard pipe, as SNI does not: an answer without a
        // pipe leaves `np:` nothing to open.
        let no_endpoint = step.ok == Some(true)
            && match target.protocol {
                Protocol::Tcp => step.detail(connect_stage::PORT).is_none(),
                Protocol::NamedPipe => step.detail(connect_stage::PIPE_PATH).is_none(),
                _ => false,
            };
        if step.ok == Some(true) && !no_endpoint {
            if let Some(port) = step.detail(connect_stage::PORT) {
                check.fields.push(Field::plain("port", port));
            }
            // The pipe SQL Server Browser listed, which the client opens
            // next, whether or not it opened (and before it is tried, after a
            // stop at resolution).
            if let Some(pipe) = step.detail(connect_stage::PIPE_PATH) {
                check
                    .fields
                    .push(Field::identifier("pipe", pipe.to_string(), Category::Pipe));
                check.fields.push(Field::plain("pipeSource", "sqlBrowser"));
            }
            self.checks.push(check);
            // The port that did not connect, again: the client does not try
            // it twice and fails with SNI's error 42, the wording of the TCP
            // connect's errors then.
            if default_dac
                && step
                    .detail(connect_stage::PORT)
                    .and_then(|p| p.parse::<u16>().ok())
                    == Some(DAC_PORT)
            {
                self.finding(
                    Certainty::Confirmed,
                    id,
                    LocalizedText::new(
                        "diagnose.finding.dac_port_1434_again",
                        format!(
                            "Port 1434 did not connect, and SQL Server Browser on {host} gave \
                             1434 as the default instance's dedicated administrator connection \
                             (DAC) port: as the client does, sqlcmd does not try it again."
                        ),
                        vec![("host", host.clone())],
                    ),
                );
            }
            return None;
        }
        if step.abandoned() && !timed_out {
            // A cancel cut the lookup short: it did not fail.
            self.checks.push(Check::skipped(id, Skip::Canceled));
            return Some(Skip::Canceled);
        }
        // Name resolution, checked first, reports a lookup that could not
        // resolve the name, unless it passed on an earlier transport's
        // resolving (a default instance's port 1434, before its DAC lookup):
        // the lookup's own resolving failed then, which it reports itself.
        let unresolved = lookup_unresolved(step, timed_out);
        let name_resolved = self
            .checks
            .iter()
            .rev()
            .find(|c| c.id == CheckId::NameResolution)
            .is_some_and(|c| c.coverage == Coverage::Passed);
        if unresolved && !name_resolved {
            self.checks
                .push(Check::skipped(id, Skip::BlockedBy(CheckId::NameResolution)));
            return Some(Skip::BlockedBy(CheckId::NameResolution));
        }
        // What is blocked without the endpoint: a port, which only the user
        // can then give, or a pipe. A dedicated administrator connection
        // takes no port: only the Browser can give it. An instance name
        // longer than a request carries was never sent: the name, not the
        // Browser, is what failed, and no port is asked for.
        let name_too_long = step.detail(connect_stage::RESULT) == Some("instanceNameTooLong");
        let needs_port = target.protocol.uses_tcp() && !dac && !name_too_long;
        let blocks = if needs_port {
            Skip::PortRequired
        } else {
            Skip::BlockedBy(id)
        };
        let code = match step.detail(connect_stage::RESULT) {
            _ if no_endpoint => "noTcpPort",
            _ if step.abandoned() && timed_out => "timedOut",
            Some(connect_stage::NO_ENDPOINT) => "noTcpPort",
            Some(code) => code,
            None => "failed",
        };
        let os_error = step.os_error();
        // A lookup whose own resolving ran out of time never asked SQL
        // Server Browser: no answer of the Browser's was missed.
        let problem = if unresolved && code == "timedOut" {
            LocalizedText::new(
                "diagnose.error.ssrp_resolve_timed_out",
                "the server name did not resolve in the time limit",
                vec![],
            )
        } else {
            ssrp_problem_text(code, step.detail(connect_stage::ERROR))
        };
        let mut record = ErrorRecord::new("sqlBrowser", id, "");
        record.message = problem.clone();
        record.code = Some(code.to_string());
        record.os_error = os_error;
        check.fields.push(Field::plain("result", code));
        if needs_port {
            check
                .fields
                .push(Field::plain(REQUIRES, REQUIRES_EXPLICIT_PORT));
        }
        if ssrp_local_failure(code, os_error) {
            // This computer would not let the request out: the check says
            // nothing about the Browser, so the diagnosis is partial, as
            // for a TCP connect this computer refuses.
            check.coverage = Coverage::Inconclusive;
            check.domain = Some(Domain::specific("client.platform"));
            self.checks.push(check);
            self.errors.push(record);
            self.status = ExecutionStatus::Partial;
            self.limitation_text(LocalizedText::new_with_args(
                "diagnose.limitation.browser_local_failure",
                format!(
                    "This computer did not let sqlcmd ask SQL Server Browser for the \
                     instance's port ({}); instance resolution could not be checked.",
                    problem.render("en-US")
                ),
                vec![LocalizedArg::localized_text("problem", &problem)],
            ));
            if needs_port {
                self.explicit_port_request(&host);
            }
            return Some(blocks);
        }
        // An answer that could not be used is evidence about the Browser; no
        // answer at all is not. A name too long to send is the input's.
        check.coverage = match code {
            "invalidResponse" | "noTcpPort" | "instanceNameTooLong" => Coverage::Diagnosed,
            _ => Coverage::Inconclusive,
        };
        check.domain = Some(if name_too_long {
            Domain::specific("client.inputConfiguration")
        } else if check.coverage == Coverage::Diagnosed {
            Domain::specific("connectivity.instanceResolution")
        } else if unresolved {
            Domain::undetermined(&["connectivity.nameResolution", "connectivity.network"])
        } else {
            Domain::undetermined(&["connectivity.instanceResolution", "connectivity.network"])
        });
        self.checks.push(check);
        if name_too_long {
            self.finding(
                Certainty::Confirmed,
                id,
                LocalizedText::new_with_args(
                    "diagnose.finding.instance_name_too_long",
                    format!(
                        "The instance name {instance} is longer than a SQL Server Browser \
                         request carries (32 bytes in the system code page), so no request was \
                         sent to SQL Server Browser on {host}."
                    ),
                    vec![
                        LocalizedArg::text("instance", instance),
                        LocalizedArg::text("host", host),
                    ],
                ),
            );
            self.errors.push(record);
            return Some(blocks);
        }
        let problem_arg = LocalizedArg::localized_text("problem", &problem);
        let finding = if default_dac {
            LocalizedText::new_with_args(
                "diagnose.finding.browser_no_default_dac_port",
                format!(
                    "Port 1434 did not connect, and SQL Server Browser on {host} gave no other \
                     dedicated administrator connection (DAC) port for the default instance: \
                     {}.",
                    problem.render("en-US")
                ),
                vec![LocalizedArg::text("host", host.clone()), problem_arg],
            )
        } else if dac {
            LocalizedText::new_with_args(
                "diagnose.finding.browser_no_dac_port",
                format!(
                    "SQL Server Browser on {host} gave no dedicated administrator connection \
                     (DAC) port for instance {instance}: {}.",
                    problem.render("en-US")
                ),
                vec![
                    LocalizedArg::text("host", host.clone()),
                    LocalizedArg::text("instance", instance),
                    problem_arg,
                ],
            )
        } else if target.protocol.uses_tcp() {
            LocalizedText::new_with_args(
                "diagnose.finding.browser_no_usable_port",
                format!(
                    "SQL Server Browser on {host} gave no usable port for instance \
                     {instance}: {}.",
                    problem.render("en-US")
                ),
                vec![
                    LocalizedArg::text("host", host.clone()),
                    LocalizedArg::text("instance", instance),
                    problem_arg,
                ],
            )
        } else {
            LocalizedText::new_with_args(
                "diagnose.finding.browser_no_usable_pipe",
                format!(
                    "SQL Server Browser on {host} gave no usable pipe for instance \
                     {instance}: {}.",
                    problem.render("en-US")
                ),
                vec![
                    LocalizedArg::text("host", host.clone()),
                    LocalizedArg::text("instance", instance),
                    problem_arg,
                ],
            )
        };
        self.quoting_finding(Certainty::Confirmed, id, finding);
        if needs_port {
            self.explicit_port_request(&host);
        }
        self.errors.push(record);
        Some(blocks)
    }

    /// The request for an explicit `host,port`, made when SQL Server
    /// Browser gave a named instance no usable port, whatever the depth: no
    /// port is guessed, so only the user can give one.
    fn explicit_port_request(&mut self, host: &str) {
        self.finding(
            Certainty::Informational,
            CheckId::InstanceResolution,
            LocalizedText::new(
                "diagnose.finding.explicit_port_request",
                format!(
                    "Give the instance's port explicitly, as -S {host},<port>: sqlcmd does not \
                     try port 1433 or any other port for a named instance whose port SQL \
                     Server Browser did not give."
                ),
                vec![("host", host.to_string())],
            ),
        );
    }

    /// The TCP connects of the TCP path, the addresses after the one used
    /// included. What it blocks when no address accepted.
    fn tcp_connect(
        &mut self,
        target: &Target,
        tcp: Option<&Transport>,
        blocked: Option<Skip>,
        not_tcp: Option<Skip>,
        superseded: bool,
        canceled: bool,
    ) -> Option<Skip> {
        let id = CheckId::TcpConnect;
        let Some(tcp) = tcp else {
            match blocked {
                Some(skip) if target.protocol.uses_tcp() => {
                    self.checks.push(Check::skipped(id, skip.clone()));
                    return Some(skip);
                }
                _ => {
                    let skip = not_tcp.unwrap_or_else(not_tcp_skip);
                    self.checks.push(Check::skipped(id, skip));
                    return None;
                }
            }
        };
        if let Some(dns) = tcp.dns
            && dns.ok != Some(true)
        {
            let skip = Skip::BlockedBy(CheckId::NameResolution);
            self.checks.push(Check::skipped(id, skip.clone()));
            return Some(skip);
        }
        // A cancel cut the connects short: the ones it abandoned did not
        // fail, and without one that connected the check did not finish.
        let steps: Vec<&Step> = tcp
            .tcp
            .iter()
            .copied()
            .filter(|s| !canceled || s.ok.is_some())
            .collect();
        if canceled && !steps.iter().any(|s| s.ok == Some(true)) {
            let listed = tcp.dns.map_or(0, |dns| listed_addresses(dns).len());
            if steps.len() < tcp.tcp.len() || steps.is_empty() || steps.len() < listed {
                self.checks.push(Check::skipped(id, Skip::Canceled));
                return Some(Skip::Canceled);
            }
        }
        let budget_s = self.request.timeout().as_secs();
        let port: u16 = tcp
            .tcp
            .iter()
            .find_map(|s| s.detail(connect_stage::PORT)?.parse().ok())
            .or(target.port)
            .unwrap_or(if target.protocol == Protocol::Admin {
                DAC_PORT
            } else {
                1433
            });
        let mut check = Check::new(id, Coverage::Passed);
        check.deadline_ms = Some(self.request.timeout_ms());
        check.fields.push(Field::plain("port", port.to_string()));
        let mut records = Vec::new();
        let mut tcp_acceptance_unknown = false;
        for step in &steps {
            let address = step
                .detail(connect_stage::ADDRESS)
                .unwrap_or_default()
                .to_string();
            let port: u16 = step
                .detail(connect_stage::PORT)
                .and_then(|p| p.parse().ok())
                .unwrap_or(port);
            let (result, os_error, message) = match step.ok {
                Some(true) => (TcpResult::Connected, None, None),
                Some(false) if step.detail(connect_stage::TIMED_OUT) == Some("true") => (
                    TcpResult::TimedOut,
                    None,
                    Some(LocalizedText::new(
                        "diagnose.error.no_answer_ms",
                        format!("no answer within {} ms", self.request.timeout_ms()),
                        vec![("ms", self.request.timeout_ms().to_string())],
                    )),
                ),
                Some(false) => {
                    let result = TcpResult::from_fields(
                        step.detail(connect_stage::IO_KIND),
                        step.os_error(),
                    );
                    let message =
                        plain::os_words(step.detail(connect_stage::ERROR).unwrap_or(result.name()));
                    (result, step.os_error(), Some(message))
                }
                // Abandoned: the attempt's time limit dropped it before it
                // answered. It did not fail; it did not answer in time.
                None => (
                    TcpResult::TimedOut,
                    None,
                    Some(LocalizedText::new(
                        "diagnose.error.no_answer_time_limit",
                        format!("no answer within the {budget_s} s time limit"),
                        vec![("seconds", budget_s.to_string())],
                    )),
                ),
            };
            let message = if result == TcpResult::TimedOut
                && step.detail(connect_stage::INCLUDES_TLS) == Some("true")
            {
                tcp_acceptance_unknown = true;
                Some(LocalizedText::new(
                    "diagnose.error.tcp_tls_time_limit",
                    "the combined TCP connection and TLS handshake exceeded the time limit; \
                     whether TCP was accepted is unknown"
                        .to_string(),
                    vec![],
                ))
            } else {
                message
            };
            check.attempts.push(TcpAttempt {
                address: address.clone(),
                port,
                result,
                os_error,
                duration_ms: step.duration_ms,
            });
            if let Some(message) = message {
                let mut record = ErrorRecord::new("os", id, "");
                record.message = address_message(&address, port, &message);
                record.os_error = os_error;
                record.code = Some(result.name().to_string());
                record.superseded = superseded;
                records.push(record);
            }
        }
        let connected = check
            .attempts
            .iter()
            .any(|a| a.result == TcpResult::Connected);
        // An address that timed out spent the time limit; otherwise the
        // attempt ended for another reason (a socket this computer would not
        // create, say) before the rest were tried.
        let limit_spent = check
            .attempts
            .iter()
            .any(|a| a.result == TcpResult::TimedOut);
        if (!connected || !canceled)
            && let Some(dns) = tcp.dns
        {
            // The attempt ended before these were tried or, once an address
            // connected, they were past the most the client checks after it:
            // listed, so no address the name gave goes unreported.
            for address in listed_addresses(dns) {
                if check.attempts.iter().any(|a| a.address == address) {
                    continue;
                }
                check.attempts.push(TcpAttempt {
                    address: address.clone(),
                    port,
                    result: TcpResult::NotAttempted,
                    os_error: None,
                    duration_ms: 0,
                });
                // Not tried after a connection is no error.
                if connected {
                    continue;
                }
                let why = if limit_spent {
                    LocalizedText::new(
                        "diagnose.error.not_tried_time_spent",
                        format!(
                            "not tried: the {budget_s} s time limit was spent on earlier \
                             addresses"
                        ),
                        vec![("seconds", budget_s.to_string())],
                    )
                } else {
                    LocalizedText::new(
                        "diagnose.error.not_tried_attempt_ended",
                        "not tried: the connection attempt ended before it",
                        vec![],
                    )
                };
                let mut record = ErrorRecord::new("os", id, "");
                record.message = address_message(&address, port, &why);
                record.code = Some(TcpResult::NotAttempted.name().to_string());
                record.superseded = superseded;
                records.push(record);
            }
        }
        let first = steps.iter().map(|s| s.started).min();
        let last = steps.iter().map(|s| s.ended).max();
        check.duration_ms = Some(match (first, last) {
            (Some(first), Some(last)) => {
                u64::try_from(last.saturating_duration_since(first).as_millis()).unwrap_or(u64::MAX)
            }
            _ => 0,
        });
        self.errors.extend(records);

        if connected {
            self.checks.push(check);
            return None;
        }
        let blocks = Some(Skip::BlockedBy(CheckId::TcpConnect));
        if tcp_acceptance_unknown {
            check.coverage = Coverage::Inconclusive;
            // Read by the error wording: no failed-open summary for it.
            check.fields.push(Field::plain("tcpAcceptance", "unknown"));
            check.domain = Some(Domain::undetermined(&[
                "connectivity.network",
                "target.sqlServer",
            ]));
            self.checks.push(check);
            self.finding(
                Certainty::Informational,
                id,
                LocalizedText::new(
                    "diagnose.finding.tcp_tls_unconfirmed",
                    format!(
                        "TCP connection and TLS negotiation did not complete within the time \
                         limit on port {port}. A server may have accepted TCP and stalled during \
                         TLS; TCP reachability is unconfirmed."
                    ),
                    vec![("port", port.to_string())],
                ),
            );
            return blocks;
        }
        // The addresses a local failure left untried say nothing either way:
        // the ones tried must all have failed here, and at least one was.
        let tried: Vec<&TcpAttempt> = check
            .attempts
            .iter()
            .filter(|a| a.result != TcpResult::NotAttempted)
            .collect();
        // Port 0, which the client takes as a port, is no port a server
        // listens on: the operating system refuses every connect to it (as
        // an address not valid here, 10049 on Windows, or as a refusal), so
        // the port given is wrong, not this computer or the network.
        if port == 0 && !tried.is_empty() {
            check.coverage = Coverage::Diagnosed;
            check.domain = Some(Domain::specific("client.inputConfiguration"));
            self.checks.push(check);
            self.finding(
                Certainty::Confirmed,
                id,
                LocalizedText::new(
                    "diagnose.finding.port_zero",
                    "The port is 0, which no server listens on: no TCP connection to it can be \
                     made.",
                    vec![],
                ),
            );
            return blocks;
        }
        if !tried.is_empty()
            && tried
                .iter()
                .all(|a| a.os_error.is_some_and(local_facility_error))
        {
            // This computer refused to open the connection: the check says
            // nothing about the target, so the diagnosis is partial.
            let codes: Vec<String> = tried
                .iter()
                .filter_map(|a| a.os_error.map(|e| e.to_string()))
                .collect();
            check.coverage = Coverage::Inconclusive;
            check.domain = Some(Domain::specific("client.platform"));
            self.checks.push(check);
            self.status = ExecutionStatus::Partial;
            self.limitation_text(LocalizedText::new_with_args(
                "diagnose.limitation.local_facility_error",
                format!(
                    "This computer did not let sqlcmd open a network connection (operating-system \
                     error {}); network reachability could not be checked.",
                    codes.join(&list_separator("en-US"))
                ),
                vec![LocalizedArg::joined(
                    "codes",
                    codes,
                    "diagnose.list.separator",
                )],
            ));
            return blocks;
        }

        let results: Vec<TcpResult> = check.attempts.iter().map(|a| a.result).collect();
        let all = |r: TcpResult| !results.is_empty() && results.iter().all(|x| *x == r);
        // No answer, or no time left to ask: nothing says whether the port is open.
        let unanswered = results
            .iter()
            .all(|r| matches!(r, TcpResult::TimedOut | TcpResult::NotAttempted));
        check.coverage = if unanswered {
            Coverage::Inconclusive
        } else {
            Coverage::Diagnosed
        };
        check.domain = Some(if all(TcpResult::Refused) {
            Domain::undetermined(&["connectivity.network", "target.sqlServer"])
        } else if !results.is_empty()
            && results.iter().all(|r| {
                matches!(
                    r,
                    TcpResult::HostUnreachable | TcpResult::NetworkUnreachable
                )
            })
        {
            Domain::specific("connectivity.network")
        } else {
            Domain::undetermined(&["connectivity.network"])
        });
        let summary: Vec<String> = check
            .attempts
            .iter()
            .map(|a| format!("{} {}", a.address, a.result.name()))
            .collect();
        // Refused away from the loopback address: the DAC listens there
        // alone unless the server allows remote admin connections.
        let dac_remote_refused = target.protocol == Protocol::Admin
            && all(TcpResult::Refused)
            && !check.attempts.iter().any(|a| {
                a.address
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            });
        self.checks.push(check);
        self.finding(
            Certainty::Confirmed,
            id,
            LocalizedText::new_with_args(
                "diagnose.finding.no_address_accepted_tcp",
                format!(
                    "No address accepted a TCP connection on port {port}: {}.",
                    summary.join(&list_separator("en-US"))
                ),
                vec![
                    LocalizedArg::text("port", port.to_string()),
                    LocalizedArg::joined("summary", summary, "diagnose.list.separator"),
                ],
            ),
        );
        if all(TcpResult::Refused) {
            self.finding(
                Certainty::Suspected,
                id,
                LocalizedText::new(
                    "diagnose.finding.no_tcp_listener",
                    format!("Nothing is listening on port {port} at those addresses."),
                    vec![("port", port.to_string())],
                ),
            );
        }
        if dac_remote_refused {
            self.finding(
                Certainty::Suspected,
                id,
                LocalizedText::new(
                    "diagnose.finding.dac_remote_admin_connections",
                    "Unless its 'remote admin connections' option is on, SQL Server accepts a \
                     dedicated administrator connection (DAC) only from its own computer, on \
                     the loopback address.",
                    vec![],
                ),
            );
        }
        blocks
    }

    /// SQL Server Browser answered, but the attempt ended (its time limit
    /// spent on the lookup, say) before the transport the answer pointed to,
    /// the TCP port or the pipe: that transport was needed, so the check is
    /// not attempted, with what ended the attempt, rather than not
    /// applicable. What it blocks.
    fn transport_not_reached(
        &mut self,
        unreached: &Unreached,
        ended: &Ended,
        attempt_ms: u64,
    ) -> Option<Skip> {
        let id = CheckId::TcpConnect;
        let error = match ended {
            Ended::Failed(error) => error,
            Ended::Canceled => {
                self.checks.push(Check::skipped(id, Skip::Canceled));
                return Some(Skip::Canceled);
            }
            // An attempt that did not fail ended on a transport.
            Ended::Connected | Ended::Stopped => {
                self.checks.push(Check::skipped(id, not_tcp_skip()));
                return None;
            }
        };
        // A client whose time limit runs out before it tries a transport
        // reports that nothing it tried worked, as a protocol error, not as a
        // timeout: the time the attempt took says which it was.
        let spent;
        let (error, text) = if matches!(error, Error::ProtocolError(_))
            && attempt_ms >= self.request.timeout_ms()
        {
            let seconds = self.request.timeout().as_secs();
            let text = LocalizedText::new(
                "diagnose.error.time_limit_after_browser",
                format!("the {seconds} s time limit ran out after SQL Server Browser answered"),
                vec![("seconds", seconds.to_string())],
            );
            spent = own_timeout(&text);
            (&spent, text)
        } else {
            (error, self.failure_text(error))
        };
        let classified = classify_connection_error(
            error,
            &text,
            None,
            &self.request.authentication,
            self.integrated_choice,
        );
        let mut check = Check::new(id, Coverage::Inconclusive);
        check.deadline_ms = Some(self.request.timeout_ms());
        let finding = match unreached {
            Unreached::Tcp(port) => {
                check.fields.push(Field::plain("port", *port));
                LocalizedText::new_with_args(
                    "diagnose.finding.tcp_not_attempted",
                    format!(
                        "No TCP connection to port {port} was attempted: the connection attempt \
                         ended first: {text}."
                    ),
                    vec![
                        LocalizedArg::text("port", port.to_string()),
                        LocalizedArg::localized_text("error", &text),
                    ],
                )
            }
            Unreached::Pipe(pipe) => {
                check
                    .fields
                    .push(Field::plain("transport", Protocol::NamedPipe.name()));
                check
                    .fields
                    .push(Field::identifier("pipe", pipe.clone(), Category::Pipe));
                let transport = Protocol::NamedPipe.name();
                LocalizedText::new_with_args(
                    "diagnose.finding.pipe_not_attempted",
                    format!(
                        "The {transport} transport to {pipe} was not attempted: the connection \
                         attempt ended first: {text}."
                    ),
                    vec![
                        LocalizedArg::text("transport", transport.to_string()),
                        LocalizedArg::text("pipe", pipe.clone()),
                        LocalizedArg::localized_text("error", &text),
                    ],
                )
            }
        };
        check
            .fields
            .push(Field::plain("result", TcpResult::NotAttempted.name()));
        check.domain = Some(classified.domain);
        self.checks.push(check);
        self.finding_quoting(Certainty::Confirmed, id, finding, &text);
        self.errors
            .extend(classified.errors.into_iter().map(|mut record| {
                record.check = id;
                record
            }));
        Some(Skip::BlockedBy(id))
    }

    /// The pipe the attempt ended on (`np:`, `lpc:`, LocalDB) did not open:
    /// reachability is checked on that transport, which the check names, and
    /// not on TCP. What it blocks.
    fn pipe_not_opened(&mut self, transport: &Transport, ended: &Ended) -> Option<Skip> {
        let id = CheckId::TcpConnect;
        let pipe = transport.pipe?;
        if pipe.abandoned() && ended.canceled() {
            self.checks.push(Check::skipped(id, Skip::Canceled));
            return Some(Skip::Canceled);
        }
        let protocol = transport.protocol();
        // The pipe ends the run here: its errors are worded as this
        // transport's, as the connection attempt words its own.
        self.transport = Some(protocol);
        // No answer in time: the attempt's limit abandoned the open, or the
        // open ended on the pipe's own time limit for a free instance, which
        // the client records as `TimedOut` (as it does Windows' semaphore
        // time-out, error 121).
        let timed_out = pipe.abandoned() || pipe.detail(connect_stage::IO_KIND) == Some("TimedOut");
        let message = if pipe.abandoned() {
            let seconds = self.request.timeout().as_secs();
            LocalizedText::new(
                "diagnose.error.no_answer_time_limit",
                format!("no answer within the {seconds} s time limit"),
                vec![("seconds", seconds.to_string())],
            )
        } else {
            match (pipe.detail(connect_stage::ERROR), ended) {
                (Some(error), _) => plain::os_words(error),
                (None, Ended::Failed(error)) => self.failure_text(error),
                (None, _) => {
                    LocalizedText::new("diagnose.error.not_opened", "it was not opened", vec![])
                }
            }
        };
        let code = if timed_out { "timedOut" } else { "failed" };
        // The operating system said no, as for a refused TCP connect; no
        // answer in time says nothing.
        let mut check = Check::new(
            id,
            if pipe.failed() && !timed_out {
                Coverage::Diagnosed
            } else {
                Coverage::Inconclusive
            },
        );
        check.deadline_ms = Some(self.request.timeout_ms());
        check.duration_ms = Some(pipe.duration_ms);
        check
            .fields
            .push(Field::plain("transport", protocol.name()));
        if let Some(path) = pipe.detail(connect_stage::PIPE_PATH) {
            check
                .fields
                .push(Field::identifier("pipe", path, Category::Pipe));
        }
        check.fields.push(Field::plain("result", code));
        check.domain = Some(Domain::undetermined(&[
            "connectivity.network",
            "target.sqlServer",
        ]));
        self.checks.push(check);
        let reason_english = message.render("en-US");
        let reason = LocalizedArg::localized_text("reason", &message);
        let finding = if protocol == Protocol::SharedMemory {
            LocalizedText::new_with_args(
                "diagnose.finding.shared_memory_did_not_open",
                format!("Shared memory to this computer did not open ({reason_english})."),
                vec![reason],
            )
        } else {
            let transport = protocol.name();
            LocalizedText::new_with_args(
                "diagnose.finding.pipe_did_not_open",
                format!("The {transport} transport did not open ({reason_english})."),
                vec![
                    LocalizedArg::text("transport", transport.to_string()),
                    reason,
                ],
            )
        };
        self.finding_quoting(Certainty::Confirmed, id, finding, &message);
        let mut record = ErrorRecord::new("os", id, "");
        record.message = message;
        record.os_error = pipe.os_error();
        record.code = Some(code.to_string());
        self.errors.push(record);
        Some(Skip::BlockedBy(id))
    }

    /// Sets aside preliminary failures that do not describe the successful
    /// connection. The errors stay as evidence, marked superseded.
    fn not_on_the_path(&mut self, reason: &Skip) {
        const PATH: [CheckId; 3] = [
            CheckId::NameResolution,
            CheckId::InstanceResolution,
            CheckId::TcpConnect,
        ];
        let mut set_aside = Vec::new();
        for check in &mut self.checks {
            if PATH.contains(&check.id)
                && (check.coverage.failed() || check.coverage == Coverage::Skipped)
            {
                *check = Check::skipped(check.id, reason.clone());
                set_aside.push(check.id);
            }
        }
        for error in &mut self.errors {
            if PATH.contains(&error.check) {
                error.superseded = true;
            }
        }
        self.findings.retain(|f| !set_aside.contains(&f.check));
    }

    /// A default instance's dedicated administrator connection did not
    /// connect on port 1434 (`group`); as the client does, sqlcmd then asked
    /// SQL Server Browser for its DAC port and connected there, checked
    /// below. Its errors, a resolver that failed (whether or not the DNS
    /// cache then gave addresses) or connects that failed, are kept,
    /// superseded: the driver reports none of them.
    fn dac_default_port_moved_past(&mut self, group: &Transport) {
        let unresolved = group
            .dns
            .filter(|d| resolver_failed(d))
            .map(|dns| self.superseded_resolver_failure(dns));
        let mut reason = None;
        for step in group.tcp.iter().filter(|s| s.ok != Some(true)) {
            let address = step.detail(connect_stage::ADDRESS).unwrap_or_default();
            let message = match step.detail(connect_stage::ERROR) {
                Some(error) => plain::os_words(error),
                None => {
                    LocalizedText::new("diagnose.error.not_connected", "it did not connect", vec![])
                }
            };
            let mut record = ErrorRecord::new("os", CheckId::TcpConnect, "");
            record.message = address_message(address, DAC_PORT, &message);
            record.os_error = step.os_error();
            record.superseded = true;
            self.errors.push(record);
            reason.get_or_insert(message);
        }
        // A connect's failure when there is one (after a failed resolving the
        // client may still try cached addresses), else the name's.
        let reason = reason.or(unresolved).unwrap_or_else(|| {
            LocalizedText::new("diagnose.error.not_connected", "it did not connect", vec![])
        });
        let reason_english = reason.render("en-US");
        self.finding_quoting(
            Certainty::Informational,
            CheckId::TcpConnect,
            LocalizedText::new_with_args(
                "diagnose.finding.dac_default_port_not_connected",
                format!(
                    "Port 1434, a default instance's dedicated administrator connection (DAC) \
                     port, did not connect ({reason_english}); as the client does, sqlcmd then \
                     asked SQL Server Browser for the DAC port, checked below."
                ),
                vec![LocalizedArg::localized_text("reason", &reason)],
            ),
            &reason,
        );
    }

    /// Keeps the failure of port 1434's resolving (`dns`), which a default
    /// instance's DAC lookup moved past, as evidence, superseded. What it
    /// failed with.
    fn superseded_resolver_failure(&mut self, dns: &Step) -> LocalizedText {
        let (code, from_text, message) = resolver_failure(dns);
        let mut record = ErrorRecord::new("os", CheckId::NameResolution, "");
        record.message = message.clone();
        record.os_error = dns.os_error();
        record.code = Some(code.to_string());
        record.from_message_text = from_text;
        record.superseded = true;
        self.errors.push(record);
        message
    }

    /// The transports the client moved past (shared memory that did not
    /// open, a TCP path that failed, without a prefix; for a default
    /// instance's dedicated administrator connection, port 1434 before its
    /// DAC port): an informational finding each, and their errors kept as
    /// evidence, marked superseded, as a normal run reports only the last
    /// transport's. `np:` is no protocol order: its one pipe is the
    /// connection's. `listed_pipe` is the pipe SQL Server Browser listed,
    /// which the order moves on to after TCP for a named instance; the
    /// order's pipe is otherwise the server's standard pipe.
    fn moved_past(
        &mut self,
        target: &Target,
        groups: &[Transport],
        current: Option<usize>,
        all: &[&Step],
        listed_pipe: Option<&str>,
    ) {
        for (index, group) in groups.iter().enumerate() {
            if Some(index) == current {
                continue;
            }
            // A default instance's dedicated administrator connection on
            // port 1434, after which the client asked for its DAC port.
            if target.protocol == Protocol::Admin && group.is_tcp() {
                self.dac_default_port_moved_past(group);
                continue;
            }
            // Without a next transport, SQL Server Browser was asked next,
            // for the TCP port.
            let next = groups.get(index + 1);
            let (next_id, next_name) = match next.map(Transport::protocol) {
                Some(Protocol::Tcp) | None => ("diagnose.transport.tcp", "TCP"),
                Some(Protocol::SharedMemory) => {
                    ("diagnose.transport.shared_memory", "shared memory")
                }
                Some(_) => ("diagnose.transport.named_pipes", "named pipes"),
            };
            // The pipe the order moved on to is the one SQL Server Browser
            // listed, as the report's `pipeSource` says.
            let to_listed_pipe = listed_pipe.is_some()
                && next
                    .and_then(|n| n.pipe)
                    .and_then(|pipe| pipe.detail(connect_stage::PIPE_PATH))
                    == listed_pipe;
            match group.pipe {
                Some(pipe) if !group.opened() => {
                    let reason = match pipe.detail(connect_stage::ERROR) {
                        Some(error) => plain::os_words(error),
                        None => LocalizedText::new(
                            "diagnose.error.not_opened",
                            "it was not opened",
                            vec![],
                        ),
                    };
                    let reason_english = reason.render("en-US");
                    let next_arg = LocalizedArg::message("next", next_id, next_name);
                    let reason_arg = LocalizedArg::localized_text("reason", &reason);
                    let finding = if group.protocol() == Protocol::SharedMemory {
                        LocalizedText::new_with_args(
                            "diagnose.finding.shared_memory_not_opened",
                            format!(
                                "Shared memory to this computer did not open ({reason_english}); \
                                 without a protocol prefix sqlcmd then tries {next_name}, \
                                 checked below."
                            ),
                            vec![reason_arg, next_arg],
                        )
                    } else {
                        let transport = group.protocol().name();
                        LocalizedText::new_with_args(
                            "diagnose.finding.pipe_transport_not_opened",
                            format!(
                                "The {transport} transport did not open ({reason_english}); \
                                 without a protocol prefix sqlcmd then tries {next_name}, \
                                 checked below."
                            ),
                            vec![
                                LocalizedArg::text("transport", transport.to_string()),
                                reason_arg,
                                next_arg,
                            ],
                        )
                    };
                    self.quoting_finding(
                        Certainty::Informational,
                        CheckId::ConnectionAttempt,
                        finding,
                    );
                    let mut record = ErrorRecord::new("os", CheckId::ConnectionAttempt, "");
                    record.message = reason;
                    record.os_error = pipe.os_error();
                    record.superseded = true;
                    self.errors.push(record);
                }
                None if !group.opened() => self.finding(
                    Certainty::Informational,
                    CheckId::ConnectionAttempt,
                    match (to_listed_pipe, self.wants(Depth::ConnectionAttempt)) {
                        (false, true) => LocalizedText::new(
                            "diagnose.finding.named_pipe_fallback",
                            "TCP did not connect; without a protocol prefix sqlcmd then tries \
                             named pipes, so the connection attempt was made over the server's \
                             standard pipe.",
                            vec![],
                        ),
                        (false, false) => LocalizedText::new(
                            "diagnose.finding.named_pipe_fallback_untried",
                            "TCP did not connect; without a protocol prefix sqlcmd then tries the \
                             server's standard pipe.",
                            vec![],
                        ),
                        (true, true) => LocalizedText::new(
                            "diagnose.finding.listed_pipe_fallback",
                            "TCP did not connect; without a protocol prefix sqlcmd then tries \
                             named pipes, so the connection attempt was made over the pipe SQL \
                             Server Browser listed.",
                            vec![],
                        ),
                        (true, false) => LocalizedText::new(
                            "diagnose.finding.listed_pipe_fallback_untried",
                            "TCP did not connect; without a protocol prefix sqlcmd then tries the \
                             pipe SQL Server Browser listed.",
                            vec![],
                        ),
                    },
                ),
                _ => {
                    // The transport opened, and the attempt over it failed in
                    // a way the client moves on from: its failed phases are
                    // kept, superseded by the transport the client moved to.
                    let from = group.started();
                    let until = next.and_then(Transport::started);
                    let failed: Vec<&Step> = all
                        .iter()
                        .copied()
                        .filter(|s| {
                            matches!(s.stage, Stage::Prelogin | Stage::Tls | Stage::Login)
                                && s.failed()
                                && from.is_none_or(|f| s.started >= f)
                                && until.is_none_or(|u| s.started < u)
                        })
                        .collect();
                    let phase_message = |step: &Step| match step.detail(connect_stage::ERROR) {
                        Some(error) => plain::phase_words(step.stage, error),
                        None => LocalizedText::new(
                            step.stage.title_id(),
                            step.stage.title_english(),
                            vec![],
                        ),
                    };
                    let first_error = failed.first().map(|step| phase_message(step));
                    for step in failed {
                        let mut record = ErrorRecord::new("client", CheckId::ConnectionAttempt, "");
                        record.message = phase_message(step);
                        record.os_error = step.os_error();
                        record.superseded = true;
                        self.errors.push(record);
                    }
                    if group.pipe.is_none() {
                        self.finding(
                            Certainty::Informational,
                            CheckId::ConnectionAttempt,
                            if to_listed_pipe {
                                LocalizedText::new(
                                    "diagnose.finding.listed_pipe_fallback_after_attempt",
                                    "The connection attempt over TCP failed; without a protocol \
                                     prefix sqlcmd then tries named pipes, so the connection \
                                     attempt was made over the pipe SQL Server Browser listed.",
                                    vec![],
                                )
                            } else {
                                LocalizedText::new(
                                    "diagnose.finding.named_pipe_fallback_after_attempt",
                                    "The connection attempt over TCP failed; without a protocol \
                                     prefix sqlcmd then tries named pipes, so the connection \
                                     attempt was made over the server's standard pipe.",
                                    vec![],
                                )
                            },
                        );
                    } else {
                        let reason = first_error.unwrap_or_else(|| {
                            LocalizedText::new(
                                "diagnose.error.attempt_ended",
                                "the connection attempt ended",
                                vec![],
                            )
                        });
                        let reason_english = reason.render("en-US");
                        let reason_arg = LocalizedArg::localized_text("reason", &reason);
                        let next_arg = LocalizedArg::message("next", next_id, next_name);
                        let transport = group.protocol().name();
                        let finding = if group.protocol() == Protocol::SharedMemory {
                            LocalizedText::new_with_args(
                                "diagnose.finding.shared_memory_attempt_failed",
                                format!(
                                    "Shared memory to this computer opened, but the connection \
                                     attempt over it failed ({reason_english}); without a \
                                     protocol prefix sqlcmd then tries {next_name}, checked below."
                                ),
                                vec![reason_arg, next_arg],
                            )
                        } else {
                            LocalizedText::new_with_args(
                                "diagnose.finding.pipe_transport_attempt_failed",
                                format!(
                                    "The {transport} transport opened, but the connection attempt \
                                     over it failed ({reason_english}); without a protocol prefix \
                                     sqlcmd then tries {next_name}, checked below."
                                ),
                                vec![
                                    LocalizedArg::text("transport", transport.to_string()),
                                    reason_arg,
                                    next_arg,
                                ],
                            )
                        };
                        self.quoting_finding(
                            Certainty::Informational,
                            CheckId::ConnectionAttempt,
                            finding,
                        );
                    }
                }
            }
        }
    }

    fn prepare_driver_checks(&mut self) {
        self.checks.retain(|check| {
            matches!(
                check.id,
                CheckId::ConnectionInput
                    | CheckId::NameResolution
                    | CheckId::InstanceResolution
                    | CheckId::TcpConnect
            )
        });
        for check in &mut self.checks {
            if check.skip == Some(Skip::BlockedBy(CheckId::ConnectionAttempt)) {
                *check = Check::skipped(
                    check.id,
                    Skip::not_applicable(
                        "diagnose.skip.diagnostic_stage_not_observed",
                        "diagnose's own check stopped before this stage; sqlcmd's own connection makes the connection attempt",
                        vec![],
                    ),
                );
            }
        }
    }

    /// The connection attempt and session validation made by sqlcmd itself,
    /// with its own driver and settings: they decide the result. `endpoint`
    /// is the host and port the SPN is made from, when `mssql-tds`'s
    /// diagnostic connection opened its transport; `preliminary` is the steps
    /// of that diagnostic connection, read only with `endpoint`, which exists
    /// only when the connection stopped where it was asked and so did not
    /// fail. When the driver fails in a way its errors leave open (not a
    /// refused login or database, not a missing driver) and that transport
    /// opened, `mssql-tds` logs in too, for evidence only: phase timings, the
    /// TLS failure, Kerberos; or, when it connects where the driver could not,
    /// that the problem is in sqlcmd's own connection. An
    /// `ActiveDirectoryIntegrated` login whose choice between Microsoft Entra
    /// and SSPI the driver did not show is tried after a refused login too: it
    /// sends no password, and the attempt shows the choice.
    async fn driver_attempt(
        &mut self,
        driver: driver::DriverHook,
        target: &Target,
        endpoint: Option<(String, u16)>,
        preliminary: &[&Step],
    ) {
        let transport_opened = endpoint.is_some();
        let started = Instant::now();
        let query = self
            .wants(Depth::SessionValidation)
            .then_some(driver::DRIVER_QUERY);
        let seconds = u32::try_from(self.request.timeout().as_secs())
            .unwrap_or(u32::MAX)
            .max(1);
        // The driver blocks this thread; a cancel is seen once it returns,
        // within the time limit it was given.
        let callback_started_unix_ms = unix_ms_now();
        let outcome = driver.connect(query, seconds);
        let probe_midpoint_unix_ms = callback_started_unix_ms
            .saturating_add(i64::try_from(outcome.connect_ms).unwrap_or(i64::MAX))
            .saturating_add(i64::try_from(outcome.query_ms / 2).unwrap_or(i64::MAX));
        let mut check = Check::new(CheckId::ConnectionAttempt, Coverage::Passed);
        check.duration_ms = Some(outcome.connect_ms.min(millis(started)));
        check.deadline_ms = Some(self.request.timeout_ms());
        self.local_endpoint = self.endpoint_is_local(
            outcome
                .cell(driver::column::TRANSPORT)
                .map(driver::transport_name),
            preliminary,
        );
        if outcome.connected {
            self.errors
                .extend(driver_records(&outcome, CheckId::ConnectionAttempt));
            let transport = outcome
                .cell(driver::column::TRANSPORT)
                .map(driver::transport_name)
                .filter(|transport| *transport != "other");
            if let Some(transport) = transport {
                check.fields.push(Field::plain("transport", transport));
            }
            if self.request.authentication == Authentication::EntraIntegrated {
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.integrated_choice_unreported",
                    "sqlcmd does not say whether this -G login used Microsoft Entra or Windows \
                     authentication (Kerberos on Linux and macOS).",
                    vec![],
                ));
            }

            let driver_check = self.checks.len();
            self.checks.push(check);
            self.authentication = Some(AuthOutcome::Succeeded);
            self.server = Some(ServerInfo {
                name: outcome
                    .cell(driver::column::SERVER_NAME)
                    .map(str::to_string),
                version: outcome
                    .cell(driver::column::VERSION)
                    .map(|version| version.split('.').take(3).collect::<Vec<_>>().join(".")),
                database: outcome
                    .cell(driver::column::DATABASE)
                    .unwrap_or_default()
                    .to_string(),
                // ODBC Driver 18 connects encrypted, or not at all, when
                // encryption is mandatory or strict; otherwise it does not say.
                encrypted: matches!(self.request.encrypt, Encrypt::Mandatory | Encrypt::Strict)
                    .then_some(true),
                engine_edition: None,
            });
            // sqlcmd connected over another transport: the TCP path is not
            // its path, so what was found on it does not count.
            if off_the_tcp_path(transport) {
                self.not_on_the_path(&own_connection_not_tcp_skip());
            } else {
                self.not_on_the_path(&own_connection_succeeded_skip());
            }
            if query.is_some() {
                if cancel_requested() && !outcome.query_failed && outcome.row.is_empty() {
                    self.checks
                        .push(Check::skipped(CheckId::SessionValidation, Skip::Canceled));
                } else {
                    self.driver_session(&outcome, probe_midpoint_unix_ms);
                    // After the check, whose timing comes from the callback, so
                    // that telemetry cannot change what it reports. With
                    // telemetry off there is no session and this does nothing.
                    if let Some(raw) = driver_server_info(&outcome) {
                        crate::telemetry::record_server_info(&raw);
                    }
                }
            }
            self.enrich_driver_check(driver_check, endpoint.as_ref(), self.request.timeout())
                .await;
            // The driver reports its result, not the certificate it saw: read
            // the server's certificate with a handshake of our own, over TCP.
            if endpoint.is_some() && on_the_tcp_path(transport, preliminary) {
                // With Strict encryption the preliminary transport included
                // the handshake: no second one for what it already saw.
                // The preliminary attempt stopped where it was asked, so it did
                // not fail.
                self.certificate_from_steps(driver_check, preliminary);
                self.certificate_attempt(driver_check).await;
            }
            return;
        }

        let records = driver_records(&outcome, CheckId::ConnectionAttempt);
        let first = first_driver_message(&outcome, CheckId::ConnectionAttempt);
        let any_error = |numbers: &[u32]| {
            records
                .iter()
                .any(|r| r.number.is_some_and(|n| numbers.contains(&n)))
        };
        let missing_driver = outcome
            .records
            .iter()
            .any(|r| driver::driver_load_failure(&r.sql_state));
        // SQL Server itself refused the connection: an error the server raised
        // has its number and a SQLSTATE the driver's own errors (08001, 08S01,
        // HYT00, IM...) do not use. The driver gives no severity at login.
        let server_refused_by = |r: &ErrorRecord| {
            r.number.is_some()
                && (r.class.is_some()
                    || r.sql_state
                        .as_deref()
                        .is_some_and(|s| matches!(s, "28000" | "42000" | "37000" | "08004")))
        };
        let server_refused = records.iter().any(server_refused_by);
        // A database that could not be opened comes after a login that
        // worked: the 18456 SQL Server sends with its 4060 is not an
        // authentication failure.
        let refused_database = any_error(&DATABASE_ERRORS);
        let refused_login = any_error(&LOGIN_ERRORS) && !refused_database;
        // 18452 is SQL Server refusing a login that used SSPI, but not of one
        // cause. An ActiveDirectoryIntegrated login gets the limitation once
        // the diagnostic client finds it to use SSPI, below.
        let refused_18452 = any_error(&[18452]) && !refused_database;
        if refused_18452 && self.logs_in_with_sspi() {
            self.limitation_text(kerberos::login_18452_limitation());
        }
        // The driver could not get a Microsoft Entra token for the login.
        let token_failed = self.request.authentication.is_entra()
            && outcome
                .records
                .iter()
                .any(|r| r.sql_state == driver::ENTRA_TOKEN_FAILED);
        if token_failed && self.request.authentication == Authentication::EntraIntegrated {
            self.integrated_choice = Some(IntegratedChoice::Entra);
        }
        let choice_open = self.request.authentication == Authentication::EntraIntegrated
            && self.integrated_choice.is_none();
        // The finding quotes the record that decided the classification
        // below, in the driver's order; with none, the first message.
        let in_number =
            |r: &ErrorRecord, numbers: &[u32]| r.number.is_some_and(|n| numbers.contains(&n));
        let decided_by: Option<&ErrorRecord> = if refused_login {
            records.iter().find(|r| in_number(r, &LOGIN_ERRORS))
        } else if refused_database {
            // Its finding is in sqlcmd's own words; nothing is quoted.
            None
        } else if token_failed {
            records
                .iter()
                .find(|r| r.sql_state.as_deref() == Some(driver::ENTRA_TOKEN_FAILED))
        } else if missing_driver {
            records.iter().find(|r| {
                r.sql_state
                    .as_deref()
                    .is_some_and(driver::driver_load_failure)
            })
        } else if server_refused {
            records.iter().find(|r| server_refused_by(r))
        } else {
            None
        };
        let first = decided_by
            .and_then(|r| r.text.clone())
            .filter(|text| !text.render("en-US").is_empty())
            .unwrap_or(first);
        let (coverage, domain, auth) = if refused_login {
            (
                Coverage::Diagnosed,
                domain_of(authentication_domains(
                    &self.request.authentication,
                    self.integrated_choice,
                )),
                AuthOutcome::Failed,
            )
        } else if refused_database {
            (
                Coverage::Diagnosed,
                Domain::specific("target.sqlServer"),
                AuthOutcome::Succeeded,
            )
        } else if token_failed {
            (
                Coverage::Diagnosed,
                Domain::specific(ENTRA_DOMAIN),
                AuthOutcome::Failed,
            )
        } else if missing_driver {
            (
                Coverage::Diagnosed,
                Domain::specific("client.driver"),
                AuthOutcome::NotEvaluated,
            )
        } else if server_refused {
            (
                Coverage::Diagnosed,
                Domain::specific("target.sqlServer"),
                AuthOutcome::Failed,
            )
        } else {
            (
                Coverage::Inconclusive,
                Domain::undetermined(&["connectivity.network", "client.driver"]),
                AuthOutcome::NotEvaluated,
            )
        };
        check.coverage = coverage;
        check.domain = Some(domain);
        self.authentication = Some(auth);
        if token_failed {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.entra_token_failure_stage",
                "sqlcmd's own connection reports that it could not get a Microsoft Entra token (FA004); \
                 its error does not tell acquiring the credential (a password, the Windows \
                 sign-in or a Kerberos ticket) apart from requesting the token.",
                vec![],
            ));
        }
        // SQL Server accepted the login but not the database: said in
        // diagnose's own words alone, as the driver's exact words are in the
        // errors. Any other failure quotes the driver's words, which are
        // flagged for review.
        if refused_database {
            self.finding(
                Certainty::Confirmed,
                CheckId::ConnectionAttempt,
                LocalizedText::new(
                    "diagnose.finding.database_not_opened",
                    "SQL Server accepted the login but could not open the database: it may not \
                     exist, or the login may have no access to it.",
                    vec![],
                ),
            );
        } else {
            let error = LocalizedArg::localized_text("error", &first);
            let failed = match &outcome.driver_name {
                Some(_) => LocalizedText::new_with_args(
                    "diagnose.finding.connection_to_server_failed",
                    format!("sqlcmd's connection to the server failed: {first}"),
                    vec![error],
                ),
                None => LocalizedText::new_with_args(
                    "diagnose.finding.driver_connection_failed_unnamed",
                    format!("sqlcmd's own connection failed: {first}"),
                    vec![error],
                ),
            };
            self.finding_quoting(
                Certainty::Confirmed,
                CheckId::ConnectionAttempt,
                failed,
                &first,
            );
        }
        self.errors.extend(records);
        // What the driver's own error shows goes on the check before the
        // diagnostic client's attempt, which a cancel can cut short: the stage
        // of a Microsoft Entra login (SQL Server ending it, or the driver not
        // getting its token), and how an ActiveDirectoryIntegrated login
        // authenticated.
        if refused_login && server_refused && self.logs_in_with_entra() {
            check
                .fields
                .push(Field::plain("entraStage", "serverRejection"));
        } else if token_failed {
            check
                .fields
                .push(Field::plain("entraStage", "tokenAcquisition"));
        }
        if !choice_open
            && self.request.authentication == Authentication::EntraIntegrated
            && let Some(choice) = self.integrated_choice
        {
            check
                .fields
                .push(Field::plain("authenticationUsed", choice.name()));
        }
        let driver_check = self.checks.len();
        self.checks.push(check.clone());
        let skip = if cancel_requested() {
            Skip::Canceled
        } else {
            Skip::BlockedBy(CheckId::ConnectionAttempt)
        };
        self.skip_rest(CheckId::ConnectionAttempt, &skip);
        self.enrich_driver_check(driver_check, endpoint.as_ref(), self.request.timeout())
            .await;
        check = self.checks[driver_check].clone();

        // A refused login or database is not repeated, unless an
        // ActiveDirectoryIntegrated login's choice between Microsoft Entra and
        // SSPI is open: it sends no password, and the diagnostic client's
        // attempt shows the choice.
        let evidence = transport_opened
            && !missing_driver
            && self.request.logs_in_itself()
            && (choice_open || !(refused_login || refused_database));
        // Whether the diagnostic client's login followed a routing redirect:
        // the SPN made for the endpoint is then the gateway's.
        let mut evidence_redirected = false;
        // What that login, with its ticket cache lookup, left of the time
        // limit.
        let mut evidence_left = self.request.timeout();
        if evidence && !cancel_requested() {
            let (checks, errors) = (self.checks.len(), self.errors.len());
            // The driver's check keeps its own transport. Its SPN is the one
            // made for the endpoint, unless mssql-tds logged in: then the SPN
            // the client recorded requesting is the one shown. A given
            // ServerSPN is the driver's own and stays.
            let (transport, spn, spn_source) = (self.transport, self.spn.take(), self.spn_source);
            let local_before = self.local_endpoint;
            let client = Box::pin(self.evidence_attempt(target)).await;
            self.transport = transport;
            // The evidence login's own attempt classified its endpoint, which
            // is another one than the driver's only after a routing redirect.
            let redirected = last_redirect_host(self.recorder.steps().iter()).is_some();
            if !redirected {
                self.local_endpoint = local_before && !self.login_used_spn();
            }
            // Kerberos evidence the driver's check got before the redirect
            // was known is of the gateway: a redirect to the loopback (on
            // Windows) leaves none to show. The converse needs no change: the
            // evidence login's own evidence (its SPN, ticket cache and
            // limitations) is added when it is not local.
            if self.local_endpoint && !local_before {
                self.drop_kerberos_evidence(&mut check);
            }
            match self.spn.take() {
                Some(recorded) if self.request.server_spn.is_none() && !self.local_endpoint => {
                    diagnostic_client_spn(&mut check, &recorded);
                    self.spn = Some(recorded);
                    self.spn_source = SPN_DIAGNOSTIC_CLIENT;
                }
                _ => (self.spn, self.spn_source) = (spn, spn_source),
            }
            if self.local_endpoint {
                self.spn = None;
            } else if self.logs_in_with_sspi()
                && let Some(given) = self.request.server_spn.clone()
                && check.field("spn").is_none()
            {
                // The driver's own SPN, as given: shown once the final
                // endpoint is one where Kerberos applies, also when the
                // enrichment before the redirect had skipped a local one.
                check
                    .fields
                    .push(Field::identifier("spn", given.clone(), Category::Spn));
                check.fields.push(Field::plain("spnSource", SPN_SERVER_SPN));
                self.spn = Some(given);
                self.spn_source = SPN_SERVER_SPN;
            }
            let tds = self.checks.drain(checks..).next();
            // What diagnose's own login found stays in the findings, the
            // check's fields and phases and the classification, but its
            // errors are not recorded: sqlcmd's own connection failed, and
            // its records are the report's errors.
            self.errors.truncate(errors);
            // The result is the driver's: mssql-tds's own outcome is evidence.
            self.authentication = Some(auth);
            self.server = None;
            if let Some(tds) = tds {
                evidence_redirected = tds.field("redirected") == Some("true");
                evidence_left = evidence_left
                    .saturating_sub(Duration::from_millis(tds.duration_ms.unwrap_or_default()));
                // The client's SSPI login looked for the ticket cache, which
                // can be slow, within what was left of its time limit: the
                // driver's check shows what it found, unless it has its own
                // (`-E`), and the cache is not looked for again.
                if check.field("kerberosTicketCache").is_none()
                    && let Some(field) = tds.fields.iter().find(|f| f.key == "kerberosTicketCache")
                {
                    check.fields.push(field.clone());
                }
                check.subphases = tds.subphases;
                let mut fields = tds.fields;
                for key in DRIVER_EVIDENCE_FIELDS {
                    if let Some(i) = fields.iter().position(|f| f.key == key) {
                        check.fields.push(fields.swap_remove(i));
                    }
                }
                check.fields.push(Field::plain(
                    "diagnosticClient",
                    if client.is_some() {
                        "connected"
                    } else {
                        "failed"
                    },
                ));
                if let Some(mut client) = client {
                    let _ = client.close_connection().await;
                    check.coverage = Coverage::Diagnosed;
                    if server_refused {
                        // The server treats the two connections differently.
                        check.domain = Some(Domain::specific("target.sqlServer"));
                        self.finding(
                            Certainty::Confirmed,
                            CheckId::ConnectionAttempt,
                            LocalizedText::new(
                                "diagnose.finding.server_refused_own_connection",
                                "SQL Server refused sqlcmd's own connection but accepted a \
                                 separate connection made by diagnose with the same login and \
                                 settings: the server treats the two connections differently.",
                                vec![],
                            ),
                        );
                        self.finding(
                            Certainty::Suspected,
                            CheckId::ConnectionAttempt,
                            LocalizedText::new(
                                "diagnose.finding.server_rule_refuses_own_connection",
                                "A server-side rule that treats the two clients differently, \
                                 such as a logon trigger or a Resource Governor classifier, \
                                 refuses sqlcmd's connection.",
                                vec![],
                            ),
                        );
                    } else {
                        check.domain = Some(Domain::undetermined(&[
                            "client.driver",
                            "connectivity.network",
                            "target.sqlServer",
                        ]));
                    }
                } else if check.coverage == Coverage::Inconclusive && tds.coverage.failed() {
                    // Supplemental evidence can classify an undetermined driver failure.
                    check.coverage = tds.coverage;
                    check.domain = tds.domain;
                }
            }
        }
        // The choice the diagnostic client made for an ActiveDirectoryIntegrated
        // login, from the server's pre-login answer: sqlcmd's driver decides
        // the same way.
        if choice_open && let Some(choice) = self.integrated_choice {
            let undecided = domain_of(authentication_domains(&self.request.authentication, None));
            if check.domain.as_ref() == Some(&undecided) {
                check.domain = Some(domain_of(authentication_domains(
                    &self.request.authentication,
                    Some(choice),
                )));
            }
            self.finding(
                Certainty::Informational,
                CheckId::ConnectionAttempt,
                match choice {
                    IntegratedChoice::Entra => LocalizedText::new(
                        "diagnose.finding.integrated_choice_entra",
                        "A separate connection made by diagnose found that the server requires \
                         Microsoft Entra on this encrypted connection; sqlcmd's own connection, \
                         which decides the same way, logs in with Microsoft Entra.",
                        vec![],
                    ),
                    IntegratedChoice::Sspi => LocalizedText::new(
                        "diagnose.finding.integrated_choice_sspi",
                        "A separate connection made by diagnose found that the server does not \
                         require Microsoft Entra on this connection, or the connection is not \
                         encrypted; sqlcmd's own connection, which decides the same way, logs in \
                         with Windows authentication (Kerberos off Windows).",
                        vec![],
                    ),
                },
            );
        }
        // SQL Server ending an ActiveDirectoryIntegrated login the diagnostic
        // client found to use Microsoft Entra.
        if choice_open && refused_login && server_refused && self.logs_in_with_entra() {
            check
                .fields
                .push(Field::plain("entraStage", "serverRejection"));
        }
        if choice_open && refused_18452 && self.logs_in_with_sspi() {
            self.limitation_text(kerberos::login_18452_limitation());
        }
        // The row shows details that came from diagnose's own attempt (its
        // phases or certificate evidence), whatever its outcome: the
        // Limitations say whose they are.
        let own_details = check.field("diagnosticClient").is_some()
            && (!check.subphases.is_empty()
                || DRIVER_EVIDENCE_FIELDS
                    .iter()
                    .any(|key| check.field(key).is_some()));
        self.checks[driver_check] = check;
        if own_details {
            self.note_diagnostic_client();
        }
        // When diagnose makes no login of its own to show what the driver's
        // attempt went through (a refused login or database is not repeated,
        // and a login method diagnose does not model is not made), read the
        // certificate and the pre-login and TLS times with a handshake that
        // stops before logging in, as for a connected driver: no credentials
        // are sent. It needs the TCP connection to have been reached.
        if !missing_driver && !evidence && !cancel_requested() && endpoint.is_some() {
            let transport = outcome
                .cell(driver::column::TRANSPORT)
                .map(driver::transport_name)
                .filter(|transport| *transport != "other");
            if on_the_tcp_path(transport, preliminary) {
                self.certificate_from_steps(driver_check, preliminary);
                self.certificate_attempt(driver_check).await;
            }
        }
        // The Kerberos evidence of a login found to use SSPI only now. After a
        // routing redirect the SPN is the one the client requested where it
        // was sent, if it got that far, never one made for the gateway. An SPN
        // made for the endpoint has only what the client's login left of the
        // time limit.
        if choice_open && self.logs_in_with_sspi() {
            let endpoint = endpoint.as_ref().filter(|_| !evidence_redirected);
            self.enrich_driver_check(driver_check, endpoint, evidence_left)
                .await;
        }
    }

    /// Whether the login's endpoint is this computer in a way Kerberos does
    /// not apply to: sqlcmd connected over shared memory, or, on Windows only,
    /// over TCP to the loopback (Windows' Negotiate falls back to NTLM for a
    /// connection to this computer; off Windows the GSSAPI login still forms
    /// an SPN for the loopback). The transport is the one the driver
    /// `reported` or, when it reported none (it failed, or named another one),
    /// the one the preliminary attempt (`preliminary`) ended on, or else where
    /// the client goes first. After a routing redirect the endpoint is the one
    /// the last redirect named, not the target the run started from. This
    /// computer's own name is local only for shared memory: over TCP it is an
    /// ordinary host and Kerberos can apply.
    fn endpoint_is_local(&self, reported: Option<&str>, preliminary: &[&Step]) -> bool {
        (self.endpoint_classifier)(self.windows, self.target.as_ref(), reported, preliminary)
    }

    /// Whether the diagnostic connection's own login negotiated with the SPN
    /// it asked for: its security context was made, so its SPN is recorded
    /// (a context that cannot be made, or is not made in time, records only
    /// the package asked for), and it neither ended on NTLM nor retried
    /// without the SPN (what a Windows login to this computer does after the
    /// SPN failed).
    fn login_used_spn(&self) -> bool {
        self.spn.is_some()
            && self.login_security.as_ref().is_some_and(|security| {
                !security.retried_without_spn && !security.negotiate_chose_ntlm()
            })
    }

    /// Whether the login authenticates with SSPI (Kerberos off Windows): `-E`,
    /// or an `ActiveDirectoryIntegrated` login that chose it.
    fn logs_in_with_sspi(&self) -> bool {
        uses_sspi(&self.request.authentication, self.integrated_choice)
    }

    /// Whether the login authenticates with Microsoft Entra: `-G` with a login
    /// or an access token, or an `ActiveDirectoryIntegrated` login that chose
    /// it.
    fn logs_in_with_entra(&self) -> bool {
        match self.request.authentication {
            Authentication::EntraPassword { .. } | Authentication::EntraAccessToken { .. } => true,
            Authentication::EntraIntegrated => {
                self.integrated_choice == Some(IntegratedChoice::Entra)
            }
            _ => false,
        }
    }

    /// Takes back the Kerberos evidence of a check and the limitations about
    /// it, once the endpoint it was shown for turns out to be a local one (a
    /// routing redirect to the loopback): the SPN, its source, the ticket
    /// cache, and the limitations about the SPN, the cache and encryption
    /// types.
    fn drop_kerberos_evidence(&mut self, check: &mut Check) {
        check
            .fields
            .retain(|f| !matches!(f.key, "spn" | "spnSource" | "kerberosTicketCache"));
        self.limitations.retain(|l| {
            !l.id.is_some_and(|id| {
                matches!(
                    id,
                    "diagnose.limitation.spn_is_server_spn"
                        | "diagnose.limitation.spn_is_diagnostic_clients"
                        | "diagnose.limitation.spn_not_canonicalized"
                        | "diagnose.limitation.kerberos_spn_not_proof"
                        | "diagnose.limitation.kerberos_cache_unverified"
                        | "diagnose.limitation.kerberos_cache_not_checked"
                        | "diagnose.limitation.kerberos_default_cache_only"
                )
            })
        });
    }

    async fn enrich_driver_check(
        &mut self,
        index: usize,
        endpoint: Option<&(String, u16)>,
        budget: Duration,
    ) {
        // Where Kerberos does not apply (a local endpoint) no SPN is
        // requested and no ticket cache or KDC is involved: nothing to add.
        if !self.logs_in_with_sspi() || self.local_endpoint {
            return;
        }
        // The callback's result is already stored if optional evidence is canceled.
        let mut check = self.checks[index].clone();
        if let Some(spn) = &self.request.server_spn {
            // The driver is given the SPN as written; it is not rebuilt.
            self.spn = Some(spn.clone());
            self.spn_source = SPN_SERVER_SPN;
        } else if self.spn.is_none()
            && let Some((host, port)) = endpoint
        {
            // The SPN the diagnostic client recorded requesting, when it
            // logged in, or the one made for the endpoint.
            let spn = self.requested_spn(host, *port, budget).await;
            self.spn = Some(platform_spn(&spn));
            self.spn_source = SPN_DERIVED;
        }
        self.kerberos_evidence(&mut check, budget).await;
        self.checks[index] = check;
    }

    /// Session validation from the driver's query.
    fn driver_session(&mut self, outcome: &driver::DriverOutcome, probe_midpoint_unix_ms: i64) {
        let mut check = Check::new(CheckId::SessionValidation, Coverage::Passed);
        check.duration_ms = Some(outcome.query_ms);
        check.deadline_ms = Some(self.request.timeout_ms());
        let edition = outcome.engine_edition();
        // Retries are the driver's own, which sqlcmd does not see.
        session_fields(&mut check, edition.is_some(), None);
        if edition.is_none() {
            let records = driver_records(outcome, CheckId::SessionValidation);
            let first = first_driver_message(outcome, CheckId::SessionValidation);
            // SQL Server's own error has its severity; the driver's own have
            // none. Through the driver only its SQLSTATE 08S01 shows a lost
            // connection, with no operating-system code.
            let server_error = records
                .iter()
                .any(|r| r.number.is_some() && r.class.is_some());
            let state = |states: &[&str]| {
                outcome
                    .records
                    .iter()
                    .skip(outcome.connect_record_count)
                    .any(|r| states.contains(&r.sql_state.as_str()))
            };
            let lost = !server_error && state(&["08S01"]);
            let finding = if lost {
                Some(self.session_transport_lost(
                    &mut check,
                    TransportLoss::CommunicationFailure,
                    None,
                ))
            } else {
                // A row the query should not give is the server's, as is
                // its own error.
                (check.coverage, check.domain) = if server_error || !outcome.query_failed {
                    (
                        Coverage::Diagnosed,
                        Some(Domain::specific("target.sqlServer")),
                    )
                } else if state(&["HYT00", "HYT01"]) {
                    (
                        Coverage::Inconclusive,
                        Some(Domain::undetermined(&[
                            "connectivity.network",
                            "target.sqlServer",
                        ])),
                    )
                } else {
                    (
                        Coverage::Inconclusive,
                        Some(Domain::undetermined(&["client.driver", "target.sqlServer"])),
                    )
                };
                None
            };
            self.checks.push(check);
            self.errors.extend(records);
            match finding {
                Some(finding) => {
                    self.finding(Certainty::Confirmed, CheckId::SessionValidation, finding)
                }
                None => self.finding_quoting(
                    Certainty::Confirmed,
                    CheckId::SessionValidation,
                    LocalizedText::new_with_args(
                        "diagnose.finding.driver_session_query_failed",
                        format!("The session was opened but a minimal query failed: {first}"),
                        vec![LocalizedArg::localized_text("error", &first)],
                    ),
                    &first,
                ),
            }
            return;
        }
        let server_ms = match (
            outcome
                .cell(driver::column::DAYS)
                .and_then(|d| d.trim().parse::<i64>().ok()),
            outcome
                .cell(driver::column::MILLISECONDS)
                .and_then(|m| m.trim().parse::<i64>().ok()),
        ) {
            (Some(days), Some(ms)) => Some(days * 86_400_000 + ms),
            _ => None,
        };
        // The server read its clock while the query was in flight.
        self.note_session(
            check,
            edition.unwrap_or_default(),
            server_ms,
            probe_midpoint_unix_ms,
        );
    }

    /// After sqlcmd's own driver connected or failed: `mssql-tds` connects
    /// once more, only as far as the TLS handshake and never to log in, so the
    /// certificate the server presents can be reported. It is a connection
    /// of its own, which the driver's does not stand for; a failure of it
    /// is not the driver's result, so it adds nothing but an informational
    /// finding that it did not complete.
    async fn certificate_attempt(&mut self, index: usize) {
        // The preliminary attempt already saw it (with Strict encryption its
        // transport includes the handshake): no second connection.
        if cancel_requested()
            || self.request.client_certificate_set
            || self.request.encrypt == Encrypt::Strict
            || self.checks[index].field("certificateValidity").is_some()
        {
            return;
        }
        self.recorder.clear();
        let context = self.client_context();
        let server = self.client_server.clone();
        let attempt = bounded(
            self.request.timeout() + Duration::from_secs(1),
            self.request.timeout().as_secs(),
            // Boxed: the client's connect future is large.
            Box::pin(TdsConnectionProvider::new().diagnose_client(
                context,
                &server,
                Some(DiagnosticStop::Tls),
            )),
        )
        .await;
        let steps = self.recorder.steps();
        let all: Vec<&Step> = steps.iter().collect();
        self.certificate_from_steps(index, &all);
        self.phases_from_steps(index, &all);
        // A cancel can end the handshake: that is not a failure of it.
        if cancel_requested() {
            return;
        }
        let reason = match &attempt {
            Ok(Ok(_)) => return,
            Err(_) | Ok(Err(Error::TimeoutError(_))) => None,
            Ok(Err(error)) => Some(plain::error_text(error)),
        };
        self.own_handshake_failed(reason);
    }

    /// Says that the TLS handshake diagnose made itself did not complete, for
    /// `reason` (in plain words; the operating system's own are quoted) or,
    /// with none, within the time limit. It claims no cause and the driver's
    /// result stands. Not said twice: the connection attempt may already have
    /// a finding of a failed handshake.
    fn own_handshake_failed(&mut self, reason: Option<LocalizedText>) {
        let said = |id: Option<&str>| {
            id.is_some_and(|id| id.starts_with("diagnose.finding.tls_handshake_failed"))
        };
        if self
            .findings
            .iter()
            .any(|f| f.check == CheckId::ConnectionAttempt && said(f.text.id))
        {
            return;
        }
        match reason {
            Some(reason) => {
                // The operating system's sentence ends with its own period.
                let reason = if reason.is_literal() {
                    LocalizedText::literal(reason.render("en-US").trim_end_matches(['.', ' ']))
                } else {
                    reason
                };
                let finding = LocalizedText::new_with_args(
                    "diagnose.finding.tls_handshake_of_diagnose_failed",
                    format!("A TLS handshake made by diagnose itself did not complete: {reason}."),
                    vec![LocalizedArg::localized_text("reason", &reason)],
                );
                self.finding_quoting(
                    Certainty::Informational,
                    CheckId::ConnectionAttempt,
                    finding,
                    &reason,
                );
            }
            None => self.finding(
                Certainty::Informational,
                CheckId::ConnectionAttempt,
                LocalizedText::new(
                    "diagnose.finding.tls_handshake_of_diagnose_timed_out",
                    "A TLS handshake made by diagnose itself did not complete within the time \
                     limit.",
                    vec![],
                ),
            ),
        }
    }

    /// Adds the pre-login and TLS times the diagnostic client measured in its
    /// own handshake (`all`) to the driver's connection attempt check, `index`:
    /// not the driver's own phase times, which it does not expose, and not a
    /// login, which the client does not make. Only when both completed.
    fn phases_from_steps(&mut self, index: usize, all: &[&Step]) {
        if !self.checks[index].subphases.is_empty() {
            return;
        }
        let from = transports(all).last().and_then(Transport::started);
        let mut phases: Vec<Step> = all
            .iter()
            .filter(|s| matches!(s.stage, Stage::Prelogin | Stage::Tls))
            .filter(|s| from.is_none_or(|f| s.started >= f))
            .map(|s| (*s).clone())
            .collect();
        let both = [Stage::Prelogin, Stage::Tls]
            .iter()
            .all(|stage| phases.iter().any(|s| s.stage == *stage));
        if !both || phases.iter().any(|s| s.ok != Some(true)) {
            return;
        }
        phases.sort_by_key(|s| s.ended);
        let check = &mut self.checks[index];
        check.subphases = phases;
        self.note_diagnostic_client();
    }

    /// Adds the certificate the diagnostic client's handshake recorded (`all`)
    /// to the driver's connection attempt check, `index`, when the check has
    /// none: the driver's result stays authoritative, and no login is made.
    fn certificate_from_steps(&mut self, index: usize, all: &[&Step]) {
        // After a redirect the evidence is the backend's: the preliminary
        // attempt's certificate is the gateway's. With a client certificate
        // the diagnostic client's handshake lacks it: not what sqlcmd's saw.
        if self.request.client_certificate_set
            || self.checks[index].field("certificateValidity").is_some()
            || self.checks[index].field("redirected").is_some()
        {
            return;
        }
        let from = transports(all).last().and_then(Transport::started);
        if Self::certificate_evidence(&mut self.checks[index], &mut self.findings, all, from) {
            self.note_diagnostic_client();
        }
    }

    /// With sqlcmd's ODBC driver as the authoritative connection, evidence
    /// from the diagnostic client is of another client's connection.
    fn note_diagnostic_client(&mut self) {
        if self.request.driver.is_some() {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.diagnostic_client",
                "This evidence comes from diagnose's own connection, not from the connection sqlcmd makes for a query, so TLS and login behavior can differ from the connection a query would use.",
                vec![],
            ));
        }
    }

    /// `mssql-tds` logs in, for evidence, after sqlcmd's own driver failed:
    /// the connection attempt check as it would report it on its own. A plain
    /// login, as a normal connection makes it: the addresses were each tried
    /// already.
    async fn evidence_attempt(&mut self, target: &Target) -> Option<TdsClient> {
        self.recorder.clear();
        let mut context = self.client_context();
        self.hand_over_access_token(&mut context);
        let server = self.client_server.clone();
        let started = Instant::now();
        let attempt = bounded(
            self.request.timeout() + Duration::from_secs(1),
            self.request.timeout().as_secs(),
            // Boxed: the client's connect future is large.
            Box::pin(TdsConnectionProvider::new().create_client(context, &server, None)),
        )
        .await
        .map(|result| result.map(Some));
        let attempt_ms = millis(started);
        let (client, ended) = self.attempt_ended(attempt);
        let steps = self.recorder.steps();
        self.attempt_from_steps(target, steps, &ended, attempt_ms, client.as_ref())
            .await;
        client
    }

    /// The SPN for integrated authentication to `host` and `port`,
    /// canonicalized once as the client does. That may block on DNS, so it
    /// runs on a thread of its own for at most `budget`; past it, the host
    /// name is used as given.
    async fn requested_spn(&mut self, host: &str, port: u16, budget: Duration) -> String {
        let lookup_host = host.to_string();
        let canonicalized = within(budget, move || {
            mssql_tds::security::make_spn_canonicalized(&lookup_host, None, port)
        })
        .await;
        match canonicalized {
            Some(spn) => spn,
            None => {
                let seconds = self.request.timeout().as_secs();
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.spn_not_canonicalized",
                    format!(
                        "The SPN's host name could not be canonicalized within the {seconds} s \
                         time limit, so the SPN is requested and shown with the host name as \
                         given."
                    ),
                    vec![("seconds", seconds.to_string())],
                ));
                mssql_tds::security::make_spn(host, None, port)
            }
        }
    }

    /// The diagnostic client reads the server certificate file itself, on the
    /// thread that runs the attempt: a pipe nobody writes to, or a share that
    /// does not answer, would stop it from seeing the time limit or a cancel.
    /// The file is read here first, off that thread and within the time
    /// limit, and the client is given it only if that works and it is at most
    /// [`MAX_SERVER_CERTIFICATE_FILE`] bytes. A file that does not exist, or a
    /// directory, is given to it, to report at once as the client does.
    async fn check_server_certificate_file(&mut self) {
        let Some(path) = self.request.server_certificate.clone() else {
            return;
        };
        // The file is read in a TLS handshake: from Connection attempt on, or
        // from Network reachability with Strict encryption, whose transport
        // includes it. Elsewhere a slow file would cost its time limit for
        // nothing.
        if !(self.wants(Depth::ConnectionAttempt)
            || (self.request.encrypt == Encrypt::Strict && self.wants(Depth::NetworkReachability)))
        {
            return;
        }
        // `None` from the closure is a file the client may read; `within`
        // gives `None` when the closure did not answer in time.
        let outcome = within(self.request.timeout(), move || {
            use std::io::Read;
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                // Missing or not allowed: the client says so at once.
                Err(_) => return None,
            };
            if metadata.is_dir() {
                // A directory fails at once, as a missing file does.
                return None;
            }
            // A pipe, device or socket may block.
            if !metadata.is_file() {
                return Some(CertificateFileUnusable::NotRegular);
            }
            // A large file is read whole by the client.
            if metadata.len() > MAX_SERVER_CERTIFICATE_FILE {
                return Some(CertificateFileUnusable::TooLarge);
            }
            // Read, to find out whether it answers; the bytes are not kept.
            let _ = std::fs::File::open(&path).and_then(|file| {
                std::io::copy(
                    &mut file.take(MAX_SERVER_CERTIFICATE_FILE),
                    &mut std::io::sink(),
                )
            });
            None
        })
        .await;
        let unusable = match outcome {
            Some(None) => return,
            Some(Some(reason)) => reason,
            None => CertificateFileUnusable::TimedOut,
        };
        self.server_certificate_unusable = true;
        let seconds = self.request.timeout().as_secs();
        let limit = format!("{} MiB", MAX_SERVER_CERTIFICATE_FILE >> 20);
        let tail = "so diagnose's own TLS check did not use it: its handshake is not compared with that certificate, and a failure of that handshake to trust the server's certificate says nothing about the file.";
        self.limitation_text(match unusable {
            CertificateFileUnusable::TimedOut => LocalizedText::new(
                "diagnose.limitation.server_certificate_file_timed_out",
                format!(
                    "The server certificate file was not read within the {seconds} s time limit, {tail}"
                ),
                vec![("seconds", seconds.to_string())],
            ),
            CertificateFileUnusable::NotRegular => LocalizedText::new(
                "diagnose.limitation.server_certificate_file_not_regular",
                format!("The server certificate file is not a regular file, {tail}"),
                vec![],
            ),
            CertificateFileUnusable::TooLarge => LocalizedText::new(
                "diagnose.limitation.server_certificate_file_too_large",
                format!("The server certificate file is larger than {limit}, {tail}"),
                vec![("limit", limit.clone())],
            ),
        });
    }
    async fn connection_input(&mut self) -> Option<Target> {
        let started = Instant::now();
        if let Some(dsn) = self.request.dsn.clone() {
            match dsn.status {
                DsnStatus::Found => {}
                DsnStatus::NotFound => {
                    self.dsn_not_found(&dsn, started);
                    return None;
                }
                DsnStatus::NoServer => self.finding(
                    Certainty::Informational,
                    CheckId::ConnectionInput,
                    LocalizedText::new(
                        "diagnose.finding.dsn_no_server",
                        format!(
                            "The DSN {} given with -D names no server, so sqlcmd uses the DSN name as the server.",
                            dsn.name
                        ),
                        vec![("dsn", dsn.name.clone())],
                    ),
                ),
            }
        }
        let driver_server = self.request.driver_server();
        let mut parsed = target::parse_for(&driver_server, self.windows);
        self.client_server = driver_server;
        // MultiSubnetFailover connects over TCP only: without a prefix the
        // client does not try shared memory or named pipes.
        if self.request.multi_subnet_failover
            && parsed
                .as_ref()
                .is_ok_and(|target| target.protocol == Protocol::Default)
        {
            let tcp = format!("tcp:{}", self.client_server);
            parsed = target::parse_for(&tcp, self.windows);
            self.client_server = tcp;
        }
        self.check_server_certificate_file().await;
        let mut check = Check::new(CheckId::ConnectionInput, Coverage::Passed);
        check.duration_ms = Some(millis(started));
        if let Some(dsn) = &self.request.dsn {
            check.fields.push(Field::plain("dsn", dsn.name.clone()));
        }
        match parsed {
            Ok(target) => {
                check
                    .fields
                    .push(Field::plain("protocol", target.protocol_name(self.windows)));
                check.fields.push(Field::identifier(
                    "host",
                    target.host.clone(),
                    Category::Host,
                ));
                if let Some(instance) = &target.instance {
                    check.fields.push(Field::identifier(
                        "instance",
                        instance.clone(),
                        Category::Instance,
                    ));
                }
                if let Some(port) = target.port {
                    check.fields.push(Field::plain("port", port.to_string()));
                }
                if let Some(database) = self.request.database.as_ref().filter(|d| !d.is_empty()) {
                    check.fields.push(Field::identifier(
                        "database",
                        database.clone(),
                        Category::Database,
                    ));
                }
                if let Authentication::EntraAccessToken { file } = &self.request.authentication {
                    // Read on a thread of its own within the time limit: the
                    // path may name a pipe no one writes to, or a share that
                    // does not answer, and a cancel is seen meanwhile.
                    let path = std::path::PathBuf::from(file);
                    let read = within(self.request.timeout(), move || {
                        entra::read_access_token(&path)
                    })
                    .await
                    .unwrap_or(Err(entra::TokenFileError::TimedOut));
                    check.duration_ms = Some(millis(started));
                    check.deadline_ms = Some(self.request.timeout_ms());
                    match read {
                        Ok(token) => self.access_token = Some(token),
                        Err(error) => {
                            self.access_token_file_unusable(check, &error);
                            return None;
                        }
                    }
                }
                if let Some(text) = self.multi_subnet_failover_refused(&target) {
                    // The client refuses the combination before any network
                    // call, as it refuses a server it cannot parse.
                    const CODE: &str = "multiSubnetFailoverNeedsTcp";
                    check.coverage = Coverage::Diagnosed;
                    check.fields.push(Field::plain("error", CODE));
                    check.domain = Some(Domain::specific("client.inputConfiguration"));
                    self.checks.push(check);
                    self.target = Some(target);
                    self.finding(Certainty::Confirmed, CheckId::ConnectionInput, text.clone());
                    let mut record = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, "");
                    record.message = text;
                    record.code = Some(CODE.to_string());
                    self.errors.push(record);
                    self.dedicated_admin_findings();
                    self.skip_rest(
                        CheckId::ConnectionInput,
                        &Skip::BlockedBy(CheckId::ConnectionInput),
                    );
                    return None;
                }
                self.checks.push(check);
                self.target = Some(target.clone());
                if target.instance.is_some() && target.port.is_some() {
                    self.finding(
                        Certainty::Informational,
                        CheckId::ConnectionInput,
                        LocalizedText::new(
                            "diagnose.finding.instance_port_used",
                            "The server includes both an instance name and a port; sqlcmd uses the port and does not look up the instance.",
                            vec![],
                        ),
                    );
                }
                if self.request.trust_server_certificate && self.request.encrypt == Encrypt::Strict
                {
                    let text = match self
                        .request
                        .sources
                        .dsn_name(|s| &s.trust_server_certificate)
                    {
                        Some(dsn) => LocalizedText::new(
                            "diagnose.finding.dsn_trust_ignored_with_strict_encryption",
                            format!(
                                "The DSN {dsn} sets TrustServerCertificate=yes, which is ignored with strict encryption (-Ns): the server certificate is validated."
                            ),
                            vec![("dsn", dsn)],
                        ),
                        None => LocalizedText::new(
                            "diagnose.finding.trust_ignored_with_strict_encryption",
                            "-C is ignored with strict encryption (-Ns): the server certificate is validated.",
                            vec![],
                        ),
                    };
                    self.finding(Certainty::Informational, CheckId::ConnectionInput, text);
                } else if self.request.trust_server_certificate
                    && self
                        .request
                        .host_name_in_certificate
                        .as_deref()
                        .is_some_and(|name| !name.is_empty())
                {
                    // -C and -F override the data source each on its own, so
                    // the finding names where each of the two settings came from.
                    let sources = &self.request.sources;
                    let text = match (
                        sources.dsn_name(|s| &s.trust_server_certificate),
                        sources.dsn_name(|s| &s.host_name_in_certificate),
                    ) {
                        (Some(dsn), Some(_)) => LocalizedText::new(
                            "diagnose.finding.dsn_certificate_name_not_validated_when_trusted",
                            format!(
                                "The certificate host name is not validated when the server certificate is trusted (DSN {dsn})."
                            ),
                            vec![("dsn", dsn)],
                        ),
                        (None, Some(dsn)) => LocalizedText::new(
                            "diagnose.finding.dsn_certificate_name_not_validated_with_c",
                            format!(
                                "The certificate host name from DSN {dsn} is not validated when -C trusts the server certificate."
                            ),
                            vec![("dsn", dsn)],
                        ),
                        (Some(dsn), None) => LocalizedText::new(
                            "diagnose.finding.certificate_name_not_validated_with_dsn_trust",
                            format!(
                                "The certificate host name from -F is not validated when the DSN {dsn} trusts the server certificate."
                            ),
                            vec![("dsn", dsn)],
                        ),
                        (None, None) => LocalizedText::new(
                            "diagnose.finding.certificate_name_not_validated_when_trusted",
                            "The certificate host name from -F is not validated when -C trusts the server certificate.",
                            vec![],
                        ),
                    };
                    self.finding(Certainty::Informational, CheckId::ConnectionInput, text);
                }
                self.trusted_connection_from_dsn_finding();
                self.dedicated_admin_findings();
                Some(target)
            }
            Err(error) => {
                check.coverage = Coverage::Diagnosed;
                check.fields.push(Field::plain("error", error.code()));
                check.domain = Some(Domain::specific("client.inputConfiguration"));
                self.checks.push(check);
                let error_text = LocalizedText::from(&error);
                let error_english = error_text.render("en-US");
                let error_arg = LocalizedArg::message_with_args(
                    "error",
                    error.message_id(),
                    error_english.clone(),
                    error_text.args.clone(),
                );
                // The client's own messages end with their period: the
                // finding adds none of its own after them.
                let sentence = error_english.ends_with('.');
                let finding = match self.request.dsn.as_ref().map(|dsn| dsn.name.clone()) {
                    Some(dsn) => {
                        let (id, english) = if sentence {
                            (
                                "diagnose.finding.dsn_server_parse_failed_sentence",
                                format!(
                                    "The server in DSN {dsn} could not be parsed: {error_english}"
                                ),
                            )
                        } else {
                            (
                                "diagnose.finding.dsn_server_parse_failed",
                                format!(
                                    "The server in DSN {dsn} could not be parsed: {error_english}."
                                ),
                            )
                        };
                        LocalizedText::new_with_args(
                            id,
                            english,
                            vec![LocalizedArg::text("dsn", dsn), error_arg],
                        )
                    }
                    None => {
                        let (id, english) = if sentence {
                            (
                                "diagnose.finding.server_parse_failed_sentence",
                                format!(
                                    "The server given to -S could not be parsed: {error_english}"
                                ),
                            )
                        } else {
                            (
                                "diagnose.finding.server_parse_failed",
                                format!(
                                    "The server given to -S could not be parsed: {error_english}."
                                ),
                            )
                        };
                        LocalizedText::new_with_args(id, english, vec![error_arg])
                    }
                };
                self.finding(Certainty::Confirmed, CheckId::ConnectionInput, finding);
                let mut record = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, "");
                record.message = error_text;
                record.code = Some(error.code().to_string());
                self.errors.push(record);
                self.dedicated_admin_findings();
                self.skip_rest(
                    CheckId::ConnectionInput,
                    &Skip::BlockedBy(CheckId::ConnectionInput),
                );
                None
            }
        }
    }

    /// Connection input for a data source (`-D`) that was not found: there is
    /// no server for the later checks, which are skipped.
    fn dsn_not_found(&mut self, dsn: &Dsn, started: Instant) {
        const CODE: &str = "dsnNotFound";
        let mut check = Check::new(CheckId::ConnectionInput, Coverage::Diagnosed);
        check.duration_ms = Some(millis(started));
        check.fields.push(Field::plain("dsn", dsn.name.clone()));
        check.fields.push(Field::plain("error", CODE));
        check.domain = Some(Domain::specific("client.inputConfiguration"));
        self.checks.push(check);
        let name = dsn.name.clone();
        let text = LocalizedText::new(
            "diagnose.finding.dsn_not_found",
            format!(
                "The DSN {name} given with -D was not found in the user or system odbc.ini, or it names no driver."
            ),
            vec![("dsn", name)],
        );
        self.finding(Certainty::Confirmed, CheckId::ConnectionInput, text.clone());
        let mut record = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, "");
        record.message = text;
        record.code = Some(CODE.to_string());
        self.errors.push(record);
        self.skip_rest(
            CheckId::ConnectionInput,
            &Skip::BlockedBy(CheckId::ConnectionInput),
        );
    }

    /// Connection input for an access token file (`-G -P`, without `-U`) that
    /// sqlcmd could not send, or that was not read within the time limit:
    /// there is no token to log in with, and the checks after connection
    /// input are skipped. The file is not named: its path is the user's.
    fn access_token_file_unusable(&mut self, mut check: Check, error: &entra::TokenFileError) {
        let code = error.code();
        // A file not read in time is not known to be wrong.
        check.coverage = match error {
            entra::TokenFileError::TimedOut => Coverage::Inconclusive,
            _ => Coverage::Diagnosed,
        };
        check.fields.push(Field::plain("error", code));
        check.domain = Some(Domain::specific("client.inputConfiguration"));
        self.checks.push(check);
        let mut record = ErrorRecord::new("sqlcmd", CheckId::ConnectionInput, "");
        record.code = Some(code.to_string());
        let (text, quotes) = match error {
            entra::TokenFileError::NotFound(io) => {
                record.os_error = io.raw_os_error();
                (
                    LocalizedText::new(
                        "diagnose.finding.access_token_file_not_found",
                        "The access token file given with -P was not found.",
                        vec![],
                    ),
                    false,
                )
            }
            entra::TokenFileError::Unreadable(io) => {
                record.os_error = io.raw_os_error();
                let words = plain::strip_rust_wrappers(&io.to_string());
                (
                    LocalizedText::new(
                        "diagnose.finding.access_token_file_unreadable",
                        format!("The access token file given with -P could not be read: {words}"),
                        vec![("error", words)],
                    ),
                    true,
                )
            }
            entra::TokenFileError::TooLarge(size) => {
                let max = entra::ACCESS_TOKEN_FILE_MAX;
                (
                    LocalizedText::new(
                        "diagnose.finding.access_token_file_too_large",
                        format!(
                            "The access token file given with -P is {size} bytes, more than the {max} bytes sqlcmd reads."
                        ),
                        vec![("size", size.to_string()), ("max", max.to_string())],
                    ),
                    false,
                )
            }
            entra::TokenFileError::NotUtf16 => (
                LocalizedText::new(
                    "diagnose.finding.access_token_file_not_utf16",
                    "The access token file given with -P is not UTF-16LE text, the form sqlcmd expects for the token.",
                    vec![],
                ),
                false,
            ),
            entra::TokenFileError::TimedOut => {
                let seconds = self.request.timeout().as_secs();
                (
                    LocalizedText::new(
                        "diagnose.finding.access_token_file_time_limit",
                        format!(
                            "The access token file given with -P was not read within the {seconds} s time limit."
                        ),
                        vec![("seconds", seconds.to_string())],
                    ),
                    false,
                )
            }
        };
        record.message = text.clone();
        self.errors.push(record);
        if quotes {
            self.quoting_finding(Certainty::Confirmed, CheckId::ConnectionInput, text);
        } else {
            self.finding(Certainty::Confirmed, CheckId::ConnectionInput, text);
        }
        self.skip_rest(
            CheckId::ConnectionInput,
            &Skip::BlockedBy(CheckId::ConnectionInput),
        );
    }

    /// A login given with `-U` (or `SQLCMDUSER`) is not used when the data
    /// source sets `Trusted_Connection=yes`: the driver then logs in with
    /// integrated authentication, as native sqlcmd resolved it.
    fn trusted_connection_from_dsn_finding(&mut self) {
        let sources = &self.request.sources;
        let Some(SettingOrigin {
            source: SettingSource::Dsn,
            name: Some(dsn),
        }) = &sources.authentication
        else {
            return;
        };
        let Some(user) = sources.user.as_ref().filter(|user| {
            matches!(
                user.source,
                SettingSource::CommandLine | SettingSource::Environment
            )
        }) else {
            return;
        };
        if self.request.authentication != Authentication::Integrated {
            return;
        }
        let (dsn, login) = (dsn.clone(), user.text_name().to_string());
        self.finding(
            Certainty::Informational,
            CheckId::ConnectionInput,
            LocalizedText::new(
                "diagnose.finding.dsn_trusted_connection_ignores_login",
                format!(
                    "The DSN {dsn} sets Trusted_Connection=yes, so sqlcmd logs in with integrated authentication and does not use the login from {login}."
                ),
                vec![("dsn", dsn), ("source", login)],
            ),
        );
    }

    /// Why the client refuses MultiSubnetFailover for `target`, when it does:
    /// it connects only over TCP, and the client (as the ODBC driver)
    /// refuses it with named pipes, shared memory or the dedicated
    /// administrator connection.
    fn multi_subnet_failover_refused(&self, target: &Target) -> Option<LocalizedText> {
        if !self.request.multi_subnet_failover {
            return None;
        }
        let protocol = match target.protocol {
            Protocol::NamedPipe => {
                LocalizedArg::message("protocol", "diagnose.transport.named_pipes", "named pipes")
            }
            Protocol::SharedMemory => LocalizedArg::message(
                "protocol",
                "diagnose.transport.shared_memory",
                "shared memory",
            ),
            Protocol::Admin => LocalizedArg::message(
                "protocol",
                "diagnose.transport.dedicated_admin",
                "the dedicated administrator connection",
            ),
            _ => return None,
        };
        let protocol_english = protocol.render("en-US");
        Some(
            match self.request.sources.dsn_name(|s| &s.multi_subnet_failover) {
                Some(dsn) => LocalizedText::new_with_args(
                    "diagnose.finding.dsn_multi_subnet_failover_needs_tcp",
                    format!(
                        "The DSN {dsn} sets MultiSubnetFailover=Yes, which connects only over \
                         TCP, and the client refuses it with {protocol_english}, so no \
                         connection is made."
                    ),
                    vec![LocalizedArg::text("dsn", dsn), protocol],
                ),
                None => LocalizedText::new_with_args(
                    "diagnose.finding.multi_subnet_failover_needs_tcp",
                    format!(
                        "-M (MultiSubnetFailover) connects only over TCP, and the client refuses \
                         it with {protocol_english}, so no connection is made."
                    ),
                    vec![protocol],
                ),
            },
        )
    }

    /// `-A` makes sqlcmd put `admin:` before the server, as it gives it to
    /// its driver: where that is not the dedicated administrator connection
    /// it asks for, connection input says what the client makes of it.
    fn dedicated_admin_findings(&mut self) {
        if !self.request.dedicated_admin {
            return;
        }
        if let Some(dsn) = &self.request.dsn {
            // sqlcmd gives its driver the data source, not a server.
            let dsn = dsn.name.clone();
            self.finding(
                Certainty::Informational,
                CheckId::ConnectionInput,
                LocalizedText::new(
                    "diagnose.finding.dedicated_admin_ignored_with_dsn",
                    format!(
                        "-A is ignored with -D: the DSN {dsn} names the server, and sqlcmd does \
                         not make the connection a dedicated administrator connection."
                    ),
                    vec![("dsn", dsn)],
                ),
            );
            return;
        }
        let server = self.request.server.trim();
        let prefix = server
            .split_once(':')
            .map(|(prefix, _)| prefix.trim().to_lowercase())
            .filter(|prefix| matches!(prefix.as_str(), "tcp" | "np" | "lpc" | "admin"));
        let text = if let Some(prefix) = prefix {
            LocalizedText::new(
                "diagnose.finding.dedicated_admin_with_prefix",
                format!(
                    "With -A sqlcmd puts admin: before the server given to -S, which already has \
                     the protocol prefix {prefix}:, so the client takes that prefix as part of the \
                     server name."
                ),
                vec![("prefix", prefix)],
            )
        } else if server.starts_with("\\\\") {
            LocalizedText::new(
                "diagnose.finding.dedicated_admin_with_pipe",
                "With -A sqlcmd puts admin: before the server given to -S, which is a pipe \
                 path, so the client opens the named pipe, not a dedicated administrator \
                 connection.",
                vec![],
            )
        } else if target::parse_for(server, self.windows).is_ok_and(|t| t.port.is_some()) {
            LocalizedText::new(
                "diagnose.finding.dedicated_admin_with_port",
                "With -A sqlcmd puts admin: before the server given to -S, which has a port; \
                 the dedicated administrator connection takes none, so the client refuses it.",
                vec![],
            )
        } else {
            return;
        };
        self.finding(Certainty::Informational, CheckId::ConnectionInput, text);
    }

    fn client_context(&self) -> ClientContext {
        let request = &self.request;
        let mut context = ClientContext::default();
        // sqlcmd connects without MultiSubnetFailover unless -M, and diagnose
        // reports each address on its own, which the parallel connect does not.
        context.multi_subnet_failover = Some(false);
        match &request.authentication {
            Authentication::SqlPassword { user, password } => {
                context.tds_authentication_method = TdsAuthenticationMethod::Password;
                context.user_name = user.clone();
                context.password = password.clone();
            }
            Authentication::Integrated => {
                context.tds_authentication_method = TdsAuthenticationMethod::SSPI;
            }
            // The token itself goes only to an attempt that logs in
            // (`hand_over_access_token`).
            Authentication::EntraAccessToken { .. } => {
                context.tds_authentication_method = TdsAuthenticationMethod::AccessToken;
            }
            // A credential provider would acquire the token: the client goes
            // as far as the server's request for it. Neither the login nor its
            // password is sent anywhere.
            Authentication::EntraPassword { .. } => {
                let method = TdsAuthenticationMethod::ActiveDirectoryPassword;
                context
                    .auth_method_map
                    .insert(method.clone(), Box::new(self.token_request.clone()));
                context.tds_authentication_method = method;
            }
            // The client chooses as the ODBC driver does, from the server's
            // pre-login answer: SSPI, or Microsoft Entra as far as the
            // server's request for a token.
            Authentication::EntraIntegrated => {
                let method = TdsAuthenticationMethod::ActiveDirectoryIntegrated;
                context
                    .auth_method_map
                    .insert(method.clone(), Box::new(self.token_request.clone()));
                context.tds_authentication_method = method;
                context.entra_integrated_sspi_fallback = true;
            }
            // Never logged in with (`Request::logs_in_itself`): the context
            // only serves the attempts that stop before login.
            Authentication::Other { .. } => {}
        }
        if let Some(database) = &request.database {
            context.database = database.clone();
        }
        context
            .security_context_provider
            .clone_from(&self.security_context_provider);
        context.encryption_options = EncryptionOptions {
            mode: match request.encrypt {
                Encrypt::Optional => EncryptionSetting::PreferOff,
                Encrypt::Mandatory => EncryptionSetting::On,
                Encrypt::Strict => EncryptionSetting::Strict,
            },
            trust_server_certificate: request.trust_server_certificate,
            host_name_in_cert: request.host_name_in_certificate.clone(),
            server_certificate: request
                .server_certificate
                .as_ref()
                .filter(|_| !self.server_certificate_unusable)
                .map(PathBuf::from),
        };
        let seconds = u32::try_from(request.timeout().as_secs()).unwrap_or(u32::MAX);
        context.connect_timeout = seconds;
        context.login_timeout = Some(seconds);
        context.ssrp_timeout_ms = BROWSER_TIMEOUT_MS;
        // One connection: no retry.
        context.connect_retry_count = 0;
        context.application_intent = match request.application_intent {
            ApplicationIntent::ReadWrite => LoginApplicationIntent::ReadWrite,
            ApplicationIntent::ReadOnly => LoginApplicationIntent::ReadOnly,
        };
        if let Some(packet_size) = request.packet_size {
            context.packet_size = packet_size;
        }
        if let Some(workstation) = &request.workstation_name {
            context.workstation_id = workstation.clone();
        }
        if let Some(spn) = &request.server_spn {
            context.server_spn = Some(spn.clone());
        }
        if let Some(file) = &request.attach_db_file {
            context.attach_db_file = file.clone();
        }
        // Without a preference the ODBC driver tries IPv4 addresses first, so
        // the diagnostic client does too.
        context.ipaddress_preference = match request.ip_address_preference {
            IpAddressPreference::Default | IpAddressPreference::IPv4First => {
                TdsIpAddressPreference::IPv4First
            }
            IpAddressPreference::IPv6First => TdsIpAddressPreference::IPv6First,
            IpAddressPreference::UsePlatformDefault => TdsIpAddressPreference::UsePlatformDefault,
        };
        context
    }

    /// Moves the access token connection input read into `context`, for the
    /// one attempt that logs in with it: moved, not copied, so the client holds
    /// the only copy.
    fn hand_over_access_token(&mut self, context: &mut ClientContext) {
        context.access_token = self.access_token.take().map(entra::AccessToken::into_inner);
    }

    /// `-M` connects to every address at once; the diagnostic client
    /// connects to them one at a time, each reported on its own. When
    /// sqlcmd's own driver made the connection attempt (`driver`), it used
    /// `-M`, and only the diagnostic client's evidence did not.
    fn multi_subnet_failover_limitation(&mut self, driver: bool) {
        self.limitation_text(if driver {
            LocalizedText::new(
                "diagnose.limitation.multi_subnet_failover_evidence",
                "sqlcmd's own connection used MultiSubnetFailover (-M); diagnose's own network \
                 checks connected to the server's addresses over TCP one at a time, not to \
                 all of them at once.",
                vec![],
            )
        } else {
            LocalizedText::new(
                "diagnose.limitation.multi_subnet_failover",
                "With MultiSubnetFailover (-M) sqlcmd connects to all of the server's addresses \
                 at once; diagnose's own checks did not use -M: they connected over \
                 TCP to the addresses one at a time.",
                vec![],
            )
        });
    }

    /// What the server certificate says, from the `certificate` stage the TLS
    /// stack's handshake recorded: when it is valid, by this computer's clock;
    /// whether it names the server; whether the stack validated it; and its
    /// subject and alternative names, which are shown only with local detail.
    /// True when the stack gave the certificate up. It does not when it rejects
    /// a certificate itself, so a failed handshake usually has none.
    fn certificate_evidence(
        check: &mut Check,
        findings: &mut Vec<Finding>,
        all: &[&Step],
        from: Option<Instant>,
    ) -> bool {
        // Only the connection the attempt ended on: after a routing redirect,
        // the gateway's certificate is not the backend's, and when the client
        // stopped following redirects, no connection was made to the last
        // target at all.
        let redirected_until = last_redirect_end(all.iter().copied());
        let Some(step) = all
            .iter()
            .copied()
            .filter(|s| s.stage == Stage::Certificate && s.ok == Some(true))
            .filter(|s| from.is_none_or(|f| s.started >= f))
            .filter(|s| redirected_until.is_none_or(|until| s.started >= until))
            .max_by_key(|s| s.ended)
        else {
            return false;
        };
        let epoch = |name: &str| step.detail(name).and_then(|v| v.parse::<i64>().ok());
        let (Some(not_before), Some(not_after)) = (
            epoch(connect_stage::NOT_BEFORE),
            epoch(connect_stage::NOT_AFTER),
        ) else {
            return false;
        };
        let timestamp = |seconds: i64| {
            crate::formatter::json::utc_timestamp_signed(seconds.saturating_mul(1000))
        };
        let date = |seconds: i64| date_of(&timestamp(seconds)).to_string();
        let mut note = |certainty: Certainty, text: LocalizedText| {
            findings.push(Finding {
                certainty,
                check: CheckId::ConnectionAttempt,
                text,
                quotes_message: false,
            });
        };
        if let Some(subject) = step.detail(connect_stage::SUBJECT) {
            check.fields.push(Field::identifier(
                "certificateSubject",
                subject,
                Category::CertificateName,
            ));
        }
        if let Some(names) = step.detail(connect_stage::SAN).filter(|n| !n.is_empty()) {
            check.fields.push(Field::identifier(
                "certificateSan",
                names,
                Category::CertificateName,
            ));
        }
        check
            .fields
            .push(Field::plain("certificateNotBefore", timestamp(not_before)));
        check
            .fields
            .push(Field::plain("certificateNotAfter", timestamp(not_after)));
        let now = unix_ms_now() / 1000;
        let validity = CertificateValidity::at(now, not_before, not_after);
        check
            .fields
            .push(Field::plain("certificateValidity", validity.name()));
        match validity {
            CertificateValidity::Expired => {
                let date_after = date(not_after);
                note(
                    Certainty::Confirmed,
                    LocalizedText::new(
                        "diagnose.finding.certificate_expired",
                        format!(
                            "The server certificate expired on {date_after} by this computer's clock; the clock here may differ from the server's."
                        ),
                        vec![("date", date_after)],
                    ),
                );
            }
            CertificateValidity::NotYetValid => {
                let date_before = date(not_before);
                note(
                    Certainty::Confirmed,
                    LocalizedText::new(
                        "diagnose.finding.certificate_not_yet_valid",
                        format!(
                            "The server certificate is not valid before {date_before} by this computer's clock; the clock here may differ from the server's."
                        ),
                        vec![("date", date_before)],
                    ),
                );
            }
            CertificateValidity::Valid => {
                let days = (not_after - now) / 86_400;
                check
                    .fields
                    .push(Field::plain("certificateExpiresInDays", days.to_string()));
                if days <= CERTIFICATE_EXPIRY_WARNING_DAYS {
                    let date_after = date(not_after);
                    note(
                        Certainty::Informational,
                        LocalizedText::new(
                            "diagnose.finding.certificate_expires_soon",
                            format!("The server certificate expires on {date_after}, in {days} d."),
                            vec![("days", days.to_string()), ("date", date_after)],
                        ),
                    );
                }
            }
        }
        let name = step
            .detail(connect_stage::EXPECTED_NAME)
            .unwrap_or_default();
        let matches = step.detail(connect_stage::NAME_MATCHES) == Some("true");
        if !name.is_empty() {
            check.fields.push(Field::identifier(
                "certificateExpectedName",
                name,
                Category::Host,
            ));
            check
                .fields
                .push(Field::plain("certificateNameMatches", matches.to_string()));
        }
        for (key, detail) in [
            ("certificateChainValidated", connect_stage::CHAIN_VALIDATED),
            ("certificateNameValidated", connect_stage::NAME_VALIDATED),
            ("certificatePinned", connect_stage::PINNED),
        ] {
            if let Some(value) = step.detail(detail) {
                check.fields.push(Field::plain(key, value));
            }
        }
        true
    }
    /// What a routing redirect adds to the connection attempt check (Azure
    /// SQL's gateway sends the client to the node that serves the database).
    /// The TCP connect to that endpoint is a connection of its own, which the
    /// gateway's does not stand for: the check names the endpoint and what the
    /// connect to it came to, and a failure there is worded as the redirect
    /// target's.
    fn redirect_evidence(
        &mut self,
        check: &mut Check,
        all: &[&Step],
        last: Option<&Transport<'_>>,
    ) {
        let hops = redirect_hops(all);
        let Some(target) = hops.last() else {
            return;
        };
        check.fields.push(Field::identifier(
            "redirectTarget",
            target.clone(),
            Category::Host,
        ));
        if hops.len() > 1 {
            check
                .fields
                .push(Field::plain("redirects", hops.len().to_string()));
        }
        // The connect to the endpoint the last redirect named: the last
        // transport tried, over TCP, whichever of its addresses answered. When
        // the client stopped following redirects, no transport was tried
        // there, and the last one is the previous hop's.
        let redirected_until = last_redirect_end(all.iter().copied());
        let Some(result) = last
            .filter(|transport| transport.is_tcp())
            .filter(|transport| {
                transport
                    .started()
                    .zip(redirected_until)
                    .is_none_or(|(started, until)| started >= until)
            })
            .and_then(|transport| redirect_tcp_result(&transport.tcp))
        else {
            return;
        };
        check
            .fields
            .push(Field::plain("redirectTcp", result.name()));
        if result != TcpResult::Connected {
            self.finding(
                Certainty::Confirmed,
                CheckId::ConnectionAttempt,
                LocalizedText::new(
                    "diagnose.finding.redirect_target_unreachable",
                    format!(
                        "The server redirected the connection to {target}, but the TCP connection there did not succeed ({}). The TCP check above is of the address the redirect started from; reaching it does not show that the redirect target is reachable.",
                        result.name()
                    ),
                    vec![
                        ("target", target.clone()),
                        ("result", result.name().to_string()),
                    ],
                ),
            );
        }
    }

    /// The connection attempt: the pre-login, TLS and login phases on the
    /// transport the attempt ended on (`last`), and how it `ended`.
    #[allow(clippy::too_many_arguments)]
    async fn connection_attempt(
        &mut self,
        target: &Target,
        all: &[&Step],
        last: Option<&Transport<'_>>,
        redirected: bool,
        ended: &Ended,
        attempt_ms: u64,
        client: Option<&TdsClient>,
    ) {
        let mut check = Check::new(CheckId::ConnectionAttempt, Coverage::Passed);
        check.duration_ms = Some(attempt_ms);
        check.deadline_ms = Some(self.request.timeout_ms());
        // The phases on the last transport: after a routing redirect, those
        // of the connection the client made where it was sent; after a
        // transport the protocol order moved past, the next one's.
        let from = last.and_then(Transport::started);
        let mut phases: Vec<Step> = all
            .iter()
            .filter(|s| matches!(s.stage, Stage::Prelogin | Stage::Tls | Stage::Login))
            .filter(|s| from.is_none_or(|f| s.started >= f))
            .map(|s| (*s).clone())
            .collect();
        // In the order they ended: login, which contains the TLS handshake
        // when encryption starts at login, follows it.
        phases.sort_by_key(|s| s.ended);
        let redirected = followed_redirect(&mut phases) || redirected;
        // An ActiveDirectoryIntegrated login: the server's pre-login answer
        // the client chose from, as the ODBC driver does, and the choice, on
        // the connection these phases are of. A routed login chooses again
        // where it was sent, so the gateway's answer and choice never stand for
        // that connection, even when it ended before the server answered.
        // The client records the choice once TLS is up, so a login whose TLS
        // handshake failed, having sent nothing to authenticate with, has none.
        let integrated =
            (self.request.authentication == Authentication::EntraIntegrated).then(|| {
                let latest = |stage| phases.iter().rev().filter(move |s| s.stage == stage);
                (
                    latest(Stage::Prelogin)
                        .find_map(|s| s.detail(connect_stage::FED_AUTH_REQUIRED))
                        .map(str::to_string),
                    latest(Stage::Login).find_map(IntegratedChoice::recorded),
                )
            });
        if matches!(ended, Ended::Failed(_)) {
            drop_enclosing_failures(&mut phases);
        }
        check.subphases = phases;
        if redirected {
            check.fields.push(Field::plain("redirected", "true"));
            self.redirect_evidence(&mut check, all, last);
        }
        let has_certificate = Self::certificate_evidence(&mut check, &mut self.findings, all, from);
        if has_certificate {
            self.note_diagnostic_client();
        }
        // Without a prefix, the protocol order may end on a pipe.
        if let Some(last) = last
            && target.protocol == Protocol::Default
            && last.protocol() != Protocol::Tcp
        {
            let transport = last.protocol();
            check
                .fields
                .push(Field::plain("transport", transport.name()));
            if transport == Protocol::NamedPipe
                && let Some(pipe) = last.pipe.and_then(|p| p.detail(connect_stage::PIPE_PATH))
            {
                check
                    .fields
                    .push(Field::identifier("pipe", pipe, Category::Pipe));
            }
        }
        // The errors are worded as the transport the attempt ended on, whatever
        // the target's protocol: a routing redirect reconnects over TCP.
        if let Some(last) = last {
            self.transport = Some(last.protocol());
        }
        self.local_endpoint = self.endpoint_is_local(None, all);
        // The SPN and security context are the login's on that transport too:
        // a gateway's login before a routing redirect is not the target's. A
        // login whose security context could not be made has only the package
        // it asked for.
        let login = all
            .iter()
            .rev()
            .filter(|s| s.stage == Stage::Login && from.is_none_or(|f| s.started >= f))
            .find(|s| {
                s.detail(connect_stage::SPN).is_some() || s.detail(connect_stage::PACKAGE).is_some()
            })
            .copied();
        self.spn = login
            .and_then(|s| s.detail(connect_stage::SPN))
            .map(str::to_string);
        self.spn_source = SPN_REQUESTED;
        self.login_security = login.and_then(kerberos::LoginSecurity::from_step);
        // A Windows login to this computer asks for its SPN first and retries
        // without it only after a failure, so the endpoint alone does not
        // show that no SPN was used: when this login's own security context
        // shows it negotiated with the SPN (and did not end on NTLM or retry
        // without it), the Kerberos evidence is shown.
        if self.local_endpoint && self.login_used_spn() {
            self.local_endpoint = false;
        }
        if let Some((required, choice)) = integrated {
            if let Some(required) = required {
                check.fields.push(Field::plain("fedAuthRequired", required));
            }
            if let Some(choice) = choice {
                check
                    .fields
                    .push(Field::plain("authenticationUsed", choice.name()));
                self.integrated_choice.get_or_insert(choice);
            }
        }
        // When sqlcmd's own driver made the attempt, mssql-tds logged in only
        // for evidence.
        if self.request.driver.is_none() {
            self.limitation_text(LocalizedText::new(
                "diagnose.limitation.mssql_tds",
                "This connection attempt is diagnose's own, made separately from the connection \
                 sqlcmd makes for a query. It reports its pre-login, TLS and login phases, but \
                 TLS and login behavior can differ from a query run.",
                vec![],
            ));
        }
        // The ticket cache is looked for within what is left of the attempt's
        // time limit, not a fresh one, and the time it takes is the check's.
        let cache_location = if self.logs_in_with_sspi() {
            let budget = self
                .request
                .timeout()
                .saturating_sub(Duration::from_millis(attempt_ms));
            let looking = Instant::now();
            let location = self.kerberos_evidence(&mut check, budget).await;
            check.duration_ms = Some(attempt_ms.saturating_add(millis(looking)));
            location
        } else {
            None
        };

        match (ended, client) {
            // The server asked for a Microsoft Entra token, which diagnose
            // does not acquire: the login was not evaluated.
            (Ended::Failed(_), _) if self.token_request.made() => {
                self.entra_login_not_evaluated(check);
            }
            (Ended::Failed(error), _) => {
                let failed_phase = failed_stage(&check.subphases, ended.timed_out());
                let text = self.failure_text(error);
                let classified = classify_connection_error(
                    error,
                    &text,
                    failed_phase,
                    &self.request.authentication,
                    self.integrated_choice,
                );
                check.coverage = classified.coverage;
                check.domain = Some(classified.domain);
                for limitation in classified.limitations {
                    self.limitation_text(limitation);
                }
                if let Some(phase) = failed_phase {
                    check.fields.push(Field::plain("failedPhase", phase.name()));
                }
                if let Some(category) = classified.tls_category {
                    check.fields.push(Field::plain("tlsFailure", category));
                    if let Some(reason) = plain::tls_row_reason(error) {
                        check.fields.push(Field::plain(TLS_ROW_REASON, reason));
                    }
                    // The certificate the stack rejected is not given up, and
                    // diagnose never accepts one it cannot validate to look at
                    // it (FR-055).
                    if !has_certificate {
                        self.limitation_text(LocalizedText::new(
                            "diagnose.limitation.certificate_details_unavailable",
                            "The server certificate's subject, alternative names and validity are not available: the TLS stack rejected the connection before exposing the certificate, and diagnose does not accept a certificate it cannot validate in order to read it.",
                            vec![],
                        ));
                    }
                }
                // The server ended a Microsoft Entra login: the stage the
                // client can see is the server's rejection.
                if self.logs_in_with_entra()
                    && classified.auth == AuthOutcome::Failed
                    && matches!(error, Error::SqlServerError { .. })
                {
                    check
                        .fields
                        .push(Field::plain("entraStage", "serverRejection"));
                }
                let no_ticket_cache = check.field("kerberosTicketCache") == Some("notFound");
                // A security failure whose codes explain it says more than
                // where sqlcmd looked for a cache: it reached the KDC, or it
                // says itself that there were no credentials.
                let explained = matches!(
                    error,
                    Error::Security(security) if kerberos::SecuritySignal::of(security).is_some()
                );
                self.checks.push(check);
                // A database the server would not open (4060, 4064) comes
                // after a login that succeeded: no ticket was missing.
                if no_ticket_cache
                    && !explained
                    && failed_phase == Some(Stage::Login)
                    && classified.auth == AuthOutcome::Failed
                {
                    self.finding(
                        Certainty::Suspected,
                        CheckId::ConnectionAttempt,
                        no_ticket_cache_finding(cache_location.as_deref()),
                    );
                }
                self.authentication = Some(classified.auth);
                self.classified_finding(
                    Certainty::Confirmed,
                    CheckId::ConnectionAttempt,
                    classified.finding,
                    classified.quotes_error,
                );
                let mut errors = classified.errors;
                // A pipe open the time limit abandoned, before any phase: the
                // timeout is the pipe's own, recorded as reachability records
                // it, so it is worded and summarized the same way.
                if failed_phase.is_none() && last.and_then(|t| t.pipe).is_some_and(Step::abandoned)
                {
                    for record in &mut errors {
                        if record.source == "client" && record.code.as_deref() == Some("timedOut") {
                            let seconds = self.request.timeout().as_secs();
                            record.source = "os";
                            record.message = LocalizedText::new(
                                "diagnose.error.no_answer_time_limit",
                                format!("no answer within the {seconds} s time limit"),
                                vec![("seconds", seconds.to_string())],
                            );
                        }
                    }
                }
                self.errors.extend(errors);
                if classified.from_message_text {
                    self.limitation_text(LocalizedText::new(
                        "diagnose.limitation.tls_classified_from_text",
                        "The TLS failure was classified from the error text; no stable error \
                         code was available.",
                        vec![],
                    ));
                }
            }
            (_, Some(client)) => {
                if let Some(encryption) = check
                    .subphases
                    .iter()
                    .find(|s| s.stage == Stage::Prelogin)
                    .and_then(|s| s.detail(connect_stage::ENCRYPTION))
                {
                    let encryption = encryption_name(encryption).to_string();
                    check.fields.push(Field::plain("encryption", encryption));
                }
                self.checks.push(check);
                self.authentication = Some(AuthOutcome::Succeeded);
                self.server = Some(ServerInfo {
                    name: client.server_reported_name().map(str::to_string),
                    version: client.server_version().map(version_text),
                    database: client.database().to_string(),
                    encrypted: Some(client.is_encrypted()),
                    engine_edition: None,
                });
            }
            // Stopped: below this depth, so not reached.
            (_, None) => self.checks.push(check),
        }
        if self.logs_in_with_sspi() {
            self.note_negotiation();
        }
    }

    /// What the diagnostic client's security context negotiated, when its
    /// attempt is the one reported: a retry without an SPN, and Negotiate's
    /// choice of NTLM once the negotiation completed, whose reason Windows
    /// does not give unless that retry was it.
    fn note_negotiation(&mut self) {
        if self.request.driver.is_some() {
            return;
        }
        let Some(security) = self.login_security.clone() else {
            return;
        };
        if security.negotiate_chose_ntlm() {
            self.finding(
                Certainty::Confirmed,
                CheckId::ConnectionAttempt,
                kerberos::negotiate_chose_ntlm_finding(),
            );
            if !security.retried_without_spn {
                self.limitation_text(kerberos::ntlm_reason_limitation());
            }
        }
        if security.retried_without_spn {
            self.finding(
                Certainty::Informational,
                CheckId::ConnectionAttempt,
                kerberos::retried_without_spn_finding(),
            );
        }
    }

    /// The connection attempt with a Microsoft Entra method that needs a
    /// credential provider: the client went as far as the server's request
    /// for a token, which diagnose does not acquire yet. The check keeps the
    /// pre-login and TLS phases that passed and is skipped as not supported:
    /// the login is not evaluated, and the execution is partial. When sqlcmd's
    /// own driver made the connection attempt, it logged in itself and this
    /// attempt is evidence only: the check gives its phases, and nothing else
    /// about the run changes.
    fn entra_login_not_evaluated(&mut self, mut check: Check) {
        check
            .subphases
            .retain(|phase| phase.stage != Stage::Login && phase.ok == Some(true));
        check.coverage = Coverage::Skipped;
        check.skip = Some(Skip::NotSupported(LocalizedText::new(
            "diagnose.skip.entra_token_not_acquired",
            "sqlcmd diagnose does not acquire Microsoft Entra tokens yet",
            vec![],
        )));
        self.checks.push(check);
        if self.request.driver.is_some() {
            return;
        }
        self.authentication = Some(AuthOutcome::NotEvaluated);
        self.status = ExecutionStatus::Partial;
        self.finding(
            Certainty::Informational,
            CheckId::ConnectionAttempt,
            LocalizedText::new(
                "diagnose.finding.entra_token_requested",
                "The server asked for a Microsoft Entra token; the login was not evaluated.",
                vec![],
            ),
        );
        let method = self.request.authentication.name();
        self.limitation_text(LocalizedText::new(
            "diagnose.limitation.entra_token_not_acquired",
            format!(
                "sqlcmd diagnose does not acquire Microsoft Entra tokens yet: with {method} it checks the connection up to the server's request for a token, and the login is not evaluated."
            ),
            vec![("method", method.to_string())],
        ));
    }

    /// The client's side of Kerberos/SSPI: the SPN the attempt requested and,
    /// off Windows, whether a ticket cache exists. Windows keeps tickets in
    /// the logon session, which needs no cache. The cache may be on a slow
    /// (network) path, so it is looked for on a thread of its own within
    /// `budget`, what is left of the attempt's time limit, and not again for a
    /// check that shows it. Where it looked (`KRB5CCNAME`, `default`, or the
    /// cache type), when it did.
    async fn kerberos_evidence(&mut self, check: &mut Check, budget: Duration) -> Option<String> {
        // Where Kerberos does not apply (shared memory, loopback), no SPN is
        // requested and no ticket cache or KDC is involved: none of it is
        // shown.
        let local = self.local_endpoint;
        if let Some(spn) = self.spn.clone()
            && !local
            && check.field("spn").is_none()
        {
            check
                .fields
                .push(Field::identifier("spn", spn, Category::Spn));
            check
                .fields
                .push(Field::plain("spnSource", self.spn_source));
        }
        if self.request.driver.is_some() {
            // The SPN and anything mssql-tds negotiated are its own, not what
            // sqlcmd's driver requested or negotiated; a given ServerSPN is
            // the driver's too.
            if local {
                // No SPN is shown, so none of its limitations applies.
            } else if self.request.server_spn.is_some() {
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.spn_is_server_spn",
                    "The SPN shown is the given ServerSPN, which sqlcmd's own connection is also \
                     given; sqlcmd's own connection does not report the package it negotiated.",
                    vec![],
                ));
            } else if self.spn.is_some() {
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.spn_is_diagnostic_clients",
                    "The SPN shown is the one diagnose forms for this endpoint; sqlcmd's own \
                     connection forms its own SPN and does not report it, or the package it \
                     negotiated.",
                    vec![],
                ));
            }
        } else if let Some(security) = &self.login_security {
            check
                .fields
                .push(Field::plain("securityPackage", security.package.clone()));
            if let Some((package, complete)) = &security.negotiated {
                check
                    .fields
                    .push(Field::plain("negotiatedPackage", package.clone()));
                check
                    .fields
                    .push(Field::plain("negotiationComplete", complete.to_string()));
            }
            if security.retried_without_spn {
                check.fields.push(Field::plain("retriedWithoutSpn", "true"));
            }
        }
        if local || check.field("kerberosTicketCache").is_some() {
            return None;
        }
        let mut looked_in = None;
        let found = match self.ticket_cache {
            Some(lookup) => Some(within(budget, lookup).await),
            None => None,
        };
        match found {
            None => {
                check
                    .fields
                    .push(Field::plain("kerberosTicketCache", "notApplicable"));
            }
            Some(Some((state, location))) => {
                check
                    .fields
                    .push(Field::plain("kerberosTicketCache", state));
                if state == "unverified" {
                    self.limitation_text(LocalizedText::new(
                        "diagnose.limitation.kerberos_cache_unverified",
                        format!(
                            "The Kerberos ticket cache is a {location} cache, which sqlcmd does \
                             not inspect."
                        ),
                        vec![("location", location.clone())],
                    ));
                } else if location == "default" {
                    self.limitation_text(LocalizedText::new(
                        "diagnose.limitation.kerberos_default_cache_only",
                        "Only the default file ticket cache was looked for; a KCM or KEYRING \
                         cache set in krb5.conf is not inspected.",
                        vec![],
                    ));
                }
                looked_in = Some(location);
            }
            Some(None) => {
                check
                    .fields
                    .push(Field::plain("kerberosTicketCache", "notChecked"));
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.kerberos_cache_not_checked",
                    "The Kerberos ticket cache could not be looked for within the time limit.",
                    vec![],
                ));
            }
        }
        self.limitation_text(LocalizedText::new(
            "diagnose.limitation.kerberos_spn_not_proof",
            "Kerberos encryption types and delegation are not inspected; the SPN is the one the \
             client requests, not proof that it is registered.",
            vec![],
        ));
        looked_in
    }

    async fn session_validation(&mut self, client: &mut TdsClient) {
        let mut check = Check::new(CheckId::SessionValidation, Coverage::Passed);
        check.deadline_ms = Some(self.request.timeout_ms());
        // Decided before the clock starts: it validates the telemetry
        // destination, which is not part of what this check measures.
        let collect = crate::telemetry::enabled();
        let columns = SessionColumns {
            auth_scheme: self.logs_in_with_sspi(),
            telemetry: collect,
        };
        let sent_unix_ms = unix_ms_now();
        let started = Instant::now();
        let result =
            tokio::time::timeout(self.request.timeout(), session_probe(client, columns)).await;
        check.duration_ms = Some(millis(started));
        let received_unix_ms = unix_ms_now();
        let error = match result {
            Ok(Ok((probe, server_info))) => {
                // After the timing is taken, so telemetry cannot skew the
                // reported duration or the clock offset.
                if let Some(raw) = server_info {
                    crate::telemetry::record_server_info(&raw);
                }
                self.session_probed(check, &probe, sent_unix_ms, received_unix_ms);
                return;
            }
            Ok(Err(error)) => Some(error),
            Err(_) => None,
        };
        self.session_failed(check, error);
    }

    /// Session validation passed: what the minimal query (`probe`) read, the
    /// query sent and answered at `sent_unix_ms` and `received_unix_ms` on
    /// the client's clock.
    fn session_probed(
        &mut self,
        mut check: Check,
        probe: &SessionProbe,
        sent_unix_ms: i64,
        received_unix_ms: i64,
    ) {
        session_fields(&mut check, true, Some(0));
        if let Some(scheme) = &probe.auth_scheme {
            check
                .fields
                .push(Field::plain("authScheme", scheme.clone()));
        }
        // The server read its clock while the query was in flight: compare
        // it with the middle of the round trip.
        let client_ms = sent_unix_ms + (received_unix_ms - sent_unix_ms) / 2;
        self.note_session(check, probe.engine_edition, probe.server_unix_ms, client_ms);
        // An integrated login the server authenticated with NTLM, which the
        // client had not reported choosing.
        let client_said_ntlm = self
            .login_security
            .as_ref()
            .is_some_and(kerberos::LoginSecurity::negotiate_chose_ntlm);
        if probe
            .auth_scheme
            .as_deref()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("NTLM"))
            && !client_said_ntlm
        {
            self.finding(
                Certainty::Confirmed,
                CheckId::SessionValidation,
                kerberos::server_reports_ntlm_finding(),
            );
        }
    }

    /// Session validation failed: the minimal query's `error`, or no answer
    /// in the time limit (`None`). The login completed; the diagnostic
    /// client made no retry, its session recovery included.
    fn session_failed(&mut self, mut check: Check, error: Option<Error>) {
        let id = CheckId::SessionValidation;
        session_fields(&mut check, false, Some(0));
        // The error's text is the client's or the server's: the finding
        // quoting it is flagged for review. The time-limit text is sqlcmd's.
        let (finding, quotes) = match error {
            Some(error) => {
                let plain = plain::error_text(&error);
                let mut records = error_records(&error, &plain, id);
                let lost = TransportLoss::from_error(&error);
                // SQL Server's own error is about the server; a lost
                // connection is the network's or the server's, which nothing
                // here tells apart; any other is undetermined, as for the
                // connection attempt.
                (check.coverage, check.domain) = match (&error, lost) {
                    (Error::SqlServerError { .. }, _) => (
                        Coverage::Diagnosed,
                        Some(Domain::specific("target.sqlServer")),
                    ),
                    (Error::TimeoutError(_), _) | (_, Some(_)) => (
                        Coverage::Inconclusive,
                        Some(Domain::undetermined(&[
                            "connectivity.network",
                            "target.sqlServer",
                        ])),
                    ),
                    _ => (
                        Coverage::Inconclusive,
                        Some(Domain::undetermined(&["client.driver", "target.sqlServer"])),
                    ),
                };
                match lost {
                    Some((loss, os_error)) => {
                        // The operating system's code from inside a wrapper
                        // is the original cause's.
                        for record in &mut records {
                            record.os_error = record.os_error.or(os_error);
                        }
                        self.errors.extend(records);
                        (
                            self.session_transport_lost(&mut check, loss, os_error),
                            false,
                        )
                    }
                    None => {
                        self.errors.extend(records);
                        (
                            LocalizedText::new_with_args(
                                "diagnose.finding.session_query_failed",
                                format!(
                                    "The session was opened but a minimal query failed: {plain}."
                                ),
                                vec![LocalizedArg::localized_text("error", &plain)],
                            ),
                            plain.quotes_outside_text(),
                        )
                    }
                }
            }
            None => {
                check.coverage = Coverage::Inconclusive;
                check.domain = Some(Domain::undetermined(&[
                    "connectivity.network",
                    "target.sqlServer",
                ]));
                let message = LocalizedText::new(
                    "diagnose.finding.session_query_timed_out",
                    format!(
                        "The session was opened but a minimal query had no answer within {} s.",
                        self.request.timeout().as_secs()
                    ),
                    vec![("seconds", self.request.timeout().as_secs().to_string())],
                );
                let mut record = ErrorRecord::new("client", id, "");
                record.message = message.clone();
                record.code = Some("timedOut".to_string());
                self.errors.push(record);
                (message, false)
            }
        };
        self.checks.push(check);
        if quotes {
            self.quoting_finding(Certainty::Confirmed, id, finding);
        } else {
            self.finding(Certainty::Confirmed, id, finding);
        }
    }

    /// The established session's connection was lost (`loss`, with the
    /// operating system's code when there was one): session validation is
    /// inconclusive, and its finding names how the connection ended but no
    /// source, since nothing observed shows which side, or which device
    /// between them, ended it. A loss can be intermittent, which one attempt
    /// does not show.
    fn session_transport_lost(
        &mut self,
        check: &mut Check,
        loss: TransportLoss,
        os_error: Option<i32>,
    ) -> LocalizedText {
        check.coverage = Coverage::Inconclusive;
        check.domain = Some(Domain::undetermined(&[
            "connectivity.network",
            "target.sqlServer",
        ]));
        check
            .fields
            .push(Field::plain("transportLoss", loss.name()));
        if let Some(code) = os_error {
            check.fields.push(Field::plain("osError", code.to_string()));
        }
        self.limitation_text(LocalizedText::new(
            "diagnose.limitation.transport_loss_intermittent",
            "A transport loss can be intermittent: this diagnosis made one attempt, and \
             reproducing the loss or analyzing how often it occurs is outside it.",
            vec![],
        ));
        let name = loss.name();
        LocalizedText::new(
            "diagnose.finding.session_transport_lost",
            format!(
                "The session was opened, but its connection was lost during a minimal query \
                 ({name}); the evidence does not show which side, or which device between them, \
                 ended it."
            ),
            vec![("loss", name.to_string())],
        )
    }

    /// A passed session validation: the engine edition, and the server's
    /// clock against the client's (`client_ms`, when the server read it).
    fn note_session(
        &mut self,
        mut check: Check,
        engine_edition: i32,
        server_ms: Option<i64>,
        client_ms: i64,
    ) {
        check
            .fields
            .push(Field::plain("engineEdition", engine_edition.to_string()));
        if let Some(server) = &mut self.server {
            server.engine_edition = Some(engine_edition);
            if let Some(target_type) = server.target_type() {
                check.fields.push(Field::plain("targetType", target_type));
            }
        }
        if let Some(server_ms) = server_ms {
            let offset = server_ms - client_ms;
            // Only a skew Kerberos would not tolerate matters, and Kerberos
            // does not apply to a local endpoint: no limitation there.
            if self.logs_in_with_sspi() && !self.local_endpoint {
                self.limitation_text(LocalizedText::new(
                    "diagnose.limitation.clock_offset_not_kdc_time",
                    "Session validation compares SQL Server's clock with this computer's; it is \
                     not the KDC's time and does not show whether either computer keeps its time \
                     synchronized.",
                    vec![],
                ));
            }
            // As in the text report, only a skew Kerberos would not tolerate
            // is reported.
            if offset.abs() > KERBEROS_CLOCK_TOLERANCE_MS {
                check
                    .fields
                    .push(Field::plain("clockOffsetMs", offset.to_string()));
                self.finding(
                    Certainty::Informational,
                    CheckId::SessionValidation,
                    LocalizedText::new(
                        if offset > 0 {
                            "diagnose.finding.clock_offset_ahead"
                        } else {
                            "diagnose.finding.clock_offset_behind"
                        },
                        format!(
                            "The server's clock is {} s {} the client's, more than the {} \
                             minutes Kerberos tolerates by default.",
                            offset.abs() / 1000,
                            if offset > 0 { "ahead of" } else { "behind" },
                            KERBEROS_CLOCK_TOLERANCE_MS / 60_000
                        ),
                        vec![
                            ("seconds", (offset.abs() / 1000).to_string()),
                            (
                                "minutes",
                                (KERBEROS_CLOCK_TOLERANCE_MS / 60_000).to_string(),
                            ),
                        ],
                    ),
                );
            }
        }
        self.checks.push(check);
    }

    fn finish(mut self, start_unix_ms: u64, duration_ms: u64) -> Report {
        // The report describes the request; the password was only for logging
        // in, so it is not kept.
        self.request.authentication.forget_password();
        // Checks in their order, whatever order the protocol order ran them in.
        self.checks.sort_by_key(|c| {
            CheckId::ORDER
                .iter()
                .position(|id| *id == c.id)
                .unwrap_or(usize::MAX)
        });
        driver_text::apply(
            &mut self.errors,
            &self.checks,
            self.transport
                .or_else(|| self.target.as_ref().map(|t| t.protocol)),
            &self.request.driver_server(),
            driver_text::Encryption {
                encrypt: self.request.encrypt,
                trust_server_certificate: self.request.trust_server_certificate,
            },
        );
        let domain = self
            .checks
            .iter()
            .find(|c| c.coverage.failed())
            .and_then(|c| {
                c.domain.clone().map(|mut domain| {
                    domain.diagnosed = c.coverage == Coverage::Diagnosed;
                    domain
                })
            });
        let outcome = match self.status {
            ExecutionStatus::InvalidInvocation => DiagnosticOutcome::NotEvaluated,
            _ if self.checks.is_empty() => DiagnosticOutcome::NotEvaluated,
            _ => aggregate(&self.checks),
        };
        // The client's evidence ran out where only the driver can see more.
        let tracing_guide = self
            .checks
            .iter()
            .any(|c| {
                matches!(
                    c.id,
                    CheckId::ConnectionAttempt | CheckId::SessionValidation
                ) && matches!(c.coverage, Coverage::Inconclusive | Coverage::Classified)
            })
            .then_some(TRACING_GUIDE);
        Report {
            request: self.request,
            start_unix_ms,
            duration_ms,
            target: self.target,
            checks: self.checks,
            findings: self.findings,
            errors: self.errors,
            authentication: self.authentication,
            server: self.server,
            domain,
            tracing_guide,
            execution_status: self.status,
            outcome,
            limitations: self.limitations,
            sqlcmd_version: None,
        }
    }
}

/// The diagnostic outcome from the checks, in the specification's precedence.
fn aggregate(checks: &[Check]) -> DiagnosticOutcome {
    let any = |wanted: &[Coverage]| checks.iter().any(|c| wanted.contains(&c.coverage));
    let operation_failed = checks.iter().any(|c| {
        c.coverage == Coverage::Inconclusive
            && matches!(
                c.id,
                CheckId::ConnectionAttempt | CheckId::SessionValidation
            )
    });
    if operation_failed || any(&[Coverage::Diagnosed, Coverage::Classified]) {
        DiagnosticOutcome::IssueDetected
    } else if any(&[Coverage::Inconclusive]) {
        DiagnosticOutcome::Inconclusive
    } else if any(&[Coverage::Skipped]) {
        DiagnosticOutcome::NotEvaluated
    } else {
        DiagnosticOutcome::Passed
    }
}

/// The resolver's result for a failed lookup, and whether it was read from the
/// message (no stable code).
#[cfg(test)]
fn dns_result(error: &std::io::Error) -> (&'static str, bool) {
    dns_result_from(error.raw_os_error(), &error.to_string())
}

/// Whether the resolver failed for `dns`, a `dns` stage: the name did not
/// resolve, or the client went on with addresses its DNS cache kept.
fn resolver_failed(dns: &Step) -> bool {
    dns.failed() || dns.detail(connect_stage::SOURCE) == Some(connect_stage::SOURCE_FALLBACK_CACHE)
}

/// A resolving that gave no address (a `dns` stage, or an instance lookup's
/// own resolving): its result, whether that was read from the resolver's
/// message, and the message.
fn resolver_failure(step: &Step) -> (&'static str, bool, LocalizedText) {
    let error = step.detail(connect_stage::ERROR);
    let no_addresses = match step.stage {
        Stage::Dns => error.is_none() && step.os_error().is_none(),
        _ => step.detail(connect_stage::RESULT) == Some("noAddresses"),
    };
    if no_addresses {
        (
            "noAddresses",
            false,
            LocalizedText::new(
                "diagnose.error.name_no_addresses",
                "the name resolved to no address",
                vec![],
            ),
        )
    } else {
        let text = error.unwrap_or_default();
        let (code, from_text) = dns_result_from(step.os_error(), text);
        (code, from_text, plain::os_words(text))
    }
}

/// [`dns_result`] from the operating-system code and the message, as the
/// client's `dns` stage records them.
fn dns_result_from(os_error: Option<i32>, message: &str) -> (&'static str, bool) {
    match os_error {
        Some(11001) => return ("notFound", false), // WSAHOST_NOT_FOUND
        Some(11002) => return ("temporaryFailure", false), // WSATRY_AGAIN
        Some(11004) => return ("noAddresses", false), // WSANO_DATA
        Some(10060) => return ("timedOut", false),
        _ => {}
    }
    let text = message.to_ascii_lowercase();
    if text.contains("not known")
        || text.contains("no such host")
        || text.contains("nodename nor servname")
        || text.contains("no address associated")
    {
        ("notFound", true)
    } else if text.contains("temporary failure") || text.contains("try again") {
        ("temporaryFailure", true)
    } else {
        ("failed", true)
    }
}

fn version_text(version: Version) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.build)
}

/// The negotiated encryption as `mssql-tds` records it, in sqlcmd's words.
fn encryption_name(negotiated: &str) -> &str {
    match negotiated {
        "Mandatory" => "mandatory",
        "Strict" => "strict",
        "LoginOnly" => "loginOnly",
        "NoEncryption" => "off",
        other => other,
    }
}

/// Whether the user has a Kerberos ticket cache, and where sqlcmd looked:
/// `KRB5CCNAME`, or the default `/tmp/krb5cc_<uid>`. The path itself is never
/// reported.
#[cfg(unix)]
fn kerberos_ticket_cache() -> (&'static str, String) {
    let name = std::env::var("KRB5CCNAME").ok();
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    ticket_cache_state(name.as_deref(), uid, |path| {
        std::path::Path::new(path).exists()
    })
}

#[cfg(not(unix))]
fn kerberos_ticket_cache() -> (&'static str, String) {
    ("notApplicable", String::new())
}

/// The ticket cache's state from `KRB5CCNAME` (or its absence) and the user's
/// id: `found` or `notFound` for a file cache, `unverified` for another type
/// (KCM, KEYRING, ...), which sqlcmd cannot inspect. Also where it looked:
/// `KRB5CCNAME`, `default`, or the cache type.
#[cfg_attr(not(unix), allow(dead_code))]
fn ticket_cache_state(
    krb5ccname: Option<&str>,
    uid: u32,
    exists: impl Fn(&str) -> bool,
) -> (&'static str, String) {
    let state = |path: &str| if exists(path) { "found" } else { "notFound" };
    match krb5ccname.filter(|name| !name.is_empty()) {
        Some(name) => match name.split_once(':') {
            Some(("FILE", path)) => (state(path), "KRB5CCNAME".to_string()),
            Some((kind, _)) if !name.starts_with('/') => ("unverified", kind.to_string()),
            _ => (state(name), "KRB5CCNAME".to_string()),
        },
        None => (state(&format!("/tmp/krb5cc_{uid}")), "default".to_string()),
    }
}

/// The finding for a login refused with no ticket cache where sqlcmd looked
/// (`location`, from [`ticket_cache_state`]). Without `KRB5CCNAME` only the
/// default file cache was looked for: krb5.conf can select another, so no
/// missing ticket is claimed beyond it.
fn no_ticket_cache_finding(location: Option<&str>) -> LocalizedText {
    match location {
        Some("KRB5CCNAME") => LocalizedText::new(
            "diagnose.finding.no_kerberos_ticket_cache_named",
            "The Kerberos ticket cache KRB5CCNAME names was not found, so the integrated login \
             had no ticket to present.",
            vec![],
        ),
        _ => LocalizedText::new(
            "diagnose.finding.no_default_kerberos_ticket_cache",
            "The default file Kerberos ticket cache was not found for this user; unless \
             krb5.conf selects another cache (KCM or KEYRING, which sqlcmd does not inspect), \
             the integrated login had no ticket to present.",
            vec![],
        ),
    }
}

/// Whether an operating-system error means this computer would not open the
/// connection (permissions, no local address, no sockets left), rather than
/// anything about the target.
fn local_facility_error(code: i32) -> bool {
    if cfg!(windows) {
        // WSAEACCES, WSAEMFILE, WSAEADDRNOTAVAIL, WSAENOBUFS
        matches!(code, 10013 | 10024 | 10049 | 10055)
    } else if cfg!(target_os = "macos") {
        // EPERM, EACCES, ENFILE, EMFILE, EADDRNOTAVAIL, ENOBUFS
        matches!(code, 1 | 13 | 23 | 24 | 49 | 55)
    } else {
        // EPERM, EACCES, ENFILE, EMFILE, EADDRNOTAVAIL, ENOBUFS
        matches!(code, 1 | 13 | 23 | 24 | 99 | 105)
    }
}

/// What the minimal session operation reads.
#[derive(Debug, PartialEq, Eq)]
struct SessionProbe {
    engine_edition: i32,
    /// The server's UTC clock, in milliseconds since the Unix epoch.
    server_unix_ms: Option<i64>,
    /// The scheme SQL Server authenticated the login with
    /// (`CONNECTIONPROPERTY('auth_scheme')`: `KERBEROS`, `NTLM`, `SQL`), when
    /// the query asked for it.
    auth_scheme: Option<String>,
}

/// The session query's column that reads the scheme SQL Server authenticated
/// the login with. `CONNECTIONPROPERTY` returns a `sql_variant`.
const AUTH_SCHEME_COLUMN: &str = "CONVERT(nvarchar(40), CONNECTIONPROPERTY('auth_scheme'))";

/// The columns the diagnostic client's session query has after the probe's
/// own: with integrated authentication, the scheme the server authenticated
/// the login with; then, with usage telemetry, the server properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionColumns {
    auth_scheme: bool,
    telemetry: bool,
}

impl SessionColumns {
    /// The query: [`driver::DRIVER_QUERY`] when there is nothing to add.
    fn query(self) -> String {
        let extra: Vec<&str> = [
            self.auth_scheme.then_some(AUTH_SCHEME_COLUMN),
            self.telemetry.then_some(crate::server_info::EXTRA_COLUMNS),
        ]
        .into_iter()
        .flatten()
        .collect();
        if extra.is_empty() {
            driver::DRIVER_QUERY.to_string()
        } else {
            driver::session_query_with(&extra.join(", "))
        }
    }

    /// Where the telemetry columns start.
    fn telemetry_offset(self) -> usize {
        SESSION_PROBE_COLUMNS + usize::from(self.auth_scheme)
    }
}

/// The minimal session operation: the engine edition and the server's UTC
/// clock, in one query. The clock is read as days plus milliseconds, which
/// every supported version can compute (`DATEDIFF_BIG` needs 2016).
///
/// The scheme the server authenticated an integrated login with, and with
/// telemetry on the server properties for usage telemetry, ride in the same
/// query, so they cost no round trip ([`SessionColumns`]); the properties are
/// returned for the caller to record, so that nothing about telemetry happens
/// inside the timed query. With neither, the query is
/// [`driver::DRIVER_QUERY`], unchanged.
async fn session_probe(
    client: &mut TdsClient,
    columns: SessionColumns,
) -> Result<(SessionProbe, Option<RawServerInfo>), Error> {
    let mut result = client.execute(columns.query(), ()).await?;
    let mut read = None;
    loop {
        match result {
            StatementResult::Rows => {
                while let Some(row) = client.next_row().await? {
                    if read.is_none() {
                        read = session_row(&row, columns);
                    }
                }
            }
            StatementResult::NoRows { .. } => {}
            StatementResult::End => break,
        }
        result = client.advance().await?;
    }
    read.ok_or_else(|| {
        Error::ProtocolError("the session validation query returned no row".to_string())
    })
}

/// What the session query's `row` holds, laid out as `columns` says: the
/// probe, with the scheme the server authenticated the login with when it
/// was asked for, and the server properties when telemetry is on. A row
/// without an edition is none.
fn session_row(
    row: &[ColumnValues],
    columns: SessionColumns,
) -> Option<(SessionProbe, Option<RawServerInfo>)> {
    let mut probe = probe_from_row(row)?;
    if columns.auth_scheme {
        probe.auth_scheme = text_column(row.get(SESSION_PROBE_COLUMNS))
            .map(|scheme| scheme.trim().to_string())
            .filter(|scheme| !scheme.is_empty());
    }
    let server_info = columns
        .telemetry
        .then(|| raw_server_info_from_row(row, columns.telemetry_offset()))
        .flatten();
    Some((probe, server_info))
}

/// The text of a string column, or `None` for `NULL` or another type.
fn text_column(value: Option<&ColumnValues>) -> Option<String> {
    match value {
        Some(ColumnValues::String(text)) => Some(text.to_utf8_string()),
        _ => None,
    }
}

/// The columns before the ones a query adds: the engine edition and the two
/// clock columns. The ones [`SessionColumns`] adds follow them; the columns
/// `server_info::EXTRA_COLUMNS` adds are, in the order of `RawServerInfo`,
/// version, OS, architecture.
const SESSION_PROBE_COLUMNS: usize = 3;

/// The server properties in the columns from `offset` on, or `None` for a
/// row without an engine edition. A `NULL` column, as for the OS and
/// architecture on Azure SQL Database, is an absent value.
fn raw_server_info_from_row(row: &[ColumnValues], offset: usize) -> Option<RawServerInfo> {
    let Some(ColumnValues::Int(edition)) = row.first() else {
        return None;
    };
    Some(RawServerInfo {
        engine_edition: *edition,
        product_version: text_column(row.get(offset)),
        os: text_column(row.get(offset + 1)),
        arch: text_column(row.get(offset + 2)),
    })
}

/// The server properties from the row of sqlcmd's own driver query, for usage
/// telemetry, or `None` when the query failed or gave no engine edition. Only
/// the engine edition is reported. The row has no operating system or
/// architecture, so those are absent, as for Azure SQL Database. The version in
/// it is native sqlcmd's own form (`SQL_DBMS_VER`, `17.00.4085`), not the
/// `ProductVersion` the other paths report, so it is left out rather than send
/// two values for one version. The columns of `server_info::EXTRA_COLUMNS` are
/// deliberately not appended to the callback's query: native's own columns sit
/// at the fixed indices of `driver::column`, so they would be read as the
/// transport and the server name.
fn driver_server_info(outcome: &driver::DriverOutcome) -> Option<RawServerInfo> {
    Some(RawServerInfo {
        engine_edition: outcome.engine_edition()?,
        ..RawServerInfo::default()
    })
}

/// The probe from the query's row: the engine edition, and the server's
/// clock from its days and milliseconds since the Unix epoch when both are
/// there. A row without an edition is none.
fn probe_from_row(row: &[ColumnValues]) -> Option<SessionProbe> {
    let Some(ColumnValues::Int(edition)) = row.first() else {
        return None;
    };
    let server_unix_ms = match (row.get(1), row.get(2)) {
        (Some(ColumnValues::Int(days)), Some(ColumnValues::Int(ms))) => {
            Some(i64::from(*days) * 86_400_000 + i64::from(*ms))
        }
        _ => None,
    };
    Some(SessionProbe {
        engine_edition: *edition,
        server_unix_ms,
        auth_scheme: None,
    })
}

/// What session validation knows of the session before its result: the
/// login completed, and the last operation that succeeded is the query when
/// it passed (`query_passed`), else the login. `retries` is how many times
/// the query was retried, when that is known.
fn session_fields(check: &mut Check, query_passed: bool, retries: Option<u32>) {
    // The text report states these only for a failed query, so a passed one
    // leaves them out of both.
    if !query_passed {
        check.fields.push(Field::plain("loginCompleted", "true"));
        check
            .fields
            .push(Field::plain("lastSuccessfulOperation", "login"));
    }
    if let Some(retries) = retries {
        check
            .fields
            .push(Field::plain("retries", retries.to_string()));
    }
}

fn unix_ms_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The failed phase: the innermost failed one, i.e. the failed one that
/// started last (a TLS handshake that fails inside login fails login too).
/// A phase that was abandoned did not fail; when a time limit ended the
/// attempt (`timed_out`) and none failed, it is the innermost abandoned one,
/// the phase the time ran out in.
fn failed_stage(steps: &[Step], timed_out: bool) -> Option<Stage> {
    let innermost = |pick: fn(&Step) -> bool| {
        steps
            .iter()
            .filter(|step| pick(step))
            .max_by_key(|step| step.started)
            .map(|step| step.stage)
    };
    innermost(Step::failed).or_else(|| {
        if timed_out {
            innermost(Step::abandoned)
        } else {
            None
        }
    })
}

/// Drops the phases up to the last login a routing redirect ended (the
/// gateway's connection), so the phases are those of the connection the
/// client made where it was sent. True when there was such a redirect.
fn followed_redirect(steps: &mut Vec<Step>) -> bool {
    let Some(redirect) = last_redirect_end(steps.iter()) else {
        return false;
    };
    steps.retain(|s| s.started > redirect);
    true
}

/// Whether sqlcmd's own connection used a pipe or shared memory: what the
/// diagnostic client found on the TCP path is not its path.
fn off_the_tcp_path(transport: Option<&str>) -> bool {
    matches!(transport, Some("namedPipe" | "sharedMemory"))
}

/// Whether what the diagnostic client found on the TCP path is sqlcmd's path:
/// by the transport the driver reported or, when it reported none (it failed,
/// or its row has no transport or names another one), by the transport the
/// preliminary attempt to the same server (`preliminary`) ended on.
fn on_the_tcp_path(transport: Option<&str>, preliminary: &[&Step]) -> bool {
    match transport {
        Some(_) => !off_the_tcp_path(transport),
        None => transports(preliminary).last().is_none_or(Transport::is_tcp),
    }
}

/// Whether `step` is a login the server answered with a routing redirect.
fn is_redirected_login(step: &Step) -> bool {
    step.stage == Stage::Login && step.detail(connect_stage::REDIRECTED) == Some("true")
}

/// When the latest redirected login ended: nothing before it is on the
/// connection the attempt ended on.
fn last_redirect_end<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Option<Instant> {
    steps
        .into_iter()
        .filter(|s| is_redirected_login(s))
        .map(|s| s.ended)
        .max()
}

/// The host the latest routing redirect named, when it named a host and a
/// port: the endpoint the login ended on.
fn last_redirect_host<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Option<&'a str> {
    steps
        .into_iter()
        .filter(|s| is_redirected_login(s) && s.detail(connect_stage::PORT).is_some())
        .filter_map(|s| Some((s.ended, s.detail(connect_stage::HOST)?)))
        .max_by_key(|(ended, _)| *ended)
        .map(|(_, host)| host)
}

/// How the login's endpoint is classified: from whether the platform is
/// Windows, the target, the transport the driver reported and the steps the
/// preliminary attempt recorded; `true` when Kerberos does not apply to it
/// (see [`Diagnosis::endpoint_is_local`]).
type EndpointClassifier = fn(bool, Option<&Target>, Option<&str>, &[&Step]) -> bool;

/// The real classifier of the login's endpoint, a pure function of its
/// inputs.
fn classify_endpoint(
    windows: bool,
    target: Option<&Target>,
    reported: Option<&str>,
    preliminary: &[&Step],
) -> bool {
    let Some(target) = target else {
        return false;
    };
    // A redirect that names a host without a port is no redirect here, as
    // `redirect_hops` has it.
    if let Some(host) = last_redirect_host(preliminary.iter().copied()) {
        return windows && target::is_loopback_host(host);
    }
    let used = reported
        .filter(|transport| *transport != "other")
        .or_else(|| {
            transports(preliminary)
                .last()
                .map(|transport| transport.protocol().name())
        });
    match used {
        Some("sharedMemory") => true,
        Some("tcp") => windows && target.is_loopback(),
        Some(_) => false,
        None => {
            expected_pipe(target, windows) == Some(Protocol::SharedMemory)
                || (windows
                    && matches!(
                        target.protocol,
                        Protocol::Default | Protocol::Tcp | Protocol::Admin
                    )
                    && target.is_loopback())
        }
    }
}

/// The host and port each routing redirect named (`host:port`), in the order
/// the client followed them.
fn redirect_hops(steps: &[&Step]) -> Vec<String> {
    let mut hops: Vec<&Step> = steps
        .iter()
        .copied()
        .filter(|s| is_redirected_login(s))
        .collect();
    hops.sort_by_key(|s| s.ended);
    hops.iter()
        .filter_map(|s| {
            Some(format!(
                "{}:{}",
                s.detail(connect_stage::HOST)?,
                s.detail(connect_stage::PORT)?
            ))
        })
        .collect()
}

/// What the connect to the endpoint a redirect named came to: that of the
/// address that answered, or else of the last one tried.
fn redirect_tcp_result(tcp: &[&Step]) -> Option<TcpResult> {
    let step = tcp
        .iter()
        .find(|s| s.ok == Some(true))
        .or_else(|| tcp.last())?;
    // A connect that includes the TLS handshake (Strict on macOS) that timed
    // out or was abandoned may have been accepted: TCP's result is unknown.
    if step.ok != Some(true)
        && step.detail(connect_stage::INCLUDES_TLS) == Some("true")
        && (step.ok.is_none() || step.detail(connect_stage::TIMED_OUT) == Some("true"))
    {
        return None;
    }
    Some(match step.ok {
        Some(true) => TcpResult::Connected,
        Some(false) if step.detail(connect_stage::TIMED_OUT) != Some("true") => {
            TcpResult::from_fields(step.detail(connect_stage::IO_KIND), step.os_error())
        }
        // Timed out, or abandoned: the attempt's time limit dropped it.
        _ => TcpResult::TimedOut,
    })
}

/// Removes a failed phase that only failed because a phase inside it did (the
/// login around a failed TLS handshake), so the report shows one failure.
fn drop_enclosing_failures(steps: &mut Vec<Step>) {
    let failed: Vec<(Instant, Instant)> = steps
        .iter()
        .filter(|step| step.ok != Some(true))
        .map(|step| (step.started, step.ended))
        .collect();
    steps.retain(|step| {
        step.ok == Some(true)
            || !failed.iter().any(|(start, end)| {
                (*start, *end) != (step.started, step.ended)
                    && *start >= step.started
                    && *end <= step.ended
            })
    });
}

/// The records of sqlcmd's own driver connection, as error-chain records.
/// Their words are the driver's, as it gave them.
fn driver_records(outcome: &driver::DriverOutcome, check: CheckId) -> Vec<ErrorRecord> {
    driver_records_for_check(outcome, check)
        .iter()
        .map(|r| {
            let mut record = ErrorRecord::new("driver", check, r.message.clone());
            record.number = u32::try_from(r.native_error).ok().filter(|n| *n != 0);
            record.native_error = Some(r.native_error).filter(|n| *n != 0);
            record.state = r.state.and_then(|s| u8::try_from(s).ok());
            record.class = r.severity;
            record.sql_state = Some(r.sql_state.clone()).filter(|s| !s.is_empty());
            record.printed = Some(r.line.trim_end().to_string()).filter(|l| !l.is_empty());
            record.text = Some(LocalizedText::literal(r.message.clone()));
            record
        })
        .chain(outcome.failed_status.map(|status| {
            let text = driver_could_not_run(status);
            let mut record = ErrorRecord::new("driver", check, String::new());
            record.message = text.clone();
            record.text = Some(text);
            record
        }))
        .collect()
}

/// sqlcmd's words for a driver connection its callback could not run at
/// all, with the callback's `status`.
fn driver_could_not_run(status: i32) -> LocalizedText {
    LocalizedText::new(
        "diagnose.error.driver_connection_could_not_run",
        format!("sqlcmd's own connection could not run (status {status})"),
        vec![("status", status.to_string())],
    )
}

/// The first message of sqlcmd's own driver connection: the driver's words,
/// as they are, or sqlcmd's when its callback could not run the connection.
fn first_driver_message(outcome: &driver::DriverOutcome, check: CheckId) -> LocalizedText {
    if let Some(status) = outcome.failed_status {
        return driver_could_not_run(status);
    }
    match driver_records_for_check(outcome, check)
        .iter()
        .map(|r| &r.message)
        .find(|m| !m.is_empty())
        .cloned()
    {
        Some(message) => LocalizedText::literal(message),
        None => LocalizedText::new(
            "diagnose.error.no_driver_records",
            "sqlcmd's own connection reported no diagnostic message.",
            vec![],
        ),
    }
}

fn driver_records_for_check(
    outcome: &driver::DriverOutcome,
    check: CheckId,
) -> &[driver::DriverRecord] {
    if !outcome.connected {
        &outcome.records
    } else {
        let boundary = outcome.connect_record_count.min(outcome.records.len());
        if check == CheckId::SessionValidation {
            &outcome.records[boundary..]
        } else {
            &outcome.records[..boundary]
        }
    }
}

/// Errors from the client, as error-chain records, every server error kept.
/// `plain` is the words both reports show for the error (see
/// `Diagnosis::failure_text`): the client library's own text is not reported.
/// The operating system's and the server's errors keep their own words.
fn error_records(error: &Error, plain: &LocalizedText, check: CheckId) -> Vec<ErrorRecord> {
    let worded = |source, code: Option<&str>| {
        let mut record = ErrorRecord::new(source, check, String::new());
        record.message = plain.clone();
        record.code = code.map(str::to_string);
        vec![record]
    };
    match error {
        Error::SqlServerError { diagnostics } if !diagnostics.errors.is_empty() => diagnostics
            .errors
            .iter()
            .map(|e| {
                let mut record = ErrorRecord::new("sqlServer", check, e.message.clone());
                record.number = Some(e.number);
                record.state = Some(e.state);
                record.class = Some(e.class);
                record
            })
            .collect(),
        Error::Io(io) => {
            // `plain` holds the words: the operating system's own, or a
            // sentence for the client library's own I/O text. The code is the
            // LocalDB status's name when the text carries a status `plain`
            // maps, else the connect result of the error's kind and
            // operating-system code (`failed` for the LocalDB texts, whose
            // kinds name no connect result and which carry no
            // operating-system code); the operating system's code, when there
            // is one, is in `os_error`.
            let library_text = io.to_string();
            let code = plain::localdb_status_name(&library_text)
                .unwrap_or_else(|| TcpResult::from_io(io).name());
            let mut records = worded("os", Some(code));
            records[0].os_error = io.raw_os_error();
            records
        }
        // The Kerberos library's own error keeps its words, which the
        // library gives for people; the package's records are in plain words.
        Error::Security(security) => kerberos::security_records(security, plain, check),
        _ if is_tls_error(error) => {
            let library_text = error.to_string();
            // The platform's symbolic status is the record's code; the text
            // report names it in the reason.
            let mut records = worded("tls", plain::symbolic_status(&library_text).as_deref());
            records[0].library_text = Some(library_text);
            records
        }
        // The server closed the connection: a read that found its end.
        Error::ConnectionClosed(_) => worded("client", Some("connectionClosed")),
        // A time limit that ran out, as the session check marks its own.
        Error::TimeoutError(_) => worded("client", Some("timedOut")),
        _ => worded("client", None),
    }
}

/// Login errors whose cause is the login itself rather than the network.
const LOGIN_ERRORS: [u32; 6] = [18456, 18452, 18470, 18486, 18487, 18488];
/// The login succeeded but the database could not be opened.
const DATABASE_ERRORS: [u32; 2] = [4060, 4064];

/// A connection-attempt failure, classified.
struct Classified {
    coverage: Coverage,
    domain: Domain,
    auth: AuthOutcome,
    tls_category: Option<&'static str>,
    from_message_text: bool,
    finding: LocalizedText,
    /// The finding quotes the error's own words (the operating system's or
    /// the server's), which may hold names sqlcmd cannot recognize: it is
    /// flagged for review. A TLS failure in plain words quotes nothing.
    quotes_error: bool,
    errors: Vec<ErrorRecord>,
    /// What the evidence does not establish.
    limitations: Vec<LocalizedText>,
}

fn classify_connection_error(
    error: &Error,
    text: &LocalizedText,
    phase: Option<Stage>,
    authentication: &Authentication,
    choice: Option<IntegratedChoice>,
) -> Classified {
    let errors = error_records(error, text, CheckId::ConnectionAttempt);
    let quotes_error = text.quotes_outside_text();
    let auth_domains = authentication_domains(authentication, choice);
    let reached_login = phase == Some(Stage::Login);

    if let Error::SqlServerError { diagnostics } = error {
        let first = diagnostics.errors.first();
        let number = first.map_or(0, |e| e.number);
        let text = first.map_or_else(|| error.to_string(), |e| e.message.clone());
        let (domain, auth) = if LOGIN_ERRORS.contains(&number) {
            (domain_of(auth_domains), AuthOutcome::Failed)
        } else if DATABASE_ERRORS.contains(&number) {
            (Domain::specific("target.sqlServer"), AuthOutcome::Succeeded)
        } else {
            (
                Domain::undetermined(&[auth_domains, &["target.sqlServer"]].concat()),
                if reached_login {
                    AuthOutcome::Failed
                } else {
                    AuthOutcome::NotEvaluated
                },
            )
        };
        let identifiers = first.map(|e| (e.state, e.class));
        // 18452 with SSPI is the server's rejection, but not of one cause.
        let limitations = if uses_sspi(authentication, choice)
            && diagnostics.errors.iter().any(|e| e.number == 18452)
        {
            vec![kerberos::login_18452_limitation()]
        } else {
            Vec::new()
        };
        return Classified {
            coverage: Coverage::Diagnosed,
            domain,
            auth,
            tls_category: None,
            from_message_text: false,
            limitations,
            quotes_error,
            finding: match identifiers {
                Some((state, class)) => LocalizedText::new_with_args(
                    "diagnose.finding.server_ended_login_with_identifiers",
                    format!(
                        "The server ended the login with error {number} (state {state}, class {class}): {text}"
                    ),
                    vec![
                        LocalizedArg::text("number", number.to_string()),
                        LocalizedArg::message_with_args(
                            "identifiers",
                            "diagnose.error_id.state_class",
                            format!("state {state}, class {class}"),
                            vec![
                                LocalizedArg::text("state", state.to_string()),
                                LocalizedArg::text("class", class.to_string()),
                            ],
                        ),
                        LocalizedArg::text("text", text),
                    ],
                ),
                None => LocalizedText::new(
                    "diagnose.finding.server_ended_login",
                    format!("The server ended the login with error {number}: {text}"),
                    vec![("number", number.to_string()), ("text", text)],
                ),
            },
            errors,
        };
    }

    if let Error::Security(security) = error {
        // The failure's codes say what they establish; a generic failure
        // establishes no single cause.
        return match kerberos::SecuritySignal::of(security) {
            // The security package's code establishes that the login used SSPI
            // or GSSAPI, even when an `ActiveDirectoryIntegrated` login's
            // choice was not recorded.
            Some(signal) => {
                let codes = kerberos::SecurityCodes::of(security);
                let (coverage, domain) = signal.coverage(codes, INTEGRATED_DOMAIN);
                let code = codes
                    .establishing()
                    .or_else(|| errors.iter().find_map(|record| record.code.clone()))
                    .unwrap_or_default();
                Classified {
                    coverage,
                    domain,
                    auth: AuthOutcome::Failed,
                    tls_category: None,
                    from_message_text: false,
                    quotes_error,
                    finding: signal.finding(&code),
                    errors,
                    limitations: Vec::new(),
                }
            }
            None => Classified {
                coverage: Coverage::Inconclusive,
                domain: domain_of(auth_domains),
                auth: AuthOutcome::Failed,
                tls_category: None,
                from_message_text: false,
                quotes_error,
                finding: LocalizedText::new_with_args(
                    "diagnose.finding.integrated_auth_client_failed",
                    format!("Integrated authentication failed on the client: {text}"),
                    vec![LocalizedArg::localized_text("error", text)],
                ),
                errors,
                limitations: vec![kerberos::generic_failure_limitation()],
            },
        };
    }

    if phase == Some(Stage::Tls) || is_tls_error(error) {
        let reason = plain::TlsReason::of(error);
        let category = reason.and_then(plain::TlsReason::category);
        // The client's own certificate errors are definite evidence; a
        // category read from the error text is weaker.
        let typed = matches!(
            error,
            Error::CertificateExpired | Error::CertificateMismatch | Error::NoServerCertificate
        );
        let (coverage, domain) = match category {
            Some("reset") | None => (
                Coverage::Inconclusive,
                Domain::undetermined(&["security.tlsCertificate", "connectivity.network"]),
            ),
            Some(_) if typed => (
                Coverage::Diagnosed,
                Domain::specific("security.tlsCertificate"),
            ),
            Some(_) => (
                Coverage::Classified,
                Domain::specific("security.tlsCertificate"),
            ),
        };
        let from_message_text = category.is_some() && !typed;
        let mut errors = errors;
        // The records say so too, so the JSON report marks them.
        for record in &mut errors {
            record.from_message_text |= from_message_text;
        }
        let plain_failure = is_tls_error(error) || reason.is_some();
        return Classified {
            coverage,
            domain,
            auth: AuthOutcome::NotEvaluated,
            tls_category: category,
            from_message_text,
            // A handshake failure in plain words quotes nothing.
            quotes_error: quotes_error && !plain_failure,
            finding: if plain_failure {
                plain::tls_finding(error)
            } else {
                // The handshake ended for another reason, such as the time
                // limit: that reason, in plain words.
                LocalizedText::new_with_args(
                    "diagnose.finding.tls_handshake_failed",
                    format!("The TLS handshake failed: {text}"),
                    vec![LocalizedArg::localized_text("error", text)],
                )
            },
            errors,
            limitations: Vec::new(),
        };
    }

    let domain = match error {
        Error::TimeoutError(_) => {
            Domain::undetermined(&["connectivity.network", "target.sqlServer"])
        }
        Error::Io(_) => Domain::undetermined(&["connectivity.network"]),
        _ => Domain::undetermined(&["client.driver", "target.sqlServer"]),
    };
    Classified {
        coverage: Coverage::Inconclusive,
        domain,
        auth: if reached_login {
            AuthOutcome::Failed
        } else {
            AuthOutcome::NotEvaluated
        },
        tls_category: None,
        from_message_text: false,
        quotes_error,
        finding: match phase {
            Some(phase) => LocalizedText::new_with_args(
                "diagnose.finding.connection_attempt_failed_during_phase",
                format!(
                    "The connection attempt failed during {}: {text}",
                    phase.detail_title_english()
                ),
                vec![
                    LocalizedArg::message(
                        "phase",
                        phase.detail_title_id(),
                        phase.detail_title_english(),
                    ),
                    LocalizedArg::localized_text("error", text),
                ],
            ),
            None => LocalizedText::new_with_args(
                "diagnose.finding.connection_attempt_failed",
                format!("The connection attempt failed: {text}"),
                vec![LocalizedArg::localized_text("error", text)],
            ),
        },
        errors,
        limitations: Vec::new(),
    }
}

/// Runs `work`, which may block (on DNS, say), on its own thread and waits
/// for it at most `budget`, without blocking the runtime, so a cancel is
/// still seen. Work that never finishes leaves its thread behind rather than
/// the diagnosis.
async fn within<T: Send + 'static>(
    budget: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    tokio::time::timeout(budget, receiver).await.ok()?.ok()
}

/// Runs the connection attempt within `bound`, the outer limit set around
/// the check's time limit (`limit_s`): the client's own limits are whole
/// seconds rounded up, so they alone cannot keep the check within it. The
/// attempt's own result, or the bound that expired first.
async fn bounded<T>(
    bound: Duration,
    limit_s: u64,
    attempt: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<Result<T, Error>, BoundExpired> {
    tokio::time::timeout(bound, attempt)
        .await
        .map_err(|_| BoundExpired { bound, limit_s })
}

/// The outer bound [`bounded`] set around a connection attempt ran out.
#[derive(Clone, Copy, Debug)]
struct BoundExpired {
    bound: Duration,
    limit_s: u64,
}

impl BoundExpired {
    /// sqlcmd's own words for it, from the catalog: the bound that expired,
    /// and the time limit it was set around.
    fn text(self) -> LocalizedText {
        let seconds = self.limit_s.to_string();
        if self.bound.subsec_millis() == 0 {
            let bound = self.bound.as_secs();
            LocalizedText::new(
                "diagnose.error.attempt_bound_expired_seconds",
                format!(
                    "the connection attempt did not finish within {bound} s, the bound set \
                     around its {seconds} s time limit"
                ),
                vec![("bound", bound.to_string()), ("seconds", seconds)],
            )
        } else {
            let bound = self.bound.as_millis();
            LocalizedText::new(
                "diagnose.error.attempt_bound_expired_ms",
                format!(
                    "the connection attempt did not finish within {bound} ms, the bound set \
                     around its {seconds} s time limit"
                ),
                vec![("bound", bound.to_string()), ("seconds", seconds)],
            )
        }
    }
}

/// The client error for a time limit sqlcmd itself found ran out, worded
/// `text`: the error the attempt is classified on. Reports word it with
/// `text` itself (see `Diagnosis::failure_text`), not with this error's
/// English.
fn own_timeout(text: &LocalizedText) -> Error {
    Error::TimeoutError(mssql_tds::error::TimeoutErrorType::String(
        text.render("en-US"),
    ))
}

/// The transport SQL Server Browser's answer pointed to, which the attempt
/// did not reach.
enum Unreached<'a> {
    /// The TCP port the answer gave.
    Tcp(&'a str),
    /// The pipe the answer gave, which the client opens next.
    Pipe(String),
}

/// The host and port the client makes its SPN from, for the transport
/// `group` opened, as `mssql-tds` does: the TCP host and port, a named
/// pipe's server, and this machine for shared memory, the pipes with port
/// 1433.
fn spn_endpoint(target: &Target, group: &Transport) -> Option<(String, u16)> {
    match group.pipe {
        None => {
            let port = group
                .tcp
                .iter()
                .find(|s| s.ok == Some(true))
                .and_then(|s| s.detail(connect_stage::PORT)?.parse().ok())?;
            let host = group
                .dns
                .and_then(|d| d.detail(connect_stage::HOST))
                .map_or_else(|| target.resolvable_host().into_owned(), str::to_string);
            Some((host, port))
        }
        Some(_) if group.protocol() == Protocol::SharedMemory => {
            Some(("localhost".to_string(), 1433))
        }
        Some(pipe) => {
            let pipe_name = pipe.detail(connect_stage::PIPE_PATH)?.to_string();
            Some((
                TransportContext::NamedPipe { pipe_name }.get_server_name(),
                1433,
            ))
        }
    }
}

/// An SPN in the form the platform's security package takes: GSSAPI's
/// host-based `service@host` off Windows, as the client converts the SPNs
/// it makes.
fn platform_spn(spn: &str) -> String {
    if cfg!(unix)
        && let Some((service, rest)) = spn.split_once('/')
    {
        let host = rest.rfind(':').map_or(rest, |at| &rest[..at]);
        return format!("{service}@{host}");
    }
    spn.to_string()
}

/// Shows on the check of sqlcmd's own driver connection the SPN the
/// diagnostic client requested in the login it made for evidence, as the
/// diagnostic client's: the driver forms its own, which it does not report.
fn diagnostic_client_spn(check: &mut Check, spn: &str) {
    match check.fields.iter_mut().find(|f| f.key == "spn") {
        Some(field) => spn.clone_into(&mut field.value),
        None => check
            .fields
            .push(Field::identifier("spn", spn, Category::Spn)),
    }
    match check.fields.iter_mut().find(|f| f.key == "spnSource") {
        Some(field) => SPN_DIAGNOSTIC_CLIENT.clone_into(&mut field.value),
        None => check
            .fields
            .push(Field::plain("spnSource", SPN_DIAGNOSTIC_CLIENT)),
    }
}

/// The pipe the client opens first for `target` before it has resolved
/// anything: shared memory to this computer without a prefix (on Windows),
/// or the target's own pipe transport.
fn expected_pipe(target: &Target, windows: bool) -> Option<Protocol> {
    match target.protocol {
        Protocol::Default if windows && target.is_local() && target.port.is_none() => {
            Some(Protocol::SharedMemory)
        }
        Protocol::NamedPipe | Protocol::SharedMemory | Protocol::LocalDb => Some(target.protocol),
        _ => None,
    }
}

/// A SQL Server Browser request this computer would not let out, from the
/// lookup's result code and operating-system error: no UDP socket opened,
/// or every send was refused for a local reason (permission, no resources,
/// no local address).
fn ssrp_local_failure(code: &str, os_error: Option<i32>) -> bool {
    match code {
        "socketFailed" => true,
        "sendFailed" => os_error.is_some_and(local_facility_error),
        _ => false,
    }
}

/// What the SQL Server Browser lookup ran into, from its result code and
/// the underlying error's text (`detail`), as evidence only: the client's
/// own message also says what to do about it, and names the server.
fn ssrp_problem_text(code: &str, detail: Option<&str>) -> LocalizedText {
    // The underlying error's text is the operating system's, without Rust's
    // wrappers.
    let detail = detail.map(plain::os_text);
    let detail = detail.as_deref();
    // A message with the underlying error's text, or without it.
    let detailed = |with: &'static str, english: &str, plain: &'static str| match detail {
        Some(detail) => LocalizedText::new(
            with,
            format!("{english}: {detail}"),
            vec![("error", detail.to_string())],
        ),
        None => LocalizedText::new(plain, english, vec![]),
    };
    match code {
        "nameResolutionFailed" => detailed(
            "diagnose.error.ssrp_resolve_failed",
            "the server name did not resolve",
            "diagnose.error.ssrp_resolve_failed_plain",
        ),
        "noAddresses" => LocalizedText::new(
            "diagnose.error.ssrp_no_addresses",
            "the server name resolved to no address",
            vec![],
        ),
        "socketFailed" => LocalizedText::new(
            "diagnose.error.ssrp_socket",
            "no UDP socket could be opened",
            vec![],
        ),
        "sendFailed" => LocalizedText::new(
            "diagnose.error.ssrp_send",
            "no UDP request could be sent",
            vec![],
        ),
        "receiveFailed" => detailed(
            "diagnose.error.ssrp_receive",
            "receiving the answer failed",
            "diagnose.error.ssrp_receive_plain",
        ),
        // No address: it may be one the report does not list, and so not redact.
        "noAnswer" => LocalizedText::new("diagnose.error.ssrp_no_answer", "no answer", vec![]),
        "timedOut" => LocalizedText::new(
            "diagnose.error.ssrp_no_answer_in_time",
            "no answer in the time limit",
            vec![],
        ),
        "invalidResponse" => detailed(
            "diagnose.error.ssrp_invalid_response",
            "the answer could not be parsed",
            "diagnose.error.ssrp_invalid_response_plain",
        ),
        "noTcpPort" => LocalizedText::new(
            "diagnose.error.ssrp_no_endpoint",
            "it answered but listed no endpoint the client can use",
            vec![],
        ),
        "instanceNameTooLong" => LocalizedText::new(
            "diagnose.error.ssrp_instance_name_too_long",
            "the instance name is longer than a SQL Server Browser request carries (32 bytes in \
             the system code page); no request was sent",
            vec![],
        ),
        _ => detailed(
            "diagnose.error.ssrp_failed",
            "the lookup failed",
            "diagnose.error.ssrp_failed_plain",
        ),
    }
}
fn is_tls_error(error: &Error) -> bool {
    matches!(
        error,
        Error::TlsError(_)
            | Error::TlsHandshakeError { .. }
            | Error::CertificateNotFound { .. }
            | Error::InvalidCertificateFormat { .. }
            | Error::CertificateExpired
            | Error::CertificateMismatch
            | Error::NoServerCertificate
    ) || error
        .to_string()
        .to_ascii_lowercase()
        .contains("tls handshake")
}

/// The kind of TLS failure a text names by Schannel's and OpenSSL's wording
/// (and Security.framework's validity names): `expired`, `trustChain`,
/// `hostnameMismatch`, `protocol`, `cipher`, or `reset` for a handshake the
/// peer ended. Only [`plain::TlsReason::of_text`] reads it; the JSON's
/// `tlsFailure` is the category of the reason.
fn tls_category_by_needles(text: &str) -> Option<&'static str> {
    let text = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&[
        "sec_e_cert_expired",
        "certificate has expired",
        "cert_e_expired",
        // Not yet valid is outside the validity period too. OpenSSL words it
        // after "certificate verify failed", which the trust-chain check
        // below would take, so it is looked for first; Security.framework
        // names both by their status.
        "not yet valid",
        "not valid yet",
        "cssmerr_tp_cert_expired",
        "cssmerr_tp_cert_not_valid_yet",
    ]) {
        Some("expired")
    } else if has(&[
        "sec_e_wrong_principal",
        "cert_e_cn_no_match",
        "hostname mismatch",
        "host name mismatch",
        // OpenSSL, connecting by IP to a certificate without that IP SAN; it
        // comes with "certificate verify failed", so it is checked first.
        "ip address mismatch",
    ]) {
        Some("hostnameMismatch")
    } else if has(&[
        "sec_e_untrusted_root",
        "cert_e_untrustedroot",
        "unable to get local issuer",
        "self-signed certificate",
        "self signed certificate",
        "certificate verify failed",
        "not trusted",
    ]) {
        Some("trustChain")
    } else if has(&[
        "sec_e_unsupported_function",
        "unsupported protocol",
        "wrong version number",
        "no protocols available",
    ]) {
        Some("protocol")
    } else if has(&["sec_e_algorithm_mismatch", "no shared cipher"]) {
        Some("cipher")
    } else if has(&[
        "peer closed",
        "connection reset",
        "forcibly closed",
        "unexpected eof",
    ]) {
        Some("reset")
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mssql_tds::error::{SqlErrorInfo, SqlServerDiagnostics};

    #[test]
    fn application_intent_names_match_the_report_contract() {
        assert_eq!(ApplicationIntent::ReadWrite.name(), "readWrite");
        assert_eq!(ApplicationIntent::ReadOnly.name(), "readOnly");
    }

    /// [`classify_connection_error`] for an error worded as it is: the
    /// client's, OS's or server's own.
    fn classify(
        error: &Error,
        phase: Option<Stage>,
        authentication: &Authentication,
    ) -> Classified {
        classify_connection_error(
            error,
            &plain::error_text(error),
            phase,
            authentication,
            None,
        )
    }

    /// The endpoint classifier of tests, whose mock servers are on the
    /// loopback: every endpoint is a remote one, where Kerberos applies,
    /// unless a routing redirect names another.
    fn remote_unless_redirected(
        windows: bool,
        target: Option<&Target>,
        reported: Option<&str>,
        steps: &[&Step],
    ) -> bool {
        last_redirect_host(steps.iter().copied()).is_some()
            && classify_endpoint(windows, target, reported, steps)
    }

    pub(crate) fn request(server: &str, depth: Depth) -> Request {
        Request {
            server: server.to_string(),
            database: None,
            authentication: Authentication::SqlPassword {
                user: "sa".to_string(),
                password: "secret-password".to_string(),
            },
            encrypt: Encrypt::Mandatory,
            trust_server_certificate: true,
            host_name_in_certificate: None,
            login_timeout_seconds: 3,
            depth,
            depth_selected: depth != Depth::SessionValidation,
            local_detail: false,
            invalid: None,
            sources: SettingSources::default(),
            dsn: None,
            driver: None,
            application_intent: ApplicationIntent::ReadWrite,
            multi_subnet_failover: false,
            packet_size: None,
            dedicated_admin: false,
            workstation_name: None,
            server_spn: None,
            attach_db_file: None,
            server_certificate: None,
            failover_partner: None,
            ip_address_preference: IpAddressPreference::Default,
            transparent_network_ip_resolution: None,
            client_certificate_set: false,
        }
    }

    fn step(stage: Stage, ok: bool, start_ms: u64, end_ms: u64, base: Instant) -> Step {
        Step {
            stage,
            ok: Some(ok),
            duration_ms: end_ms - start_ms,
            details: Vec::new(),
            started: base + Duration::from_millis(start_ms),
            ended: base + Duration::from_millis(end_ms),
        }
    }

    fn server_error(number: u32, message: &str) -> Error {
        let mut diagnostics = SqlServerDiagnostics::default();
        diagnostics.errors.push(SqlErrorInfo {
            message: message.to_string(),
            state: 1,
            class: 14,
            number,
            server_name: None,
            proc_name: None,
            line_number: None,
            ..Default::default()
        });
        Error::SqlServerError { diagnostics }
    }

    /// The target type follows `SERVERPROPERTY('EngineEdition')` as documented;
    /// Fabric is not reported as SQL Server, and an unknown edition is not guessed.
    #[test]
    fn the_engine_edition_names_the_target() {
        let target = |edition: i32| {
            ServerInfo {
                name: None,
                version: None,
                database: String::new(),
                encrypted: Some(true),
                engine_edition: Some(edition),
            }
            .target_type()
        };
        for (edition, expected) in [
            (1, "sqlServer"),
            (2, "sqlServer"),
            (3, "sqlServer"),
            (4, "sqlServer"),
            (5, "azureSqlDatabase"),
            (6, "azureSynapseAnalytics"),
            (8, "azureSqlManagedInstance"),
            (9, "azureSqlEdge"),
            (11, "azureSynapseServerlessOrFabric"),
            (12, "fabricSqlDatabase"),
            (7, "unknown"),
            (13, "unknown"),
        ] {
            assert_eq!(target(edition), Some(expected), "edition {edition}");
        }
    }

    /// A login the gateway redirected is not a failure: the phases reported
    /// are those of the connection the client made where it was sent.
    #[test]
    fn a_redirected_login_reports_the_connection_after_it() {
        let base = Instant::now();
        let mut redirected_login = step(Stage::Login, false, 2, 10, base);
        redirected_login
            .details
            .push(("redirected", "true".to_string()));
        let mut steps = vec![
            step(Stage::Prelogin, true, 0, 1, base),
            step(Stage::Tls, true, 1, 2, base),
            redirected_login,
            step(Stage::Prelogin, true, 11, 12, base),
            step(Stage::Tls, true, 12, 14, base),
            step(Stage::Login, true, 14, 30, base),
        ];
        assert!(followed_redirect(&mut steps));
        assert_eq!(steps.len(), 3);
        assert!(steps.iter().all(|s| s.ok == Some(true)), "{steps:#?}");
        assert_eq!(failed_stage(&steps, false), None);

        let mut direct = vec![
            step(Stage::Prelogin, true, 0, 1, base),
            step(Stage::Login, false, 1, 5, base),
        ];
        assert!(!followed_redirect(&mut direct));
        assert_eq!(failed_stage(&direct, false), Some(Stage::Login));
    }

    fn sql_login() -> Authentication {
        Authentication::SqlPassword {
            user: "sa".to_string(),
            password: "x".to_string(),
        }
    }

    #[test]
    fn a_rejected_login_is_diagnosed_as_sql_authentication() {
        let c = classify(
            &server_error(18456, "Login failed for user 'sa'."),
            Some(Stage::Login),
            &sql_login(),
        );
        assert_eq!(c.coverage, Coverage::Diagnosed);
        assert_eq!(c.domain, Domain::specific("security.authentication.sql"));
        assert_eq!(c.auth, AuthOutcome::Failed);
        assert_eq!(c.errors[0].number, Some(18456));
        assert_eq!(c.errors[0].class, Some(14));
        assert!(
            c.finding.contains("error 18456 (state 1, class 14)"),
            "{}",
            c.finding
        );
        let qps_finding = c.finding.render("qps-ploc");
        assert!(!qps_finding.contains("state"), "{qps_finding}");
        assert!(!qps_finding.contains("class"), "{qps_finding}");
        assert!(qps_finding.contains("[!!!"), "{qps_finding}");
        // Integrated is SSPI on Windows and Kerberos (GSSAPI) elsewhere.
        let integrated = classify(
            &server_error(18456, "x"),
            Some(Stage::Login),
            &Authentication::Integrated,
        );
        let expected = if cfg!(windows) {
            "security.authentication.windows"
        } else {
            "security.authentication.kerberos"
        };
        assert_eq!(integrated.domain, Domain::specific(expected));
    }

    #[test]
    fn an_unopenable_database_is_a_target_issue_after_a_good_login() {
        let c = classify(
            &server_error(4060, "Cannot open database"),
            Some(Stage::Login),
            &sql_login(),
        );
        assert_eq!(c.domain, Domain::specific("target.sqlServer"));
        assert_eq!(c.auth, AuthOutcome::Succeeded);
    }

    /// The path of a certificate file and the host a handshake names are the
    /// user's input, not evidence: a path or host that holds a status or a
    /// phrase the classifier looks for changes neither the JSON `tlsFailure`,
    /// the `code`, nor the words of the reports.
    #[test]
    fn a_certificate_path_or_host_name_never_picks_the_tls_category() {
        for needle in [
            "self-signed certificate",
            "not trusted",
            "certificate verify failed",
            "certificate has expired",
            "SEC_E_UNTRUSTED_ROOT",
        ] {
            let path = std::path::PathBuf::from(format!("/certs/{needle}.pem"));
            for error in [
                Error::CertificateNotFound { path: path.clone() },
                Error::InvalidCertificateFormat { path: path.clone() },
            ] {
                let classified = classify(&error, Some(Stage::Tls), &sql_login());
                assert_eq!(classified.tls_category, None, "{error}");
                assert!(!classified.from_message_text, "{error}");
                assert!(
                    classified.errors.iter().all(|e| !e.from_message_text),
                    "{error}"
                );
                let json = report::json(&report_of_failure(error)).unwrap();
                assert!(!json.contains("tlsFailure"), "{json}");
                assert!(!json.contains("trustChain"), "{json}");
            }
        }

        // A host that holds a needle: the reason and the status are those of
        // the text after the host.
        for (host, text, category, code) in [
            (
                "SEC_E_UNTRUSTED_ROOT",
                "peer closed connection",
                Some("reset"),
                None,
            ),
            (
                "sec_e_cert_expired",
                "SEC_E_WRONG_PRINCIPAL",
                Some("hostnameMismatch"),
                Some("SEC_E_WRONG_PRINCIPAL"),
            ),
            ("not trusted", "something odd", None, None),
            ("error code -9807", "something odd", None, None),
            ("self-signed certificate", "something odd", None, None),
            (
                "certificate has expired",
                "The validity period in the certificate exceeds the maximum allowed.",
                Some("trustChain"),
                Some("errSecCertificateValidityPeriodTooLong"),
            ),
        ] {
            let on = |host: &str| Error::TlsHandshakeError {
                source: text.into(),
                expected_host: host.to_string(),
            };
            let error = on(host);
            let classified = classify(&error, Some(Stage::Tls), &sql_login());
            assert_eq!(classified.tls_category, category, "{host}: {text}");
            let record = classified
                .errors
                .iter()
                .find(|e| e.source == "tls")
                .unwrap();
            assert_eq!(record.code.as_deref(), code, "{host}: {text}");
            // The words are those of an ordinary host.
            let plain_host = on("db01");
            assert_eq!(
                classified.finding.render("en-US"),
                classify(&plain_host, Some(Stage::Tls), &sql_login())
                    .finding
                    .render("en-US"),
                "{host}: {text}"
            );
            assert_eq!(
                plain::phase_words(Stage::Tls, &error.to_string()).render("en-US"),
                plain::phase_words(Stage::Tls, &plain_host.to_string()).render("en-US"),
                "{host}: {text}"
            );
        }
    }

    #[test]
    fn tls_failures_are_classified_from_types_then_text() {
        // The client's typed certificate errors are diagnosed; a category
        // read from the text is only classified.
        for (error, category) in [
            (Error::CertificateExpired, "expired"),
            (Error::CertificateMismatch, "trustChain"),
            (Error::NoServerCertificate, "trustChain"),
        ] {
            let c = classify(&error, Some(Stage::Tls), &sql_login());
            assert_eq!(
                (c.coverage, c.tls_category),
                (Coverage::Diagnosed, Some(category))
            );
            assert_eq!(c.domain, Domain::specific("security.tlsCertificate"));
        }
        let typed = classify(&Error::CertificateExpired, Some(Stage::Tls), &sql_login());
        assert_eq!(typed.coverage, Coverage::Diagnosed);
        assert_eq!(typed.tls_category, Some("expired"));
        assert!(!typed.from_message_text);
        assert!(typed.errors.iter().all(|e| !e.from_message_text));

        let untrusted = classify(
            &Error::ImplementationError(
                "Schannel TLS handshake failed: SEC_E_UNTRUSTED_ROOT (status=0x80090325)"
                    .to_string(),
            ),
            Some(Stage::Tls),
            &sql_login(),
        );
        assert_eq!(untrusted.tls_category, Some("trustChain"));
        assert_eq!(untrusted.coverage, Coverage::Classified);
        assert_eq!(
            untrusted.domain,
            Domain::specific("security.tlsCertificate")
        );
        let qps = untrusted.finding.render("qps-ploc");
        assert!(qps.contains("[!!!"), "{qps}");
        assert_eq!(
            untrusted.finding.render("en-US"),
            "The TLS handshake failed: the server's certificate chain was issued by an \
             authority that is not trusted (SEC_E_UNTRUSTED_ROOT)."
        );
        assert!(untrusted.from_message_text);
        assert!(untrusted.errors.iter().all(|e| e.from_message_text));
        assert_eq!(untrusted.auth, AuthOutcome::NotEvaluated);

        // OpenSSL by IP: the IP is not in the certificate, which is otherwise
        // trusted. It comes with "certificate verify failed", but it is the
        // name, not the trust chain.
        let ip = classify(
            &Error::ImplementationError(
                "error:0A000086:SSL routines:tls_post_process_server_certificate:certificate \
                 verify failed:../ssl/statem/statem_clnt.c:1890: (IP address mismatch)"
                    .to_string(),
            ),
            Some(Stage::Tls),
            &sql_login(),
        );
        assert_eq!(ip.tls_category, Some("hostnameMismatch"));
        assert_eq!(ip.coverage, Coverage::Classified);

        // OpenSSL words a certificate that is not yet valid after "certificate
        // verify failed": a validity failure, not an untrusted chain, which
        // an unrelated verify failure still is.
        for (text, category) in [
            (
                "error:0A000086:SSL routines::certificate verify failed:../ssl/statem/statem_clnt.c:1890: (certificate is not yet valid)",
                "expired",
            ),
            (
                "error:0A000086:SSL routines::certificate verify failed:../ssl/statem/statem_clnt.c:1890: (certificate has expired)",
                "expired",
            ),
            (
                "error:0A000086:SSL routines::certificate verify failed:../ssl/statem/statem_clnt.c:1890: (unable to get local issuer certificate)",
                "trustChain",
            ),
        ] {
            let classified = classify(
                &Error::ImplementationError(text.to_string()),
                Some(Stage::Tls),
                &sql_login(),
            );
            assert_eq!(classified.tls_category, Some(category), "{text}");
        }

        // macOS: Security.framework's message for the status (the comment
        // after the constant in SecBase.h) or `error code <N>`, as
        // security-framework displays it. A status is a category and a
        // symbolic name; the finding says it in words, with the name only.
        for (message, category, name) in [
            (
                "invalid certificate chain",
                "trustChain",
                "errSSLXCertChainInvalid",
            ),
            (
                "Invalid certificate chain",
                "trustChain",
                "errSSLXCertChainInvalid",
            ),
            (
                "valid cert chain, untrusted root",
                "trustChain",
                "errSSLUnknownRootCert",
            ),
            (
                "cert chain not verified by root",
                "trustChain",
                "errSSLNoRootCert",
            ),
            (
                "The certificate was not trusted.",
                "trustChain",
                "errSecNotTrusted",
            ),
            ("chain had an expired cert", "expired", "errSSLCertExpired"),
            (
                "An expired certificate was detected.",
                "expired",
                "errSecCertificateExpired",
            ),
            (
                "chain had a cert not yet valid",
                "expired",
                "errSSLCertNotYetValid",
            ),
            (
                "The certificate is not yet valid.",
                "expired",
                "errSecCertificateNotValidYet",
            ),
            (
                "peer host name mismatch",
                "hostnameMismatch",
                "errSSLHostNameMismatch",
            ),
            (
                "A host name mismatch has occurred.",
                "hostnameMismatch",
                "errSecHostNameMismatch",
            ),
            ("error code -9807", "trustChain", "errSSLXCertChainInvalid"),
            ("error code -9815", "expired", "errSSLCertNotYetValid"),
            (
                "TLS handshake failed for '127.0.0.1': The validity period in the certificate exceeds the maximum allowed.",
                "trustChain",
                "errSecCertificateValidityPeriodTooLong",
            ),
            (
                "error code -67901",
                "trustChain",
                "errSecCertificateValidityPeriodTooLong",
            ),
        ] {
            let error = Error::TlsHandshakeError {
                source: message.into(),
                expected_host: "127.0.0.1".to_string(),
            };
            let classified = classify(&error, Some(Stage::Tls), &sql_login());
            assert_eq!(classified.tls_category, Some(category), "{message}");
            assert_eq!(classified.coverage, Coverage::Classified, "{message}");
            let finding = classified.finding.render("en-US");
            assert!(
                finding.contains(&format!("({name})")),
                "{message}: {finding}"
            );
            assert!(
                !finding.contains("-9")
                    && !finding.contains("-67")
                    && plain::leaks(&finding).is_empty(),
                "{message}: {finding}"
            );
            let record = classified
                .errors
                .iter()
                .find(|e| e.source == "tls")
                .unwrap();
            assert_eq!(record.code.as_deref(), Some(name), "{message}");
        }
        // A bare number that is not the status's is not read as one.
        for message in [
            "error code -98071",
            "error code -9806",
            "no certificate chain",
        ] {
            let error = Error::TlsHandshakeError {
                source: message.into(),
                expected_host: "127.0.0.1".to_string(),
            };
            let classified = classify(&error, Some(Stage::Tls), &sql_login());
            assert_eq!(classified.tls_category, None, "{message}");
        }

        let reset = classify(
            &Error::ImplementationError(
                "Schannel TLS handshake failed: peer closed connection during TLS handshake"
                    .to_string(),
            ),
            Some(Stage::Tls),
            &sql_login(),
        );
        assert_eq!(
            reset.coverage,
            Coverage::Inconclusive,
            "a reset is not specific"
        );
        assert_eq!(reset.domain.primary, "undetermined");

        let unknown = classify(
            &Error::ImplementationError("opaque TLS failure".to_string()),
            Some(Stage::Tls),
            &sql_login(),
        );
        let qps_without_category = unknown.finding.render("qps-ploc");
        assert!(
            !qps_without_category.contains("()"),
            "{qps_without_category}"
        );
        assert!(
            qps_without_category.contains("[!!!"),
            "{qps_without_category}"
        );
    }

    #[test]
    fn a_generic_timeout_selects_no_specific_domain() {
        let c = classify(
            &Error::TimeoutError(mssql_tds::error::TimeoutErrorType::String("x".to_string())),
            Some(Stage::Prelogin),
            &sql_login(),
        );
        assert_eq!(c.coverage, Coverage::Inconclusive);
        assert_eq!(c.domain.primary, "undetermined");
    }

    #[test]
    fn tcp_results_follow_the_operating_system_codes() {
        use std::io::{Error as IoError, ErrorKind};
        assert_eq!(
            TcpResult::from_io(&IoError::from(ErrorKind::ConnectionRefused)),
            TcpResult::Refused
        );
        let (refused, timed_out, host, network, other_platform) = if cfg!(windows) {
            (10061, 10060, 10065, 10051, 111)
        } else if cfg!(target_os = "macos") {
            (61, 60, 65, 51, 111)
        } else {
            // On Linux 61 is ENODATA, not a refusal.
            (111, 110, 113, 101, 61)
        };
        for (code, expected) in [
            (refused, TcpResult::Refused),
            (timed_out, TcpResult::TimedOut),
            (host, TcpResult::HostUnreachable),
            (network, TcpResult::NetworkUnreachable),
            (other_platform, TcpResult::Failed),
        ] {
            assert_eq!(
                TcpResult::from_io(&IoError::from_raw_os_error(code)),
                expected,
                "{code}"
            );
            assert_eq!(tcp_result_from_code(code), expected, "{code}");
        }
        assert_eq!(TcpResult::from_io(&IoError::other("x")), TcpResult::Failed);
    }
    #[test]
    fn dns_results_prefer_codes_and_fall_back_to_text() {
        assert_eq!(
            dns_result(&std::io::Error::from_raw_os_error(11001)),
            ("notFound", false)
        );
        assert_eq!(
            dns_result(&std::io::Error::from_raw_os_error(11002)),
            ("temporaryFailure", false)
        );
        assert_eq!(
            dns_result(&std::io::Error::other(
                "failed to lookup address information: Name or service not known"
            )),
            ("notFound", true)
        );
        assert_eq!(
            dns_result(&std::io::Error::other("strange")),
            ("failed", true)
        );
    }

    #[test]
    fn a_failed_handshake_inside_the_login_is_reported_once() {
        let base = Instant::now();
        let mut steps = vec![
            step(Stage::Prelogin, true, 0, 1, base),
            step(Stage::Tls, false, 2, 9, base),
            step(Stage::Login, false, 1, 9, base),
        ];
        assert_eq!(failed_stage(&steps, false), Some(Stage::Tls));
        drop_enclosing_failures(&mut steps);
        let stages: Vec<Stage> = steps.iter().map(|s| s.stage).collect();
        assert_eq!(stages, [Stage::Prelogin, Stage::Tls]);
    }

    /// The report, not just the helper, drops the login that failed only
    /// because the TLS handshake inside it did: the attempt shows pre-login
    /// and TLS, with TLS the one failed phase, in JSON and text.
    #[test]
    fn the_report_shows_a_failed_handshake_inside_the_login_once() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Login, Some(false), 3, 10, &[])
            .add(Stage::Tls, Some(false), 4, 9, &[]);
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::ProtocolError("TLS handshake failed".to_string())),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        let phases: Vec<Stage> = attempt.subphases.iter().map(|s| s.stage).collect();
        assert_eq!(phases, [Stage::Prelogin, Stage::Tls], "{attempt:#?}");

        let value: serde_json::Value =
            serde_json::from_str(&report::json(&report).unwrap()).unwrap();
        let check = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "connectionAttempt")
            .unwrap();
        let listed: Vec<(&str, &str)> = check["phases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["phase"].as_str().unwrap(), p["status"].as_str().unwrap()))
            .collect();
        assert_eq!(
            listed,
            [("prelogin", "passed"), ("tls", "failed")],
            "{check:#}"
        );

        let text = report::text(&report);
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with("Connection attempt"))
            .unwrap();
        assert_eq!(line.matches("FAILED").count(), 1, "{text}");
        assert!(!line.contains(", login"), "{text}");
    }

    #[test]
    fn the_outcome_follows_the_specification_precedence() {
        use Coverage::*;
        let checks = |list: &[(CheckId, Coverage)]| -> Vec<Check> {
            list.iter().map(|(id, c)| Check::new(*id, *c)).collect()
        };
        assert_eq!(
            aggregate(&checks(&[
                (CheckId::ConnectionInput, Passed),
                (CheckId::InstanceResolution, NotApplicable)
            ])),
            DiagnosticOutcome::Passed
        );
        assert_eq!(
            aggregate(&checks(&[
                (CheckId::TcpConnect, Diagnosed),
                (CheckId::ConnectionAttempt, Skipped)
            ])),
            DiagnosticOutcome::IssueDetected
        );
        assert_eq!(
            aggregate(&checks(&[
                (CheckId::InstanceResolution, Inconclusive),
                (CheckId::TcpConnect, Skipped)
            ])),
            DiagnosticOutcome::Inconclusive
        );
        assert_eq!(
            aggregate(&checks(&[(CheckId::ConnectionAttempt, Inconclusive)])),
            DiagnosticOutcome::IssueDetected,
            "a known failed operation stays issueDetected"
        );
        assert_eq!(
            aggregate(&checks(&[(CheckId::TcpConnect, Skipped)])),
            DiagnosticOutcome::NotEvaluated
        );
    }

    #[test]
    fn exit_codes_follow_the_category_precedence() {
        let mut report = run(request("db,abc", Depth::SessionValidation));
        assert_eq!(report.exit_category(), ExitCategory::IssueDetected);
        assert_eq!(report.exit_code(), 1);
        report.execution_status = ExecutionStatus::Partial;
        assert_eq!(report.exit_code(), 3, "partial outranks issueDetected");
        report.execution_status = ExecutionStatus::InvalidInvocation;
        assert_eq!(report.exit_code(), 6);
    }

    #[test]
    fn an_invalid_request_runs_nothing() {
        let mut invalid = request("db01", Depth::SessionValidation);
        invalid.invalid = Some("-Q cannot be used".to_string());
        let report = run(invalid);
        assert_eq!(report.execution_status, ExecutionStatus::InvalidInvocation);
        assert_eq!(report.outcome, DiagnosticOutcome::NotEvaluated);
        assert!(report.checks.is_empty());
        assert_eq!(report.exit_code(), 6);
        assert_eq!(report.errors[0].code.as_deref(), Some("invalidInvocation"));
    }

    #[test]
    fn connection_input_depth_makes_no_external_call() {
        let report = run(request(
            "tcp:no-such-host.invalid,1433",
            Depth::ConnectionInput,
        ));
        let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(ids, [CheckId::ConnectionInput]);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);
        assert_eq!(
            report.deepest_phase_evaluated(),
            Some(Depth::ConnectionInput)
        );
    }

    #[test]
    fn connection_input_labels_the_database() {
        let mut with_database = request("tcp:db01,1433", Depth::ConnectionInput);
        with_database.database = Some("sales".to_string());
        let mut report = run(with_database);
        // The measured duration, set to 0 so the rendered time is always `<1 ms`.
        report.checks[0].duration_ms = Some(0);
        let text = report::text(&report);
        assert!(
            text.contains("  Connection input      PASSED           <1 ms  tcp, host db01, port 1433, database database-1\n"),
            "{text}"
        );
        assert!(!text.contains("sales"), "{text}");

        let report = run(request("tcp:db01,1433", Depth::ConnectionInput));
        assert!(report.checks[0].field("database").is_none());
    }

    #[test]
    fn connection_input_reports_setting_sources() {
        let mut with_sources = request("tcp:db01,1433", Depth::ConnectionInput);
        with_sources.database = Some("sales".to_string());
        with_sources.sources = SettingSources {
            server: Some(SettingOrigin::command_line("-S")),
            database: Some(SettingOrigin::default_source()),
            user: Some(SettingOrigin::environment("SQLCMDUSER")),
            authentication: Some(SettingOrigin::environment("SQLCMDUSER")),
            encrypt: Some(SettingOrigin::default_source()),
            trust_server_certificate: Some(SettingOrigin::command_line("-C")),
            host_name_in_certificate: None,
            login_timeout: Some(SettingOrigin::command_line("-l")),
            ..SettingSources::default()
        };

        let report = run(with_sources);
        let text = report::text(&report);
        let sources = "server from -S, login from SQLCMDUSER, authentication from SQLCMDUSER, database default, encrypt default, certificate trust from -C, time limit from -l\n";
        let row = text
            .lines()
            .position(|line| line.starts_with("  Connection input"))
            .unwrap();
        assert_eq!(
            text.lines().nth(row + 1).map(str::trim_start),
            Some(sources.trim_end()),
            "{text}"
        );
        assert!(!text.contains("Settings:"), "{text}");
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value["target"].get("sources").is_none(), "{json}");
        let input_sources = &value["checks"][0]["sources"];
        assert_eq!(value["checks"][0]["check"], "connectionInput");
        assert_eq!(
            input_sources["server"],
            serde_json::json!({ "source": "commandLine", "name": "-S" })
        );
        assert_eq!(
            input_sources["database"],
            serde_json::json!({ "source": "default" })
        );
        assert_eq!(
            input_sources["user"],
            serde_json::json!({ "source": "environment", "name": "SQLCMDUSER" })
        );
        assert!(
            value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .skip(1)
                .all(|check| check.get("sources").is_none()),
            "{json}"
        );

        // The sources line starts under the Details column in any language,
        // whose labels set the column widths.
        for locale in ["en-US", "qps-ploc"] {
            let text = report::text_in(&report, locale);
            let lines: Vec<&str> = text.lines().collect();
            let row = lines
                .iter()
                .position(|line| line.starts_with("  ") && !line.starts_with("   "))
                .unwrap();
            let header = lines[row];
            let details = crate::i18n::tr_for_locale(locale, "diagnose.table.details", &[]);
            let column = unicode_width::UnicodeWidthStr::width(header)
                - unicode_width::UnicodeWidthStr::width(details.as_str());
            let sources_line = lines[row + 2];
            assert_eq!(
                sources_line.len() - sources_line.trim_start().len(),
                column,
                "{locale}: {text}"
            );
        }
    }

    #[test]
    fn a_dsn_and_the_settings_it_supplied_are_reported() {
        let mut from_dsn = request("tcp:db01,1433", Depth::ConnectionInput);
        from_dsn.database = Some("sales".to_string());
        from_dsn.authentication = Authentication::Integrated;
        from_dsn.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        from_dsn.sources = SettingSources {
            server: Some(SettingOrigin::dsn("SalesDsn")),
            database: Some(SettingOrigin::dsn("SalesDsn")),
            authentication: Some(SettingOrigin::dsn("SalesDsn")),
            encrypt: Some(SettingOrigin::default_source()),
            login_timeout: Some(SettingOrigin::command_line("-l")),
            ..SettingSources::default()
        };

        let report = run(from_dsn);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        assert_eq!(report.checks[0].field("dsn"), Some("SalesDsn"));
        assert!(report.findings.is_empty(), "{:#?}", report.findings);
        let text = report::text(&report);
        assert!(text.contains("sqlcmd diagnose: tcp:db01,1433\n"), "{text}");
        assert!(
            text.contains("server from DSN SalesDsn, authentication from DSN SalesDsn, database from DSN SalesDsn, encrypt default, time limit from -l\n"),
            "{text}"
        );
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let input = &value["checks"][0];
        assert_eq!(input["dsn"], "SalesDsn", "{json}");
        for setting in ["server", "database", "authentication"] {
            assert_eq!(
                input["sources"][setting],
                serde_json::json!({ "source": "dsn", "name": "SalesDsn" }),
                "{setting}: {json}"
            );
        }
    }

    /// A data source that was not found leaves no server: connection input is
    /// diagnosed and every later check is skipped.
    #[test]
    fn a_dsn_that_is_not_found_is_a_connection_input_issue() {
        let code = "dsnNotFound";
        let mut missing = request("", Depth::SessionValidation);
        missing.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::NotFound,
        });
        let report = run(missing);
        assert_eq!(report.checks[0].id, CheckId::ConnectionInput);
        assert_eq!(report.checks[0].coverage, Coverage::Diagnosed);
        assert_eq!(report.checks[0].field("error"), Some(code));
        assert_eq!(report.checks[0].field("dsn"), Some("SalesDsn"));
        assert!(report.checks.len() > 1);
        assert!(
            report.checks[1..]
                .iter()
                .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
            "{:#?}",
            report.checks
        );
        assert_eq!(report.errors.len(), 1, "{:#?}", report.errors);
        assert_eq!(report.errors[0].code.as_deref(), Some(code));
        let findings: Vec<String> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert_eq!(
            findings,
            [
                "The DSN SalesDsn given with -D was not found in the user or system odbc.ini, or it names no driver."
            ]
        );
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        assert_eq!(report.exit_code(), 1);
        let text = report::text(&report);
        assert!(text.contains("sqlcmd diagnose: DSN SalesDsn\n"), "{text}");
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["checks"][0]["error"], code, "{json}");
        assert_eq!(value["checks"][0]["dsn"], "SalesDsn", "{json}");
    }

    /// The driver connects to the data source name when the data source names
    /// no server: connection input says so, and the checks go on with it.
    #[test]
    fn a_dsn_that_names_no_server_is_its_own_server() {
        let mut no_server = request("SalesDsn", Depth::ConnectionInput);
        no_server.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::NoServer,
        });
        no_server.sources.server = Some(SettingOrigin::default_source());
        let report = run(no_server);
        assert_eq!(report.checks[0].id, CheckId::ConnectionInput);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        assert_eq!(report.checks[0].field("dsn"), Some("SalesDsn"));
        assert_eq!(report.checks[0].field("host"), Some("SalesDsn"));
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert_eq!(report.findings.len(), 1, "{:#?}", report.findings);
        assert_eq!(report.findings[0].certainty, Certainty::Informational);
        assert_eq!(
            report.findings[0].text.render("en-US"),
            "The DSN SalesDsn given with -D names no server, so sqlcmd uses the DSN name as the server."
        );
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);
    }

    #[test]
    fn a_dsn_server_that_cannot_be_parsed_names_the_dsn() {
        let mut bad = request("tcp:127.0.0.1, 50001 \\SQL2022", Depth::ConnectionInput);
        bad.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        let report = run(bad);
        assert_eq!(report.checks[0].coverage, Coverage::Diagnosed);
        assert_eq!(report.errors[0].code.as_deref(), Some("invalidPort"));
        let finding = report.findings[0].text.render("en-US");
        assert!(
            finding.starts_with("The server in DSN SalesDsn could not be parsed: "),
            "{finding}"
        );
        assert!(!finding.contains("-S"), "{finding}");

        // A client message that is a sentence keeps its one closing period.
        let mut local_db = request("(localdb)\\MSSQLLocalDB", Depth::ConnectionInput);
        local_db.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        let report = run_on(local_db, false);
        assert_eq!(
            report.errors[0].code.as_deref(),
            Some("localDbNotSupported")
        );
        let finding = report.findings[0].text.render("en-US");
        assert!(
            finding.starts_with("The server in DSN SalesDsn could not be parsed: LocalDB "),
            "{finding}"
        );
        assert!(finding.ends_with("(e.g., 'tcp:server,port')."), "{finding}");
    }

    /// The driver logs in with integrated authentication when the data source
    /// sets `Trusted_Connection=yes`, and does not use a login given with `-U`
    /// or `SQLCMDUSER`.
    #[test]
    fn a_dsn_trusted_connection_is_reported_over_the_login() {
        let findings = |user: Option<SettingOrigin>, authentication: SettingOrigin| {
            let mut trusted = request("tcp:db01,1433", Depth::ConnectionInput);
            trusted.authentication = Authentication::Integrated;
            trusted.dsn = Some(Dsn {
                name: "SalesDsn".to_string(),
                status: DsnStatus::Found,
            });
            trusted.sources.user = user;
            trusted.sources.authentication = Some(authentication);
            run(trusted)
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .collect::<Vec<String>>()
        };
        assert_eq!(
            findings(
                Some(SettingOrigin::command_line("-U")),
                SettingOrigin::dsn("SalesDsn")
            ),
            [
                "The DSN SalesDsn sets Trusted_Connection=yes, so sqlcmd logs in with integrated authentication and does not use the login from -U."
            ]
        );
        assert_eq!(
            findings(
                Some(SettingOrigin::environment("SQLCMDUSER")),
                SettingOrigin::dsn("SalesDsn")
            ),
            [
                "The DSN SalesDsn sets Trusted_Connection=yes, so sqlcmd logs in with integrated authentication and does not use the login from SQLCMDUSER."
            ]
        );
        // -E chose it, or no login was given: nothing goes unused.
        assert!(
            findings(
                Some(SettingOrigin::command_line("-U")),
                SettingOrigin::command_line("-E")
            )
            .is_empty()
        );
        assert!(findings(None, SettingOrigin::dsn("SalesDsn")).is_empty());

        // A SQL login uses the login, wherever the authentication came from.
        let mut sql_login = request("tcp:db01,1433", Depth::ConnectionInput);
        sql_login.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        sql_login.sources.user = Some(SettingOrigin::command_line("-U"));
        sql_login.sources.authentication = Some(SettingOrigin::dsn("SalesDsn"));
        assert!(run(sql_login).findings.is_empty());
    }

    /// With -D and neither -U nor -E, the driver logs in as a SQL login with
    /// no name: the depth line shows no name for it.
    #[test]
    fn a_login_with_no_name_is_shown_without_one() {
        let mut nameless = request("tcp:db01,1433", Depth::ConnectionInput);
        nameless.authentication = Authentication::SqlPassword {
            user: String::new(),
            password: String::new(),
        };
        let text = report::text(&run(nameless));
        assert!(
            text.contains("; SqlPassword login; encrypt mandatory"),
            "{text}"
        );
    }

    /// Certificate settings a data source supplied name it, not -C or -F, in
    /// the depth line and in the findings about them.
    #[test]
    fn dsn_certificate_settings_name_the_dsn() {
        let report_for = |encrypt: Encrypt| {
            let mut from_dsn = request("tcp:db01,1433", Depth::ConnectionInput);
            from_dsn.encrypt = encrypt;
            from_dsn.host_name_in_certificate = Some("db01.contoso.com".to_string());
            from_dsn.dsn = Some(Dsn {
                name: "SalesDsn".to_string(),
                status: DsnStatus::Found,
            });
            from_dsn.sources = SettingSources {
                trust_server_certificate: Some(SettingOrigin::dsn("SalesDsn")),
                host_name_in_certificate: Some(SettingOrigin::dsn("SalesDsn")),
                ..SettingSources::default()
            };
            let report = run(from_dsn);
            let findings: Vec<String> = report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .collect();
            (report::text(&report), findings)
        };

        let (text, findings) = report_for(Encrypt::Mandatory);
        assert!(
            text.contains(
                "; server certificate trusted (DSN SalesDsn); certificate name db01.contoso.com (DSN SalesDsn)\n"
            ),
            "{text}"
        );
        assert_eq!(
            findings,
            [
                "The certificate host name is not validated when the server certificate is trusted (DSN SalesDsn)."
            ]
        );

        let (text, findings) = report_for(Encrypt::Strict);
        assert!(
            text.contains(
                "; TrustServerCertificate from DSN SalesDsn ignored (strict encryption validates the certificate)"
            ),
            "{text}"
        );
        assert!(!text.contains("-C"), "{text}");
        assert_eq!(
            findings,
            [
                "The DSN SalesDsn sets TrustServerCertificate=yes, which is ignored with strict encryption (-Ns): the server certificate is validated."
            ]
        );
    }

    /// -C and -F override the data source each on its own: when one of the
    /// two certificate settings comes from the data source and the other from
    /// the command line, the depth line and the finding name both origins.
    #[test]
    fn mixed_certificate_sources_name_both_origins() {
        let report_for = |trust: SettingOrigin, name: SettingOrigin| {
            let mut mixed = request("tcp:db01,1433", Depth::ConnectionInput);
            mixed.host_name_in_certificate = Some("db01.contoso.com".to_string());
            mixed.dsn = Some(Dsn {
                name: "SalesDsn".to_string(),
                status: DsnStatus::Found,
            });
            mixed.sources = SettingSources {
                trust_server_certificate: Some(trust),
                host_name_in_certificate: Some(name),
                ..SettingSources::default()
            };
            let report = run(mixed);
            let findings: Vec<String> = report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .collect();
            (report::text(&report), findings)
        };

        // Trust from -C, the certificate name from the data source.
        let (text, findings) = report_for(
            SettingOrigin::command_line("-C"),
            SettingOrigin::dsn("SalesDsn"),
        );
        assert!(
            text.contains(
                "; server certificate trusted (-C); certificate name db01.contoso.com (DSN SalesDsn)\n"
            ),
            "{text}"
        );
        assert_eq!(
            findings,
            [
                "The certificate host name from DSN SalesDsn is not validated when -C trusts the server certificate."
            ]
        );
        assert!(findings[0].contains("SalesDsn") && findings[0].contains("-C"));

        // Trust from the data source, the certificate name from -F.
        let (text, findings) = report_for(
            SettingOrigin::dsn("SalesDsn"),
            SettingOrigin::command_line("-F"),
        );
        assert!(
            text.contains(
                "; server certificate trusted (DSN SalesDsn); certificate name db01.contoso.com (-F)\n"
            ),
            "{text}"
        );
        assert_eq!(
            findings,
            [
                "The certificate host name from -F is not validated when the DSN SalesDsn trusts the server certificate."
            ]
        );
        assert!(findings[0].contains("SalesDsn") && findings[0].contains("-F"));

        // Both from the command line: the wording without a data source.
        let (_, findings) = report_for(
            SettingOrigin::command_line("-C"),
            SettingOrigin::command_line("-F"),
        );
        assert_eq!(
            findings,
            [
                "The certificate host name from -F is not validated when -C trusts the server certificate."
            ]
        );
    }

    #[test]
    fn connection_input_reports_local_validation_findings() {
        let mut request = request("tcp:db01\\SQL2022,1433", Depth::ConnectionInput);
        request.host_name_in_certificate = Some("wrong.example.test".to_string());
        request.trust_server_certificate = true;

        let report = run(request);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        let findings: Vec<_> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            findings
                .iter()
                .any(|text| text.contains("uses the port and does not look up the instance")),
            "{findings:#?}"
        );
        assert!(
            findings
                .iter()
                .any(|text| text.contains("not validated when -C trusts the server certificate")),
            "{findings:#?}"
        );
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.certainty == Certainty::Informational),
            "{:#?}",
            report.findings
        );
    }

    #[test]
    fn strict_encryption_ignores_trust_and_does_not_report_it_as_trusted() {
        let mut request = request("db01", Depth::ConnectionInput);
        request.encrypt = Encrypt::Strict;
        request.trust_server_certificate = true;
        request.host_name_in_certificate = Some("wrong.example.test".to_string());

        let report = run(request);
        let findings: Vec<_> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            findings
                .iter()
                .any(|text| text.contains("-C is ignored with strict encryption")),
            "{findings:#?}"
        );
        assert!(
            findings.iter().all(|text| !text.contains("not validated")),
            "the certificate name is validated in strict mode: {findings:#?}"
        );
        let text = report::text(&report);
        assert!(text.contains("-C ignored"), "{text}");
        assert!(!text.contains("server certificate trusted"), "{text}");
    }

    #[test]
    fn a_parse_failure_skips_every_later_check_in_scope() {
        let report = run(request("db01,99999", Depth::NetworkReachability));
        let summary: Vec<(CheckId, Coverage)> =
            report.checks.iter().map(|c| (c.id, c.coverage)).collect();
        assert_eq!(
            summary,
            [
                (CheckId::ConnectionInput, Coverage::Diagnosed),
                (CheckId::NameResolution, Coverage::Skipped),
                (CheckId::InstanceResolution, Coverage::Skipped),
                (CheckId::TcpConnect, Coverage::Skipped),
            ]
        );
        assert_eq!(
            report.checks[3].skip,
            Some(Skip::BlockedBy(CheckId::ConnectionInput))
        );
        assert_eq!(
            report.domain,
            Some(Domain {
                diagnosed: true,
                ..Domain::specific("client.inputConfiguration")
            })
        );
        assert_eq!(report.errors[0].code.as_deref(), Some("invalidPort"));
    }

    /// A space before an instance after the port (`tcp:host, 50001 \SQL2022`)
    /// is in the client's port, which it then refuses: Connection input
    /// fails, at any depth, and nothing after it runs. Without that space
    /// the port passes.
    #[test]
    fn a_space_before_the_instance_after_the_port_fails_connection_input() {
        for server in [
            "tcp:127.0.0.1, 50001 \\SQL2022",
            "127.0.0.1,50001 \\SQL2022",
        ] {
            for depth in [Depth::ConnectionInput, Depth::EndpointResolution] {
                let report = run(request(server, depth));
                assert_eq!(report.checks[0].id, CheckId::ConnectionInput);
                assert_eq!(report.checks[0].coverage, Coverage::Diagnosed, "{server}");
                assert_eq!(
                    report.errors[0].code.as_deref(),
                    Some("invalidPort"),
                    "{server}: {:#?}",
                    report.errors
                );
                assert!(
                    report
                        .errors
                        .iter()
                        .all(|e| e.check == CheckId::ConnectionInput),
                    "{server}: {:#?}",
                    report.errors
                );
                assert!(
                    report.checks[1..]
                        .iter()
                        .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
                    "{server}: {:#?}",
                    report.checks
                );
                assert_eq!(report.exit_code(), 1, "{server}");
            }
        }
        for server in ["tcp:127.0.0.1, 50001\\SQL2022", "tcp:127.0.0.1 , 50001 "] {
            let report = run(request(server, Depth::ConnectionInput));
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
            assert_eq!(report.exit_code(), 0, "{server}");
        }
    }

    /// An empty port and port 0 pass Connection input, as the client takes
    /// them: an empty port is 1433, or for a named instance before it the
    /// port SQL Server Browser gives; port 0 is a port, which the connect
    /// then fails on.
    #[test]
    fn an_empty_port_and_port_0_pass_connection_input_as_for_the_client() {
        let field = |report: &Report, key: &str| {
            report.checks[0]
                .fields
                .iter()
                .find(|f| f.key == key)
                .map(|f| f.value.clone())
        };
        for (server, port, instance) in [
            ("tcp:127.0.0.1,", Some("1433"), None),
            ("127.0.0.1, ", Some("1433"), None),
            ("127.0.0.1,\\SQL2022", Some("1433"), None),
            ("tcp:127.0.0.1,0", Some("0"), None),
            ("127.0.0.1\\SQL2022,", None, Some("SQL2022")),
        ] {
            let report = run(request(server, Depth::ConnectionInput));
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
            assert!(report.errors.is_empty(), "{server}: {:#?}", report.errors);
            assert_eq!(field(&report, "port").as_deref(), port, "{server}");
            assert_eq!(field(&report, "instance").as_deref(), instance, "{server}");
            assert_eq!(report.exit_code(), 0, "{server}");
        }
        // The reserved name with an empty port is refused, as with none.
        let report = run(request("127.0.0.1\\MSSQLSERVER,", Depth::ConnectionInput));
        assert_eq!(report.checks[0].coverage, Coverage::Diagnosed);
        assert_eq!(report.exit_code(), 1);
    }

    /// Port 0 passes Connection input, as the client takes it, and every
    /// connect to it fails: Windows says the address is not valid (10049),
    /// which is not this computer refusing to connect, and elsewhere the
    /// connect is refused. Either way TCP connect is diagnosed, with the port
    /// as the area, not a partial run.
    #[test]
    fn port_0_fails_tcp_connect_as_the_port_given() {
        let port_0 = |os_error: &str, io_kind: &str, error: &str| {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1, 10.0.0.2")],
                )
                .add(
                    Stage::Tcp,
                    Some(false),
                    1,
                    2,
                    &[
                        (cs::ADDRESS, "10.0.0.1"),
                        (cs::PORT, "0"),
                        (cs::OS_ERROR, os_error),
                        (cs::IO_KIND, io_kind),
                        (cs::ERROR, error),
                    ],
                )
                .add(
                    Stage::Tcp,
                    Some(false),
                    2,
                    3,
                    &[
                        (cs::ADDRESS, "10.0.0.2"),
                        (cs::PORT, "0"),
                        (cs::OS_ERROR, os_error),
                        (cs::IO_KIND, io_kind),
                        (cs::ERROR, error),
                    ],
                )
        };
        for stages in [
            port_0(
                "10049",
                "AddrNotAvailable",
                "The requested address is not valid in its context. (os error 10049)",
            ),
            port_0(
                "111",
                "ConnectionRefused",
                "Connection refused (os error 111)",
            ),
        ] {
            let report = observed(
                request("tcp:db01,0", Depth::NetworkReachability),
                stages,
                Ended::Failed(Error::Io(std::io::Error::from(
                    std::io::ErrorKind::AddrNotAvailable,
                ))),
            );
            assert_eq!(
                checked(&report, CheckId::ConnectionInput).coverage,
                Coverage::Passed
            );
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.coverage, Coverage::Diagnosed, "{report:#?}");
            assert_eq!(check.field("port"), Some("0"));
            assert_eq!(check.attempts.len(), 2);
            assert_eq!(report.execution_status, ExecutionStatus::Completed);
            assert!(report.limitations.is_empty(), "{:#?}", report.limitations);
            assert_eq!(
                report.domain.as_ref().map(|d| d.primary),
                Some("client.inputConfiguration")
            );
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.text.contains("The port is 0")),
                "{:#?}",
                report.findings
            );
            // The finding is a catalog message.
            let pseudo = report::text_in(&report, "qps-ploc");
            assert!(!pseudo.contains("The port is 0"), "{pseudo}");
            assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
            assert_eq!(report.exit_code(), 1);
        }

        // Live, on this platform: the connect to port 0 fails at once, and
        // at the default depth the connection attempt is not made.
        for depth in [Depth::NetworkReachability, Depth::SessionValidation] {
            let report = run(request("tcp:127.0.0.1,0", depth));
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{report:#?}");
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.coverage, Coverage::Diagnosed, "{report:#?}");
            if depth == Depth::SessionValidation {
                assert_eq!(
                    checked(&report, CheckId::ConnectionAttempt).skip,
                    Some(Skip::BlockedBy(CheckId::TcpConnect))
                );
            }
            assert_eq!(report.exit_code(), 1, "{report:#?}");
        }
    }
    /// Shared memory to another computer fails Connection input, as the
    /// client refuses it, rather than passing a server the client rejects.
    #[test]
    fn shared_memory_to_another_computer_fails_connection_input() {
        let report = run(request("lpc:remoteserver", Depth::ConnectionInput));
        assert_eq!(report.checks[0].coverage, Coverage::Diagnosed);
        let expected = if cfg!(windows) {
            "sharedMemoryNotLocal"
        } else {
            "sharedMemoryNotSupported"
        };
        assert_eq!(report.errors[0].code.as_deref(), Some(expected));
        assert_eq!(report.exit_code(), 1);
    }

    /// [`run`] as on Windows (`windows`) or not.
    fn run_on(request: Request, windows: bool) -> Report {
        run_until_on(request, &|| false, windows)
    }

    /// Off Windows the client refuses LocalDB and named pipes before it
    /// connects, so Connection input fails, at any depth, and nothing after
    /// it runs; on Windows the same servers pass it.
    #[test]
    fn windows_only_servers_fail_connection_input_off_windows() {
        let cases = [
            ("(localdb)\\MSSQLLocalDB", "localDbNotSupported"),
            ("np:db01", "namedPipesNotSupported"),
            ("\\\\db01\\pipe\\sql\\query", "namedPipesNotSupported"),
            ("lpc:.", "sharedMemoryNotSupported"),
        ];
        for (server, code) in cases {
            for depth in [Depth::ConnectionInput, Depth::SessionValidation] {
                let report = run_on(request(server, depth), false);
                assert_eq!(report.checks[0].id, CheckId::ConnectionInput);
                assert_eq!(report.checks[0].coverage, Coverage::Diagnosed, "{server}");
                assert_eq!(report.errors[0].code.as_deref(), Some(code), "{server}");
                assert!(
                    report.checks[1..]
                        .iter()
                        .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
                    "{server}: {:#?}",
                    report.checks
                );
                assert_eq!(report.exit_code(), 1, "{server}");
            }
            let report = run_on(request(server, Depth::ConnectionInput), true);
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
            assert_eq!(report.exit_code(), 0, "{server}");
        }
        // The client's message keeps its one closing period in the finding.
        let report = run_on(
            request("(localdb)\\MSSQLLocalDB", Depth::ConnectionInput),
            false,
        );
        assert!(
            report.findings[0]
                .text
                .render("en-US")
                .ends_with("(e.g., 'tcp:server,port')."),
            "{:#?}",
            report.findings
        );
    }

    /// An empty instance after `\` is the default instance, as for the
    /// client: Connection input passes it, with no instance.
    #[test]
    fn an_empty_instance_passes_connection_input_as_the_default_instance() {
        for server in ["tcp:127.0.0.1\\", "127.0.0.1\\", "tcp:127.0.0.1\\,1433"] {
            let report = run(request(server, Depth::ConnectionInput));
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
            assert!(
                report.checks[0].fields.iter().all(|f| f.key != "instance"),
                "{server}: {:#?}",
                report.checks[0]
            );
            assert_eq!(report.exit_code(), 0, "{server}");
        }
        let report = run_on(request("np:127.0.0.1\\", Depth::ConnectionInput), true);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        let report = run_on(request("(localdb)\\", Depth::ConnectionInput), true);
        assert_eq!(report.errors[0].code.as_deref(), Some("missingInstance"));
    }

    /// Connection input names no transport for an unprefixed server without a
    /// port on Windows (`auto`: the client tries shared memory, TCP and named
    /// pipes in turn); a port makes it TCP, as for the client, and off
    /// Windows the client has only TCP.
    #[test]
    fn connection_input_reports_the_protocol_the_client_will_use() {
        for (server, windows, expected) in [
            (".", true, "auto"),
            ("db01", true, "auto"),
            ("db01\\SQL2022", true, "auto"),
            ("db01,1433", true, "tcp"),
            ("db01,", true, "tcp"),
            ("db01\\SQL2022,", true, "tcp"),
            ("tcp:db01", true, "tcp"),
            (".", false, "tcp"),
            ("db01", false, "tcp"),
            ("db01,1433", false, "tcp"),
        ] {
            let report = run_on(request(server, Depth::ConnectionInput), windows);
            let protocol = report.checks[0]
                .fields
                .iter()
                .find(|f| f.key == "protocol")
                .map(|f| f.value.clone());
            assert_eq!(
                protocol.as_deref(),
                Some(expected),
                "{server} windows={windows}"
            );
        }
    }

    /// A pipe path after `tcp:`, `admin:` or `lpc:` is a named pipe, as the
    /// client takes it: Connection input passes it on Windows, with the pipe's
    /// host, and refuses it off Windows as it does a bare pipe path.
    #[test]
    fn a_pipe_path_after_any_prefix_passes_connection_input_as_a_named_pipe() {
        let pipe = "\\\\127.0.0.1\\pipe\\sql\\query";
        for prefix in ["", "np:", "tcp:", "admin:", "lpc:"] {
            let server = format!("{prefix}{pipe}");
            let report = run_on(request(&server, Depth::ConnectionInput), true);
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
            let field = |key: &str| {
                report.checks[0]
                    .fields
                    .iter()
                    .find(|f| f.key == key)
                    .map(|f| f.value.clone())
            };
            assert_eq!(field("protocol").as_deref(), Some("namedPipe"), "{server}");
            assert_eq!(field("host").as_deref(), Some("127.0.0.1"), "{server}");
            assert!(report.errors.is_empty(), "{server}: {:#?}", report.errors);
            assert_eq!(report.exit_code(), 0, "{server}");
            for depth in [Depth::ConnectionInput, Depth::SessionValidation] {
                let report = run_on(request(&server, depth), false);
                assert_eq!(
                    report.errors[0].code.as_deref(),
                    Some("namedPipesNotSupported"),
                    "{server}"
                );
                assert_eq!(report.exit_code(), 1, "{server}");
            }
        }
    }

    /// An unknown prefix is part of the server name, as for the client:
    /// Connection input passes it on, on either platform.
    #[test]
    fn an_unknown_prefix_passes_connection_input_as_part_of_the_host() {
        for windows in [true, false] {
            let report = run_on(request("udp:db01", Depth::ConnectionInput), windows);
            assert_eq!(report.checks[0].coverage, Coverage::Passed);
            let host = report.checks[0].fields.iter().find(|f| f.key == "host");
            assert_eq!(host.map(|f| f.value.as_str()), Some("udp:db01"));
            assert_eq!(report.exit_code(), 0);
        }
    }

    #[test]
    fn parse_errors_render_in_the_report_locale() {
        let report = run(request("tcp:127.0.0.1,99999", Depth::ConnectionInput));
        let text = report::text_in(&report, "qps-ploc");
        assert!(
            !text.contains("is not a port number from 0 to 65535"),
            "{text}"
        );
        assert!(
            text.lines().any(|l| l.starts_with("  [confirmed] [!!!")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with("  sqlcmd [invalidPort]: [!!!")),
            "{text}"
        );
        // So does the JSON document's, and its contract values do not.
        let json = report::json_in(&report, "qps-ploc").unwrap();
        assert!(
            !json.contains("is not a port number from 0 to 65535"),
            "{json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["errors"][0]["source"], "sqlcmd");
        assert_eq!(value["errors"][0]["code"], "invalidPort");
        assert!(
            value["errors"][0]["message"]
                .as_str()
                .unwrap()
                .starts_with("[!!!"),
            "{json}"
        );
        let english = report::json(&report).unwrap();
        assert!(
            english.contains("is not a port number from 0 to 65535"),
            "{english}"
        );
    }

    #[test]
    fn nested_diagnostic_messages_render_in_the_report_locale() {
        let name_message = LocalizedText::new(
            "diagnose.error.name_no_addresses",
            "the name resolved to no address",
            vec![],
        );
        let browser_problem = LocalizedText::new(
            "diagnose.error.ssrp_no_endpoint",
            "it answered but listed no endpoint the client can use",
            vec![],
        );
        let tcp_message = LocalizedText::new(
            "diagnose.error.no_answer_ms",
            "no answer within 10 ms",
            vec![("ms", "10".to_string())],
        );
        let mut report = Report {
            sqlcmd_version: None,
            request: request("tcp:db01,1433", Depth::NetworkReachability),
            start_unix_ms: 0,
            duration_ms: 0,
            target: None,
            checks: Vec::new(),
            findings: vec![
                Finding {
                    certainty: Certainty::Confirmed,
                    check: CheckId::NameResolution,
                    text: LocalizedText::new_with_args(
                        "diagnose.finding.name_resolution_failed",
                        "Name resolution for db01 failed (noAddresses): the name resolved to no address.",
                        vec![
                            LocalizedArg::text("host", "db01".to_string()),
                            LocalizedArg::text("code", "noAddresses".to_string()),
                            LocalizedArg::localized_text("message", &name_message),
                        ],
                    ),
                    quotes_message: false,
                },
                Finding {
                    certainty: Certainty::Confirmed,
                    check: CheckId::InstanceResolution,
                    text: LocalizedText::new_with_args(
                        "diagnose.finding.browser_no_usable_port",
                        "SQL Server Browser on db01 gave no usable port for instance inst: it answered but listed no endpoint the client can use.",
                        vec![
                            LocalizedArg::text("host", "db01".to_string()),
                            LocalizedArg::text("instance", "inst".to_string()),
                            LocalizedArg::localized_text("problem", &browser_problem),
                        ],
                    ),
                    quotes_message: false,
                },
            ],
            errors: {
                let mut record = ErrorRecord::new("os", CheckId::TcpConnect, "");
                record.message = LocalizedText::new_with_args(
                    "diagnose.error.tcp_address_port",
                    "10.0.0.1:1433: no answer within 10 ms",
                    vec![
                        LocalizedArg::text("address", "10.0.0.1".to_string()),
                        LocalizedArg::text("port", "1433".to_string()),
                        LocalizedArg::localized_text("message", &tcp_message),
                    ],
                );
                vec![record]
            },
            authentication: None,
            server: None,
            domain: None,
            tracing_guide: None,
            execution_status: ExecutionStatus::Completed,
            outcome: DiagnosticOutcome::IssueDetected,
            limitations: Vec::new(),
        };
        let text = report::text_in(&report, "qps-ploc");
        for rendered in [&text] {
            for english in [
                "the name resolved to no address",
                "listed no endpoint the client can use",
                "no answer within",
            ] {
                assert!(
                    !rendered.contains(english),
                    "{english} survived in {rendered}"
                );
            }
        }
        // Keep a mutable use so this fixture follows Report if fields are added.
        report.checks.clear();
    }

    #[test]
    fn browser_failure_problem_renders_in_the_report_locale() {
        let report = run(request(
            "127.0.0.1\\NoSuchDiagnoseInstance",
            Depth::EndpointResolution,
        ));
        let text = report::text_in(&report, "qps-ploc");
        assert!(text.contains("[!!!"), "{text}");
        for english in [
            "no answer",
            "the server name resolved",
            "receiving the answer failed",
            "the answer could not be parsed",
            "no UDP",
        ] {
            assert!(!text.contains(english), "{english} survived in {text}");
        }
    }

    /// Port 1 on the loopback address refuses at once: name resolution
    /// passes, TCP is diagnosed, and the connection attempt is skipped.
    #[test]
    fn a_refused_port_reads_as_a_normal_sqlcmd_run() {
        let report = run(request("tcp:127.0.0.1,1", Depth::NetworkReachability));
        let codes: Vec<Option<&str>> = report.errors.iter().map(|e| e.code.as_deref()).collect();
        let tcp_text = if cfg!(windows) {
            "TCP Provider: No connection could be made because the target machine actively \
             refused it"
        } else {
            "TCP Provider: Error code 0x274D"
        };
        // Refused at once: no time limit ran out, so no timeout summary.
        let expected = vec![Some("refused"), Some("networkRelatedError")];
        assert_eq!(codes, expected, "{:#?}", report.errors);
        let refused = report.errors.iter().find(|e| e.source == "os").unwrap();
        assert_eq!(
            refused.text.as_ref().map(|t| t.render("en-US")).as_deref(),
            Some(tcp_text)
        );
        let network = report.errors.last().unwrap();
        assert!(
            network
                .text
                .as_ref()
                .is_some_and(|t| t.contains("connection to tcp:127.0.0.1,1. Server is not found")),
            "{network:#?}"
        );
    }

    #[test]
    fn a_refused_port_is_diagnosed_without_a_server() {
        let report = run(request("tcp:127.0.0.1,1", Depth::SessionValidation));
        let tcp = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::TcpConnect)
            .unwrap();
        assert_eq!(tcp.coverage, Coverage::Diagnosed);
        assert_eq!(tcp.attempts[0].result, TcpResult::Refused);
        assert!(tcp.attempts[0].os_error.is_some());
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.skip, Some(Skip::BlockedBy(CheckId::TcpConnect)));
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        assert_eq!(report.domain.as_ref().unwrap().primary, "undetermined");
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Suspected)
        );
        assert_eq!(
            report.deepest_phase_evaluated(),
            Some(Depth::NetworkReachability)
        );
        assert_eq!(report.exit_code(), 1);
    }

    /// A live server over a named pipe, when `MSSQL_SQLCMD_DIAGNOSTICS_PIPE`
    /// names one, in any case (`\\.\PIPE\sql\query`), with the `..._USER`
    /// and `..._PASSWORD` of the live test: passes through session validation.
    #[cfg(windows)]
    #[test]
    fn a_live_named_pipe_passes_whatever_its_case() {
        let Ok(pipe) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PIPE") else {
            return;
        };
        let mut live = request(&pipe, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        let report = run(live);
        assert_eq!(
            report.outcome,
            DiagnosticOutcome::Passed,
            "{pipe}: {report:#?}"
        );
    }
    /// A live server over IPv6, when `MSSQL_SQLCMD_DIAGNOSTICS_IPV6` names a
    /// bare IPv6 target such as `::1,1433` (with the `..._USER` and
    /// `..._PASSWORD` of the live test): passes through session validation
    /// with and without the `tcp:` prefix.
    /// Without a prefix, on Windows, a name that does not resolve is tried
    /// over named pipes next, as the client does: the report ends with the
    /// errors a normal run prints for it.
    #[cfg(windows)]
    #[test]
    fn without_a_prefix_a_failed_tcp_path_falls_back_to_named_pipes() {
        let report = run(request("nosuchhost.invalid", Depth::SessionValidation));
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert!(attempt.coverage.failed(), "{attempt:#?}");
        assert_eq!(attempt.field("transport"), Some("namedPipe"));
        assert_eq!(
            attempt.field("pipe"),
            Some(r"\\nosuchhost.invalid\pipe\sql\query")
        );
        let resolution = report
            .errors
            .iter()
            .find(|e| e.check == CheckId::NameResolution)
            .unwrap();
        assert!(
            resolution.superseded && resolution.text.is_none(),
            "{resolution:#?}"
        );
        let printed: Vec<String> = report
            .errors
            .iter()
            .filter(|e| !e.superseded)
            .filter_map(|e| e.text.as_ref().map(|t| t.render("en-US")))
            .collect();
        // The pipe was not found: no time limit ran out, so no timeout line.
        assert_eq!(printed.len(), 2, "{:#?}", report.errors);
        assert!(
            printed[0]
                .starts_with("Named Pipes Provider: Could not open a connection to SQL Server ["),
            "{printed:#?}"
        );
        assert!(printed[1].starts_with("A network-related"), "{printed:#?}");
        let order: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(order, CheckId::ORDER, "checks stay in their order");
    }

    /// Elsewhere there is no other transport: the TCP path's failure blocks
    /// the attempt.
    #[cfg(not(windows))]
    #[test]
    fn without_a_prefix_only_tcp_is_tried_off_windows() {
        let report = run(request("nosuchhost.invalid", Depth::SessionValidation));
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.skip, Some(Skip::BlockedBy(CheckId::NameResolution)));
        assert!(report.errors.iter().all(|e| !e.superseded));
    }

    /// Shared memory to an instance that is not there cannot be opened: the
    /// attempt is set aside, noted, and the TCP checks follow.
    #[cfg(windows)]
    #[test]
    fn shared_memory_that_does_not_open_is_set_aside_for_tcp() {
        let report = run(request(
            r"localhost\NOSUCHINSTANCE1",
            Depth::SessionValidation,
        ));
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Informational
                    && f.text
                        .render("en-US")
                        .starts_with("Shared memory to this computer did not open")),
            "{:#?}",
            report.findings
        );
        let resolution = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::NameResolution)
            .unwrap();
        assert_eq!(resolution.coverage, Coverage::Passed, "TCP checks ran");
        let attempts: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.id == CheckId::ConnectionAttempt)
            .collect();
        assert_eq!(attempts.len(), 1, "{:#?}", report.checks);
        // The attempt left is the TCP path's: skipped, as the named instance
        // has no port, not the shared-memory one that was set aside.
        assert_eq!(
            attempts[0].skip,
            Some(Skip::PortRequired),
            "{:#?}",
            attempts[0]
        );
        // Shared memory's error is kept as evidence only, marked superseded.
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.check != CheckId::ConnectionAttempt || e.superseded),
            "{:#?}",
            report.errors
        );
        assert!(
            report
                .checks
                .iter()
                .all(|c| c.field("transport") != Some("sharedMemory")),
            "{:#?}",
            report.checks
        );
    }

    /// An unknown prefix is part of the server name, as for the client: the
    /// whole name is resolved, and its resolution fails.
    #[test]
    fn an_unknown_prefix_fails_name_resolution_for_the_whole_name() {
        let report = run(request("udp:db01", Depth::EndpointResolution));
        assert_eq!(
            checked(&report, CheckId::ConnectionInput).coverage,
            Coverage::Passed
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.field("host"), Some("udp:db01"), "{report:#?}");
        assert_eq!(name.field("result"), Some("notFound"), "{name:#?}");
        assert!(name.coverage.failed(), "{name:#?}");
        assert_eq!(report.exit_code(), 1);
    }

    /// A local named instance without a prefix, at a depth that stops after
    /// resolution: the client would try shared memory before SQL Server
    /// Browser, so the instance was not looked up, which is inconclusive, not
    /// a pass. A default instance there has nothing to look up.
    #[cfg(windows)]
    #[test]
    fn a_local_named_instance_is_not_looked_up_before_shared_memory() {
        let report = run(request(
            ".\\NoSuchDiagnoseInstance",
            Depth::EndpointResolution,
        ));
        let instance = checked(&report, CheckId::InstanceResolution);
        assert_eq!(instance.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(instance.field("result"), Some("notLookedUp"));
        assert_eq!(instance.field("instance"), Some("NoSuchDiagnoseInstance"));
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.check == CheckId::InstanceResolution
                    && f.certainty == Certainty::Informational
                    && f.text.contains("tcp:host\\instance")),
            "{:#?}",
            report.findings
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).coverage,
            Coverage::NotApplicable
        );
        assert_eq!(report.exit_category(), ExitCategory::Inconclusive);
        assert_eq!(report.exit_code(), 2);

        // Through the stages too: none, stopped where asked.
        let report = observed(
            request("localhost\\SQLEXPRESS", Depth::EndpointResolution),
            Stages::new(),
            Ended::Stopped,
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).field("result"),
            Some("notLookedUp")
        );

        // A default instance, or a named one given with tcp:, is unchanged.
        let report = run(request(".", Depth::EndpointResolution));
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).coverage,
            Coverage::NotApplicable
        );
        assert_eq!(report.exit_code(), 0, "{report:#?}");
        let report = observed(
            request("tcp:.\\SQLEXPRESS", Depth::EndpointResolution),
            Stages::new(),
            Ended::Stopped,
        );
        assert_ne!(
            checked(&report, CheckId::InstanceResolution).field("result"),
            Some("notLookedUp")
        );
    }

    /// A live default instance on this computer, when
    /// `MSSQL_SQLCMD_DIAGNOSTICS_SHARED_MEMORY` names it without a prefix,
    /// with a wrong password: SQL Server answered over shared memory, so the
    /// client tries no other transport and the diagnosis ends there.
    #[cfg(windows)]
    #[test]
    fn a_refused_login_over_shared_memory_ends_the_protocol_order() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SHARED_MEMORY") else {
            return;
        };
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: "not-the-password".to_string(),
        };
        let report = run(live);
        let attempts: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.id == CheckId::ConnectionAttempt)
            .collect();
        assert_eq!(attempts.len(), 1, "{:#?}", report.checks);
        assert_eq!(attempts[0].coverage, Coverage::Diagnosed);
        assert_eq!(attempts[0].field("transport"), Some("sharedMemory"));
        let tcp = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::TcpConnect)
            .unwrap();
        assert_eq!(tcp.coverage, Coverage::NotApplicable, "{tcp:#?}");
    }

    /// Blocking work the diagnosis started (a name lookup that does not
    /// return) does not hold up the report once the diagnosis ends.
    #[test]
    fn the_runtime_does_not_wait_for_blocking_work() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = Instant::now();
        block_on_and_leave(runtime, async {
            drop(tokio::task::spawn_blocking(|| {
                std::thread::sleep(Duration::from_secs(5));
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        });
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// The report keeps the request without its password, and no `Debug`
    /// output shows one.
    #[test]
    fn the_report_does_not_keep_the_password() {
        let mut with_password = request("tcp:db01,1433", Depth::ConnectionInput);
        with_password.authentication = Authentication::SqlPassword {
            user: "sa".to_string(),
            password: "secret-password".to_string(),
        };
        assert!(!format!("{with_password:?}").contains("secret-password"));
        let report = run(with_password);
        assert_eq!(
            report.request.authentication,
            Authentication::SqlPassword {
                user: "sa".to_string(),
                password: String::new(),
            }
        );
        assert!(!format!("{report:?}").contains("secret-password"));
    }

    /// A live default instance on this computer, when
    /// `MSSQL_SQLCMD_DIAGNOSTICS_SHARED_MEMORY` names it without a prefix
    /// (e.g. `localhost`), with the `..._USER` and `..._PASSWORD` of the live
    /// test: it connects over shared memory and the TCP checks do not apply.
    #[cfg(windows)]
    #[test]
    fn a_live_local_server_without_a_prefix_connects_over_shared_memory() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SHARED_MEMORY") else {
            return;
        };
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        let report = run(live);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.field("transport"), Some("sharedMemory"));
        for id in [
            CheckId::NameResolution,
            CheckId::InstanceResolution,
            CheckId::TcpConnect,
        ] {
            let check = report.checks.iter().find(|c| c.id == id).unwrap();
            assert_eq!(check.coverage, Coverage::NotApplicable, "{check:#?}");
        }
        let order: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(order, CheckId::ORDER);
    }

    #[test]
    fn optional_kerberos_lookup_cannot_erase_completed_driver_results() {
        fn delayed_cache() -> (&'static str, String) {
            std::thread::sleep(Duration::from_millis(100));
            ("missing", "default".to_string())
        }
        for connected in [false, true] {
            let mut input = request("tcp:127.0.0.1,1433", Depth::SessionValidation);
            input.authentication = Authentication::Integrated;
            let mut diagnosis = Diagnosis::new(input);
            diagnosis.endpoint_classifier = remote_unless_redirected;
            let target = self::input(&mut diagnosis).unwrap();
            diagnosis.ticket_cache = Some(delayed_cache);
            let mut outcome = driver_failure("28000", 18456, "Login failed");
            if connected {
                outcome.connected = true;
                outcome.records.clear();
                outcome.row = driver_row("TCP");
            }
            let (hook, _) = fake_driver(outcome);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let canceled = runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_millis(20),
                    diagnosis.driver_attempt(hook, &target, None, &[]),
                )
                .await
            });
            assert!(canceled.is_err());
            assert_eq!(
                diagnosis.authentication,
                Some(if connected {
                    AuthOutcome::Succeeded
                } else {
                    AuthOutcome::Failed
                })
            );
            let check = diagnosis
                .checks
                .iter()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            assert_eq!(
                check.coverage,
                if connected {
                    Coverage::Passed
                } else {
                    Coverage::Diagnosed
                }
            );
            if connected {
                assert_eq!(
                    diagnosis
                        .checks
                        .iter()
                        .find(|c| c.id == CheckId::SessionValidation)
                        .unwrap()
                        .coverage,
                    Coverage::Passed
                );
            } else {
                assert!(diagnosis.errors.iter().any(|e| e.number == Some(18456)));
            }
        }
    }

    #[test]
    fn unrecognized_physical_transport_does_not_override_native_success() {
        for transport in ["Session", "unrecognized"] {
            let mut diagnosis =
                Diagnosis::new(request("tcp:127.0.0.1,1", Depth::SessionValidation));
            let target = input(&mut diagnosis).unwrap();
            diagnosis
                .checks
                .push(Check::new(CheckId::TcpConnect, Coverage::Diagnosed));
            let (hook, _) = fake_driver(driver::DriverOutcome {
                connected: true,
                row: driver_row(transport),
                ..driver::DriverOutcome::default()
            });
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(diagnosis.driver_attempt(hook, &target, None, &[]));
            let report = diagnosis.finish(0, 0);
            assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).field("transport"),
                None
            );
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(own_connection_succeeded_skip())
            );
        }
    }

    #[test]
    fn signed_driver_native_errors_round_trip_without_a_server_number() {
        let outcome = driver_failure("08001", -2146893019, "TLS error");
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionAttempt));
        input(&mut diagnosis).unwrap();
        diagnosis
            .errors
            .extend(driver_records(&outcome, CheckId::ConnectionAttempt));
        let report = diagnosis.finish(0, 0);
        let json: serde_json::Value =
            serde_json::from_str(&report::json(&report).unwrap()).unwrap();
        assert_eq!(json["errors"][0]["nativeError"], -2146893019i64);
        assert!(json["errors"][0].get("number").is_none());
    }

    #[test]
    fn post_probe_callback_delay_is_not_clock_skew() {
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        let target = input(&mut diagnosis).unwrap();
        let hook = driver::DriverHook::new(|_, _| {
            let server_ms = unix_ms_now();
            std::thread::sleep(Duration::from_millis(400));
            driver::DriverOutcome {
                connected: true,
                row: vec![
                    Some("2".to_string()),
                    Some((server_ms / 86_400_000).to_string()),
                    Some((server_ms % 86_400_000).to_string()),
                ],
                ..driver::DriverOutcome::default()
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(diagnosis.driver_attempt(hook, &target, None, &[]));
        let report = diagnosis.finish(0, 0);
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(check.field("clockOffsetMs"), None, "{check:#?}");
    }

    #[test]
    fn driver_preparation_does_not_leave_prerequisites_blocked_by_its_result() {
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionAttempt));
        input(&mut diagnosis).unwrap();
        for id in [
            CheckId::NameResolution,
            CheckId::InstanceResolution,
            CheckId::TcpConnect,
        ] {
            diagnosis.checks.push(Check::skipped(
                id,
                Skip::BlockedBy(CheckId::ConnectionAttempt),
            ));
        }
        diagnosis.prepare_driver_checks();
        for check in diagnosis
            .checks
            .iter()
            .filter(|c| c.id != CheckId::ConnectionInput)
        {
            assert_eq!(check.coverage, Coverage::NotApplicable);
            assert!(matches!(check.skip, Some(Skip::NotApplicable(_))));
        }
    }

    fn fake_driver(
        outcome: driver::DriverOutcome,
    ) -> (
        driver::DriverHook,
        std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    ) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let hook = driver::DriverHook::new(move |query, _seconds| {
            seen.lock().unwrap().push(query.map(str::to_string));
            outcome.clone()
        });
        (hook, calls)
    }

    fn driver_row(transport: &str) -> Vec<Option<String>> {
        [
            "2",
            "20738",
            "3600000",
            "17.0.4085.2",
            transport,
            "db01",
            "master",
        ]
        .iter()
        .map(|v| Some((*v).to_string()))
        .collect()
    }

    fn driver_failure(sql_state: &str, native_error: i32, message: &str) -> driver::DriverOutcome {
        driver::DriverOutcome {
            connect_ms: 12,
            records: vec![driver::DriverRecord {
                sql_state: sql_state.to_string(),
                native_error,
                severity: (native_error > 0).then_some(14),
                state: (native_error > 0).then_some(1),
                message: message.to_string(),
                line: format!(
                    "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : {message}."
                ),
            }],
            driver_name: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..driver::DriverOutcome::default()
        }
    }

    /// A TCP listener that accepts the connection and never answers.
    fn silent_listener() -> (std::net::TcpListener, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, format!("tcp:127.0.0.1,{port}"))
    }

    #[test]
    fn the_native_session_needs_only_the_minimal_probe() {
        let (_listener, server) = silent_listener();
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP").into_iter().take(3).collect(),
            ..driver::DriverOutcome::default()
        });
        let mut request = request(&server, Depth::SessionValidation);
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert_eq!(
            checked(&report, CheckId::SessionValidation).coverage,
            Coverage::Passed
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![Some(driver::DRIVER_QUERY.to_string())]
        );
        assert!(report.errors.is_empty(), "{report:#?}");
        let server = report.server.unwrap();
        assert_eq!(server.version, None);
        assert_eq!(server.name, None);
        assert!(server.database.is_empty());
    }

    #[test]
    fn native_success_supersedes_preliminary_failure_for_all_transport_evidence() {
        for (transport, expected_transport, reason) in [
            (None, None, own_connection_succeeded_skip()),
            (Some("TCP"), Some("tcp"), own_connection_succeeded_skip()),
            (
                Some("Named pipe"),
                Some("namedPipe"),
                own_connection_not_tcp_skip(),
            ),
        ] {
            let row = transport.map_or_else(
                || driver_row("TCP").into_iter().take(3).collect(),
                driver_row,
            );
            let (hook, _) = fake_driver(driver::DriverOutcome {
                connected: true,
                row,
                ..driver::DriverOutcome::default()
            });
            let mut request = request("tcp:nosuchhost.invalid,1433", Depth::SessionValidation);
            request.driver = Some(hook);
            let report = run(request);
            assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
            assert_eq!(report.exit_code(), 0, "{report:#?}");
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).coverage,
                Coverage::Passed
            );
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).field("transport"),
                expected_transport
            );
            let resolution = checked(&report, CheckId::NameResolution);
            assert_eq!(resolution.coverage, Coverage::NotApplicable);
            assert_eq!(resolution.skip, Some(reason));
            assert!(!report.errors.is_empty());
            assert!(
                report.errors.iter().all(|error| error.superseded),
                "{report:#?}"
            );
        }
    }

    #[test]
    fn a_cancel_during_evidence_keeps_the_authoritative_driver_result() {
        let (_listener, server) = silent_listener();
        let canceled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = canceled.clone();
        let mut request = request(&server, Depth::SessionValidation);
        request.driver = Some(driver::DriverHook::new(move |_, _| {
            seen.store(true, Ordering::SeqCst);
            driver_failure("08001", 0, "driver connection failed")
        }));
        let report = run_until(request, &|| canceled.load(Ordering::SeqCst));
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        let check = checked(&report, CheckId::ConnectionAttempt);
        assert_ne!(check.coverage, Coverage::Skipped, "{report:#?}");
        assert!(report.errors.iter().any(|error| error.source == "driver"));
    }

    #[test]
    fn a_cancel_during_the_driver_call_marks_unstarted_session_checks_canceled() {
        let (_listener, server) = silent_listener();
        let mut request = request(&server, Depth::SessionValidation);
        request.driver = Some(driver::DriverHook::new(|_, _| {
            cancel();
            driver_failure("IM002", 0, "driver is unavailable")
        }));
        let report = run(request);
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).coverage,
            Coverage::Diagnosed
        );
        assert_eq!(
            checked(&report, CheckId::SessionValidation).skip,
            Some(Skip::Canceled)
        );
    }

    #[test]
    fn cancellation_distinguishes_an_unstarted_probe_from_completed_results() {
        for (completed, failed) in [(false, false), (true, false), (false, true)] {
            let (_listener, server) = silent_listener();
            let mut request = request(&server, Depth::SessionValidation);
            request.driver = Some(driver::DriverHook::new(move |_, _| {
                cancel();
                driver::DriverOutcome {
                    connected: true,
                    query_failed: failed,
                    row: if completed {
                        driver_row("TCP").into_iter().take(3).collect()
                    } else {
                        Vec::new()
                    },
                    records: if failed {
                        driver_failure("HYT00", 0, "actual query failure").records
                    } else {
                        Vec::new()
                    },
                    ..driver::DriverOutcome::default()
                }
            }));
            let report = run(request);
            assert_eq!(report.execution_status, ExecutionStatus::Canceled);
            let session = checked(&report, CheckId::SessionValidation);
            if completed {
                assert_eq!(session.coverage, Coverage::Passed, "{report:#?}");
            } else if failed {
                assert_eq!(session.coverage, Coverage::Inconclusive, "{report:#?}");
                assert!(
                    report
                        .errors
                        .iter()
                        .any(|e| { e.message == LocalizedText::literal("actual query failure") })
                );
            } else {
                assert_eq!(session.coverage, Coverage::Skipped, "{report:#?}");
                assert_eq!(session.skip, Some(Skip::Canceled));
                assert!(
                    !report
                        .findings
                        .iter()
                        .any(|f| f.check == CheckId::SessionValidation)
                );
            }
        }
    }

    /// sqlcmd's own driver decides the connection even when the diagnostic
    /// connection's DAC lookup fails (no SQL Server Browser answers here):
    /// once it connects, the failed lookup is set aside.
    #[test]
    fn the_driver_is_called_even_when_the_diagnostic_dac_lookup_fails() {
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            ..driver::DriverOutcome::default()
        });
        let mut request = request("admin:127.0.0.1\\example", Depth::ConnectionAttempt);
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).coverage,
            Coverage::NotApplicable,
            "{report:#?}"
        );
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).coverage,
            Coverage::Passed,
            "{report:#?}"
        );
    }

    #[test]
    fn sqlcmds_own_driver_decides_a_passed_connection() {
        let (_listener, server) = silent_listener();
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            connect_ms: 20,
            query_ms: 3,
            row: driver_row("TCP"),
            driver_name: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..driver::DriverOutcome::default()
        });
        let mut request = request(&server, Depth::SessionValidation);
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert_eq!(
            *calls.lock().unwrap(),
            [Some(driver::DRIVER_QUERY.to_string())]
        );
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        // The driver's product name is in no field of the report.
        assert_eq!(attempt.field("driver"), None);
        assert_eq!(attempt.field("transport"), Some("tcp"));
        let session = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::SessionValidation)
            .unwrap();
        assert_eq!(session.coverage, Coverage::Passed);
        assert_eq!(session.field("engineEdition"), Some("2"));
        assert!(session.field("clockOffsetMs").is_some());
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert_eq!(
            report.server.as_ref().and_then(|s| s.version.as_deref()),
            Some("17.0.4085")
        );
        assert!(
            report.limitations.iter().all(|l| !l.contains("mssql-tds")),
            "mssql-tds did not connect: {:#?}",
            report.limitations
        );
        // mssql-tds's diagnostic connection opened its transport, which the
        // silent listener accepted, and stopped there, without logging in.
        let tcp = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::TcpConnect)
            .unwrap();
        assert_eq!(tcp.coverage, Coverage::Passed, "{report:#?}");
    }

    /// The SPN is made from the endpoint the diagnostic connection opened,
    /// as the client makes it, in the form the platform takes.
    #[test]
    fn the_spn_follows_the_transport_the_diagnostic_connection_opened() {
        let target = target::parse("tcp:db01,1500").unwrap();
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1500")],
            );
        let all: Vec<&Step> = stages.list.iter().collect();
        let groups = transports(&all);
        assert_eq!(
            spn_endpoint(&target, &groups[0]),
            Some(("db01".to_string(), 1500))
        );
        let pipe = Stages::new().add(
            Stage::Pipe,
            Some(true),
            0,
            1,
            &[
                (cs::KIND, cs::KIND_NAMED_PIPE),
                (cs::PIPE_PATH, r"\\db02\pipe\sql\query"),
            ],
        );
        let all: Vec<&Step> = pipe.list.iter().collect();
        assert_eq!(
            spn_endpoint(&target, &transports(&all)[0]),
            Some(("db02".to_string(), 1433))
        );
        let shared = Stages::new().add(
            Stage::Pipe,
            Some(true),
            0,
            1,
            &[(cs::KIND, cs::KIND_SHARED_MEMORY)],
        );
        let all: Vec<&Step> = shared.list.iter().collect();
        assert_eq!(
            spn_endpoint(&target, &transports(&all)[0]),
            Some(("localhost".to_string(), 1433))
        );
        let expected = if cfg!(unix) {
            "MSSQLSvc@fe80::1"
        } else {
            "MSSQLSvc/fe80::1:1433"
        };
        assert_eq!(platform_spn("MSSQLSvc/fe80::1:1433"), expected);
    }

    #[test]
    fn a_login_the_driver_was_refused_is_not_tried_again() {
        let (_listener, server) = silent_listener();
        let (hook, calls) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let mut request = request(&server, Depth::SessionValidation);
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.coverage, Coverage::Diagnosed);
        assert_eq!(
            attempt.domain.as_ref().map(|d| d.primary),
            Some("security.authentication.sql")
        );
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        let error = report.errors.iter().find(|e| e.source == "driver").unwrap();
        assert_eq!(error.number, Some(18456));
        assert_eq!(error.sql_state.as_deref(), Some("28000"));
        assert_eq!(
            error.printed.as_deref(),
            Some(
                "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login failed for user \
                 'sa'.."
            )
        );
        // No second login: mssql-tds left no evidence errors and the check
        // has no result of a login of diagnose's own. (The handshake that
        // stops before the login is made, and holds for the time limit here.)
        assert_eq!(attempt.field("diagnosticClient"), None, "{attempt:#?}");
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.text.render("en-US").starts_with(
                    "sqlcmd's connection to the server failed: Login failed for user 'sa'."
                )),
            "{:#?}",
            report.findings
        );
        assert!(report.limitations.iter().all(|l| !l.contains("mssql-tds")));
        assert!(report.errors.iter().all(|e| !e.superseded));
    }

    /// A right password with a database that cannot be opened gets the
    /// driver's 18456 and 4060 together: the database is what failed, in
    /// either order, not the authentication. 18456 alone still is.
    #[test]
    fn a_login_refused_with_a_database_error_is_not_an_authentication_failure() {
        let (_listener, server) = silent_listener();
        let refused = || driver_failure("28000", 18456, "Login failed for user 'sa'.");
        let database = || {
            driver_failure(
                "42000",
                4060,
                "Cannot open database \"nosuchdb\" requested by the login. The login failed.",
            )
        };
        let both = |first: driver::DriverOutcome, second: driver::DriverOutcome| {
            let mut outcome = first;
            outcome.records.extend(second.records);
            outcome
        };
        for outcome in [both(refused(), database()), both(database(), refused())] {
            let (hook, calls) = fake_driver(outcome);
            let mut request = request(&server, Depth::SessionValidation);
            request.driver = Some(hook);
            let report = run(request);
            assert_eq!(calls.lock().unwrap().len(), 1);
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
            assert_eq!(attempt.domain, Some(Domain::specific("target.sqlServer")));
            assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
            assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
            let numbers: Vec<_> = report.errors.iter().filter_map(|e| e.number).collect();
            assert!(
                numbers.contains(&18456) && numbers.contains(&4060),
                "{numbers:?}"
            );
            let rendered = report::text(&report);
            assert!(
                rendered.contains("Login:     SqlPassword: succeeded"),
                "{rendered}"
            );
            assert!(
                rendered.contains("Specialist area: SQL Server"),
                "{rendered}"
            );
            assert!(!rendered.contains("SQL authentication"), "{rendered}");
            assert!(rendered.contains("Login failed for user"), "{rendered}");
            assert!(rendered.contains("Cannot open database"), "{rendered}");
        }

        // The SSPI refusal 18452 with a database error adds no limitation
        // about the login; alone it does.
        let limitation = kerberos::login_18452_limitation();
        for (outcome, expected) in [
            (driver_failure("28000", 18452, "Login failed."), true),
            (
                both(driver_failure("28000", 18452, "Login failed."), database()),
                false,
            ),
        ] {
            let (hook, _) = fake_driver(outcome);
            let mut given = request(&server, Depth::ConnectionAttempt);
            given.authentication = Authentication::Integrated;
            given.driver = Some(hook);
            let report = run_with(given, |diagnosis| diagnosis.windows = true);
            assert_eq!(report.limitations.contains(&limitation), expected);
        }
    }

    /// The finding for a failed driver connection quotes the record that
    /// decided the classification, in the driver's order, and the first
    /// message when none did; the errors keep every record in order.
    #[test]
    fn the_finding_quotes_the_driver_record_that_decided_the_classification() {
        let (_listener, server) = silent_listener();
        let records = |list: &[(&str, i32, &str)]| driver::DriverOutcome {
            connect_ms: 12,
            records: list
                .iter()
                .map(|(sql_state, native_error, message)| driver::DriverRecord {
                    sql_state: (*sql_state).to_string(),
                    native_error: *native_error,
                    severity: (*native_error > 0).then_some(14),
                    state: (*native_error > 0).then_some(1),
                    message: (*message).to_string(),
                    line: format!(
                        "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : {message}."
                    ),
                })
                .collect(),
            driver_name: Some("Microsoft ODBC Driver 18 for SQL Server".to_string()),
            ..driver::DriverOutcome::default()
        };
        const LOGIN: &str = "Login failed for user 'sa'.";
        const ATTRIBUTE: &str = "Driver's SQLSetConnectAttr failed";
        const TOKEN: &str = "Could not get a Microsoft Entra token";
        const TIMEOUT: &str = "TCP Provider: Timeout error [258].";
        let cases: Vec<(&str, Authentication, driver::DriverOutcome, &str)> = vec![
            (
                "wrong password",
                Authentication::SqlPassword {
                    user: "sa".into(),
                    password: "x".into(),
                },
                records(&[("28000", 18456, LOGIN)]),
                LOGIN,
            ),
            (
                "wrong password, then the attribute",
                Authentication::SqlPassword {
                    user: "sa".into(),
                    password: "x".into(),
                },
                records(&[("28000", 18456, LOGIN), ("HY000", 0, ATTRIBUTE)]),
                LOGIN,
            ),
            (
                "Entra token failure",
                entra_password(),
                records(&[
                    ("08001", 0, "Client unable to establish connection"),
                    ("FA004", 0, TOKEN),
                    ("HY000", 0, ATTRIBUTE),
                ]),
                TOKEN,
            ),
            (
                "missing driver",
                Authentication::Integrated,
                records(&[
                    ("HY000", 0, ATTRIBUTE),
                    ("IM002", 0, "Data source name not found"),
                ]),
                "Data source name not found",
            ),
            (
                "another server error",
                Authentication::Integrated,
                records(&[
                    ("HY000", 0, ATTRIBUTE),
                    ("42000", 233, "No process is on the other end of the pipe."),
                ]),
                "No process is on the other end of the pipe.",
            ),
            (
                "timeout",
                Authentication::Integrated,
                records(&[
                    ("08001", 0, TIMEOUT),
                    ("HY000", 0, ATTRIBUTE),
                    ("HYT00", 0, "Login timeout expired"),
                ]),
                TIMEOUT,
            ),
        ];
        for (name, authentication, outcome, quoted) in cases {
            let expected: Vec<String> = outcome.records.iter().map(|r| r.message.clone()).collect();
            let (hook, _) = fake_driver(outcome);
            let mut request = request(&server, Depth::ConnectionAttempt);
            request.login_timeout_seconds = 1;
            request.authentication = authentication;
            request.driver = Some(hook);
            let report = run(request);
            let finding = report
                .findings
                .iter()
                .find(|f| f.text.contains("sqlcmd's connection to the server failed"))
                .unwrap_or_else(|| panic!("{name}: {:#?}", report.findings));
            assert_eq!(
                finding.text.render("en-US"),
                format!("sqlcmd's connection to the server failed: {quoted}"),
                "{name}"
            );
            assert!(finding.quotes_message, "{name}: {finding:#?}");
            let messages: Vec<String> = report
                .errors
                .iter()
                .filter(|e| e.source == "driver")
                .map(|e| e.message.render("en-US"))
                .collect();
            assert_eq!(messages, expected, "{name}");
        }
    }

    /// A database SQL Server would not open (4060, 4064) is said in
    /// diagnose's own words alone, not flagged for review: the driver's exact
    /// text is in the errors, which carry the review note. 18456 alone keeps
    /// the quoted finding.
    #[test]
    fn a_database_that_cannot_be_opened_has_one_finding_in_diagnoses_own_words() {
        let (_listener, server) = silent_listener();
        let own_words = |report: &Report| -> Vec<(String, bool)> {
            // The silent server never answers the handshake diagnose makes of
            // its own: its informational finding is not the driver's.
            report
                .findings
                .iter()
                .filter(|f| {
                    !f.text.id.is_some_and(|id| {
                        id.starts_with("diagnose.finding.tls_handshake_of_diagnose")
                    })
                })
                .map(|f| (f.text.render("en-US"), f.quotes_message))
                .collect()
        };
        let run_with_records = |records: Vec<driver::DriverOutcome>| {
            let mut outcome = driver::DriverOutcome::default();
            for part in records {
                outcome.connect_ms = part.connect_ms;
                outcome.driver_name = part.driver_name;
                outcome.records.extend(part.records);
            }
            let (hook, _) = fake_driver(outcome);
            let mut request = request(&server, Depth::ConnectionAttempt);
            request.login_timeout_seconds = 1;
            request.driver = Some(hook);
            run(request)
        };
        let login = || driver_failure("28000", 18456, "Login failed for user 'sa'.");
        let own = "SQL Server accepted the login but could not open the database: it may not \
                   exist, or the login may have no access to it.";
        for (number, message) in [
            (
                4060,
                "Cannot open database \"nosuchdb\" requested by the login. The login failed.",
            ),
            (4064, "Cannot open user default database. Login failed."),
        ] {
            let report = run_with_records(vec![login(), driver_failure("42000", number, message)]);
            let findings = own_words(&report);
            // Only the own-words finding: the exact driver text is in the errors.
            assert_eq!(
                findings,
                [(own.to_string(), false)],
                "{number}: {findings:#?}"
            );
            let rendered = report::text(&report);
            assert!(
                !rendered.contains("connection to the server failed"),
                "{rendered}"
            );
            assert!(rendered.contains(message), "the errors keep it: {rendered}");
            let note = "Review error messages before sharing: they may hold names sqlcmd cannot recognize.";
            assert_eq!(rendered.matches(note).count(), 1, "{rendered}");
            assert_eq!(rendered.matches("Review findings").count(), 0, "{rendered}");
            let value: serde_json::Value =
                serde_json::from_str(&report::json(&report).unwrap()).unwrap();
            let texts: Vec<&str> = value["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|f| f["text"].as_str())
                .filter(|text| !text.starts_with("A TLS handshake made by diagnose itself"))
                .collect();
            assert_eq!(texts, [own], "{number}");
            assert_eq!(
                value["reviewBeforeSharing"],
                serde_json::json!([note]),
                "{number}"
            );
            for internal in [
                "mssql-tds",
                "diagnostic client",
                "ODBC driver",
                "authoritative",
            ] {
                assert!(!own.contains(internal));
            }
        }

        // 18456 alone keeps the quoted finding, flagged for review.
        let report = run_with_records(vec![login()]);
        assert_eq!(
            own_words(&report),
            [(
                "sqlcmd's connection to the server failed: Login failed for user 'sa'.".to_string(),
                true
            )],
            "{:#?}",
            report.findings
        );
    }

    /// A driver connection its callback could not run at all is worded by
    /// sqlcmd itself, from the catalog: the finding quotes no outside message.
    #[test]
    fn a_driver_connection_that_could_not_run_is_worded_by_sqlcmd() {
        let (_listener, server) = silent_listener();
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            failed_status: Some(-3),
            ..driver::DriverOutcome::default()
        });
        let mut request = request(&server, Depth::ConnectionAttempt);
        request.login_timeout_seconds = 1;
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(*calls.lock().unwrap(), [None]);
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.contains("sqlcmd's own connection failed"))
            .unwrap();
        assert!(
            finding
                .text
                .contains("sqlcmd's own connection could not run (status -3)"),
            "{finding:#?}"
        );
        assert!(!finding.quotes_message, "{finding:#?}");
        let error = report.errors.iter().find(|e| e.source == "driver").unwrap();
        assert_eq!(
            error.message.render("en-US"),
            "sqlcmd's own connection could not run (status -3)"
        );
        assert!(error.printed.is_none());
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
    }

    #[test]
    fn a_driver_failure_its_errors_leave_open_gets_mssql_tds_evidence() {
        let (_listener, server) = silent_listener();
        let (hook, _) = fake_driver(driver_failure("08001", 0, "TCP Provider: Error code 0x102"));
        let mut request = request(&server, Depth::SessionValidation);
        request.login_timeout_seconds = 1;
        request.driver = Some(hook);
        let report = run(request);
        let attempts: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.id == CheckId::ConnectionAttempt)
            .collect();
        assert_eq!(attempts.len(), 1, "{:#?}", report.checks);
        assert!(attempts[0].coverage.failed());
        // sqlcmd's driver made the attempt: mssql-tds's login is evidence only.
        assert!(
            report.limitations.iter().all(|l| !l.contains("mssql-tds")),
            "{:#?}",
            report.limitations
        );
        let driver = report.errors.iter().find(|e| e.source == "driver").unwrap();
        assert!(!driver.superseded);
        // The evidence login's own errors are not recorded: the driver's are
        // the report's, and the login's facts are in the check.
        assert!(
            report.errors.iter().all(|e| e.source == "driver"),
            "{:#?}",
            report.errors
        );
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        let session = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::SessionValidation)
            .unwrap();
        assert_eq!(
            session.skip,
            Some(Skip::BlockedBy(CheckId::ConnectionAttempt))
        );
    }

    #[test]
    fn a_diagnosed_driver_rejection_survives_a_supplemental_timeout() {
        let (_listener, server) = silent_listener();
        let mut refused = driver_failure(
            "42000",
            17892,
            "Logon failed for login 'sa' due to trigger execution.",
        );
        refused.records[0].severity = None;
        refused.records[0].state = None;
        let (hook, calls) = fake_driver(refused);
        let mut request = request(&server, Depth::SessionValidation);
        request.login_timeout_seconds = 1;
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        let attempts: Vec<&Check> = report
            .checks
            .iter()
            .filter(|c| c.id == CheckId::ConnectionAttempt)
            .collect();
        assert_eq!(attempts.len(), 1, "{report:#?}");
        let attempt = attempts[0];
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain.as_ref().map(|d| d.primary),
            Some("target.sqlServer")
        );
        assert_eq!(attempt.field("diagnosticClient"), Some("failed"));
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        let driver = report.errors.iter().find(|e| e.source == "driver").unwrap();
        assert_eq!(driver.number, Some(17892));
        assert_eq!(driver.sql_state.as_deref(), Some("42000"));
        assert!(!driver.superseded);
        assert!(
            report.errors.iter().all(|e| e.source == "driver"),
            "{:#?}",
            report.errors
        );
        let session = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::SessionValidation)
            .unwrap();
        assert_eq!(
            session.skip,
            Some(Skip::BlockedBy(CheckId::ConnectionAttempt))
        );
    }

    /// The limitation that the attempt is mssql-tds's, not the ODBC driver's,
    /// is given only when mssql-tds made the attempt: when sqlcmd's own
    /// driver made it, mssql-tds's login is evidence only.
    #[test]
    fn the_mssql_tds_limitation_is_given_only_when_mssql_tds_made_the_attempt() {
        let limitation = |driver: Option<driver::DriverHook>| {
            let (_listener, server) = silent_listener();
            let mut request = request(&server, Depth::SessionValidation);
            request.login_timeout_seconds = 1;
            request.driver = driver;
            let report = run(request);
            let attempt = report
                .checks
                .iter()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            assert!(attempt.coverage.failed(), "{report:#?}");
            report
                .limitations
                .iter()
                .any(|l| l.contains("This connection attempt is diagnose's own"))
        };
        assert!(limitation(None));
        let (hook, calls) =
            fake_driver(driver_failure("08001", 0, "TCP Provider: Error code 0x102"));
        assert!(!limitation(Some(hook)));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    /// The driver found another transport (named pipes, after the name did not
    /// resolve for TCP): the TCP path was not sqlcmd's path.
    #[cfg(windows)]
    #[test]
    fn with_the_driver_the_tcp_path_it_did_not_use_does_not_count() {
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("Named pipe"),
            ..driver::DriverOutcome::default()
        });
        let mut request = request("nosuchhost.invalid", Depth::SessionValidation);
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        let resolution = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::NameResolution)
            .unwrap();
        assert_eq!(resolution.coverage, Coverage::NotApplicable);
        assert!(
            report.errors.iter().all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.field("transport"), Some("namedPipe"));
    }

    /// A named instance whose port SQL Server Browser did not give, which
    /// sqlcmd's own driver reached over named pipes: the port is not asked
    /// for, as the TCP path was not sqlcmd's path.
    #[cfg(windows)]
    #[test]
    fn with_the_driver_over_pipes_no_port_is_asked_for() {
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("Named pipe"),
            ..driver::DriverOutcome::default()
        });
        let mut request = request(
            r"127.0.0.1\NoSuchDiagnoseInstance",
            Depth::SessionValidation,
        );
        request.driver = Some(hook);
        let report = run(request);
        let lookup = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::InstanceResolution)
            .unwrap();
        assert_eq!(lookup.coverage, Coverage::NotApplicable, "{report:#?}");
        assert_eq!(lookup.field(REQUIRES), None);
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.text.contains("port explicitly")),
            "{:#?}",
            report.findings
        );
    }

    /// A live server, when `MSSQL_SQLCMD_DIAGNOSTICS_SERVER` names one: a driver
    /// that cannot connect where mssql-tds can does not establish a root cause.
    #[test]
    fn a_live_server_mssql_tds_reaches_does_not_prove_a_driver_root_cause() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SERVER") else {
            return;
        };
        let (hook, _) = fake_driver(driver_failure(
            "08001",
            0,
            "SSL Provider: The certificate chain was issued by an authority that is not trusted",
        ));
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        live.login_timeout_seconds = 15;
        live.driver = Some(hook);
        let report = run(live);
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain,
            Some(Domain::undetermined(&[
                "client.driver",
                "connectivity.network",
                "target.sqlServer",
            ]))
        );
        assert!(
            report.findings.iter().all(|f| !f
                .text
                .contains("This difference does not establish the cause")),
            "{:#?}",
            report.findings
        );
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
        assert!(report.server.is_none());
    }

    /// A live server, when MSSQL_SQLCMD_DIAGNOSTICS_SERVER names one: when
    /// SQL Server refuses sqlcmd's own connection (a logon trigger, error
    /// 17892) but accepts mssql-tds's, the server is the area, not the driver.
    #[test]
    fn a_live_server_that_refuses_only_sqlcmd_is_the_area() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SERVER") else {
            return;
        };
        // As sqlcmd's driver gives it at login: no severity.
        let mut refused = driver_failure(
            "42000",
            17892,
            "Logon failed for login 'sa' due to trigger execution.",
        );
        refused.records[0].severity = None;
        refused.records[0].state = None;
        let (hook, _) = fake_driver(refused);
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        live.login_timeout_seconds = 15;
        live.driver = Some(hook);
        let report = run(live);
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain.as_ref().map(|d| d.primary),
            Some("target.sqlServer")
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Suspected && f.text.contains("logon trigger")),
            "{:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.text.contains("SQLCMD") && !f.text.contains("application name")),
            "{:#?}",
            report.findings
        );
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(attempt.field("diagnosticClient"), Some("connected"));
        let text = report::text(&report);
        assert!(text.contains("pre-login"), "{text}");
        assert!(!text.contains("diagnose's own check:"), "{text}");
        // sqlcmd's own connection made the attempt, not diagnose.
        assert!(
            !text.contains("This connection attempt is diagnose's own"),
            "{text}"
        );
    }

    #[test]
    fn a_live_ipv6_server_passes_with_and_without_a_prefix() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_IPV6") else {
            return;
        };
        for target in [server.clone(), format!("tcp:{server}")] {
            let mut live = request(&target, Depth::SessionValidation);
            live.authentication = Authentication::SqlPassword {
                user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
                password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
            };
            let report = run(live);
            assert_eq!(
                report.outcome,
                DiagnosticOutcome::Passed,
                "{target}: {report:#?}"
            );
        }
    }

    #[test]
    #[ignore]
    fn print_diagnose_text_for_environment_locale() {
        let sqlcmd_lang = std::env::var("SQLCMD_LANG").ok();
        let lc_all = std::env::var("LC_ALL").ok();
        let lc_messages = std::env::var("LC_MESSAGES").ok();
        let lang = std::env::var("LANG").ok();
        let locale = crate::i18n::resolve_from_env_values(
            sqlcmd_lang.as_deref(),
            lc_all.as_deref(),
            lc_messages.as_deref(),
            lang.as_deref(),
            None,
        );
        println!("resolved locale: {locale}");
        let report = run(request("tcp:127.0.0.1,1", Depth::NetworkReachability));
        println!("{}", report::text_in(&report, locale));
    }

    /// A live server, when `MSSQL_SQLCMD_DIAGNOSTICS_SERVER` names one (with
    /// `..._USER` and `..._PASSWORD`): every check passes, through session
    /// validation.
    #[test]
    fn a_live_server_passes_every_check() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SERVER") else {
            return;
        };
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        live.login_timeout_seconds = 15;
        let report = run(live);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        let session = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::SessionValidation)
            .unwrap();
        assert_eq!(session.coverage, Coverage::Passed);
        assert!(report.server.as_ref().unwrap().target_type().is_some());
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert_eq!(session.field("clockOffsetMs"), None);
        assert_eq!(session.field("loginCompleted"), None);
        assert_eq!(session.field("lastSuccessfulOperation"), None);
        assert_eq!(session.field("retries"), Some("0"));
        assert_eq!(session.field("transportLoss"), None);
        for id in [
            CheckId::NameResolution,
            CheckId::TcpConnect,
            CheckId::ConnectionAttempt,
            CheckId::SessionValidation,
        ] {
            let check = report.checks.iter().find(|c| c.id == id).unwrap();
            // An address literal needs no lookup, so has no time limit.
            let expected = (check.field("result") != Some("addressLiteral")).then_some(15_000);
            assert_eq!(check.deadline_ms, expected, "{id:?}");
        }
        assert_eq!(report.tracing_guide, None);
    }

    #[test]
    fn driver_tracing_is_suggested_only_where_the_client_sees_no_further() {
        let guide = |id: CheckId, coverage: Coverage| {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            diagnosis.checks.push(Check::new(id, coverage));
            diagnosis.finish(0, 0).tracing_guide
        };
        for coverage in [Coverage::Inconclusive, Coverage::Classified] {
            assert_eq!(
                guide(CheckId::ConnectionAttempt, coverage),
                Some(TRACING_GUIDE)
            );
            assert_eq!(
                guide(CheckId::SessionValidation, coverage),
                Some(TRACING_GUIDE)
            );
        }
        assert_eq!(guide(CheckId::ConnectionAttempt, Coverage::Diagnosed), None);
        assert_eq!(guide(CheckId::ConnectionAttempt, Coverage::Passed), None);
        assert_eq!(guide(CheckId::TcpConnect, Coverage::Inconclusive), None);
    }

    #[test]
    fn only_a_diagnosed_check_makes_the_specialist_area_diagnosed() {
        let domain = |coverage: Coverage| {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            let mut check = Check::new(CheckId::ConnectionAttempt, coverage);
            check.domain = Some(Domain::specific("security.authentication.sql"));
            diagnosis.checks.push(check);
            diagnosis.finish(0, 0).domain.unwrap()
        };
        assert!(domain(Coverage::Diagnosed).diagnosed);
        assert!(!domain(Coverage::Classified).diagnosed);
        assert!(!domain(Coverage::Inconclusive).diagnosed);
    }
    /// A live LocalDB instance, when `MSSQL_SQLCMD_DIAGNOSTICS_LOCALDB` names
    /// one: connected to as the client does (no encryption), it passes through
    /// session validation, the TCP checks not applying.
    #[cfg(windows)]
    #[test]
    fn a_live_localdb_instance_passes() {
        let Ok(instance) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_LOCALDB") else {
            return;
        };
        let mut localdb = request(&format!("(localdb)\\{instance}"), Depth::SessionValidation);
        localdb.authentication = Authentication::Integrated;
        let report = run(localdb);
        for check in &report.checks {
            assert!(
                matches!(check.coverage, Coverage::Passed | Coverage::NotApplicable),
                "{:?}: {report:#?}",
                check.id
            );
        }
        assert_eq!(report.exit_code(), 0, "{report:#?}");
    }
    /// The attempt ends at the check's time limit, whatever the client's own
    /// (whole-second, rounded-up) limits would allow.
    #[test]
    fn the_attempt_ends_at_the_time_limit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let started = Instant::now();
        let hung = runtime.block_on(bounded(
            Duration::from_millis(50),
            15,
            std::future::pending::<Result<(), Error>>(),
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        // The bound that expired, not only the time limit it was set
        // around, in sqlcmd's own words: from the catalog.
        let expired = hung.unwrap_err();
        let text = expired.text();
        assert_eq!(
            text.render("en-US"),
            "the connection attempt did not finish within 50 ms, the bound set around its \
             15 s time limit"
        );
        let pseudo = text.render("qps-ploc");
        assert!(
            pseudo.starts_with("[!!!") && pseudo.contains("50"),
            "{pseudo}"
        );
        // The error the attempt ends on carries the same English.
        assert!(matches!(own_timeout(&text), Error::TimeoutError(_)));
        assert!(
            own_timeout(&text)
                .to_string()
                .contains("did not finish within 50 ms, the bound set around its 15 s"),
        );
        // `-l 5`: the bound is 11 s.
        let mut five = request("tcp:db01,1433", Depth::NetworkReachability);
        five.login_timeout_seconds = 5;
        assert_eq!(five.attempt_bound(), Duration::from_secs(11));
        let text = BoundExpired {
            bound: five.attempt_bound(),
            limit_s: 5,
        }
        .text()
        .render("en-US");
        assert!(
            text.contains("within 11 s, the bound set around its 5 s time limit"),
            "{text}"
        );
        let done = runtime.block_on(bounded(Duration::from_secs(5), 15, async {
            Ok::<_, Error>(7)
        }));
        assert_eq!(done.unwrap().unwrap(), 7);
    }
    #[cfg(windows)]
    #[test]
    fn a_localdb_resolution_failure_does_not_replace_the_driver_result() {
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            ..driver::DriverOutcome::default()
        });
        let mut request = request(
            "(localdb)\\NoSuchDiagnoseInstance",
            Depth::ConnectionAttempt,
        );
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).coverage,
            Coverage::Passed
        );
        assert!(
            report.errors.iter().all(|error| error.superseded),
            "{report:#?}"
        );
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.check != CheckId::ConnectionAttempt),
            "{report:#?}"
        );
    }

    /// LocalDB is resolved before the attempt (on a thread of its own); an
    /// instance that does not exist, or no LocalDB at all, fails the attempt.
    #[cfg(windows)]
    #[test]
    fn a_localdb_instance_that_does_not_exist_fails_the_attempt() {
        let report = run(request(
            "(localdb)\\NoSuchDiagnoseInstance",
            Depth::ConnectionAttempt,
        ));
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.skip, None, "{report:#?}");
        assert_ne!(attempt.coverage, Coverage::Passed, "{report:#?}");
        assert!(!report.errors.is_empty());
        // No pipe was reached: the driver's network summary closes the errors.
        assert_eq!(
            report.errors.last().and_then(|e| e.code.as_deref()),
            Some("networkRelatedError"),
            "{:#?}",
            report.errors
        );
    }

    /// `lpc:` with a named instance opens that instance's shared memory
    /// directly, as the driver does: no SQL Server Browser lookup and no TCP.
    /// An instance that does not exist is the driver's shared-memory error.
    #[cfg(windows)]
    #[test]
    fn a_shared_memory_named_instance_is_opened_without_sql_server_browser() {
        let report = run(request(
            "lpc:(local)\\NoSuchDiagnoseInstance",
            Depth::ConnectionAttempt,
        ));
        let check = |id| report.checks.iter().find(|c| c.id == id).unwrap();
        assert_eq!(
            check(CheckId::InstanceResolution).skip,
            Some(not_tcp_skip()),
            "{report:#?}"
        );
        assert_ne!(
            check(CheckId::ConnectionAttempt).coverage,
            Coverage::Passed,
            "{report:#?}"
        );
        let texts: Vec<_> = report
            .errors
            .iter()
            .filter_map(|e| e.text.as_ref().map(|t| t.render("en-US")))
            .collect();
        assert_eq!(
            texts.first().map(String::as_str),
            Some("Shared Memory Provider: Could not open a connection to SQL Server [2]. "),
            "{:#?}",
            report.errors
        );
        assert_eq!(
            report.errors.last().and_then(|e| e.code.as_deref()),
            Some("networkRelatedError")
        );
    }

    /// A cancel counts only for the run in progress: one with no run is not
    /// kept, one during the run is never cleared by it, and none is carried
    /// into the next run.
    #[test]
    fn a_cancel_counts_only_for_the_run_in_progress() {
        let _only = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        end_run();
        assert!(
            !cancel_seen(STATE.load(Ordering::SeqCst)),
            "no run was in progress"
        );
        begin_run();
        assert!(!cancel_requested());
        cancel();
        assert!(cancel_requested(), "the run in progress is canceled");
        cancel();
        assert!(cancel_requested());
        end_run();
        assert!(!cancel_requested());
        // A cancel that read the state during one run, but lands after the
        // next has started, does not cancel the next.
        begin_run();
        let seen = STATE.load(Ordering::SeqCst);
        end_run();
        begin_run();
        assert!(!cancel_seen(seen), "a late cancel for an earlier run");
        assert!(!cancel_requested(), "not carried into the next run");
        end_run();
    }
    /// A canceled run keeps what finished, skips the rest as canceled, and
    /// reports itself canceled (exit code 4).
    #[test]
    fn a_canceled_run_reports_what_it_reached() {
        // A name that needs a lookup: the diagnosis is waiting when it is canceled.
        let report = run_until(
            request("tcp:canceled-run.invalid,1433", Depth::SessionValidation),
            &|| true,
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(report.exit_category(), ExitCategory::Canceled);
        assert_eq!(report.exit_code(), 4);
        // Every check at the depth is accounted for, once.
        assert_eq!(report.checks.len(), CheckId::ORDER.len(), "{report:#?}");
        for id in CheckId::ORDER {
            let check = report.checks.iter().find(|c| c.id == id).unwrap();
            // What the client finished stands; what it did not is canceled.
            assert!(
                matches!(
                    check.skip,
                    None | Some(Skip::Canceled | Skip::NotApplicable(_))
                ),
                "{check:#?}"
            );
            assert!(!check.coverage.failed(), "{check:#?}");
        }
        assert!(
            report.checks.iter().any(|c| c.skip == Some(Skip::Canceled)),
            "{report:#?}"
        );
    }
    /// The dedicated administrator connection goes over TCP to port 1434, so
    /// its name resolution and TCP connect run against that port. Where port
    /// 1434 does not connect, the client then asks SQL Server Browser for the
    /// default instance's DAC port: when the Browser gives none, port 1434
    /// stays the TCP path.
    #[test]
    fn the_admin_connection_is_checked_on_port_1434() {
        let connected = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1434")],
            );
        let no_dac_port = default_dac_stages(Some(false), &[RESOLVED, (cs::RESULT, "noAnswer")]);
        let failed = Ended::Failed(Error::ConnectionError("no answer".to_string()));
        for (stages, ended, tcp_coverage) in [
            (connected, Ended::Stopped, Coverage::Passed),
            (no_dac_port, failed, Coverage::Diagnosed),
        ] {
            let report = observed(
                request("admin:db01", Depth::NetworkReachability),
                stages,
                ended,
            );
            assert_eq!(
                checked(&report, CheckId::NameResolution).coverage,
                Coverage::Passed,
                "{report:#?}"
            );
            let tcp = checked(&report, CheckId::TcpConnect);
            assert_eq!(tcp.coverage, tcp_coverage, "{report:#?}");
            assert_eq!(tcp.field("port"), Some("1434"), "{report:#?}");
            assert!(tcp.attempts.iter().all(|a| a.port == 1434), "{tcp:#?}");
            let lookup = checked(&report, CheckId::InstanceResolution);
            if tcp_coverage == Coverage::Passed {
                assert_eq!(lookup.coverage, Coverage::NotApplicable, "{report:#?}");
            } else {
                assert_eq!(lookup.field(BROWSER_REQUEST), Some("dac"), "{report:#?}");
                assert_eq!(lookup.field("instance"), None);
            }
        }
    }
    /// A named instance whose port SQL Server Browser does not give: nothing
    /// that needs a port is tried, and the findings state evidence only, no
    /// advice (FR-012), but for the request for an explicit `host,port`
    /// (FR-067).
    #[test]
    fn a_named_instance_without_a_port_asks_only_for_the_port() {
        let report = run(request(
            "127.0.0.1\\NoSuchDiagnoseInstance",
            Depth::NetworkReachability,
        ));
        let check = |id: CheckId| report.checks.iter().find(|c| c.id == id).unwrap();
        let lookup = check(CheckId::InstanceResolution);
        assert_ne!(lookup.coverage, Coverage::Passed);
        assert_eq!(lookup.field(REQUIRES), Some(REQUIRES_EXPLICIT_PORT));
        assert_eq!(check(CheckId::TcpConnect).skip, Some(Skip::PortRequired));
        let (request, evidence): (Vec<&Finding>, Vec<&Finding>) =
            report.findings.iter().partition(|f| {
                f.text
                    .render("en-US")
                    .starts_with("Give the instance's port explicitly")
            });
        assert_eq!(request.len(), 1, "{:#?}", report.findings);
        assert!(
            request[0].text.contains("-S 127.0.0.1,<port>"),
            "{}",
            request[0].text
        );
        assert!(!evidence.is_empty());
        for finding in evidence {
            for advice in ["give ", "explicit", "Verify", "Ensure", "should", "Contact"] {
                assert!(!finding.text.contains(advice), "{}", finding.text);
            }
        }
    }
    /// A named instance's DAC port comes from SQL Server Browser's DAC
    /// request: without an answer no port is guessed, none is asked for
    /// (`admin:` takes none), and nothing past it is checked.
    #[test]
    fn a_named_instance_admin_connection_is_not_guessed() {
        let report = run(request("admin:127.0.0.1\\INST", Depth::SessionValidation));
        let check = |id: CheckId| report.checks.iter().find(|c| c.id == id).unwrap();
        let lookup = check(CheckId::InstanceResolution);
        assert_ne!(lookup.coverage, Coverage::Passed, "{report:#?}");
        assert!(lookup.field("result").is_some(), "{lookup:#?}");
        assert_eq!(lookup.field(BROWSER_REQUEST), Some("dac"));
        assert_eq!(lookup.field("instance"), Some("INST"));
        assert_eq!(lookup.field(REQUIRES), None);
        for id in [
            CheckId::TcpConnect,
            CheckId::ConnectionAttempt,
            CheckId::SessionValidation,
        ] {
            assert_eq!(
                check(id).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{id:?}"
            );
        }
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.text.render("en-US").starts_with(
                    "SQL Server Browser on 127.0.0.1 gave no dedicated administrator"
                )),
            "{:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.text.contains("port explicitly")),
            "{:#?}",
            report.findings
        );
        assert!(report.limitations.is_empty(), "{:#?}", report.limitations);
        assert_eq!(report.exit_code(), 2, "{report:#?}");
    }

    /// An instance name longer than a SQL Server Browser request carries
    /// (32 bytes in the system code page) is not sent: instance resolution
    /// is the input's failure, not the Browser's, asks for no port, and
    /// blocks the checks after it. The errors read as the driver words a
    /// failed lookup.
    #[test]
    fn an_instance_name_too_long_for_a_browser_request_is_the_inputs_failure() {
        let long = "A".repeat(33);
        for (server, lookup_error) in [
            (
                format!("admin:127.0.0.1\\{long}"),
                "An error occurred while obtaining the dedicated administrator connection (DAC) \
                 port.",
            ),
            (
                format!("tcp:127.0.0.1\\{long}"),
                "Error Locating Server/Instance Specified",
            ),
        ] {
            let report = run(request(&server, Depth::SessionValidation));
            let lookup = checked(&report, CheckId::InstanceResolution);
            assert_eq!(
                lookup.coverage,
                Coverage::Diagnosed,
                "{server}: {report:#?}"
            );
            assert_eq!(lookup.field("result"), Some("instanceNameTooLong"));
            assert_eq!(lookup.field(REQUIRES), None);
            assert_eq!(
                lookup.domain,
                Some(Domain::specific("client.inputConfiguration"))
            );
            for id in [
                CheckId::TcpConnect,
                CheckId::ConnectionAttempt,
                CheckId::SessionValidation,
            ] {
                assert_eq!(
                    checked(&report, id).skip,
                    Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                    "{server}: {id:?}"
                );
            }
            let findings: Vec<String> = report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .collect();
            assert_eq!(
                findings,
                [format!(
                    "The instance name {long} is longer than a SQL Server Browser request \
                     carries (32 bytes in the system code page), so no request was sent to SQL \
                     Server Browser on 127.0.0.1."
                )],
                "{server}"
            );
            let text = report::text(&report);
            assert!(
                text.contains(&format!(
                    "127.0.0.1\\{long}: instance name too long for a SQL Server Browser request"
                )),
                "{text}"
            );
            let errors = error_lines(&text);
            assert_eq!(errors.len(), 2, "{text}");
            assert!(errors[0].contains(lookup_error), "{text}");
            assert!(errors[1].contains("A network-related"), "{text}");
            assert_eq!(report.exit_code(), 1, "{server}");
        }
    }

    /// A default instance's dedicated administrator connection to db01: port
    /// 1434 refused, then SQL Server Browser's DAC lookup for `MSSQLServer`,
    /// ended (`ok`) with `lookup`'s details. A lookup that resolved the name
    /// lists its addresses there (see [`RESOLVED`]).
    fn default_dac_stages(ok: Option<bool>, lookup: &[(&'static str, &'static str)]) -> Stages {
        refused_default_dac_stages(&[], ok, lookup)
    }

    /// [`default_dac_stages`], with port 1434's resolver failing and the
    /// client going on with the address its DNS cache kept, which refused.
    fn cached_default_dac_stages(
        ok: Option<bool>,
        lookup: &[(&'static str, &'static str)],
    ) -> Stages {
        refused_default_dac_stages(
            &[
                (cs::SOURCE, cs::SOURCE_FALLBACK_CACHE),
                (cs::OS_ERROR, "11001"),
                (cs::IO_KIND, "Uncategorized"),
                (cs::ERROR, "No such host is known. (os error 11001)"),
            ],
            ok,
            lookup,
        )
    }

    /// [`default_dac_stages`], with `resolving`'s details added to port
    /// 1434's resolving.
    fn refused_default_dac_stages(
        resolving: &[(&'static str, &'static str)],
        ok: Option<bool>,
        lookup: &[(&'static str, &'static str)],
    ) -> Stages {
        let mut dns = vec![(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")];
        dns.extend_from_slice(resolving);
        let refused = Stages::new().add(Stage::Dns, Some(true), 0, 1, &dns).add(
            Stage::Tcp,
            Some(false),
            1,
            2,
            &[
                (cs::ADDRESS, "10.0.0.1"),
                (cs::PORT, "1434"),
                (cs::OS_ERROR, "10061"),
                (cs::IO_KIND, "ConnectionRefused"),
                (cs::ERROR, "refused"),
            ],
        );
        then_default_dac_lookup(refused, 2, ok, lookup)
    }

    /// [`default_dac_stages`], with port 1434's name not resolving (it
    /// resolves again for the lookup, which lists the addresses).
    fn unresolved_default_dac_stages(
        ok: Option<bool>,
        lookup: &[(&'static str, &'static str)],
    ) -> Stages {
        let unresolved = Stages::new().add(
            Stage::Dns,
            Some(false),
            0,
            1,
            &[
                (cs::HOST, "db01"),
                (cs::OS_ERROR, "11001"),
                (cs::ERROR, "No such host is known. (os error 11001)"),
            ],
        );
        then_default_dac_lookup(unresolved, 1, ok, lookup)
    }

    /// `stages`, then SQL Server Browser's DAC lookup for db01's
    /// `MSSQLServer`, from `at` ms for 3 ms, ended (`ok`) with `lookup`'s
    /// details.
    fn then_default_dac_lookup(
        stages: Stages,
        at: u64,
        ok: Option<bool>,
        lookup: &[(&'static str, &'static str)],
    ) -> Stages {
        let mut details = vec![
            (cs::SERVER, "db01"),
            (cs::INSTANCE, "MSSQLServer"),
            (cs::REQUEST, cs::REQUEST_DAC),
        ];
        details.extend_from_slice(lookup);
        stages.add(Stage::InstanceLookup, ok, at, at + 3, &details)
    }

    /// The addresses a lookup that resolved db01 records.
    const RESOLVED: (&str, &str) = (cs::ADDRESSES, "10.0.0.1");

    fn error_lines(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|l| l.trim_start().starts_with("Sqlcmd: Error:"))
            .collect()
    }

    /// A named instance's DAC port, from SQL Server Browser's DAC request, is
    /// the TCP path's port.
    #[test]
    fn a_named_instance_admin_connection_connects_to_its_dac_port() {
        let stages = Stages::new()
            .add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "INST"),
                    (cs::REQUEST, cs::REQUEST_DAC),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PORT, "1500"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                3,
                4,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                4,
                5,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1500")],
            );
        let report = observed(
            request(r"admin:db01\INST", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(lookup.field(BROWSER_REQUEST), Some("dac"));
        assert_eq!(lookup.field("port"), Some("1500"));
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(tcp.field("port"), Some("1500"));
        assert!(report.findings.is_empty(), "{:#?}", report.findings);
        let text = report::text(&report);
        assert!(text.contains(r"db01\INST: DAC port 1500"), "{text}");
    }

    /// An answer to the DAC request that is not a DAC port: evidence about
    /// the Browser, reported as SNI reports it (error 43), with no port asked
    /// for and no timeout line.
    #[test]
    fn a_named_instance_dac_answer_that_is_not_a_port_is_sni_error_43() {
        let stages = Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            3,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "INST"),
                (cs::REQUEST, cs::REQUEST_DAC),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::RESULT, "invalidResponse"),
                (
                    cs::ERROR,
                    "SQL Server Browser's DAC answer is 5 bytes, not 6",
                ),
            ],
        );
        let report = observed(
            request(r"admin:db01\INST", Depth::SessionValidation),
            stages,
            Ended::Failed(Error::ConnectionError("no DAC port".to_string())),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(lookup.field("result"), Some("invalidResponse"));
        assert_eq!(lookup.field(REQUIRES), None);
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::BlockedBy(CheckId::InstanceResolution))
        );
        let text = report::text(&report);
        assert!(text.contains(r"db01\INST: no DAC port"), "{text}");
        let errors = error_lines(&text);
        assert_eq!(errors.len(), 2, "{text}");
        assert!(
            errors[0].contains(
                "An error occurred while obtaining the dedicated administrator connection (DAC) \
                 port. Make sure that SQL Browser is running, or check the error log for the \
                 port number [xFFFFFFFF]."
            ),
            "{text}"
        );
        assert!(errors[1].contains("A network-related"), "{text}");
    }

    /// The DAC lookup's failures keep their classes: no answer, and a time
    /// limit spent on it, are inconclusive, with the timeout line; a request
    /// this computer would not send makes the run partial; a name that does
    /// not resolve is name resolution's. None asks for a port, and each
    /// reads as SNI's error 43.
    #[test]
    fn a_named_instance_dac_lookup_keeps_its_failure_classes() {
        const NOT_OBTAINED: &str = "SQL Server Network Interfaces: An error occurred while \
             obtaining the dedicated administrator connection (DAC) port.";
        let lookup = |ok: Option<bool>, details: &[(&'static str, &'static str)]| {
            let mut all = vec![
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "INST"),
                (cs::REQUEST, cs::REQUEST_DAC),
            ];
            all.extend_from_slice(details);
            Stages::new().add(Stage::InstanceLookup, ok, 0, 2000, &all)
        };
        let failed = || Ended::Failed(Error::ConnectionError("no DAC port".to_string()));
        let dac = || request(r"admin:db01\INST", Depth::SessionValidation);
        let no_port_asked = |report: &Report| {
            assert_eq!(
                checked(report, CheckId::InstanceResolution).field(REQUIRES),
                None
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| !f.text.contains("port explicitly")),
                "{:#?}",
                report.findings
            );
        };

        for (stages, ended, result) in [
            (
                lookup(
                    Some(false),
                    &[(cs::ADDRESSES, "10.0.0.1"), (cs::RESULT, "noAnswer")],
                ),
                failed(),
                "noAnswer",
            ),
            (
                lookup(None, &[(cs::ADDRESSES, "10.0.0.1")]),
                timed_out(),
                "timedOut",
            ),
        ] {
            let report = observed(dac(), stages, ended);
            let check = checked(&report, CheckId::InstanceResolution);
            assert_eq!(check.coverage, Coverage::Inconclusive, "{report:#?}");
            assert_eq!(check.field("result"), Some(result));
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{result}"
            );
            no_port_asked(&report);
            let text = report::text(&report);
            assert!(text.contains(NOT_OBTAINED), "{text}");
            assert!(text.contains("Login timeout expired"), "{text}");
        }

        let report = observed(
            dac(),
            lookup(
                Some(false),
                &[(cs::RESULT, "socketFailed"), (cs::OS_ERROR, "10055")],
            ),
            failed(),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.contains("did not let sqlcmd ask SQL Server Browser")),
            "{:#?}",
            report.limitations
        );
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::BlockedBy(CheckId::InstanceResolution))
        );
        no_port_asked(&report);
        assert!(report::text(&report).contains(NOT_OBTAINED));

        let report = observed(
            dac(),
            lookup(
                Some(false),
                &[
                    (cs::RESULT, "nameResolutionFailed"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known."),
                ],
            ),
            failed(),
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("result"),
            Some("notFound")
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).skip,
            Some(Skip::BlockedBy(CheckId::NameResolution))
        );
        let text = report::text(&report);
        let errors = error_lines(&text);
        assert!(errors[0].contains(NOT_OBTAINED), "{text}");
        assert!(!text.contains("Error Locating Server"), "{text}");
    }

    /// Port 1434 refused and SQL Server Browser gave no DAC port: SNI
    /// reports the lookup's failure (error 43), not port 1434's, whose
    /// error is kept, superseded, and the lookup blocks the checks after it.
    /// Refused away from the loopback address, the DAC may be accepted only
    /// on it.
    #[test]
    fn a_default_dac_lookup_that_fails_is_reported_instead_of_port_1434() {
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            default_dac_stages(Some(false), &[RESOLVED, (cs::RESULT, "noAnswer")]),
            Ended::Failed(Error::ConnectionError("no answer".to_string())),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(lookup.field(BROWSER_REQUEST), Some("dac"));
        assert_eq!(lookup.field("instance"), None);
        assert_eq!(lookup.field("result"), Some("noAnswer"));
        assert_eq!(lookup.field(REQUIRES), None);
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(tcp.field("port"), Some("1434"));
        for id in [CheckId::ConnectionAttempt, CheckId::SessionValidation] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{id:?}: {report:#?}"
            );
        }
        let port_1434: Vec<&ErrorRecord> = report
            .errors
            .iter()
            .filter(|e| e.check == CheckId::TcpConnect)
            .collect();
        assert!(
            !port_1434.is_empty() && port_1434.iter().all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        let rendered: Vec<String> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            rendered.iter().any(|f| f.starts_with(
                "Port 1434 did not connect, and SQL Server Browser on db01 gave no other \
                 dedicated administrator connection (DAC) port for the default instance: "
            )),
            "{rendered:#?}"
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Suspected
                    && f.text.contains("'remote admin connections'")),
            "{rendered:#?}"
        );
        let text = report::text(&report);
        assert!(text.contains("db01: no DAC port"), "{text}");
        let errors = error_lines(&text);
        assert_eq!(errors.len(), 3, "{text}");
        assert!(
            errors.iter().any(|l| l.contains(
                "An error occurred while obtaining the dedicated administrator connection (DAC) \
                 port."
            )),
            "{text}"
        );
        assert!(
            errors.iter().any(|l| l.contains("Login timeout expired")),
            "{text}"
        );
        assert!(errors[2].contains("A network-related"), "{text}");
        assert!(!text.contains("TCP Provider"), "{text}");
    }

    /// Port 1434 refused after its name resolved, and then the DAC lookup's
    /// own resolving failed (another resolution of the same name, within the
    /// Browser's time limit): name resolution passed, so the lookup reports
    /// its failure itself, worded as SNI's error 43, rather than deferring
    /// to name resolution and leaving no error current.
    #[test]
    fn a_default_dac_lookup_that_cannot_resolve_the_name_again_reports_it() {
        const NOT_OBTAINED: &str = "SQL Server Network Interfaces: An error occurred while \
             obtaining the dedicated administrator connection (DAC) port.";
        let not_found = || {
            default_dac_stages(
                Some(false),
                &[
                    (cs::RESULT, "nameResolutionFailed"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known. (os error 11001)"),
                ],
            )
        };
        let failed = || Ended::Failed(Error::ConnectionError("no DAC port".to_string()));
        for (stages, ended, result, problem, timeout_line) in [
            (
                not_found(),
                failed(),
                "nameResolutionFailed",
                "the server name did not resolve: No such host is known",
                false,
            ),
            (
                default_dac_stages(Some(false), &[(cs::RESULT, "timedOut")]),
                failed(),
                "timedOut",
                "the server name did not resolve in the time limit",
                true,
            ),
            (
                default_dac_stages(None, &[]),
                timed_out(),
                "timedOut",
                "the server name did not resolve in the time limit",
                true,
            ),
        ] {
            let report = observed(
                request("admin:db01", Depth::SessionValidation),
                stages,
                ended,
            );
            assert_eq!(
                checked(&report, CheckId::NameResolution).coverage,
                Coverage::Passed,
                "{result}: {report:#?}"
            );
            let lookup = checked(&report, CheckId::InstanceResolution);
            assert_eq!(lookup.skip, None, "{result}: {report:#?}");
            assert_eq!(lookup.coverage, Coverage::Inconclusive, "{result}");
            assert_eq!(lookup.field("result"), Some(result));
            assert_eq!(lookup.field(BROWSER_REQUEST), Some("dac"));
            assert_eq!(
                lookup.domain,
                Some(Domain::undetermined(&[
                    "connectivity.nameResolution",
                    "connectivity.network"
                ])),
                "{result}"
            );
            assert!(
                report.findings.iter().any(|f| f.text.render("en-US")
                    == format!(
                        "Port 1434 did not connect, and SQL Server Browser on db01 gave no \
                         other dedicated administrator connection (DAC) port for the default \
                         instance: {problem}."
                    )),
                "{result}: {:#?}",
                report.findings
            );
            assert!(
                report
                    .errors
                    .iter()
                    .filter(|e| e.check == CheckId::TcpConnect)
                    .all(|e| e.superseded),
                "{result}: {:#?}",
                report.errors
            );
            let text = report::text(&report);
            let errors = error_lines(&text);
            // `Login timeout expired` comes first outside Windows.
            assert!(
                errors.iter().any(|l| l.contains(NOT_OBTAINED)),
                "{result}: {text}"
            );
            assert_eq!(
                errors.iter().any(|l| l.contains("Login timeout expired")),
                timeout_line,
                "{result}: {text}"
            );
            assert!(
                errors
                    .last()
                    .is_some_and(|l| l.contains("A network-related")),
                "{result}: {text}"
            );
        }

        // Port 1434's own resolving failed too: name resolution reports it,
        // in SNI's words for the DAC lookup, as before.
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(false),
                0,
                1,
                &[
                    (cs::HOST, "db01"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known. (os error 11001)"),
                ],
            )
            .add(
                Stage::InstanceLookup,
                Some(false),
                1,
                2,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "MSSQLServer"),
                    (cs::REQUEST, cs::REQUEST_DAC),
                    (cs::RESULT, "nameResolutionFailed"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known. (os error 11001)"),
                ],
            );
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            stages,
            failed(),
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("result"),
            Some("notFound")
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).skip,
            Some(Skip::BlockedBy(CheckId::NameResolution))
        );
        let text = report::text(&report);
        assert!(error_lines(&text)[0].contains(NOT_OBTAINED), "{text}");
    }

    /// Port 1434 refused and SQL Server Browser gave 1434 again: the client
    /// stops there, and reports port 1434's failure as SNI's error 42. When
    /// the client went on with the address its DNS cache kept after the
    /// resolver failed, the lookup resolved the name: name resolution is the
    /// lookup's, the resolver's error is kept, superseded, and the report is
    /// the same, with the refused connect's error 42 alone.
    #[test]
    fn a_default_dac_port_given_again_is_port_1434s_failure() {
        for (stages, resolver_errors) in [
            (
                default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1434")]),
                0,
            ),
            (
                cached_default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1434")]),
                1,
            ),
        ] {
            let report = observed(
                request("admin:db01", Depth::SessionValidation),
                stages,
                Ended::Failed(Error::ConnectionError(
                    "Could not establish dedicated administrator connection (DAC) on default port."
                        .to_string(),
                )),
            );
            assert_eq!(
                checked(&report, CheckId::NameResolution).coverage,
                Coverage::Passed,
                "{report:#?}"
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.check != CheckId::NameResolution),
                "{:#?}",
                report.findings
            );
            let resolver: Vec<&ErrorRecord> = report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::NameResolution)
                .collect();
            assert_eq!(resolver.len(), resolver_errors, "{:#?}", report.errors);
            assert!(
                resolver.iter().all(|e| e.superseded && e.text.is_none()),
                "{:#?}",
                report.errors
            );
            let lookup = checked(&report, CheckId::InstanceResolution);
            assert_eq!(lookup.coverage, Coverage::Passed, "{report:#?}");
            assert_eq!(lookup.field("port"), Some("1434"));
            assert_eq!(lookup.field("instance"), None);
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.certainty == Certainty::Confirmed
                        && f.check == CheckId::InstanceResolution
                        && f.text.render("en-US")
                            == "Port 1434 did not connect, and SQL Server Browser on db01 gave \
                            1434 as the default instance's dedicated administrator connection \
                            (DAC) port: as the client does, sqlcmd does not try it again."),
                "{:#?}",
                report.findings
            );
            let tcp = checked(&report, CheckId::TcpConnect);
            assert_eq!(tcp.coverage, Coverage::Diagnosed, "{report:#?}");
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.check == CheckId::TcpConnect && !e.superseded),
                "{:#?}",
                report.errors
            );
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).skip,
                Some(Skip::BlockedBy(CheckId::TcpConnect))
            );
            let text = report::text(&report);
            assert!(text.contains("db01: DAC port 1434"), "{text}");
            let errors = error_lines(&text);
            assert_eq!(errors.len(), 2, "{text}");
            assert!(
                errors[0].contains(
                    "SQL Server Network Interfaces: Could not establish dedicated administrator \
                     connection (DAC) on default port. Make sure that DAC is enabled [10061]."
                ),
                "{text}"
            );
            assert!(errors[1].contains("A network-related"), "{text}");
        }
    }

    /// Port 1434 refused and SQL Server Browser gave another DAC port, which
    /// connected: port 1434 was moved past, its error kept, superseded.
    #[test]
    fn a_default_dac_moves_past_port_1434_to_the_port_the_browser_gave() {
        let stages = default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1500")])
            .add(
                Stage::Dns,
                Some(true),
                5,
                6,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                6,
                7,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1500")],
            );
        let report = observed(
            request("admin:db01", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).field("port"),
            Some("1500")
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(tcp.field("port"), Some("1500"));
        assert!(tcp.attempts.iter().all(|a| a.port == 1500), "{tcp:#?}");
        assert!(
            report.checks.iter().all(|c| !c.coverage.failed()),
            "{report:#?}"
        );
        assert!(
            report.findings.iter().any(|f| f.certainty == Certainty::Informational
                && f.text.render("en-US")
                    == "Port 1434, a default instance's dedicated administrator connection (DAC) \
                        port, did not connect (refused); as the client does, sqlcmd then asked \
                        SQL Server Browser for the DAC port, checked below."),
            "{:#?}",
            report.findings
        );
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.superseded && e.text.is_none()),
            "{:#?}",
            report.errors
        );
    }

    /// Port 1434's resolver failed, and SQL Server Browser gave another DAC
    /// port, which connected: port 1434 was moved past, its resolver error
    /// kept, superseded, whether its name did not resolve, given as the
    /// reason, or the client went on with the address its DNS cache kept,
    /// whose refused connect is then the reason.
    #[test]
    fn a_default_dac_port_1434_whose_name_did_not_resolve_is_moved_past_with_its_error() {
        for (stages, reason) in [
            (
                unresolved_default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1500")]),
                "No such host is known",
            ),
            (
                cached_default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1500")]),
                "refused",
            ),
        ] {
            let stages = stages
                .add(
                    Stage::Dns,
                    Some(true),
                    5,
                    6,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    6,
                    7,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1500")],
                );
            let report = observed(
                request("admin:db01", Depth::NetworkReachability),
                stages,
                Ended::Stopped,
            );
            assert!(
                report.checks.iter().all(|c| !c.coverage.failed()),
                "{reason}: {report:#?}"
            );
            assert_eq!(
                checked(&report, CheckId::TcpConnect).field("port"),
                Some("1500")
            );
            let unresolved: Vec<&ErrorRecord> = report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::NameResolution)
                .collect();
            assert_eq!(unresolved.len(), 1, "{reason}: {:#?}", report.errors);
            assert!(unresolved[0].superseded && unresolved[0].text.is_none());
            assert_eq!(unresolved[0].os_error, Some(11001));
            assert_eq!(unresolved[0].code.as_deref(), Some("notFound"));
            assert!(
                report.errors.iter().all(|e| e.superseded),
                "{reason}: {:#?}",
                report.errors
            );
            assert!(
                report.findings.iter().any(|f| f.certainty == Certainty::Informational
                    && f.text.render("en-US")
                        == format!(
                            "Port 1434, a default instance's dedicated administrator connection \
                             (DAC) port, did not connect ({reason}); as the client does, sqlcmd \
                             then asked SQL Server Browser for the DAC port, checked below."
                        )),
                "{reason}: {:#?}",
                report.findings
            );
        }
    }

    /// Port 1434's name did not resolve, and SQL Server Browser gave 1434
    /// again: SNI's error 42, with the resolver's code, not a TCP provider
    /// line.
    #[test]
    fn a_default_dac_port_given_again_after_its_name_did_not_resolve_is_sni_error_42() {
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            unresolved_default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1434")]),
            Ended::Failed(Error::ConnectionError(
                "Could not establish dedicated administrator connection (DAC) on default port."
                    .to_string(),
            )),
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("result"),
            Some("notFound"),
            "{report:#?}"
        );
        let text = report::text(&report);
        let errors = error_lines(&text);
        assert_eq!(errors.len(), 2, "{text}");
        assert!(
            errors[0].contains(
                "SQL Server Network Interfaces: Could not establish dedicated administrator \
                 connection (DAC) on default port. Make sure that DAC is enabled [11001]."
            ),
            "{text}"
        );
        assert!(errors[1].contains("A network-related"), "{text}");
        assert!(!text.contains("TCP Provider"), "{text}");
    }

    /// Port 1434's name did not resolve, the DAC lookup resolved it again,
    /// and SQL Server Browser gave no DAC port: name resolution is the
    /// lookup's, which passed, and port 1434's resolver error is kept,
    /// superseded. The lookup's failure is the report's, blocks the checks
    /// after it, and is what SNI reports (error 43), with the time-limit
    /// line.
    #[test]
    fn a_default_dac_lookup_that_resolved_the_name_again_is_reported_instead_of_it() {
        const NOT_OBTAINED: &str = "SQL Server Network Interfaces: An error occurred while \
             obtaining the dedicated administrator connection (DAC) port.";
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            unresolved_default_dac_stages(Some(false), &[RESOLVED, (cs::RESULT, "noAnswer")]),
            Ended::Failed(Error::ConnectionError("no answer".to_string())),
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(name.field("result"), Some("resolved"));
        assert_eq!(name.field("addresses"), Some("10.0.0.1"));
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.check != CheckId::NameResolution),
            "{:#?}",
            report.findings
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).field("result"),
            Some("noAnswer"),
            "{report:#?}"
        );
        assert_eq!(
            report.domain,
            Some(Domain::undetermined(&[
                "connectivity.instanceResolution",
                "connectivity.network"
            ])),
            "{report:#?}"
        );
        for id in [
            CheckId::TcpConnect,
            CheckId::ConnectionAttempt,
            CheckId::SessionValidation,
        ] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{id:?}: {report:#?}"
            );
        }
        let unresolved: Vec<&ErrorRecord> = report
            .errors
            .iter()
            .filter(|e| e.check == CheckId::NameResolution)
            .collect();
        assert_eq!(unresolved.len(), 1, "{:#?}", report.errors);
        assert!(unresolved[0].superseded && unresolved[0].text.is_none());
        assert_eq!(unresolved[0].os_error, Some(11001));
        assert_eq!(unresolved[0].code.as_deref(), Some("notFound"));
        let text = report::text(&report);
        let errors = error_lines(&text);
        assert_eq!(errors.len(), 3, "{text}");
        // `Login timeout expired` comes first outside Windows.
        assert!(errors.iter().any(|l| l.contains(NOT_OBTAINED)), "{text}");
        assert!(
            errors.iter().any(|l| l.contains("Login timeout expired")),
            "{text}"
        );
        assert!(
            errors
                .last()
                .is_some_and(|l| l.contains("A network-related")),
            "{text}"
        );
        assert!(!text.contains("TCP Provider"), "{text}");
    }

    /// Port 1434's resolver failed and the client went on with the address
    /// its DNS cache kept, which refused; the DAC lookup, which resolves
    /// without that cache, then resolved the name, and SQL Server Browser
    /// gave no DAC port: name resolution is the lookup's, port 1434's
    /// resolver error is kept, superseded, and its refused connect is still
    /// checked. The lookup's failure is the report's and blocks the checks
    /// after it.
    #[test]
    fn a_default_dac_lookup_that_resolved_the_name_supersedes_port_1434s_cache_fallback() {
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            cached_default_dac_stages(Some(false), &[RESOLVED, (cs::RESULT, "noAnswer")]),
            Ended::Failed(Error::ConnectionError("no answer".to_string())),
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(name.field("result"), Some("resolved"));
        assert_eq!(name.field("source"), None);
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.check != CheckId::NameResolution),
            "{:#?}",
            report.findings
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(tcp.field("port"), Some("1434"));
        let results: Vec<TcpResult> = tcp.attempts.iter().map(|a| a.result).collect();
        assert_eq!(results, [TcpResult::Refused], "{tcp:#?}");
        assert_eq!(
            report.domain,
            Some(Domain::undetermined(&[
                "connectivity.instanceResolution",
                "connectivity.network"
            ])),
            "{report:#?}"
        );
        for id in [CheckId::ConnectionAttempt, CheckId::SessionValidation] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{id:?}: {report:#?}"
            );
        }
        let resolver: Vec<&ErrorRecord> = report
            .errors
            .iter()
            .filter(|e| e.check == CheckId::NameResolution)
            .collect();
        assert_eq!(resolver.len(), 1, "{:#?}", report.errors);
        assert!(resolver[0].superseded && resolver[0].text.is_none());
        assert_eq!(resolver[0].os_error, Some(11001));
        assert_eq!(resolver[0].code.as_deref(), Some("notFound"));
        assert!(
            report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::TcpConnect)
                .all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        let text = report::text(&report);
        assert_eq!(error_lines(&text).len(), 3, "{text}");
        assert!(!text.contains("TCP Provider"), "{text}");
    }

    /// The time limit ran out after SQL Server Browser gave another DAC port,
    /// before the client tried it: port 1434 was moved past, and the port
    /// the Browser gave is not attempted.
    #[test]
    fn a_default_dac_port_the_time_limit_left_untried_is_not_attempted() {
        let report = observed(
            request("admin:db01", Depth::SessionValidation),
            default_dac_stages(Some(true), &[RESOLVED, (cs::PORT, "1500")]),
            timed_out(),
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(tcp.field("result"), Some("notAttempted"));
        assert_eq!(tcp.field("port"), Some("1500"));
        assert!(
            report
                .errors
                .iter()
                .filter(|e| e.code.as_deref() == Some("refused"))
                .all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        assert!(
            report.findings.iter().any(|f| f
                .text
                .render("en-US")
                .starts_with("Port 1434, a default instance's")),
            "{:#?}",
            report.findings
        );
    }
    /// Work that blocks (a slow DNS server, say) does not block the runtime:
    /// a cancel racing it is seen at once, and the work gets only its budget.
    #[test]
    fn a_slow_lookup_does_not_hold_up_a_cancel() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let slow = || std::thread::sleep(Duration::from_secs(3));
        let started = Instant::now();
        let canceled = runtime.block_on(async {
            tokio::select! {
                _ = within(Duration::from_secs(3), slow) => false,
                () = tokio::time::sleep(Duration::from_millis(50)) => true,
            }
        });
        assert!(canceled);
        assert!(started.elapsed() < Duration::from_secs(1));

        let started = Instant::now();
        assert_eq!(
            runtime.block_on(within(Duration::from_millis(50), slow)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            runtime.block_on(within(Duration::from_secs(5), || 7)),
            Some(7)
        );
    }
    #[test]
    fn a_ticket_cache_is_looked_for_where_kerberos_keeps_it() {
        let present = |path: &str| path == "/tmp/krb5cc_1000" || path == "/home/u/cc";
        assert_eq!(
            ticket_cache_state(None, 1000, present),
            ("found", "default".to_string())
        );
        assert_eq!(
            ticket_cache_state(Some(""), 1001, present),
            ("notFound", "default".to_string())
        );
        assert_eq!(
            ticket_cache_state(Some("FILE:/home/u/cc"), 0, present),
            ("found", "KRB5CCNAME".to_string())
        );
        assert_eq!(
            ticket_cache_state(Some("/home/u/other"), 0, present),
            ("notFound", "KRB5CCNAME".to_string())
        );
        assert_eq!(
            ticket_cache_state(Some("KCM:1000"), 0, present),
            ("unverified", "KCM".to_string())
        );
        assert_eq!(
            ticket_cache_state(Some("KEYRING:persistent:1000"), 0, present),
            ("unverified", "KEYRING".to_string())
        );
    }

    /// A cancel while SQL Server Browser is asked for a named instance's DAC:
    /// the addresses the lookup already resolved still pass name resolution,
    /// and the DAC lookup was canceled. Without them, name resolution was
    /// canceled.
    #[test]
    fn a_canceled_named_admin_connection_keeps_its_name_resolution() {
        let pending = |addresses: Option<&'static str>| {
            let mut details = vec![
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "INST"),
                (cs::REQUEST, cs::REQUEST_DAC),
            ];
            details.extend(addresses.map(|a| (cs::ADDRESSES, a)));
            Stages::new().add(Stage::InstanceLookup, None, 0, 900, &details)
        };
        let report = canceled_with(
            request(r"admin:db01\INST", Depth::SessionValidation),
            pending(Some("10.0.0.1, 10.0.0.2")),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(name.field("result"), Some("resolved"));
        assert_eq!(name.deadline_ms, Some(BROWSER_TIMEOUT_MS));
        let addresses: Vec<&str> = name
            .fields
            .iter()
            .filter(|f| f.key == "addresses")
            .map(|f| f.value.as_str())
            .collect();
        assert_eq!(addresses, ["10.0.0.1", "10.0.0.2"]);
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.skip, Some(Skip::Canceled), "{report:#?}");
        for id in [
            CheckId::TcpConnect,
            CheckId::ConnectionAttempt,
            CheckId::SessionValidation,
        ] {
            assert_eq!(checked(&report, id).coverage, Coverage::Skipped, "{id:?}");
        }

        let report = canceled_with(
            request(r"admin:db01\INST", Depth::SessionValidation),
            pending(None),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(
            checked(&report, CheckId::NameResolution).skip,
            Some(Skip::Canceled),
            "{report:#?}"
        );
    }

    /// Name resolution read from the Browser lookup has the lookup's 2 s
    /// limit, which includes resolving, whether it resolved or not, and
    /// which `-l` does not shorten (`-l 1` too); the client's own `dns`
    /// stage has `-l`.
    #[test]
    fn name_resolution_takes_its_deadline_from_its_stage() {
        for login_timeout in [1, 60] {
            let mut lookup = request(r"db01\SQL2022", Depth::EndpointResolution);
            lookup.login_timeout_seconds = login_timeout;
            let resolved = Stages::new().add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PORT, "50001"),
                ],
            );
            let report = observed(lookup.clone(), resolved, Ended::Stopped);
            let name = checked(&report, CheckId::NameResolution);
            assert_eq!(name.field("result"), Some("resolved"), "{name:#?}");
            assert_eq!(name.deadline_ms, Some(2000), "-l {login_timeout}");

            let not_found = Stages::new().add(
                Stage::InstanceLookup,
                Some(false),
                0,
                5,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::RESULT, "nameResolutionFailed"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known."),
                ],
            );
            let report = observed(
                lookup.clone(),
                not_found,
                Ended::Failed(Error::ConnectionError("not found".to_string())),
            );
            let name = checked(&report, CheckId::NameResolution);
            assert_ne!(name.coverage, Coverage::Passed, "{name:#?}");
            assert_eq!(name.deadline_ms, Some(2000), "-l {login_timeout}");
        }

        let mut direct = request("tcp:db01,1433", Depth::EndpointResolution);
        direct.login_timeout_seconds = 60;
        let dns = Stages::new().add(
            Stage::Dns,
            Some(true),
            0,
            1,
            &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
        );
        let report = observed(direct, dns, Ended::Stopped);
        assert_eq!(
            checked(&report, CheckId::NameResolution).deadline_ms,
            Some(60_000)
        );
    }

    #[test]
    fn local_refusals_are_told_apart_from_network_failures() {
        let (local, remote) = if cfg!(windows) {
            ([10013, 10024, 10049, 10055], [10061, 10060, 10065, 10051])
        } else if cfg!(target_os = "macos") {
            ([1, 13, 49, 55], [61, 60, 65, 51])
        } else {
            ([1, 13, 99, 105], [111, 110, 113, 101])
        };
        for code in local {
            assert!(local_facility_error(code), "{code}");
        }
        for code in remote {
            assert!(!local_facility_error(code), "{code}");
        }
    }

    /// Windows will not open a TCP connection to the broadcast address
    /// (WSAEADDRNOTAVAIL): the check cannot complete, so the run is partial.
    #[cfg(windows)]
    #[test]
    fn a_connection_this_computer_refuses_makes_the_diagnosis_partial() {
        let report = run(request(
            "tcp:255.255.255.255,1433",
            Depth::SessionValidation,
        ));
        let tcp = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::TcpConnect)
            .unwrap();
        assert_eq!(tcp.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(tcp.domain.as_ref().unwrap().primary, "client.platform");
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert_eq!(report.exit_category(), ExitCategory::Partial);
        assert_eq!(report.exit_code(), 3);
        assert!(
            report.limitations.iter().any(|l| l.contains("error 10049")),
            "{report:#?}"
        );
        let attempt = report
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_eq!(attempt.coverage, Coverage::Skipped);
    }

    /// Connect stages, as the client records them, at offsets in ms.
    struct Stages {
        base: Instant,
        list: Vec<Step>,
    }

    impl Stages {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                list: Vec::new(),
            }
        }

        fn add(
            mut self,
            stage: Stage,
            ok: Option<bool>,
            from: u64,
            to: u64,
            details: &[(&'static str, &str)],
        ) -> Self {
            self.list.push(Step {
                stage,
                ok,
                duration_ms: to - from,
                details: details
                    .iter()
                    .map(|(k, v)| (*k, (*v).to_string()))
                    .collect(),
                started: self.base + Duration::from_millis(from),
                ended: self.base + Duration::from_millis(to),
            });
            self
        }
    }

    /// The report the checks give for `stages` and how the attempt `ended`,
    /// as [`Diagnosis::execute`] builds it, without a connection. The stages
    /// are a client's on Windows, which alone has pipes and shared memory, so
    /// the diagnosis models Windows whatever platform the test runs on.
    fn observed(request: Request, stages: Stages, ended: Ended) -> Report {
        observed_on(request, stages, ended, true)
    }

    /// [`observed`], modeling Windows (`windows`) or another platform.
    fn observed_on(request: Request, stages: Stages, ended: Ended, windows: bool) -> Report {
        observed_with(request, stages, ended, |diagnosis| {
            diagnosis.windows = windows
        })
    }

    /// [`observed`], with the diagnosis `prepare`d first.
    fn observed_with(
        request: Request,
        stages: Stages,
        ended: Ended,
        prepare: impl FnOnce(&mut Diagnosis),
    ) -> Report {
        observed_lasting_with(request, stages, ended, 10, prepare)
    }

    /// [`observed`], for an attempt that took `attempt_ms`.
    fn observed_lasting(request: Request, stages: Stages, ended: Ended, attempt_ms: u64) -> Report {
        observed_lasting_with(request, stages, ended, attempt_ms, |_| {})
    }

    fn observed_lasting_with(
        request: Request,
        stages: Stages,
        ended: Ended,
        attempt_ms: u64,
        prepare: impl FnOnce(&mut Diagnosis),
    ) -> Report {
        let mut diagnosis = Diagnosis::new(request);
        diagnosis.windows = true;
        prepare(&mut diagnosis);
        observe_ended(diagnosis, stages, &ended, attempt_ms)
    }

    /// [`observed`], for an attempt whose result within its outer bound was
    /// `attempt`: it ends as [`Diagnosis::execute`] ends it.
    fn observed_attempt(
        request: Request,
        stages: Stages,
        attempt: Result<Result<Option<()>, Error>, BoundExpired>,
    ) -> Report {
        let mut diagnosis = Diagnosis::new(request);
        diagnosis.windows = true;
        let (_, ended) = diagnosis.attempt_ended(attempt);
        observe_ended(diagnosis, stages, &ended, 10)
    }

    /// [`Diagnosis::connection_input`], run to completion.
    fn input(diagnosis: &mut Diagnosis) -> Option<Target> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(diagnosis.connection_input())
    }

    fn observe_ended(
        mut diagnosis: Diagnosis,
        stages: Stages,
        ended: &Ended,
        attempt_ms: u64,
    ) -> Report {
        let target = input(&mut diagnosis).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(diagnosis.observe(&target, stages.list, ended, attempt_ms, None, None));
        if !matches!(ended, Ended::Connected) {
            diagnosis.skip_rest(
                CheckId::ConnectionAttempt,
                &Skip::BlockedBy(CheckId::ConnectionAttempt),
            );
        }
        diagnosis.finish(0, 0)
    }

    fn timed_out() -> Ended {
        Ended::Failed(Error::TimeoutError(
            mssql_tds::error::TimeoutErrorType::String("Timeout while connecting".to_string()),
        ))
    }

    fn checked(report: &Report, id: CheckId) -> &Check {
        report.checks.iter().find(|c| c.id == id).unwrap()
    }

    use mssql_tds::connection::connect_stage as cs;

    /// Every address shares the attempt's time limit: one that does not
    /// answer leaves the others untried, and nothing says the port is closed.
    #[test]
    fn the_time_limit_covers_every_address_together() {
        let mut timed = request("tcp:db01,1433", Depth::NetworkReachability);
        timed.login_timeout_seconds = 1;
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[
                    (cs::HOST, "db01"),
                    (cs::ADDRESSES, "192.0.2.1, 192.0.2.2, 192.0.2.3"),
                ],
            )
            // Abandoned: the time limit dropped it.
            .add(
                Stage::Tcp,
                None,
                1,
                1000,
                &[(cs::ADDRESS, "192.0.2.1"), (cs::PORT, "1433")],
            );
        let report = observed(timed, stages, timed_out());
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.deadline_ms, Some(1000));
        let results: Vec<TcpResult> = check.attempts.iter().map(|a| a.result).collect();
        assert_eq!(
            results,
            [
                TcpResult::TimedOut,
                TcpResult::NotAttempted,
                TcpResult::NotAttempted
            ],
            "{check:#?}"
        );
        assert!(check.duration_ms.unwrap() < 1600);
        assert_eq!(check.coverage, Coverage::Inconclusive);
        // It timed out, so a normal run's timeout line is there.
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.code.as_deref() == Some("loginTimeoutExpired")),
            "{:#?}",
            report.errors
        );
    }

    /// A login the time limit ended after the transport opened, before the
    /// client had an operating-system error to report, still gets the
    /// driver's timeout line, as a normal sqlcmd run prints it.
    #[test]
    fn a_login_that_runs_out_of_time_reads_as_a_login_timeout() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, None, 2, 900, &[]);
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            timed_out(),
        );
        let codes: Vec<Option<&str>> = report.errors.iter().map(|e| e.code.as_deref()).collect();
        assert_eq!(
            codes,
            [Some("timedOut"), Some("loginTimeoutExpired")],
            "{:#?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.check == CheckId::ConnectionAttempt)
        );
        assert_eq!(
            report.errors[1]
                .text
                .as_ref()
                .map(|t| t.render("en-US"))
                .as_deref(),
            Some("Login timeout expired")
        );
    }

    /// An address connected, and the client checked no more than its most
    /// after it: the rest the name gave are listed as not tried, which is no
    /// error and no timeout.
    #[test]
    fn addresses_past_the_ones_checked_after_a_connection_are_listed() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[
                    (cs::HOST, "db01"),
                    (cs::ADDRESSES, "192.0.2.1, 192.0.2.2, 192.0.2.3"),
                ],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "192.0.2.1"), (cs::PORT, "1433")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                2,
                3,
                &[(cs::ADDRESS, "192.0.2.2"), (cs::PORT, "1433")],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.coverage, Coverage::Passed, "{check:#?}");
        let results: Vec<(&str, TcpResult)> = check
            .attempts
            .iter()
            .map(|a| (a.address.as_str(), a.result))
            .collect();
        assert_eq!(
            results,
            [
                ("192.0.2.1", TcpResult::Connected),
                ("192.0.2.2", TcpResult::Connected),
                ("192.0.2.3", TcpResult::NotAttempted),
            ]
        );
        assert!(
            !report.errors.iter().any(|e| e.check == CheckId::TcpConnect),
            "{:#?}",
            report.errors
        );
        let text = report::text(&report);
        let line = text.lines().find(|l| l.contains("TCP connect")).unwrap();
        assert!(line.contains("192.0.2.3 notAttempted"), "{text}");
        assert!(!text.contains("not tried"), "{text}");
    }

    /// A stage the client abandoned (a time limit or a cancel dropped it) is
    /// not a failure: only a time limit makes it the phase that failed, and
    /// a name lookup it cut short is inconclusive, not diagnosed.
    #[test]
    fn an_abandoned_stage_is_not_a_failure() {
        let session = || {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Login, None, 3, 900, &[])
        };
        let protocol = Ended::Failed(Error::ProtocolError("unexpected token".to_string()));
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            session(),
            protocol,
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("failedPhase"), None, "{attempt:#?}");
        // Nor is it shown as failed: the attempt ended elsewhere.
        let phase_status = |report: &Report| {
            let value: serde_json::Value =
                serde_json::from_str(&report::json(report).unwrap()).unwrap();
            let check = value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["check"] == "connectionAttempt")
                .unwrap()
                .clone();
            check["phases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["phase"] == "login")
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(phase_status(&report), "abandoned");
        let text = report::text(&report);
        assert!(text.contains("login 897 ms ABANDONED"), "{text}");
        assert!(!text.contains("FAILED"), "{text}");

        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            session(),
            timed_out(),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("failedPhase"), Some("login"), "{attempt:#?}");
        // The phase that ran out of time failed.
        assert_eq!(phase_status(&report), "failed");
        assert!(report::text(&report).contains("login 897 ms FAILED"));

        let cut_short = Stages::new().add(Stage::Dns, None, 0, 900, &[(cs::HOST, "db01")]);
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            cut_short,
            timed_out(),
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Inconclusive, "{name:#?}");
        assert_eq!(name.field("result"), Some("timedOut"));
        let failed = Stages::new().add(
            Stage::Dns,
            Some(false),
            0,
            5,
            &[
                (cs::HOST, "db01"),
                (cs::OS_ERROR, "11001"),
                (cs::ERROR, "No such host is known."),
            ],
        );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            failed,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(11001))),
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Diagnosed, "{name:#?}");
        assert_eq!(name.field("result"), Some("notFound"));
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::BlockedBy(CheckId::NameResolution))
        );
    }

    /// The resolver failed and the client went on with addresses the DNS
    /// cache kept from an earlier resolution (the `dns` stage succeeds with
    /// `source=fallbackCache` and the resolver's error): name resolution is
    /// the resolver's failure, and the TCP connect is still checked with the
    /// cached addresses.
    #[test]
    fn addresses_from_the_fallback_cache_do_not_pass_name_resolution() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                5,
                &[
                    (cs::HOST, "db01"),
                    (cs::ADDRESSES, "10.0.0.1, 10.0.0.2"),
                    (cs::SOURCE, cs::SOURCE_FALLBACK_CACHE),
                    (cs::OS_ERROR, "11001"),
                    (cs::IO_KIND, "Uncategorized"),
                    (cs::ERROR, "No such host is known. (os error 11001)"),
                ],
            )
            .add(
                Stage::Tcp,
                Some(true),
                5,
                6,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                7,
                9,
                &[
                    (cs::ADDRESS, "10.0.0.2"),
                    (cs::PORT, "1433"),
                    (cs::OS_ERROR, "10061"),
                    (cs::IO_KIND, "ConnectionRefused"),
                    (cs::ERROR, "refused"),
                ],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.coverage, Coverage::Diagnosed, "{name:#?}");
        assert_eq!(name.field("result"), Some("notFound"));
        assert_eq!(name.field("source"), Some("fallbackCache"));
        let addresses: Vec<&str> = name
            .fields
            .iter()
            .filter(|f| f.key == "addresses")
            .map(|f| f.value.as_str())
            .collect();
        assert_eq!(addresses, ["10.0.0.1", "10.0.0.2"]);
        let record = report
            .errors
            .iter()
            .find(|e| e.check == CheckId::NameResolution)
            .unwrap();
        assert_eq!(record.os_error, Some(11001));
        assert_eq!(record.code.as_deref(), Some("notFound"));
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.check == CheckId::NameResolution
                    && f.certainty == Certainty::Informational
                    && f.text.contains("cached from an earlier resolution")),
            "{:#?}",
            report.findings
        );
        // The TCP connect is not blocked: each cached address is reported.
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.skip, None, "{tcp:#?}");
        let results: Vec<TcpResult> = tcp.attempts.iter().map(|a| a.result).collect();
        assert_eq!(
            results,
            [TcpResult::Connected, TcpResult::Refused],
            "{tcp:#?}"
        );
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        assert_eq!(report.exit_code(), 1);
    }

    #[test]
    fn a_combined_tcp_tls_timeout_does_not_claim_tcp_was_rejected() {
        for ok in [Some(false), None] {
            let stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    ok,
                    1,
                    1001,
                    &[
                        (cs::ADDRESS, "10.0.0.1"),
                        (cs::PORT, "1433"),
                        (cs::INCLUDES_TLS, "true"),
                        (cs::TIMED_OUT, "true"),
                    ],
                );
            let report = observed(
                request("tcp:db01,1433", Depth::NetworkReachability),
                stages,
                Ended::Failed(Error::TimeoutError(
                    mssql_tds::error::TimeoutErrorType::String("connect deadline".to_string()),
                )),
            );
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.coverage, Coverage::Inconclusive);
            assert_eq!(check.attempts[0].result, TcpResult::TimedOut);
            assert_eq!(check.field("tcpAcceptance"), Some("unknown"));
            // The time limit ran out, so the timeout line; but TCP may have
            // been accepted, so no failed-open summary.
            let summaries: Vec<&str> = report
                .errors
                .iter()
                .filter(|e| e.source == "client")
                .filter_map(|e| e.code.as_deref())
                .collect();
            assert!(
                summaries.contains(&"loginTimeoutExpired"),
                "{ok:?}: {:#?}",
                report.errors
            );
            assert!(
                !summaries.contains(&"networkRelatedError"),
                "{ok:?}: {:#?}",
                report.errors
            );
            assert!(report.findings.iter().any(|f| {
                f.check == CheckId::TcpConnect
                    && f.certainty == Certainty::Informational
                    && f.text
                        .render("en-US")
                        .contains("TCP reachability is unconfirmed")
            }));
            assert!(!report.findings.iter().any(|f| {
                let text = f.text.render("en-US");
                text.contains("No address accepted") || text.contains("Nothing is listening")
            }));
        }
    }

    /// The addresses after the one the connection used are tried too: each
    /// is reported, and the check passes with the one that accepted.
    #[test]
    fn the_addresses_after_the_one_used_are_reported() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1, 10.0.0.2")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                3,
                9,
                &[
                    (cs::ADDRESS, "10.0.0.2"),
                    (cs::PORT, "1433"),
                    (cs::IO_KIND, "ConnectionRefused"),
                    (cs::OS_ERROR, "10061"),
                    (cs::ERROR, "refused"),
                ],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.coverage, Coverage::Passed);
        let attempts: Vec<(&str, TcpResult)> = check
            .attempts
            .iter()
            .map(|a| (a.address.as_str(), a.result))
            .collect();
        assert_eq!(
            attempts,
            [
                ("10.0.0.1", TcpResult::Connected),
                ("10.0.0.2", TcpResult::Refused)
            ]
        );
        assert_eq!(check.attempts[1].os_error, Some(10061));
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);
        let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            [
                CheckId::ConnectionInput,
                CheckId::NameResolution,
                CheckId::InstanceResolution,
                CheckId::TcpConnect
            ],
            "the stop leaves nothing deeper"
        );
    }

    /// A connect to a later address that the attempt's bound dropped, whose
    /// span the runtime had not closed when the stages were read, is still
    /// reported: it did not answer in time.
    #[test]
    fn a_later_address_still_connecting_when_read_is_reported() {
        let recorder = StageRecorder::new();
        let subscriber =
            tracing_subscriber::registry().with(recorder.clone().with_filter(ConnectStagesOnly));
        let list = tracing::subscriber::with_default(subscriber, || {
            let dns = tracing::info_span!(
                target: cs::TARGET,
                cs::DNS,
                host = "db01",
                addresses = "10.0.0.1, 10.0.0.2",
                ok = tracing::field::Empty
            );
            dns.record(cs::OK, true);
            drop(dns);
            let used = tracing::info_span!(
                target: cs::TARGET,
                cs::TCP,
                address = "10.0.0.1",
                port = "1433",
                ok = tracing::field::Empty
            );
            used.record(cs::OK, true);
            drop(used);
            let _dropped_by_the_bound = tracing::info_span!(
                target: cs::TARGET,
                cs::TCP,
                address = "10.0.0.2",
                port = "1433",
                ok = tracing::field::Empty
            );
            recorder.steps()
        });
        let stages = Stages {
            base: Instant::now(),
            list,
        };
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.coverage, Coverage::Passed, "{check:#?}");
        let attempts: Vec<(&str, TcpResult)> = check
            .attempts
            .iter()
            .map(|a| (a.address.as_str(), a.result))
            .collect();
        assert_eq!(
            attempts,
            [
                ("10.0.0.1", TcpResult::Connected),
                ("10.0.0.2", TcpResult::TimedOut)
            ]
        );
    }

    #[test]
    fn a_link_local_address_keeps_its_scope() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "fe80::1%12, fe80::1%7")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                2,
                &[
                    (cs::ADDRESS, "fe80::1%12"),
                    (cs::PORT, "1433"),
                    (cs::IO_KIND, "ConnectionRefused"),
                ],
            )
            .add(
                Stage::Tcp,
                Some(true),
                2,
                3,
                &[(cs::ADDRESS, "fe80::1%7"), (cs::PORT, "1433")],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Stopped,
        );
        let name = checked(&report, CheckId::NameResolution);
        let listed: Vec<&str> = name
            .fields
            .iter()
            .filter(|f| f.key == "addresses")
            .map(|f| f.value.as_str())
            .collect();
        assert_eq!(listed, ["fe80::1%12", "fe80::1%7"]);
        let shown: Vec<(&str, u16)> = checked(&report, CheckId::TcpConnect)
            .attempts
            .iter()
            .map(|a| (a.address.as_str(), a.port))
            .collect();
        assert_eq!(shown, [("fe80::1%12", 1433), ("fe80::1%7", 1433)]);
        let refused = report.errors.iter().find(|e| e.source == "os").unwrap();
        assert!(
            refused
                .message
                .render("en-US")
                .starts_with("fe80::1%12:1433: "),
            "{refused:#?}"
        );
    }

    /// A login the gateway redirected: the TCP connect reported is the
    /// target's, and the phases are those of the connection the client made
    /// where it was sent.
    #[test]
    fn a_redirect_reports_the_connection_after_it() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(true), 4, 5, &[])
            .add(Stage::Login, None, 3, 6, &[(cs::REDIRECTED, "true")])
            .add(
                Stage::Dns,
                Some(true),
                7,
                8,
                &[(cs::HOST, "node7"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(Stage::Prelogin, Some(true), 9, 10, &[])
            .add(Stage::Tls, Some(true), 11, 12, &[])
            .add(Stage::Login, Some(true), 10, 20, &[]);
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.attempts.len(), 1);
        assert_eq!(tcp.attempts[0].address, "10.0.0.1");
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Passed);
        assert_eq!(attempt.field("redirected"), Some("true"));
        assert_eq!(attempt.subphases.len(), 3, "{attempt:#?}");
        assert!(attempt.subphases.iter().all(|s| s.ok == Some(true)));
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("host"),
            Some("db01")
        );
    }

    /// A redirect names where the server sent the client, and the connect to
    /// that endpoint is reported: the TCP check above it is of the address the
    /// redirect started from.
    #[test]
    fn a_redirect_names_the_endpoint_the_client_was_sent_to() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(true), 4, 5, &[])
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node7.example.net"),
                    (cs::PORT, "11000"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                7,
                8,
                &[(cs::HOST, "node7.example.net"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(Stage::Prelogin, Some(true), 9, 10, &[])
            .add(Stage::Tls, Some(true), 11, 12, &[])
            .add(Stage::Login, Some(true), 10, 20, &[]);
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Passed);
        assert_eq!(attempt.field("redirected"), Some("true"));
        assert_eq!(
            attempt.field("redirectTarget"),
            Some("node7.example.net:11000")
        );
        assert_eq!(attempt.field("redirectTcp"), Some("connected"));
        assert_eq!(attempt.field("redirects"), None);
        assert!(report.findings.is_empty(), "{:#?}", report.findings);
        let text = report::text(&report);
        assert!(
            text.contains("redirected to node7.example.net:11000"),
            "{text}"
        );
        let json = report::json(&report).unwrap();
        assert!(json.contains("\"redirectTarget\""), "{json}");
        assert!(json.contains("node7.example.net:11000"), "{json}");
        assert!(json.contains("\"redirectTcp\""), "{json}");
    }

    /// A redirect target that does not accept the connection is the
    /// attempt's failure, said so: reaching the gateway does not show the
    /// target is reachable, and the report does not name a cause.
    #[test]
    fn a_redirect_target_that_refuses_the_connection_is_reported_as_the_targets() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(true), 4, 5, &[])
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node7.example.net"),
                    (cs::PORT, "11000"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                7,
                8,
                &[(cs::HOST, "node7.example.net"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                8,
                9,
                &[
                    (cs::ADDRESS, "10.0.0.9"),
                    (cs::PORT, "11000"),
                    (cs::OS_ERROR, "10061"),
                    (cs::IO_KIND, "ConnectionRefused"),
                    (cs::ERROR, "refused"),
                ],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::Io(std::io::ErrorKind::ConnectionRefused.into())),
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.attempts.len(), 1);
        assert_eq!(tcp.attempts[0].address, "10.0.0.1");
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("redirectTarget"),
            Some("node7.example.net:11000")
        );
        assert_eq!(attempt.field("redirectTcp"), Some("refused"));
        let findings: Vec<String> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            findings.iter().any(|f| f
                == "The server redirected the connection to node7.example.net:11000, but the TCP connection there did not succeed (refused). The TCP check above is of the address the redirect started from; reaching it does not show that the redirect target is reachable."),
            "{findings:#?}"
        );
    }

    /// When the client stops following redirects, no connection was made to
    /// the last target: the connect reported is not credited to it, and nor is
    /// the certificate of the gateway that sent the client there.
    #[test]
    fn a_redirect_that_was_not_followed_reports_no_tcp_result() {
        let now = unix_ms_now() / 1000;
        let (not_before, not_after) =
            ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(
                Stage::Certificate,
                Some(true),
                3,
                3,
                &[
                    (cs::NOT_BEFORE, not_before.as_str()),
                    (cs::NOT_AFTER, not_after.as_str()),
                    (cs::EXPECTED_NAME, "db01"),
                    (cs::NAME_MATCHES, "true"),
                    (cs::CHAIN_VALIDATED, "true"),
                    (cs::NAME_VALIDATED, "true"),
                ],
            )
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node7.example.net"),
                    (cs::PORT, "11000"),
                ],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::ConnectionClosed("too many redirects".to_string())),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("redirectTarget"),
            Some("node7.example.net:11000")
        );
        assert_eq!(attempt.field("redirectTcp"), None);
        assert_eq!(attempt.field("certificateValidity"), None);
        assert!(
            !finding_texts(&report)
                .iter()
                .any(|f| f.contains("the TCP connection there did not succeed")),
            "{:#?}",
            report.findings
        );
    }

    /// A connect that includes the TLS handshake (Strict on macOS) and timed
    /// out may have been accepted: the redirect target's TCP result is unknown,
    /// not a failure. One that connected, or failed before TLS, still is one.
    #[test]
    fn a_combined_tcp_and_tls_timeout_gives_no_redirect_tcp_result() {
        let timed_out = Stages::new().add(
            Stage::Tcp,
            Some(false),
            0,
            5,
            &[
                (cs::ADDRESS, "10.0.0.9"),
                (cs::PORT, "11000"),
                (cs::INCLUDES_TLS, "true"),
                (cs::TIMED_OUT, "true"),
            ],
        );
        assert_eq!(
            redirect_tcp_result(&timed_out.list.iter().collect::<Vec<_>>()),
            None
        );
        let abandoned = Stages::new().add(
            Stage::Tcp,
            None,
            0,
            5,
            &[(cs::ADDRESS, "10.0.0.9"), (cs::INCLUDES_TLS, "true")],
        );
        assert_eq!(
            redirect_tcp_result(&abandoned.list.iter().collect::<Vec<_>>()),
            None
        );
        let plain = Stages::new().add(
            Stage::Tcp,
            Some(false),
            0,
            5,
            &[(cs::ADDRESS, "10.0.0.9"), (cs::TIMED_OUT, "true")],
        );
        assert_eq!(
            redirect_tcp_result(&plain.list.iter().collect::<Vec<_>>()),
            Some(TcpResult::TimedOut)
        );
        let connected = Stages::new().add(
            Stage::Tcp,
            Some(true),
            0,
            5,
            &[(cs::ADDRESS, "10.0.0.9"), (cs::INCLUDES_TLS, "true")],
        );
        assert_eq!(
            redirect_tcp_result(&connected.list.iter().collect::<Vec<_>>()),
            Some(TcpResult::Connected)
        );
    }

    /// The server certificate file is read off the attempt's thread and
    /// within the time limit: a file that is too large, or is not a regular
    /// file or a directory (a pipe, say), is not given to the diagnostic
    /// client, and a limitation says so; a regular file, a directory or a file
    /// that does not exist (the client reports those at once) is.
    #[test]
    fn a_server_certificate_file_that_cannot_be_read_is_not_given_to_the_client() {
        let file = entra::testing::file_with(b"certificate");
        let missing = std::env::temp_dir().join("sqlcmd-diagnose-no-such-certificate.pem");
        let directory = std::env::temp_dir();
        let given_at = |path: &std::path::Path, depth: Depth, encrypt: Encrypt| {
            let mut input = request("tcp:db01,1433", depth);
            input.encrypt = encrypt;
            input.server_certificate = Some(path.to_string_lossy().into_owned());
            let mut diagnosis = Diagnosis::new(input);
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(diagnosis.check_server_certificate_file());
            diagnosis
        };
        let given =
            |path: &std::path::Path| given_at(path, Depth::ConnectionAttempt, Encrypt::Mandatory);
        // A directory fails at once, as a missing file does: it is given to
        // the client, which reports it.
        for usable in [&file.0, &missing, &directory] {
            let diagnosis = given(usable);
            assert!(diagnosis.limitations.is_empty(), "{usable:?}");
            assert_eq!(
                diagnosis
                    .client_context()
                    .encryption_options
                    .server_certificate,
                Some(usable.clone())
            );
        }
        // Withheld: a file larger than the client should read whole, and, on
        // Unix, a pipe nobody writes to.
        let large =
            entra::testing::file_with(&vec![0u8; (MAX_SERVER_CERTIFICATE_FILE + 1) as usize]);
        #[cfg(unix)]
        let fifo = entra::testing::Fifo::new();
        let withheld = [
            (&large.0, "The server certificate file is larger than 1 MiB"),
            #[cfg(unix)]
            (&fifo.0, "The server certificate file is not a regular file"),
        ];
        // Where the client makes no TLS handshake the file is not even read:
        // below Connection attempt, except at Network reachability with Strict
        // encryption, whose transport includes the handshake.
        for (depth, encrypt) in [
            (Depth::ConnectionInput, Encrypt::Mandatory),
            (Depth::NetworkReachability, Encrypt::Mandatory),
            (Depth::EndpointResolution, Encrypt::Strict),
        ] {
            let shallow = given_at(&large.0, depth, encrypt);
            assert!(
                shallow.limitations.is_empty(),
                "{depth:?} {encrypt:?}: {:#?}",
                shallow.limitations
            );
        }
        for (path, expected) in withheld {
            for diagnosis in [
                given(path),
                given_at(path, Depth::NetworkReachability, Encrypt::Strict),
            ] {
                assert_eq!(
                    diagnosis
                        .client_context()
                        .encryption_options
                        .server_certificate,
                    None,
                    "{path:?}"
                );
                assert!(
                    diagnosis
                        .limitations
                        .iter()
                        .any(|l| l.render("en-US").starts_with(expected)),
                    "{path:?}: {:#?}",
                    diagnosis.limitations
                );
            }
        }
    }

    /// Two redirects: the target is the last one, and the count is reported.
    #[test]
    fn the_last_of_several_redirects_is_the_target() {
        let stages = Stages::new()
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node1.example.net"),
                    (cs::PORT, "11000"),
                ],
            )
            .add(
                Stage::Login,
                None,
                13,
                16,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node2.example.net"),
                    (cs::PORT, "11001"),
                ],
            );
        let hops = redirect_hops(&stages.list.iter().collect::<Vec<_>>());
        assert_eq!(hops, ["node1.example.net:11000", "node2.example.net:11001"]);
    }

    /// The server closing the connection in pre-login or in login: the error
    /// keeps the client's `connectionClosed` code and gets the driver's
    /// summary for the read that failed in that phase.
    #[test]
    fn a_connection_the_server_closed_gets_the_read_summary_for_its_phase() {
        for (failed, expected) in [
            (Stage::Prelogin, "preloginFailure"),
            (Stage::Login, "communicationLinkFailure"),
        ] {
            let mut stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                );
            stages = if failed == Stage::Login {
                stages.add(Stage::Prelogin, Some(true), 2, 3, &[]).add(
                    Stage::Login,
                    Some(false),
                    3,
                    4,
                    &[],
                )
            } else {
                stages.add(Stage::Prelogin, Some(false), 2, 3, &[])
            };
            let report = observed(
                request("tcp:db01,1433", Depth::ConnectionAttempt),
                stages,
                Ended::Failed(Error::ConnectionClosed("closed by the server".to_string())),
            );
            let codes: Vec<&str> = report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::ConnectionAttempt)
                .filter_map(|e| e.code.as_deref())
                .collect();
            assert_eq!(
                codes,
                ["connectionClosed", expected],
                "{failed:?}: {:#?}",
                report.errors
            );
        }
    }

    /// After a redirect the certificate is the backend's: the gateway's is
    /// not reported for a connection whose handshake failed.
    #[test]
    fn the_gateways_certificate_is_not_reported_for_the_redirect_target() {
        let now = unix_ms_now() / 1000;
        let (not_before, not_after) =
            ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(
                Stage::Certificate,
                Some(true),
                4,
                4,
                &[
                    (cs::NOT_BEFORE, not_before.as_str()),
                    (cs::NOT_AFTER, not_after.as_str()),
                    (cs::EXPECTED_NAME, "db01"),
                    (cs::NAME_MATCHES, "true"),
                    (cs::CHAIN_VALIDATED, "true"),
                    (cs::NAME_VALIDATED, "true"),
                ],
            )
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::HOST, "node7.example.net"),
                    (cs::PORT, "11000"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                7,
                8,
                &[(cs::HOST, "node7.example.net"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(Stage::Prelogin, Some(true), 9, 10, &[])
            .add(Stage::Tls, Some(false), 10, 12, &[]);
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::CertificateMismatch),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("certificateValidity"), None);
        assert!(
            report.limitations.iter().any(|l| l
                .render("en-US")
                .starts_with("The server certificate's subject")),
            "{:#?}",
            report.limitations
        );
    }

    /// A routing redirect reconnects over TCP whatever the target's protocol:
    /// a refused connect where a named pipe login was sent is worded as TCP's,
    /// not as a pipe that did not open.
    #[test]
    fn a_pipe_login_redirected_to_a_refused_tcp_port_reads_as_tcp() {
        let refused = if cfg!(windows) {
            10061
        } else if cfg!(target_os = "macos") {
            61
        } else {
            111
        };
        let stages = Stages::new()
            .add(
                Stage::Pipe,
                Some(true),
                0,
                1,
                &[
                    (cs::KIND, cs::KIND_NAMED_PIPE),
                    (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                ],
            )
            .add(Stage::Prelogin, Some(true), 1, 2, &[])
            .add(Stage::Login, None, 2, 4, &[(cs::REDIRECTED, "true")])
            .add(
                Stage::Dns,
                Some(true),
                5,
                6,
                &[(cs::HOST, "node7"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                6,
                7,
                &[
                    (cs::ADDRESS, "10.0.0.9"),
                    (cs::PORT, "11000"),
                    (cs::OS_ERROR, &refused.to_string()),
                    (cs::ERROR, "Connection refused"),
                ],
            );
        let report = observed(
            request(r"np:\\db01\pipe\sql\query", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(refused))),
        );
        let worded: Vec<String> = report
            .errors
            .iter()
            .filter(|e| !e.superseded && e.source == "os")
            .filter_map(|e| e.text.as_ref().map(|t| t.render("en-US")))
            .collect();
        assert!(
            worded.iter().any(|t| t.starts_with("TCP Provider: ")),
            "{:#?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .filter_map(|e| e.text.as_ref().map(|t| t.render("en-US")))
                .all(|t| !t.starts_with("Named Pipes Provider: ")),
            "{:#?}",
            report.errors
        );
    }

    /// Without a prefix the client's protocol order moves on: the transports
    /// it moved past are evidence, marked superseded, and the attempt is the
    /// last transport's. A TCP path the pipe that opened replaced does not
    /// apply.
    #[test]
    fn the_protocol_order_is_reported_as_the_client_followed_it() {
        // A name that does not resolve, then the server's standard pipe.
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(false),
                0,
                5,
                &[
                    (cs::HOST, "db01"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known."),
                ],
            )
            .add(
                Stage::Pipe,
                Some(true),
                6,
                7,
                &[
                    (cs::KIND, cs::KIND_NAMED_PIPE),
                    (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                ],
            )
            .add(Stage::Prelogin, Some(true), 7, 8, &[])
            .add(Stage::Login, Some(true), 8, 9, &[]);
        let report = observed(
            request("db01", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        );
        for id in [CheckId::NameResolution, CheckId::TcpConnect] {
            assert_eq!(
                checked(&report, id).skip,
                Some(not_on_the_path_skip()),
                "{id:?}"
            );
        }
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Passed);
        assert_eq!(attempt.field("transport"), Some("namedPipe"));
        assert_eq!(attempt.field("pipe"), Some(r"\\db01\pipe\sql\query"));
        assert!(
            report.errors.iter().all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.text.render("en-US").starts_with("TCP did not connect")),
            "{:#?}",
            report.findings
        );

        // Shared memory first, which did not open, then TCP.
        let stages = Stages::new()
            .add(
                Stage::Pipe,
                Some(false),
                0,
                1,
                &[
                    (cs::KIND, cs::KIND_SHARED_MEMORY),
                    (cs::PIPE_PATH, r"\\.\pipe\SQLLocal\MSSQLSERVER"),
                    (cs::OS_ERROR, "2"),
                    (cs::ERROR, "The system cannot find the file specified."),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                2,
                3,
                &[(cs::HOST, "localhost"), (cs::ADDRESSES, "127.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                3,
                4,
                &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 4, 5, &[])
            .add(Stage::Login, Some(true), 5, 6, &[]);
        let report = observed(
            request("localhost", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        );
        assert!(
            report.findings.iter().any(|f| f
                .text
                .render("en-US")
                .starts_with("Shared memory to this computer did not open")),
            "{:#?}",
            report.findings
        );
        let set_aside = report
            .errors
            .iter()
            .find(|e| e.os_error == Some(2))
            .unwrap();
        assert!(set_aside.superseded && set_aside.text.is_none());
        assert_eq!(
            checked(&report, CheckId::TcpConnect).coverage,
            Coverage::Passed
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("transport"), None, "{attempt:#?}");
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);

        // Shared memory opened, but its pre-login failed in a way the client
        // moves on from: not "did not open", and its phase error is kept as
        // superseded evidence, named with the transport.
        let stages = Stages::new()
            .add(
                Stage::Pipe,
                Some(true),
                0,
                1,
                &[
                    (cs::KIND, cs::KIND_SHARED_MEMORY),
                    (cs::PIPE_PATH, r"\\.\pipe\SQLLocal\MSSQLSERVER"),
                ],
            )
            .add(
                Stage::Prelogin,
                Some(false),
                1,
                2,
                &[
                    (cs::OS_ERROR, "232"),
                    (cs::ERROR, "The pipe is being closed."),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                3,
                4,
                &[(cs::HOST, "localhost"), (cs::ADDRESSES, "127.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                4,
                5,
                &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 5, 6, &[])
            .add(Stage::Login, Some(true), 6, 7, &[]);
        let report = observed(
            request("localhost", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        );
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.text.contains("did not open")),
            "{:#?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| f.text.render("en-US")
                == "Shared memory to this computer opened, but the connection attempt over it \
                    failed (The pipe is being closed); without a protocol prefix sqlcmd then \
                    tries TCP, checked below."),
            "{:#?}",
            report.findings
        );
        let phase = report
            .errors
            .iter()
            .find(|e| e.os_error == Some(232))
            .unwrap();
        assert!(phase.superseded, "{phase:#?}");
        assert_eq!(phase.message.render("en-US"), "The pipe is being closed");
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("transport"), None, "{attempt:#?}");
        assert_eq!(report.outcome, DiagnosticOutcome::Passed);

        // Shared memory that answered ends the protocol order there.
        let stages = Stages::new()
            .add(
                Stage::Pipe,
                Some(true),
                0,
                1,
                &[
                    (cs::KIND, cs::KIND_SHARED_MEMORY),
                    (cs::PIPE_PATH, r"\\.\pipe\SQLLocal\MSSQLSERVER"),
                ],
            )
            .add(Stage::Prelogin, Some(true), 1, 2, &[])
            .add(Stage::Login, Some(false), 2, 3, &[]);
        let report = observed(
            request("localhost", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(server_error(18456, "Login failed for user 'sa'.")),
        );
        for id in [
            CheckId::NameResolution,
            CheckId::InstanceResolution,
            CheckId::TcpConnect,
        ] {
            assert_eq!(
                checked(&report, id).skip,
                Some(shared_memory_first_skip()),
                "{id:?}"
            );
        }
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed);
        assert_eq!(attempt.field("transport"), Some("sharedMemory"));
        assert_eq!(attempt.field("failedPhase"), Some("login"));
    }

    /// Without a prefix, a named instance's protocol order moves on from TCP
    /// to the pipe SQL Server Browser listed, and the finding says so, as
    /// `pipeSource` does, whether TCP did not connect or connected and its
    /// attempt failed before the login; a default instance's order moves on
    /// to the server's standard pipe.
    #[test]
    fn the_pipe_the_protocol_order_moved_on_to_is_named_by_its_source() {
        let listed = r"\\db01\pipe\MSSQL$INST\custom";
        let refused = (
            Stage::Tcp,
            Some(false),
            &[
                (cs::ADDRESS, "10.0.0.1"),
                (cs::PORT, "50001"),
                (cs::IO_KIND, "ConnectionRefused"),
                (cs::OS_ERROR, "10061"),
                (cs::ERROR, "refused"),
            ][..],
        );
        // SQL Server Browser listed a TCP port and a custom pipe; TCP did not
        // connect, or connected and pre-login failed; then the listed pipe.
        let named = |tcp_connected: bool, depth_reached: bool| {
            let stages = Stages::new()
                .add(
                    Stage::InstanceLookup,
                    Some(true),
                    0,
                    1,
                    &[
                        (cs::SERVER, "db01"),
                        (cs::INSTANCE, "INST"),
                        (cs::ADDRESSES, "10.0.0.1"),
                        (cs::PORT, "50001"),
                        (cs::PIPE_PATH, listed),
                    ],
                )
                .add(
                    Stage::Dns,
                    Some(true),
                    1,
                    2,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                );
            let stages = if tcp_connected {
                stages
                    .add(
                        Stage::Tcp,
                        Some(true),
                        2,
                        3,
                        &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "50001")],
                    )
                    .add(
                        Stage::Prelogin,
                        Some(false),
                        3,
                        5,
                        &[(cs::ERROR, "The connection was reset.")],
                    )
            } else {
                stages.add(refused.0, refused.1, 2, 5, refused.2)
            };
            let stages = stages.add(
                Stage::Pipe,
                Some(true),
                6,
                7,
                &[(cs::KIND, cs::KIND_NAMED_PIPE), (cs::PIPE_PATH, listed)],
            );
            if depth_reached {
                stages.add(Stage::Prelogin, Some(true), 7, 8, &[]).add(
                    Stage::Login,
                    Some(true),
                    8,
                    9,
                    &[],
                )
            } else {
                stages
            }
        };
        let finding = |report: &Report, start: &str| {
            report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .find(|text| text.starts_with(start))
                .unwrap_or_else(|| panic!("{start}: {:#?}", report.findings))
        };

        for (tcp_connected, start) in [
            (false, "TCP did not connect"),
            (true, "The connection attempt over TCP failed"),
        ] {
            let report = observed(
                request(r"db01\INST", Depth::ConnectionAttempt),
                named(tcp_connected, true),
                Ended::Connected,
            );
            let text = finding(&report, start);
            assert!(
                text.ends_with("was made over the pipe SQL Server Browser listed."),
                "{text}"
            );
            assert_eq!(
                checked(&report, CheckId::InstanceResolution).field("pipeSource"),
                Some("sqlBrowser")
            );
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).field("pipe"),
                Some(listed)
            );
            let text = report::text(&report);
            assert!(!text.contains("standard pipe"), "{text}");
        }

        // Below the connection attempt: the pipe the order tries next.
        let report = observed(
            request(r"db01\INST", Depth::NetworkReachability),
            named(false, false),
            Ended::Stopped,
        );
        let text = finding(&report, "TCP did not connect");
        assert!(
            text.ends_with("then tries the pipe SQL Server Browser listed."),
            "{text}"
        );

        // A default instance: the server's standard pipe.
        let standard = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(refused.0, refused.1, 1, 5, refused.2)
            .add(
                Stage::Pipe,
                Some(true),
                6,
                7,
                &[
                    (cs::KIND, cs::KIND_NAMED_PIPE),
                    (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                ],
            )
            .add(Stage::Prelogin, Some(true), 7, 8, &[])
            .add(Stage::Login, Some(true), 8, 9, &[]);
        let report = observed(
            request("db01", Depth::ConnectionAttempt),
            standard,
            Ended::Connected,
        );
        let text = finding(&report, "TCP did not connect");
        assert!(text.ends_with("over the server's standard pipe."), "{text}");
    }

    /// The SQL Server Browser lookup is read from its stage: its port, or why
    /// it gave none, with the checks that need a port skipped.
    #[test]
    fn the_instance_lookup_is_read_from_its_stage() {
        let answered = Stages::new()
            .add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PORT, "50001"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                3,
                4,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            );
        let report = observed(
            request(r"db01\SQL2022", Depth::EndpointResolution),
            answered,
            Ended::Stopped,
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Passed);
        assert_eq!(lookup.field("port"), Some("50001"));
        assert_eq!(lookup.deadline_ms, Some(BROWSER_TIMEOUT_MS));

        let unusable = Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            3,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::RESULT, cs::NO_ENDPOINT),
            ],
        );
        let report = observed(
            request(r"db01\SQL2022", Depth::SessionValidation),
            unusable,
            Ended::Failed(Error::ConnectionError("no endpoint".to_string())),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Diagnosed);
        assert_eq!(lookup.field("result"), Some("noTcpPort"));
        assert_eq!(
            checked(&report, CheckId::NameResolution).coverage,
            Coverage::Passed
        );
        for id in [CheckId::TcpConnect, CheckId::ConnectionAttempt] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::PortRequired),
                "{id:?}"
            );
        }
        // One failure, reported once: by the lookup, not the attempt too.
        let failing: Vec<CheckId> = report
            .errors
            .iter()
            .filter(|e| e.source != "client")
            .map(|e| e.check)
            .collect();
        assert_eq!(
            failing,
            [CheckId::InstanceResolution],
            "{:#?}",
            report.errors
        );

        let unresolved = Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            3,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::RESULT, "nameResolutionFailed"),
                (cs::OS_ERROR, "11001"),
                (cs::ERROR, "No such host is known."),
            ],
        );
        let report = observed(
            request(r"db01\SQL2022", Depth::NetworkReachability),
            unresolved,
            Ended::Failed(Error::ConnectionError("x".to_string())),
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("result"),
            Some("notFound")
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).skip,
            Some(Skip::BlockedBy(CheckId::NameResolution))
        );
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::BlockedBy(CheckId::NameResolution))
        );
        // Worded as the driver prints it: SNI resolves the name inside its
        // SQL Server Browser lookup and reports error 26, not the TCP
        // provider; the network-related summary follows.
        let text = report::text(&report);
        let errors: Vec<&str> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("Sqlcmd: Error:"))
            .collect();
        assert!(
            errors[0].contains(
                "SQL Server Network Interfaces: Error Locating Server/Instance Specified \
                 [xFFFFFFFF]."
            ),
            "{text}"
        );
        assert!(errors[1].contains("A network-related"), "{text}");
        assert!(!text.contains("TCP Provider"), "{text}");
    }

    /// SQL Server Browser answered for `db01\SQL2022` with no TCP port.
    fn no_port_stages(result: &str) -> Stages {
        Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            3,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::RESULT, result),
            ],
        )
    }

    /// The Browser lookup's resolving used up its time limit before SQL
    /// Server Browser was asked (`timedOut`, no addresses; a silent Browser is
    /// `noAnswer`): name resolution timed out, within the lookup's limit, and
    /// instance resolution is blocked by it, asking for no port.
    #[test]
    fn a_lookup_whose_resolving_timed_out_is_a_name_resolution_timeout() {
        let stages = || {
            Stages::new().add(
                Stage::InstanceLookup,
                Some(false),
                0,
                2000,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::RESULT, "timedOut"),
                    (
                        cs::ERROR,
                        "Resolving 'db01' for the SQL Server Browser lookup did not complete \
                         within 2000ms.",
                    ),
                ],
            )
        };
        for depth in [Depth::EndpointResolution, Depth::NetworkReachability] {
            let report = observed(
                request("db01\\SQL2022", depth),
                stages(),
                Ended::Failed(Error::ConnectionError("timed out".to_string())),
            );
            let name = checked(&report, CheckId::NameResolution);
            assert_eq!(name.coverage, Coverage::Inconclusive, "{name:#?}");
            assert_eq!(name.field("result"), Some("timedOut"));
            assert_eq!(name.field("host"), Some("db01"));
            assert_eq!(name.deadline_ms, Some(BROWSER_TIMEOUT_MS));
            assert_eq!(
                checked(&report, CheckId::InstanceResolution).skip,
                Some(Skip::BlockedBy(CheckId::NameResolution))
            );
            assert!(
                report
                    .checks
                    .iter()
                    .all(|c| c.field(REQUIRES).is_none() && c.skip != Some(Skip::PortRequired)),
                "{:#?}",
                report.checks
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.text.render("en-US") != PORT_REQUEST),
                "{:#?}",
                report.findings
            );
            assert!(
                report.findings.iter().all(|f| !f.text.contains("2000ms..")),
                "{:#?}",
                report.findings
            );
            assert_eq!(report.exit_code(), 2, "{depth:?}");
        }
    }

    /// The attempt's time limit dropped the Browser lookup while it was still
    /// resolving (abandoned, no addresses): name resolution timed out within
    /// `-l`, and instance resolution is blocked by it, asking for no port.
    /// Dropped after resolving, the lookup is the Browser's to answer.
    #[test]
    fn a_lookup_dropped_while_resolving_is_a_name_resolution_timeout() {
        let dropped = |addresses: Option<&'static str>| {
            let mut fields = vec![(cs::SERVER, "db01"), (cs::INSTANCE, "SQL2022")];
            if let Some(addresses) = addresses {
                fields.push((cs::ADDRESSES, addresses));
            }
            Stages::new().add(Stage::InstanceLookup, None, 0, 1000, &fields)
        };
        for depth in [Depth::EndpointResolution, Depth::NetworkReachability] {
            let mut short = request("db01\\SQL2022", depth);
            short.login_timeout_seconds = 1;
            let report = observed(short, dropped(None), timed_out());
            let name = checked(&report, CheckId::NameResolution);
            assert_eq!(name.coverage, Coverage::Inconclusive, "{name:#?}");
            assert_eq!(name.field("result"), Some("timedOut"));
            assert_eq!(name.field("host"), Some("db01"));
            assert_eq!(name.deadline_ms, Some(1000));
            assert_eq!(
                checked(&report, CheckId::InstanceResolution).skip,
                Some(Skip::BlockedBy(CheckId::NameResolution)),
                "{depth:?}"
            );
            assert!(
                report
                    .checks
                    .iter()
                    .all(|c| c.field(REQUIRES).is_none() && c.skip != Some(Skip::PortRequired)),
                "{:#?}",
                report.checks
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.text.render("en-US") != PORT_REQUEST),
                "{:#?}",
                report.findings
            );
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.text.contains("no answer within 1 s")),
                "{:#?}",
                report.findings
            );
            assert_eq!(report.exit_code(), 2, "{depth:?}");
        }

        // Resolved, then dropped while waiting for SQL Server Browser.
        let mut short = request("db01\\SQL2022", Depth::EndpointResolution);
        short.login_timeout_seconds = 1;
        let report = observed(short, dropped(Some("10.0.0.1")), timed_out());
        assert_eq!(
            checked(&report, CheckId::NameResolution).field("result"),
            Some("resolved")
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.field("result"), Some("timedOut"), "{lookup:#?}");

        // A cancel while resolving is a cancel, not a timeout.
        let report = canceled_with(
            request("db01\\SQL2022", Depth::NetworkReachability),
            dropped(None),
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).skip,
            Some(Skip::Canceled)
        );
    }

    const PORT_REQUEST: &str = "Give the instance's port explicitly, as -S db01,<port>: sqlcmd \
                                does not try port 1433 or any other port for a named instance \
                                whose port SQL Server Browser did not give.";

    /// The request for an explicit `host,port` is on instance resolution
    /// itself, in the text and JSON reports, with the host and instance shown
    /// as they are.
    fn assert_port_requested(report: &Report) {
        let lookup = checked(report, CheckId::InstanceResolution);
        assert_eq!(lookup.field(REQUIRES), Some(REQUIRES_EXPLICIT_PORT));
        let requests: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.text.render("en-US") == PORT_REQUEST)
            .collect();
        assert_eq!(requests.len(), 1, "{:#?}", report.findings);
        assert_eq!(requests[0].check, CheckId::InstanceResolution);
        assert_eq!(requests[0].certainty, Certainty::Informational);

        let text = report::text(report);
        assert!(
            text.contains(
                "  Instance resolution   DIAGNOSED         3 ms  db01\\SQL2022: no usable port; needs an explicit host,port\n"
            ) || text.contains(
                "  Instance resolution   INCONCLUSIVE      3 ms  db01\\SQL2022: no usable port; needs an explicit host,port\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "[informational] Give the instance's port explicitly, as -S db01,<port>: sqlcmd \
                 does not try port 1433"
            ),
            "{text}"
        );
        let json = report::json(report).unwrap();
        assert!(json.contains("\"requires\": \"explicitPort\""), "{json}");
        assert!(
            json.contains("\"text\": \"Give the instance's port explicitly, as -S db01,<port>:"),
            "{json}"
        );
    }

    /// At `endpointResolution` no check that needs a port is in scope, and
    /// instance resolution still asks for the port.
    #[test]
    fn a_named_instance_without_a_port_asks_for_it_at_endpoint_resolution() {
        let report = observed(
            request(r"db01\SQL2022", Depth::EndpointResolution),
            no_port_stages(cs::NO_ENDPOINT),
            Ended::Stopped,
        );
        assert_port_requested(&report);
        let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            [
                CheckId::ConnectionInput,
                CheckId::NameResolution,
                CheckId::InstanceResolution
            ]
        );
        let json = report::json(&report).unwrap();
        assert!(!json.contains("explicitPortRequired"), "{json}");

        let mut local = request(r"db01\SQL2022", Depth::EndpointResolution);
        local.local_detail = true;
        let report = observed(local, no_port_stages(cs::NO_ENDPOINT), Ended::Stopped);
        let text = report::text(&report);
        assert!(text.contains("as -S db01,<port>:"), "{text}");
    }

    /// At the default depth the checks that need the port are skipped,
    /// blocked by instance resolution, which asks for it.
    #[test]
    fn a_named_instance_without_a_port_blocks_the_deeper_checks() {
        let report = observed(
            request(r"db01\SQL2022", Depth::SessionValidation),
            no_port_stages(cs::NO_ENDPOINT),
            Ended::Failed(Error::ConnectionError("no endpoint".to_string())),
        );
        assert_port_requested(&report);
        let text = report::text(&report);
        let json = report::json(&report).unwrap();
        for id in [
            CheckId::TcpConnect,
            CheckId::ConnectionAttempt,
            CheckId::SessionValidation,
        ] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::PortRequired),
                "{id:?}"
            );
            let line = format!(
                "  {:<20}  SKIPPED                 blocked by Instance resolution: give an \
                 explicit host,port for the named instance\n",
                id.title_in("en-US")
            );
            assert!(text.contains(&line), "{line}{text}");
            let entry = format!(
                "{{ \"check\": \"{}\", \"depth\": \"{}\", \"status\": \"skipped\", \
                 \"reason\": \"explicitPortRequired\", \"blockedBy\": \"instanceResolution\", \
                 \"detail\": \"blocked by Instance resolution: give an explicit host,port for \
                 the named instance\" }}",
                id.name(),
                id.depth().name()
            );
            assert!(json.contains(&entry), "{entry}\n{json}");
        }
    }

    /// When this computer would not let the Browser request out, the run is
    /// partial, and instance resolution still asks for the port it blocks on.
    #[test]
    fn a_browser_request_refused_here_still_asks_for_the_port() {
        let report = observed(
            request(r"db01\SQL2022", Depth::SessionValidation),
            no_port_stages("socketFailed"),
            Ended::Failed(Error::ConnectionError("no socket".to_string())),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).coverage,
            Coverage::Inconclusive
        );
        assert_port_requested(&report);
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::PortRequired)
        );
    }

    /// `np:host\instance` with no pipe from the Browser: the checks after it
    /// are blocked by it, and no port is asked for.
    #[test]
    fn a_pipe_instance_without_a_pipe_asks_for_no_port() {
        let report = observed(
            request(r"np:db01\SQL2022", Depth::SessionValidation),
            no_port_stages("noAnswer"),
            Ended::Failed(Error::ConnectionError("no answer".to_string())),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_ne!(lookup.coverage, Coverage::Passed);
        assert_eq!(lookup.field(REQUIRES), None);
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.text.contains("port explicitly")),
            "{:#?}",
            report.findings
        );
        for id in [CheckId::ConnectionAttempt, CheckId::SessionValidation] {
            assert_eq!(
                checked(&report, id).skip,
                Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                "{id:?}"
            );
        }
        let json = report::json(&report).unwrap();
        assert!(!json.contains("explicitPort"), "{json}");
    }

    /// The text report says what the Browser did not give a pipe instance:
    /// its pipe, not a port.
    #[test]
    fn a_pipe_instance_without_a_pipe_reads_as_no_usable_pipe() {
        let report = observed(
            request(r"np:db01\SQL2022", Depth::SessionValidation),
            no_port_stages("noAnswer"),
            Ended::Failed(Error::ConnectionError("no answer".to_string())),
        );
        let text = report::text(&report);
        assert!(
            text.contains(
                "  Instance resolution   INCONCLUSIVE      3 ms  db01\\SQL2022: no usable pipe\n"
            ),
            "{text}"
        );
        assert!(!text.contains("no usable port"), "{text}");
    }

    /// The SPN reported is the one the client recorded requesting.
    #[test]
    fn the_reported_spn_is_the_one_the_client_requested() {
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(
                Stage::Login,
                Some(false),
                3,
                4,
                &[(cs::SPN, "MSSQLSvc/db01.contoso.com:1433")],
            );
        let report = observed(
            integrated,
            stages,
            Ended::Failed(server_error(18456, "Login failed.")),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("spn"), Some("MSSQLSvc/db01.contoso.com:1433"));
    }

    /// The ticket cache is looked for within what is left of the attempt's
    /// time limit: an attempt that used it all waits no longer for a slow
    /// cache (on a network mount, say), and the lookup's time is the check's.
    #[test]
    fn the_ticket_cache_lookup_has_only_what_is_left_of_the_time_limit() {
        let stages = || {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Login, Some(false), 3, 4, &[])
        };
        let slow: fn() -> (&'static str, String) = || {
            std::thread::sleep(Duration::from_millis(1500));
            ("found", "KRB5CCNAME".to_string())
        };
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        integrated.login_timeout_seconds = 1;

        let started = Instant::now();
        let report = observed_lasting_with(
            integrated.clone(),
            stages(),
            Ended::Failed(server_error(18456, "Login failed.")),
            1000,
            |diagnosis| diagnosis.ticket_cache = Some(slow),
        );
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "{:?}",
            started.elapsed()
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("kerberosTicketCache"), Some("notChecked"));
        assert!(attempt.duration_ms.unwrap() < 1500, "{attempt:#?}");

        // With time left, the lookup finishes, and its time is counted.
        let quick: fn() -> (&'static str, String) = || {
            std::thread::sleep(Duration::from_millis(200));
            ("found", "KRB5CCNAME".to_string())
        };
        let report = observed_lasting_with(
            integrated,
            stages(),
            Ended::Failed(server_error(18456, "Login failed.")),
            10,
            |diagnosis| diagnosis.ticket_cache = Some(quick),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
        assert!(attempt.duration_ms.unwrap() >= 200, "{attempt:#?}");
    }

    /// A login with integrated authentication that the server refused,
    /// replayed with the ticket cache lookup giving `state` (looked for in
    /// `KRB5CCNAME`), failing in `failed` (the login, or before it).
    fn integrated_login_refused(state: &'static str, failed: Stage) -> Report {
        integrated_login_ended(state, failed, 18456, "Login failed.")
    }

    /// As [`integrated_login_refused`], with the server's error `number`.
    fn integrated_login_ended(
        state: &'static str,
        failed: Stage,
        number: u32,
        message: &str,
    ) -> Report {
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        let mut stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            );
        stages = if failed == Stage::Login {
            stages.add(Stage::Prelogin, Some(true), 2, 3, &[]).add(
                Stage::Login,
                Some(false),
                3,
                4,
                &[],
            )
        } else {
            stages.add(failed, Some(false), 2, 3, &[])
        };
        let lookup: fn() -> (&'static str, String) = match state {
            "notFound" => || ("notFound", "KRB5CCNAME".to_string()),
            _ => || ("found", "KRB5CCNAME".to_string()),
        };
        observed_with(
            integrated,
            stages,
            Ended::Failed(server_error(number, message)),
            |diagnosis| diagnosis.ticket_cache = Some(lookup),
        )
    }

    /// A login refused with integrated authentication, and no ticket cache
    /// where sqlcmd looked: the connection attempt says so. With a cache, or
    /// a failure before the login, it does not.
    #[test]
    fn a_refused_integrated_login_without_a_ticket_cache_is_suspected() {
        let suspected = no_ticket_cache_finding(Some("KRB5CCNAME"));
        let claims = |report: &Report| {
            report.findings.iter().any(|f| {
                f.check == CheckId::ConnectionAttempt
                    && f.certainty == Certainty::Suspected
                    && f.text == suspected
            })
        };
        let report = integrated_login_refused("notFound", Stage::Login);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("kerberosTicketCache"), Some("notFound"));
        assert_eq!(attempt.field("failedPhase"), Some("login"));
        assert!(claims(&report), "{:#?}", report.findings);

        let report = integrated_login_refused("found", Stage::Login);
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).field("kerberosTicketCache"),
            Some("found")
        );
        assert!(!claims(&report), "{:#?}", report.findings);

        let report = integrated_login_refused("notFound", Stage::Prelogin);
        assert_ne!(
            checked(&report, CheckId::ConnectionAttempt).field("failedPhase"),
            Some("login")
        );
        assert!(!claims(&report), "{:#?}", report.findings);

        // A database the server would not open comes after a login that
        // succeeded: a cache sqlcmd did not find (a KCM or KEYRING one, say)
        // served it, and no missing ticket is suggested.
        for number in DATABASE_ERRORS {
            let report =
                integrated_login_ended("notFound", Stage::Login, number, "Cannot open database");
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.field("kerberosTicketCache"), Some("notFound"));
            assert_eq!(attempt.field("failedPhase"), Some("login"));
            assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
            assert!(!claims(&report), "{number}: {:#?}", report.findings);
        }
    }

    /// The session's clock offset beyond what Kerberos tolerates by default
    /// is noted; within it, nothing is.
    #[test]
    fn a_clock_offset_beyond_the_kerberos_tolerance_is_noted() {
        let sent = 1_800_000_000_000;
        let received = sent + 20;
        let middle = sent + 10;
        for (offset, noted) in [
            (KERBEROS_CLOCK_TOLERANCE_MS + 1_000, Some("ahead of")),
            (-(KERBEROS_CLOCK_TOLERANCE_MS + 60_000), Some("behind")),
            (KERBEROS_CLOCK_TOLERANCE_MS, None),
            (-KERBEROS_CLOCK_TOLERANCE_MS + 1, None),
            (0, None),
        ] {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            let probe = SessionProbe {
                engine_edition: 2,
                server_unix_ms: Some(middle + offset),
                auth_scheme: None,
            };
            diagnosis.session_probed(
                Check::new(CheckId::SessionValidation, Coverage::Passed),
                &probe,
                sent,
                received,
            );
            let report = diagnosis.finish(0, 0);
            let check = checked(&report, CheckId::SessionValidation);
            assert_eq!(check.coverage, Coverage::Passed);
            let expected_offset = offset.to_string();
            assert_eq!(
                check.field("clockOffsetMs"),
                noted.map(|_| expected_offset.as_str())
            );
            let notes: Vec<&Finding> = report
                .findings
                .iter()
                .filter(|f| f.check == CheckId::SessionValidation)
                .collect();
            match noted {
                Some(direction) => {
                    assert_eq!(notes.len(), 1, "{offset}: {notes:#?}");
                    assert_eq!(notes[0].certainty, Certainty::Informational);
                    let seconds = offset.abs() / 1000;
                    assert_eq!(
                        notes[0].text.render("en-US"),
                        format!(
                            "The server's clock is {seconds} s {direction} the client's, more \
                             than the 5 minutes Kerberos tolerates by default."
                        )
                    );
                }
                None => assert!(notes.is_empty(), "{offset}: {notes:#?}"),
            }
        }
    }

    /// An integrated login over TCP whose login stage recorded `details` and
    /// ended as `ended`, without a ticket cache lookup.
    fn integrated_login(details: &[(&'static str, &str)], ended: Ended) -> Report {
        integrated_login_with_cache(details, ended, None)
    }

    /// [`integrated_login`], looking for the ticket cache with `cache`.
    fn integrated_login_with_cache(
        details: &[(&'static str, &str)],
        ended: Ended,
        cache: Option<fn() -> (&'static str, String)>,
    ) -> Report {
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        let ok = matches!(ended, Ended::Connected);
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Login, Some(ok), 3, 4, details);
        observed_with(integrated, stages, ended, |diagnosis| {
            diagnosis.ticket_cache = cache;
        })
    }

    /// The failure this platform's security package reports when the KDC has
    /// no single account for the SPN.
    fn spn_unknown_failure() -> Error {
        #[cfg(unix)]
        let error = mssql_tds::security::SecurityError::GssapiError {
            major: 13 << 16,
            minor: (-1_765_328_377_i32) as u32,
            message: "Major: Unspecified GSS failure; Minor: Server not found in Kerberos \
                      database"
                .to_string(),
        };
        #[cfg(windows)]
        let error = mssql_tds::security::SecurityError::InitContextFailed {
            code: 0x8009_0303,
            message: "Target unknown (SPN not found)".to_string(),
        };
        Error::Security(error)
    }

    /// A security package's code is kept, outer status first, and the finding
    /// says what the code establishes and no more: a principal the KDC does
    /// not know is a missing SPN, a duplicate one, or another one.
    #[test]
    fn a_kerberos_code_is_kept_and_says_no_more_than_it_establishes() {
        let report = integrated_login(
            &[
                (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                (cs::PACKAGE, "Kerberos"),
            ],
            Ended::Failed(spn_unknown_failure()),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{attempt:#?}");
        assert_eq!(
            attempt.domain.as_ref().unwrap().primary,
            "security.authentication.kerberos"
        );
        assert_eq!(attempt.field("spnSource"), Some("requested"));
        assert_eq!(attempt.field("securityPackage"), Some("Kerberos"));
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        let codes: Vec<(&str, Option<&str>)> = report
            .errors
            .iter()
            .map(|e| (e.source, e.code.as_deref()))
            .collect();
        #[cfg(unix)]
        assert_eq!(
            codes,
            [
                ("gssapi", Some("GSS_S_FAILURE")),
                ("kerberos", Some("KRB5KDC_ERR_S_PRINCIPAL_UNKNOWN"))
            ]
        );
        #[cfg(windows)]
        assert_eq!(codes, [("sspi", Some("SEC_E_TARGET_UNKNOWN"))]);
        // GSSAPI's code is the KDC's own; SSPI's says the target is unknown
        // or unreachable.
        let says = if cfg!(windows) {
            "unknown or unreachable"
        } else {
            "no single account"
        };
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.contains(says))
            .expect("the code's signal is a finding");
        assert_eq!(finding.certainty, Certainty::Confirmed);
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Suspected),
            "{:#?}",
            report.findings
        );
        assert!(
            !report
                .limitations
                .iter()
                .any(|l| l.contains("generic SSPI")),
            "{:#?}",
            report.limitations
        );

        // Where sqlcmd looked for a cache says less than the KDC's answer: a
        // client that reached the KDC had a ticket, whatever cache held it.
        let report = integrated_login_with_cache(
            &[(cs::SPN, "MSSQLSvc/db01.contoso.com:1433")],
            Ended::Failed(spn_unknown_failure()),
            Some(|| ("notFound", "default".to_string())),
        );
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).field("kerberosTicketCache"),
            Some("notFound")
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Suspected),
            "{:#?}",
            report.findings
        );
    }

    /// A failure whose codes establish nothing specific is inconclusive, and
    /// the report says that it establishes no single cause.
    #[test]
    fn a_generic_security_failure_is_inconclusive() {
        let report = integrated_login(
            &[(cs::SPN, "MSSQLSvc/db01.contoso.com:1433")],
            Ended::Failed(Error::Security(
                mssql_tds::security::SecurityError::InternalError("unexpected".to_string()),
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Inconclusive, "{attempt:#?}");
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.contains("does not establish a missing or duplicate SPN")),
            "{:#?}",
            report.limitations
        );
    }

    /// What the security context negotiated is reported: the package asked
    /// for, the one negotiated and whether it completed. Negotiate's choice
    /// of NTLM, once the negotiation completed, is a finding; why it chose
    /// NTLM is a limitation, unless the retry without an SPN explains it.
    /// Before it completed, NTLM is only the package being tried.
    #[test]
    fn what_negotiate_chose_is_reported() {
        let refused = || {
            Ended::Failed(server_error(
                18452,
                "Login failed. The login is from an untrusted domain and cannot be used with \
                 Integrated authentication.",
            ))
        };
        let chose_ntlm = |report: &Report| {
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Confirmed && f.text.contains("chose NTLM"))
        };
        let reason_unknown = |report: &Report| {
            report
                .limitations
                .iter()
                .any(|l| l.contains("does not report why Negotiate chose NTLM"))
        };

        let report = integrated_login(
            &[
                (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "NTLM"),
                (cs::NEGOTIATION_COMPLETE, "true"),
            ],
            refused(),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("securityPackage"), Some("Negotiate"));
        assert_eq!(attempt.field("negotiatedPackage"), Some("NTLM"));
        assert_eq!(attempt.field("negotiationComplete"), Some("true"));
        assert_eq!(attempt.field("retriedWithoutSpn"), None);
        assert!(chose_ntlm(&report), "{:#?}", report.findings);
        assert!(reason_unknown(&report), "{:#?}", report.limitations);
        // 18452 with integrated authentication is not one cause.
        assert!(
            report.limitations.iter().any(|l| l.contains("18452")),
            "{:#?}",
            report.limitations
        );

        // NTLM tried before the negotiation completed, then the next
        // exchange failed: the package is shown as the one tried, and the
        // failed exchange, not a choice of NTLM, is what the report says.
        let report = integrated_login(
            &[
                (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "NTLM"),
                (cs::NEGOTIATION_COMPLETE, "false"),
            ],
            Ended::Failed(Error::Security(
                mssql_tds::security::SecurityError::InitContextFailed {
                    code: 0x8009_0308,
                    message: "The token supplied to the function is invalid".to_string(),
                },
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("negotiatedPackage"), Some("NTLM"));
        assert_eq!(attempt.field("negotiationComplete"), Some("false"));
        assert_eq!(attempt.coverage, Coverage::Inconclusive, "{attempt:#?}");
        assert!(!chose_ntlm(&report), "{:#?}", report.findings);
        assert!(!reason_unknown(&report), "{:#?}", report.limitations);
        assert!(
            report.findings.iter().any(|f| {
                f.certainty == Certainty::Confirmed && f.text.contains("failed on the client")
            }),
            "{:#?}",
            report.findings
        );

        let report = integrated_login(
            &[
                (cs::SPN, "MSSQLSvc/localhost:1433"),
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "NTLM"),
                (cs::NEGOTIATION_COMPLETE, "true"),
                (cs::SPN_RETRY, "true"),
            ],
            refused(),
        );
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).field("retriedWithoutSpn"),
            Some("true")
        );
        assert!(chose_ntlm(&report), "{:#?}", report.findings);
        assert!(!reason_unknown(&report), "{:#?}", report.limitations);
        assert!(
            report.findings.iter().any(|f| {
                f.certainty == Certainty::Informational && f.text.contains("retried without an SPN")
            }),
            "{:#?}",
            report.findings
        );

        // Kerberos, completed: nothing to note.
        let report = integrated_login(
            &[
                (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "Kerberos"),
                (cs::NEGOTIATION_COMPLETE, "true"),
            ],
            Ended::Connected,
        );
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).field("negotiatedPackage"),
            Some("Kerberos")
        );
        assert!(!chose_ntlm(&report), "{:#?}", report.findings);
        assert!(!reason_unknown(&report), "{:#?}", report.limitations);
    }

    /// After a routing redirect, the SPN and security context reported are
    /// the login's where the client was sent: a target whose security context
    /// could not be made reports the package it asked for there, and none of
    /// the gateway's SPN or negotiation.
    #[test]
    fn a_redirect_does_not_report_the_gateways_security_context_as_the_targets() {
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(
                Stage::Login,
                None,
                3,
                6,
                &[
                    (cs::REDIRECTED, "true"),
                    (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                    (cs::PACKAGE, "Negotiate"),
                    (cs::NEGOTIATED_PACKAGE, "NTLM"),
                    (cs::NEGOTIATION_COMPLETE, "true"),
                ],
            )
            .add(
                Stage::Dns,
                Some(true),
                7,
                8,
                &[(cs::HOST, "node7"), (cs::ADDRESSES, "10.0.0.9")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(Stage::Prelogin, Some(true), 9, 10, &[])
            .add(
                Stage::Login,
                Some(false),
                10,
                11,
                &[(cs::PACKAGE, "Negotiate")],
            );
        let report = observed_with(
            integrated,
            stages,
            Ended::Failed(Error::Security(
                mssql_tds::security::SecurityError::AcquireCredentialsFailed {
                    code: 0x8009_0304,
                    message: "The Local Security Authority cannot be contacted".to_string(),
                },
            )),
            |diagnosis| diagnosis.ticket_cache = None,
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"));
        assert_eq!(attempt.field("securityPackage"), Some("Negotiate"));
        for key in [
            "spn",
            "spnSource",
            "negotiatedPackage",
            "negotiationComplete",
        ] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.text.contains("chose NTLM")),
            "{:#?}",
            report.findings
        );
    }

    /// 18452 is the server's rejection of a login it could not authenticate
    /// with Windows authentication; with a SQL login there is nothing to add.
    #[test]
    fn only_an_integrated_18452_is_said_to_have_more_than_one_cause() {
        let stages = || {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Login, Some(false), 3, 4, &[])
        };
        let report = observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages(),
            Ended::Failed(server_error(18452, "Login failed.")),
        );
        assert!(
            !report.limitations.iter().any(|l| l.contains("18452")),
            "{:#?}",
            report.limitations
        );
    }

    /// SQL Server's own word on the scheme it authenticated an integrated
    /// login with is reported; NTLM is a finding, unless the client already
    /// said Negotiate chose it. The clock offset is not the KDC's time.
    #[test]
    fn the_server_confirms_the_scheme_of_an_integrated_login() {
        // `client_ntlm`: the client reported NTLM, with whether its
        // negotiation completed.
        let probed = |scheme: &str, client_ntlm: Option<bool>| {
            let mut integrated = request("tcp:db01,1433", Depth::SessionValidation);
            integrated.authentication = Authentication::Integrated;
            let mut diagnosis = Diagnosis::new(integrated);
            if let Some(complete) = client_ntlm {
                diagnosis.login_security = Some(kerberos::LoginSecurity {
                    package: "Negotiate".to_string(),
                    negotiated: Some(("NTLM".to_string(), complete)),
                    retried_without_spn: false,
                });
            }
            diagnosis.session_probed(
                Check::new(CheckId::SessionValidation, Coverage::Passed),
                &SessionProbe {
                    engine_edition: 2,
                    server_unix_ms: Some(1_000_010),
                    auth_scheme: Some(scheme.to_string()),
                },
                1_000_000,
                1_000_020,
            );
            diagnosis.finish(0, 0)
        };
        let server_said_ntlm = |report: &Report| {
            report
                .findings
                .iter()
                .any(|f| f.check == CheckId::SessionValidation && f.text.contains("used NTLM"))
        };
        let report = probed("KERBEROS", None);
        let session = checked(&report, CheckId::SessionValidation);
        assert_eq!(session.coverage, Coverage::Passed);
        assert_eq!(session.field("authScheme"), Some("KERBEROS"));
        assert!(!server_said_ntlm(&report), "{:#?}", report.findings);
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.contains("it is not the KDC's time")),
            "{:#?}",
            report.limitations
        );

        let report = probed("NTLM", None);
        assert_eq!(
            checked(&report, CheckId::SessionValidation).field("authScheme"),
            Some("NTLM")
        );
        assert!(server_said_ntlm(&report), "{:#?}", report.findings);
        assert!(!server_said_ntlm(&probed("NTLM", Some(true))));
        // NTLM the client tried before its negotiation completed is not the
        // client saying that Negotiate chose it.
        assert!(server_said_ntlm(&probed("NTLM", Some(false))));

        // A SQL login: no scheme was asked for, and the clock offset is not
        // read as Kerberos evidence.
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        diagnosis.session_probed(
            Check::new(CheckId::SessionValidation, Coverage::Passed),
            &SessionProbe {
                engine_edition: 2,
                server_unix_ms: Some(1_000_010),
                auth_scheme: None,
            },
            1_000_000,
            1_000_020,
        );
        let report = diagnosis.finish(0, 0);
        assert_eq!(
            checked(&report, CheckId::SessionValidation).field("authScheme"),
            None
        );
        assert!(
            !report.limitations.iter().any(|l| l.contains("KDC's time")),
            "{:#?}",
            report.limitations
        );
    }

    /// An `ActiveDirectoryIntegrated` login that chose SSPI gets the SSPI
    /// evidence `-E` gets: Negotiate's choice of NTLM, 18452 as not one
    /// cause, and a clock offset that is not the KDC's time. One that chose
    /// Microsoft Entra gets none of it.
    #[test]
    fn an_integrated_login_that_chose_sspi_gets_the_sspi_evidence() {
        let mut integrated = request("tcp:db01,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::EntraIntegrated;
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(
                Stage::Prelogin,
                Some(true),
                2,
                3,
                &[(cs::FED_AUTH_REQUIRED, "false")],
            )
            .add(
                Stage::Login,
                Some(false),
                3,
                4,
                &[
                    (cs::AUTHENTICATION, cs::AUTHENTICATION_SSPI),
                    (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                    (cs::PACKAGE, "Negotiate"),
                    (cs::NEGOTIATED_PACKAGE, "NTLM"),
                    (cs::NEGOTIATION_COMPLETE, "true"),
                ],
            );
        let report = observed(
            integrated,
            stages,
            Ended::Failed(server_error(
                18452,
                "Login failed. The login is from an untrusted domain and cannot be used with \
                 Integrated authentication.",
            )),
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.certainty == Certainty::Confirmed && f.text.contains("chose NTLM")),
            "{:#?}",
            report.findings
        );
        assert!(
            report.limitations.iter().any(|l| l.contains("18452")),
            "{:#?}",
            report.limitations
        );

        let kdc_time_limitation = |choice: IntegratedChoice| {
            let mut integrated = request("tcp:db01,1433", Depth::SessionValidation);
            integrated.authentication = Authentication::EntraIntegrated;
            let mut diagnosis = Diagnosis::new(integrated);
            diagnosis.integrated_choice = Some(choice);
            diagnosis.session_probed(
                Check::new(CheckId::SessionValidation, Coverage::Passed),
                &SessionProbe {
                    engine_edition: 2,
                    server_unix_ms: Some(1_000_010),
                    auth_scheme: None,
                },
                1_000_000,
                1_000_020,
            );
            let report = diagnosis.finish(0, 0);
            report.limitations.iter().any(|l| l.contains("KDC's time"))
        };
        assert!(kdc_time_limitation(IntegratedChoice::Sspi));
        assert!(!kdc_time_limitation(IntegratedChoice::Entra));
    }

    /// The scheme rides in the diagnostic client's session query, between
    /// the probe's columns and the telemetry ones, which move after it; the
    /// query is unchanged without it.
    #[test]
    fn the_auth_scheme_column_sits_between_the_probe_and_the_telemetry_columns() {
        let plain = SessionColumns {
            auth_scheme: false,
            telemetry: false,
        };
        assert_eq!(plain.query(), driver::DRIVER_QUERY);
        let both = SessionColumns {
            auth_scheme: true,
            telemetry: true,
        };
        let (columns, _) = driver::DRIVER_QUERY.split_once(" FROM ").unwrap();
        let query = both.query();
        assert!(
            query.starts_with(&format!(
                "{columns}, {AUTH_SCHEME_COLUMN}, {}",
                crate::server_info::EXTRA_COLUMNS
            )),
            "{query}"
        );
        let row = [
            ColumnValues::Int(2),
            ColumnValues::Int(20_000),
            ColumnValues::Int(1),
            text("KERBEROS  "),
            text("17.0.5015.4"),
            text("linux"),
            text("x64"),
        ];
        let (probe, server_info) = session_row(&row, both).unwrap();
        assert_eq!(probe.auth_scheme.as_deref(), Some("KERBEROS"));
        let server_info = server_info.unwrap();
        assert_eq!(server_info.product_version.as_deref(), Some("17.0.5015.4"));
        assert_eq!(server_info.arch.as_deref(), Some("x64"));
        // Without the scheme, the same columns are the telemetry ones.
        let (probe, server_info) = session_row(
            &row,
            SessionColumns {
                auth_scheme: false,
                telemetry: true,
            },
        )
        .unwrap();
        assert_eq!(probe.auth_scheme, None);
        assert_eq!(
            server_info.unwrap().product_version.as_deref(),
            Some("KERBEROS  ")
        );
        assert!(session_row(&[ColumnValues::Null], both).is_none());
    }

    /// When sqlcmd's own driver made the attempt, the SPN shown is the one
    /// diagnose derives for the endpoint, said to be the diagnostic client's,
    /// and nothing the diagnostic client negotiated is reported as the
    /// driver's.
    #[test]
    fn the_drivers_check_does_not_take_the_diagnostic_clients_spn_as_its_own() {
        let mut integrated = request("tcp:db01.contoso.com,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::Integrated;
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18452,
            "Login failed. The login is from an untrusted domain and cannot be used with \
             Integrated authentication.",
        ));
        integrated.driver = Some(hook.clone());
        let mut diagnosis = Diagnosis::new(integrated);
        diagnosis.ticket_cache = None;
        diagnosis.login_security = Some(kerberos::LoginSecurity {
            package: "Negotiate".to_string(),
            negotiated: Some(("Kerberos".to_string(), true)),
            retried_without_spn: false,
        });
        let target = input(&mut diagnosis).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(diagnosis.driver_attempt(
            hook,
            &target,
            Some(("db01.contoso.com".to_string(), 1433)),
            &[],
        ));
        let report = diagnosis.finish(0, 0);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("spn"),
            Some(platform_spn("MSSQLSvc/db01.contoso.com:1433").as_str())
        );
        assert_eq!(attempt.field("spnSource"), Some("derived"));
        for key in [
            "securityPackage",
            "negotiatedPackage",
            "negotiationComplete",
        ] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.contains("forms its own SPN and does not report it")),
            "{:#?}",
            report.limitations
        );
        assert!(
            report.limitations.iter().any(|l| l.contains("18452")),
            "{:#?}",
            report.limitations
        );
    }

    /// When the diagnostic client logged in for evidence after the driver
    /// failed, the SPN it requested replaces the derived one on the driver's
    /// check, as the diagnostic client's, never as one the driver requested.
    #[test]
    fn the_evidence_logins_spn_is_the_diagnostic_clients() {
        let mut check = Check::new(CheckId::ConnectionAttempt, Coverage::Inconclusive);
        check.fields.push(Field::identifier(
            "spn",
            "MSSQLSvc/db01:1433",
            Category::Spn,
        ));
        check.fields.push(Field::plain("spnSource", SPN_DERIVED));
        diagnostic_client_spn(&mut check, "MSSQLSvc/db01.contoso.com:1433");
        assert_eq!(check.field("spn"), Some("MSSQLSvc/db01.contoso.com:1433"));
        assert_eq!(check.field("spnSource"), Some("diagnosticClient"));
        assert_eq!(check.fields.len(), 2, "{check:#?}");

        let mut bare = Check::new(CheckId::ConnectionAttempt, Coverage::Inconclusive);
        diagnostic_client_spn(&mut bare, "MSSQLSvc/db01.contoso.com:1433");
        assert_eq!(bare.field("spnSource"), Some("diagnosticClient"));
        assert_eq!(
            bare.fields
                .iter()
                .find(|f| f.key == "spn")
                .unwrap()
                .category,
            Some(Category::Spn)
        );
    }

    /// Every login error the server ends a login with is an authentication
    /// failure, in the area that owns the authentication used; every
    /// database error is the server's, after a good login.
    #[test]
    fn every_login_and_database_error_is_classified() {
        let sql = Authentication::SqlPassword {
            user: "sa".to_string(),
            password: String::new(),
        };
        let integrated_area = if cfg!(windows) {
            "security.authentication.windows"
        } else {
            "security.authentication.kerberos"
        };
        assert_eq!(LOGIN_ERRORS, [18456, 18452, 18470, 18486, 18487, 18488]);
        assert_eq!(DATABASE_ERRORS, [4060, 4064]);
        for number in LOGIN_ERRORS {
            for (authentication, area) in [
                (&sql, "security.authentication.sql"),
                (&Authentication::Integrated, integrated_area),
            ] {
                let classified = classify(
                    &server_error(number, "Login failed."),
                    Some(Stage::Login),
                    authentication,
                );
                assert_eq!(classified.coverage, Coverage::Diagnosed, "{number}");
                assert_eq!(classified.domain, Domain::specific(area), "{number}");
                assert_eq!(classified.auth, AuthOutcome::Failed, "{number}");
            }
        }
        for number in DATABASE_ERRORS {
            let classified = classify(
                &server_error(number, "Cannot open database."),
                Some(Stage::Login),
                &sql,
            );
            assert_eq!(classified.coverage, Coverage::Diagnosed, "{number}");
            assert_eq!(
                classified.domain,
                Domain::specific("target.sqlServer"),
                "{number}"
            );
            assert_eq!(classified.auth, AuthOutcome::Succeeded, "{number}");
        }
        // Any other server error is not taken for either.
        let other = classify(&server_error(50000, "x"), Some(Stage::Login), &sql);
        assert_eq!(
            other.domain,
            Domain::undetermined(&["security.authentication.sql", "target.sqlServer"])
        );
    }

    /// The connection is one attempt, without a retry, in the time limit;
    /// SQL Server Browser has its own.
    #[test]
    fn the_client_makes_one_attempt_in_the_time_limit() {
        let diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionAttempt));
        let context = diagnosis.client_context();
        assert_eq!(context.connect_retry_count, 0);
        assert_eq!(context.connect_timeout, 3);
        assert_eq!(context.login_timeout, Some(3));
        assert_eq!(context.ssrp_timeout_ms, BROWSER_TIMEOUT_MS);
    }

    /// The report of a run canceled after the client recorded `stages`, on
    /// Windows, as [`observed`].
    fn canceled_with(request: Request, stages: Stages) -> Report {
        let mut diagnosis = Diagnosis::new(request);
        diagnosis.windows = true;
        input(&mut diagnosis).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(diagnosis.canceled_after(stages.list));
        diagnosis.finish(0, 0)
    }

    /// The cancel decides the status: a local TCP failure replayed from the
    /// stages before it (which makes a run partial) does not downgrade it.
    #[test]
    fn a_cancel_stays_canceled_after_a_local_failure() {
        let local = if cfg!(windows) { "10024" } else { "24" };
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                2,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::OS_ERROR, local),
                    (cs::ERROR, "too many open files"),
                ],
            )
            .add(
                Stage::Pipe,
                None,
                2,
                900,
                &[
                    (cs::KIND, cs::KIND_NAMED_PIPE),
                    (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                ],
            );
        for depth in [Depth::NetworkReachability, Depth::SessionValidation] {
            let report = canceled_with(request("db01", depth), stages_clone(&stages));
            assert_eq!(
                report.execution_status,
                ExecutionStatus::Canceled,
                "{depth:?}: {report:#?}"
            );
            assert_eq!(report.exit_code(), 4, "{depth:?}");
        }
    }

    fn stages_clone(stages: &Stages) -> Stages {
        Stages {
            base: stages.base,
            list: stages.list.clone(),
        }
    }

    /// A cancel keeps the checks the client finished: the stages it recorded
    /// are read as after a normal attempt, and those it abandoned are skipped
    /// as canceled, not failed, with no error.
    #[test]
    fn a_cancel_keeps_the_stages_the_client_finished() {
        let connected = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1, 10.0.0.2")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(
                Stage::Tcp,
                None,
                2,
                900,
                &[(cs::ADDRESS, "10.0.0.2"), (cs::PORT, "1433")],
            );
        let report = canceled_with(
            request("tcp:db01,1433", Depth::NetworkReachability),
            connected,
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(
            checked(&report, CheckId::NameResolution).coverage,
            Coverage::Passed
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).coverage,
            Coverage::NotApplicable
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.coverage, Coverage::Passed, "{tcp:#?}");
        assert_eq!(
            tcp.attempts.len(),
            1,
            "the abandoned connect is not a result"
        );
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert_eq!(
            report.deepest_phase_evaluated(),
            Some(Depth::NetworkReachability)
        );
        assert_eq!(report.exit_code(), 4);

        // Cut short while resolving: nothing failed, the rest is canceled.
        for (server, stages) in [
            (
                "tcp:db01,1433",
                Stages::new().add(Stage::Dns, None, 0, 900, &[(cs::HOST, "db01")]),
            ),
            (
                r"db01\SQL2022",
                Stages::new().add(
                    Stage::InstanceLookup,
                    None,
                    0,
                    900,
                    &[(cs::SERVER, "db01"), (cs::INSTANCE, "SQL2022")],
                ),
            ),
        ] {
            let report = canceled_with(request(server, Depth::NetworkReachability), stages);
            for check in &report.checks {
                assert!(!check.coverage.failed(), "{server}: {check:#?}");
            }
            for id in [CheckId::NameResolution, CheckId::TcpConnect] {
                assert_eq!(
                    checked(&report, id).skip,
                    Some(Skip::Canceled),
                    "{server}: {id:?}"
                );
            }
            assert!(report.errors.is_empty(), "{server}: {:#?}", report.errors);
            assert_eq!(report.exit_code(), 4);
        }
    }

    /// Phases the cancel cut short (pre-login started, not finished) do not
    /// fail the connection attempt: it is skipped as canceled.
    #[test]
    fn a_phase_a_cancel_cut_short_is_not_a_failure() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, None, 2, 900, &[]);
        let report = canceled_with(request("tcp:db01,1433", Depth::SessionValidation), stages);
        for id in [CheckId::ConnectionAttempt, CheckId::SessionValidation] {
            assert_eq!(checked(&report, id).skip, Some(Skip::Canceled), "{id:?}");
        }
        assert_eq!(
            checked(&report, CheckId::TcpConnect).coverage,
            Coverage::Passed
        );
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert_eq!(report.exit_code(), 4);
    }

    /// A run canceled while the client waits on the server keeps the checks
    /// the client already finished: a server that accepts TCP and never
    /// answers, canceled after a second, passes name resolution and the TCP
    /// connect, and the connection attempt is skipped as canceled, not failed.
    #[test]
    fn a_cancel_during_the_attempt_keeps_the_network_checks() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let _held: Vec<_> = listener.incoming().take(1).collect();
            std::thread::sleep(Duration::from_secs(10));
        });
        let started = Instant::now();
        let report = run_until(
            request(&format!("tcp:127.0.0.1,{port}"), Depth::SessionValidation),
            &|| started.elapsed() > Duration::from_secs(1),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(
            checked(&report, CheckId::NameResolution).coverage,
            Coverage::Passed,
            "{report:#?}"
        );
        assert_eq!(
            checked(&report, CheckId::TcpConnect).coverage,
            Coverage::Passed,
            "{report:#?}"
        );
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).skip,
            Some(Skip::Canceled),
            "{report:#?}"
        );
        assert_eq!(
            report.deepest_phase_evaluated(),
            Some(Depth::NetworkReachability)
        );
        assert!(
            report.checks.iter().all(|c| !c.coverage.failed()),
            "{report:#?}"
        );
        assert_eq!(report.exit_code(), 4);
    }

    /// A run canceled while the client waits on an address leaves no error
    /// behind: the canceled report lists no address, so none is redacted.
    #[test]
    fn a_run_canceled_part_way_leaves_no_error() {
        let started = Instant::now();
        let report = run_until(
            request("tcp:192.0.2.1,1433", Depth::NetworkReachability),
            &|| started.elapsed() > Duration::from_millis(300),
        );
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::Canceled)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// A Browser request this computer would not let out is the client's own
    /// limit, so the run is partial; a send the network refused is not.
    #[test]
    fn a_browser_request_this_computer_refuses_is_a_local_failure() {
        let permission = if cfg!(windows) { 10013 } else { 13 };
        let refused = if cfg!(windows) { 10061 } else { 111 };
        assert!(ssrp_local_failure("socketFailed", None));
        assert!(ssrp_local_failure("sendFailed", Some(permission)));
        assert!(!ssrp_local_failure("sendFailed", Some(refused)));
        assert!(!ssrp_local_failure("sendFailed", None));
        assert!(!ssrp_local_failure("noAnswer", None));
    }

    /// The Browser's failure is evidence only: the client's message, which
    /// also gives advice and names the server, is not copied into the report.
    #[test]
    fn a_browser_failure_is_described_without_advice() {
        for code in [
            "sendFailed",
            "noAnswer",
            "timedOut",
            "socketFailed",
            "noAddresses",
            "noTcpPort",
            "nameResolutionFailed",
            "receiveFailed",
            "invalidResponse",
        ] {
            let problem = ssrp_problem_text(code, None).render("en-US");
            assert!(!problem.is_empty());
            for advice in ["Verify", "Ensure", "Contact", "Check "] {
                assert!(!problem.contains(advice), "{problem}");
            }
        }
    }

    /// `np:host\instance`: the client asks SQL Server Browser for the pipe;
    /// with no answer it does not connect, and no pipe is reported. Named pipes
    /// are Windows-only in the client.
    #[cfg(windows)]
    #[test]
    fn a_named_pipe_instance_is_looked_up_as_the_client_does() {
        let report = run(request(
            "np:127.0.0.1\\NoSuchDiagnosePipe",
            Depth::EndpointResolution,
        ));
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.skip, None, "{report:#?}");
        assert_eq!(lookup.field("instance"), Some("NoSuchDiagnosePipe"));
        assert_ne!(lookup.coverage, Coverage::Passed);
        assert_eq!(lookup.field("pipe"), None, "{report:#?}");
    }

    /// Diagnose checks the transports the client tries; nothing is left to
    /// a note that only TCP was checked.
    #[test]
    fn no_transport_is_left_unchecked() {
        for server in [
            "127.0.0.1,1",
            r"no-such-host.invalid\SQL1",
            r"tcp:no-such-host.invalid\SQL1",
        ] {
            let report = run(request(server, Depth::NetworkReachability));
            assert!(
                !report.limitations.iter().any(|l| l.contains("TCP only")),
                "{server}: {report:#?}"
            );
        }
        let report = run(request("127.0.0.1,1", Depth::SessionValidation));
        assert!(report.checks.iter().all(|c| c.field("transport").is_none()));
        assert!(report.errors.iter().all(|e| !e.superseded));
    }

    /// The client's connects to the addresses after the one it used run in
    /// tasks of their own; the diagnosis records them as it records the rest.
    #[test]
    fn the_connects_to_the_other_addresses_are_recorded() {
        let resolved: Vec<std::net::SocketAddr> =
            std::net::ToSocketAddrs::to_socket_addrs(&("localhost", 0))
                .unwrap()
                .collect();
        let first = std::net::TcpListener::bind((resolved[0].ip(), 0)).unwrap();
        let port = first.local_addr().unwrap().port();
        let mut listeners = vec![first];
        for address in &resolved[1..] {
            if let Ok(listener) = std::net::TcpListener::bind((address.ip(), port)) {
                listeners.push(listener);
            }
        }
        if listeners.len() < 2 {
            // This computer gives localhost one address.
            return;
        }
        let report = run(request(
            &format!("tcp:localhost,{port}"),
            Depth::NetworkReachability,
        ));
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.attempts.len(), listeners.len(), "{report:#?}");
        assert!(
            tcp.attempts
                .iter()
                .all(|a| a.result == TcpResult::Connected),
            "{report:#?}"
        );
    }

    /// `tcp`, the TCP path of `db01`, then the named pipe the client falls
    /// back to, which opened.
    fn fell_back_to_a_pipe(tcp: Stages) -> Stages {
        tcp.add(
            Stage::Pipe,
            Some(true),
            50,
            52,
            &[(cs::PIPE_PATH, r"\\db01\pipe\sql\query")],
        )
    }

    /// Without a prefix, TCP did not connect and the client's named pipe
    /// then opened: the TCP path's checks are not on the connection's path.
    /// They neither fail nor set the outcome, the status or the specialist
    /// area; their errors stay as superseded evidence.
    #[test]
    fn a_tcp_path_a_working_pipe_replaced_does_not_fail() {
        let local = if cfg!(windows) { "10024" } else { "24" };
        let refused = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                5,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::IO_KIND, "ConnectionRefused"),
                    (cs::OS_ERROR, "10061"),
                    (cs::ERROR, "refused"),
                ],
            );
        let unresolved = Stages::new().add(
            Stage::Dns,
            Some(false),
            0,
            5,
            &[
                (cs::HOST, "db01"),
                (cs::OS_ERROR, "11001"),
                (cs::ERROR, "No such host is known."),
            ],
        );
        // This computer would not open the socket: not partial either.
        let local_refusal = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                2,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::OS_ERROR, local),
                    (cs::ERROR, "too many open sockets"),
                ],
            );
        for (case, tcp) in [
            ("refused", refused),
            ("unresolved", unresolved),
            ("local refusal", local_refusal),
        ] {
            let report = observed(
                request("db01", Depth::NetworkReachability),
                fell_back_to_a_pipe(tcp),
                Ended::Stopped,
            );
            assert_eq!(
                report.outcome,
                DiagnosticOutcome::Passed,
                "{case}: {report:#?}"
            );
            assert_eq!(
                report.execution_status,
                ExecutionStatus::Completed,
                "{case}"
            );
            assert_eq!(report.exit_code(), 0, "{case}");
            assert_eq!(report.domain, None, "{case}");
            assert!(
                report.limitations.is_empty(),
                "{case}: {:#?}",
                report.limitations
            );
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(not_on_the_path_skip()),
                "{case}"
            );
            assert!(
                report.checks.iter().all(|c| !c.coverage.failed()),
                "{case}: {:#?}",
                report.checks
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.certainty == Certainty::Informational
                        && f.check == CheckId::ConnectionAttempt),
                "{case}: {:#?}",
                report.findings
            );
            assert!(!report.errors.is_empty(), "{case}");
            assert!(
                report.errors.iter().all(|e| e.superseded),
                "{case}: {:#?}",
                report.errors
            );
        }
    }

    /// Without a prefix, shared memory to this computer that ends the run at
    /// `networkReachability` is worded as the shared-memory provider's, the
    /// transport its check names, not as TCP: abandoned by the time limit,
    /// and refused by the operating system.
    #[test]
    fn a_shared_memory_open_that_ends_the_run_is_worded_as_shared_memory() {
        let pipe = r"\\.\pipe\SQLLocal\MSSQLSERVER";
        for (ok, details, ended, code) in [
            (None, vec![], timed_out(), 121),
            (
                Some(false),
                vec![
                    (cs::OS_ERROR, "2"),
                    (
                        cs::ERROR,
                        "The system cannot find the file specified. (os error 2)",
                    ),
                ],
                Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(2))),
                2,
            ),
        ] {
            let mut fields = vec![(cs::KIND, cs::KIND_SHARED_MEMORY), (cs::PIPE_PATH, pipe)];
            fields.extend(details);
            let report = observed(
                request("localhost", Depth::NetworkReachability),
                Stages::new().add(Stage::Pipe, ok, 0, 900, &fields),
                ended,
            );
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.field("transport"), Some("sharedMemory"), "{check:#?}");
            let error = report
                .errors
                .iter()
                .find(|e| !e.superseded && e.source == "os")
                .unwrap();
            assert_eq!(
                error.text.as_ref().map(|t| t.render("en-US")).as_deref(),
                Some(
                    format!("Shared Memory Provider: Could not open a connection to SQL Server [{code}]. ")
                        .as_str()
                ),
                "{:#?}",
                report.errors
            );
            let text = report::text(&report);
            assert!(!text.contains("TCP Provider"), "{text}");
        }
    }

    /// An explicit pipe that does not open at `networkReachability` is a
    /// failed reachability check on that transport, with its error: not a
    /// clean run, and not a TCP attempt.
    #[test]
    fn a_pipe_that_does_not_open_fails_reachability() {
        let missing = Stages::new().add(
            Stage::Pipe,
            Some(false),
            0,
            4,
            &[
                (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                (cs::OS_ERROR, "2"),
                (
                    cs::ERROR,
                    "The system cannot find the file specified. (os error 2)",
                ),
            ],
        );
        let report = observed(
            request(r"np:\\db01\pipe\sql\query", Depth::NetworkReachability),
            missing,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(2))),
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(check.field("transport"), Some("namedPipe"));
        assert_eq!(check.field("pipe"), Some(r"\\db01\pipe\sql\query"));
        assert_eq!(check.field("port"), None);
        assert!(check.attempts.is_empty());
        assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
        assert_eq!(report.exit_code(), 1);
        let errors: Vec<&ErrorRecord> = report
            .errors
            .iter()
            .filter(|e| !e.superseded && e.source == "os")
            .collect();
        assert_eq!(errors.len(), 1, "{:#?}", report.errors);
        assert_eq!(errors[0].check, CheckId::TcpConnect);
        assert_eq!(errors[0].os_error, Some(2));
        // Worded as the driver words a pipe that does not open, not as TCP.
        assert_eq!(
            errors[0]
                .text
                .as_ref()
                .map(|t| t.render("en-US"))
                .as_deref(),
            Some("Named Pipes Provider: Could not open a connection to SQL Server [2]. ")
        );
        let text = report::text(&report);
        assert!(!text.contains("TCP Provider"), "{text}");
        assert!(
            text.contains(r"namedPipe \\db01\pipe\sql\query: failed"),
            "{text}"
        );
        assert!(!text.contains("port :"), "{text}");
        assert!(
            report::json(&report)
                .unwrap()
                .contains("\"transport\": \"namedPipe\""),
            "{report:#?}"
        );

        // No answer in the time limit: inconclusive. Deeper, the connection
        // attempt reports it, once.
        let unanswered = || {
            Stages::new().add(
                Stage::Pipe,
                None,
                0,
                3000,
                &[(cs::PIPE_PATH, r"\\db01\pipe\sql\query")],
            )
        };
        let report = observed(
            request(r"np:\\db01\pipe\sql\query", Depth::NetworkReachability),
            unanswered(),
            timed_out(),
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(check.field("result"), Some("timedOut"));
        assert_eq!(report.exit_code(), 2);
        // Deeper, the connection attempt reports it as reachability does:
        // the pipe's own timeout, worded as SNI words a pipe that did not
        // open in time, then `Login timeout expired` and the network summary.
        for depth in [Depth::ConnectionAttempt, Depth::SessionValidation] {
            let report = observed(
                request(r"np:\\db01\pipe\sql\query", depth),
                unanswered(),
                timed_out(),
            );
            let pipe: Vec<&ErrorRecord> = report
                .errors
                .iter()
                .filter(|e| !e.superseded && e.source == "os")
                .collect();
            assert_eq!(pipe.len(), 1, "{depth:?}: {:#?}", report.errors);
            assert_eq!(pipe[0].check, CheckId::ConnectionAttempt, "{depth:?}");
            assert_eq!(pipe[0].code.as_deref(), Some("timedOut"), "{depth:?}");
            assert_eq!(
                pipe[0].text.as_ref().map(|t| t.render("en-US")).as_deref(),
                Some("Named Pipes Provider: Could not open a connection to SQL Server [121]. "),
                "{depth:?}"
            );
            assert_eq!(
                pipe[0].message.render("en-US"),
                format!(
                    "no answer within the {} s time limit",
                    report.request.timeout().as_secs()
                ),
                "{depth:?}"
            );
            let pseudo = pipe[0].message.render("qps-ploc");
            assert!(pseudo.starts_with("[!!!"), "{depth:?}: {pseudo}");
            let codes: Vec<&str> = report
                .errors
                .iter()
                .filter(|e| e.source == "client")
                .filter_map(|e| e.code.as_deref())
                .collect();
            assert_eq!(
                codes,
                ["loginTimeoutExpired", "networkRelatedError"],
                "{depth:?}: {:#?}",
                report.errors
            );
        }
        // Timed out before any pipe stage: the timeout alone, no pipe line.
        let report = observed(
            request(r"np:\\db01\pipe\sql\query", Depth::SessionValidation),
            Stages::new(),
            timed_out(),
        );
        assert!(
            report.errors.iter().all(|e| e.source != "os"),
            "{:#?}",
            report.errors
        );
        let report = observed(
            request(r"np:\\db01\pipe\sql\query", Depth::SessionValidation),
            unanswered(),
            timed_out(),
        );
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(not_tcp_skip())
        );
        assert!(
            checked(&report, CheckId::ConnectionAttempt)
                .coverage
                .failed(),
            "{report:#?}"
        );
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.check == CheckId::ConnectionAttempt),
            "{:#?}",
            report.errors
        );
        assert_ne!(report.exit_code(), 0);

        // The pipe's own wait for a free instance timed out (all instances
        // busy, the operating system's semaphore time-out 121) before the
        // login limit: the open failed, but with no answer in time, so it is
        // inconclusive too, with the error as it was recorded.
        let busy = |path: &str, kind: &str, os_error: Option<&str>, error: &str| {
            let mut details = vec![
                (cs::PIPE_PATH, path.to_string()),
                (cs::KIND, kind.to_string()),
                (cs::IO_KIND, "TimedOut".to_string()),
                (cs::ERROR, error.to_string()),
            ];
            if let Some(code) = os_error {
                details.push((cs::OS_ERROR, code.to_string()));
            }
            let details: Vec<(&'static str, &str)> =
                details.iter().map(|(k, v)| (*k, v.as_str())).collect();
            Stages::new().add(Stage::Pipe, Some(false), 0, 5008, &details)
        };
        let semaphore = "The semaphore timeout period has expired. (os error 121)";
        let all_busy = "Named pipe connection timed out after 5001ms: all pipe instances busy";
        for (server, kind, path, os_error, error) in [
            (
                r"np:\\db01\pipe\sql\query",
                cs::KIND_NAMED_PIPE,
                r"\\db01\pipe\sql\query",
                Some("121"),
                semaphore,
            ),
            (
                r"np:\\db01\pipe\sql\query",
                cs::KIND_NAMED_PIPE,
                r"\\db01\pipe\sql\query",
                None,
                all_busy,
            ),
            (
                "lpc:localhost",
                cs::KIND_SHARED_MEMORY,
                r"\\.\pipe\SQLLocal\MSSQLSERVER",
                Some("121"),
                semaphore,
            ),
            (
                r"(localdb)\MSSQLLocalDB",
                cs::KIND_LOCALDB,
                r"\\.\pipe\LOCALDB#12345678\tsql\query",
                None,
                all_busy,
            ),
        ] {
            for depth in [Depth::NetworkReachability, Depth::SessionValidation] {
                let deeper = depth == Depth::SessionValidation;
                let mut request = request(server, depth);
                request.login_timeout_seconds = 15;
                let failed = std::io::Error::new(std::io::ErrorKind::TimedOut, error);
                let report = observed(
                    request,
                    busy(path, kind, os_error, error),
                    Ended::Failed(Error::Io(failed)),
                );
                // Deeper, the connection attempt reports it, as it does the
                // abandoned pipe.
                let id = if deeper {
                    assert_eq!(
                        checked(&report, CheckId::TcpConnect).skip,
                        Some(not_tcp_skip()),
                        "{server}"
                    );
                    CheckId::ConnectionAttempt
                } else {
                    CheckId::TcpConnect
                };
                let check = checked(&report, id);
                assert_eq!(
                    check.coverage,
                    Coverage::Inconclusive,
                    "{server}: {report:#?}"
                );
                let errors: Vec<&ErrorRecord> = report
                    .errors
                    .iter()
                    .filter(|e| !e.superseded && e.source == "os")
                    .collect();
                assert_eq!(errors.len(), 1, "{server}: {:#?}", report.errors);
                assert_eq!(errors[0].check, id, "{server}");
                assert_eq!(errors[0].code.as_deref(), Some("timedOut"), "{server}");
                assert_eq!(
                    errors[0].message.render("en-US"),
                    plain::os_text(error),
                    "{server}"
                );
                // Worded as the driver words a pipe that did not open in
                // time, as for the abandoned pipe: SNI's error 40 with
                // `WaitNamedPipe`'s 121, `Login timeout expired` and the
                // network summary.
                let provider = if kind == cs::KIND_SHARED_MEMORY {
                    "Shared Memory Provider: "
                } else {
                    "Named Pipes Provider: "
                };
                assert_eq!(
                    errors[0].text.as_ref().map(|t| t.render("en-US")),
                    Some(format!(
                        "{provider}Could not open a connection to SQL Server [121]. "
                    )),
                    "{server}"
                );
                let codes: Vec<&str> = report
                    .errors
                    .iter()
                    .filter(|e| !e.superseded && e.source == "client")
                    .filter_map(|e| e.code.as_deref())
                    .collect();
                assert_eq!(
                    codes,
                    ["loginTimeoutExpired", "networkRelatedError"],
                    "{server}: {:#?}",
                    report.errors
                );
                assert!(
                    report
                        .findings
                        .iter()
                        .any(|f| f.text.contains(&plain::os_text(error))),
                    "{server}: {:#?}",
                    report.findings
                );
                if deeper {
                    // A connection attempt that did not succeed.
                    assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected, "{server}");
                    assert_eq!(report.exit_code(), 1, "{server}");
                } else {
                    assert_eq!(check.field("result"), Some("timedOut"), "{server}");
                    assert_eq!(check.field("pipe"), Some(path), "{server}");
                    assert_eq!(
                        errors[0].os_error,
                        os_error.map(|c| c.parse().unwrap()),
                        "{server}"
                    );
                    assert_eq!(report.outcome, DiagnosticOutcome::Inconclusive, "{server}");
                    assert_eq!(report.exit_code(), 2, "{server}");
                }
            }
        }
    }

    /// `tcp:host\instance` needs a TCP port: a Browser answer with only a
    /// pipe is no usable port, and the port is asked for. Without a prefix
    /// the pipe is usable.
    #[test]
    fn an_explicit_tcp_instance_needs_a_tcp_port() {
        let pipe_only = || {
            Stages::new().add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PIPE_PATH, r"\\db01\pipe\MSSQL$SQL2022\sql\query"),
                ],
            )
        };
        let report = observed(
            request(r"tcp:db01\SQL2022", Depth::NetworkReachability),
            pipe_only(),
            Ended::Failed(Error::ConnectionError("no TCP transport".to_string())),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(lookup.field("result"), Some("noTcpPort"));
        assert_port_requested(&report);
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(Skip::PortRequired)
        );
        assert_ne!(report.exit_code(), 0);

        let report = observed(
            request(r"db01\SQL2022", Depth::EndpointResolution),
            pipe_only(),
            Ended::Stopped,
        );
        assert_eq!(
            checked(&report, CheckId::InstanceResolution).coverage,
            Coverage::Passed
        );
    }

    /// A time limit that ran out after SQL Server Browser answered, before
    /// the transport its answer pointed to, reads as the driver's login
    /// timeout: the line follows the time-limit error, on the TCP connect,
    /// with no network-related summary, as no provider message precedes it.
    fn assert_login_timeout_line(report: &Report, text: &str, server: &str) {
        let codes: Vec<Option<&str>> = report
            .errors
            .iter()
            .filter(|e| e.check == CheckId::TcpConnect && !e.superseded)
            .map(|e| e.code.as_deref())
            .collect();
        assert_eq!(
            codes,
            [Some("timedOut"), Some("loginTimeoutExpired")],
            "{server}: {:#?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.code.as_deref() != Some("networkRelatedError")),
            "{server}: {:#?}",
            report.errors
        );
        assert!(text.contains("Login timeout expired"), "{server}: {text}");
    }

    /// A time limit sqlcmd itself found ran out is worded from the catalog,
    /// in the error record and in the finding that quotes it.
    fn assert_own_timeout_localized(report: &Report, check: CheckId, server: &str) {
        let record = report
            .errors
            .iter()
            .find(|e| e.check == check && e.code.as_deref() == Some("timedOut"))
            .unwrap_or_else(|| panic!("{server}: {:#?}", report.errors));
        let pseudo = record.message.render("qps-ploc");
        assert!(pseudo.starts_with("[!!!"), "{server}: {pseudo}");
        let finding = report
            .findings
            .iter()
            .find(|f| f.check == check)
            .unwrap_or_else(|| panic!("{server}: {:#?}", report.findings));
        let quoted = finding.text.render("qps-ploc");
        // sqlcmd's own words hold no names: nothing to review before sharing.
        assert!(!finding.quotes_message, "{server}: {finding:#?}");
        // The finding's own words and the error it quotes are both the
        // pseudo-locale's: two marked spans.
        assert!(quoted.matches("[!!!").count() >= 2, "{server}: {quoted}");
        let value: serde_json::Value =
            serde_json::from_str(&report::json_in(report, "qps-ploc").unwrap()).unwrap();
        let messages: Vec<&str> = value["errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["code"] == "timedOut")
            .map(|e| e["message"].as_str().unwrap())
            .collect();
        assert!(
            !messages.is_empty() && messages.iter().all(|m| m.starts_with("[!!!")),
            "{server}: {value:#}"
        );
    }

    /// The outer bound around the attempt ran out: sqlcmd's own words for
    /// it, the bound and the time limit, are the catalog's in every
    /// rendering (records, findings, text and JSON), and English in en-US.
    #[test]
    fn an_expired_attempt_bound_is_worded_from_the_catalog() {
        let expired = BoundExpired {
            bound: Duration::from_secs(21),
            limit_s: 15,
        };
        let english = "the connection attempt did not finish within 21 s, the bound set around \
                       its 15 s time limit";
        let stages = || {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "192.0.2.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "192.0.2.1"), (cs::PORT, "1433")],
                )
                // Abandoned: the bound dropped it.
                .add(Stage::Tls, None, 3, 21000, &[])
        };
        // Ended as execute ends an attempt the bound cut short.
        let report = observed_attempt(
            request("tcp:db01,1433", Depth::SessionValidation),
            stages(),
            Err(expired),
        );
        let text = report::text(&report);
        assert!(text.contains(english), "{text}");
        let pseudo = report::text_in(&report, "qps-ploc");
        let pseudo_json = report::json_in(&report, "qps-ploc").unwrap();
        for rendered in [&pseudo, &pseudo_json] {
            assert!(!rendered.contains("did not finish within"), "{rendered}");
        }
        assert_own_timeout_localized(&report, CheckId::ConnectionAttempt, "tcp:db01,1433");

        // A client's own time-limit error is worded plainly, not as the
        // client said it.
        let report = observed(
            request("tcp:db01,1433", Depth::SessionValidation),
            stages(),
            timed_out(),
        );
        assert!(
            report.errors.iter().any(|e| e.message.render("en-US")
                == "the operation did not finish within the time limit"),
            "{:#?}",
            report.errors
        );
        assert!(
            report.errors.iter().all(|e| !e
                .message
                .render("en-US")
                .contains("Timeout while connecting")),
            "{:#?}",
            report.errors
        );
    }

    /// The login time limit spent on SQL Server Browser before any TCP
    /// connect: TCP was needed, so the check is not attempted, with the
    /// time-limit error, not not applicable. A pipe instance keeps its skip.
    #[test]
    fn tcp_left_unreached_by_the_time_limit_is_not_attempted() {
        let answered = || {
            Stages::new().add(
                Stage::InstanceLookup,
                Some(true),
                0,
                1500,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PORT, "50001"),
                ],
            )
        };
        for server in [r"db01\SQL2022", r"tcp:db01\SQL2022"] {
            let mut short = request(server, Depth::SessionValidation);
            short.login_timeout_seconds = 1;
            let report = observed(short, answered(), timed_out());
            let tcp = checked(&report, CheckId::TcpConnect);
            assert_eq!(
                tcp.coverage,
                Coverage::Inconclusive,
                "{server}: {report:#?}"
            );
            assert_eq!(tcp.field("result"), Some("notAttempted"));
            assert_eq!(tcp.field("port"), Some("50001"));
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.check == CheckId::TcpConnect && !e.superseded),
                "{server}: {:#?}",
                report.errors
            );
            assert_eq!(report.exit_code(), 2, "{server}");
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).skip,
                Some(Skip::BlockedBy(CheckId::TcpConnect)),
                "{server}"
            );
            let text = report::text(&report);
            assert!(text.contains("port 50001: notAttempted"), "{text}");
            assert_login_timeout_line(&report, &text, server);

            // A client that reports the limit's end as nothing having
            // worked: the attempt took the time limit, so the limit ran out.
            let mut short = request(server, Depth::SessionValidation);
            short.login_timeout_seconds = 1;
            let nothing_worked = || {
                Ended::Failed(Error::ProtocolError(
                    "All connection attempts from action chain failed.".to_string(),
                ))
            };
            let report = observed_lasting(short, answered(), nothing_worked(), 1500);
            let tcp = checked(&report, CheckId::TcpConnect);
            assert_eq!(tcp.field("result"), Some("notAttempted"), "{server}");
            assert_eq!(
                tcp.domain,
                Some(Domain::undetermined(&[
                    "connectivity.network",
                    "target.sqlServer"
                ])),
                "{server}: {tcp:#?}"
            );
            let text = report::text(&report);
            assert!(
                text.contains("the 1 s time limit ran out after SQL Server Browser answered"),
                "{text}"
            );
            // sqlcmd's own words: the error and the finding quoting it are
            // in the report's language, the client's text is not used.
            let pseudo = report::text_in(&report, "qps-ploc");
            let pseudo_json = report::json_in(&report, "qps-ploc").unwrap();
            for rendered in [&pseudo, &pseudo_json] {
                assert!(
                    !rendered.contains("time limit ran out after SQL Server Browser"),
                    "{server}: {rendered}"
                );
            }
            assert_own_timeout_localized(&report, CheckId::TcpConnect, server);
            // The same error from an attempt that did not take the limit
            // stays what the client said.
            let report = observed_lasting(
                request(server, Depth::SessionValidation),
                answered(),
                nothing_worked(),
                10,
            );
            assert_eq!(
                checked(&report, CheckId::TcpConnect).domain,
                Some(Domain::undetermined(&["client.driver", "target.sqlServer"])),
                "{server}"
            );

            let report = canceled_with(request(server, Depth::NetworkReachability), answered());
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(Skip::Canceled),
                "{server}"
            );
        }

        let pipe = Stages::new()
            .add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::PIPE_PATH, r"\\db01\pipe\MSSQL$SQL2022\sql\query"),
                ],
            )
            .add(
                Stage::Pipe,
                Some(true),
                3,
                5,
                &[(cs::PIPE_PATH, r"\\db01\pipe\MSSQL$SQL2022\sql\query")],
            );
        let report = observed(
            request(r"np:db01\SQL2022", Depth::NetworkReachability),
            pipe,
            Ended::Stopped,
        );
        assert_eq!(
            checked(&report, CheckId::TcpConnect).skip,
            Some(not_tcp_skip())
        );
        assert_eq!(report.exit_code(), 0);
    }

    /// The login time limit spent on SQL Server Browser before the pipe its
    /// answer pointed to (`np:`, or without a prefix an answer with only a
    /// pipe): the pipe was needed, so the check is not attempted, with the
    /// time-limit error, not not applicable. A stop keeps its skip.
    #[test]
    fn a_pipe_left_unreached_by_the_time_limit_is_not_attempted() {
        let listed = r"\\db01\pipe\MSSQL$SQL2022\sql\query";
        let answered = |pipe: Option<&'static str>| {
            let mut details = vec![
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
            ];
            details.extend(pipe.map(|p| (cs::PIPE_PATH, p)));
            Stages::new().add(Stage::InstanceLookup, Some(true), 0, 1500, &details)
        };
        for (server, pipe) in [
            (r"np:db01\SQL2022", Some(listed)),
            (r"db01\SQL2022", Some(listed)),
        ] {
            let mut short = request(server, Depth::SessionValidation);
            short.login_timeout_seconds = 1;
            let report = observed(short, answered(pipe), timed_out());
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(
                check.coverage,
                Coverage::Inconclusive,
                "{server}: {report:#?}"
            );
            assert_eq!(check.field("result"), Some("notAttempted"));
            assert_eq!(check.field("transport"), Some("namedPipe"));
            assert_eq!(check.field("pipe"), Some(listed), "{server}");
            assert_eq!(check.field("port"), None);
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.check == CheckId::TcpConnect
                        && f.certainty == Certainty::Confirmed
                        && f.text.contains("namedPipe transport")
                        && f.text.contains("was not attempted")),
                "{server}: {:#?}",
                report.findings
            );
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.check == CheckId::TcpConnect && !e.superseded),
                "{server}: {:#?}",
                report.errors
            );
            assert_ne!(report.exit_code(), 0, "{server}");
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).skip,
                Some(Skip::BlockedBy(CheckId::TcpConnect)),
                "{server}"
            );
            let text = report::text(&report);
            assert!(
                text.contains(&format!("namedPipe {listed}: notAttempted")),
                "{text}"
            );
            assert_login_timeout_line(&report, &text, server);
            let pseudo = report::text_in(&report, "qps-ploc");
            assert!(!pseudo.contains("was not attempted"), "{pseudo}");
            assert!(pseudo.contains(listed), "{pseudo}");

            let report = canceled_with(request(server, Depth::NetworkReachability), answered(pipe));
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(Skip::Canceled),
                "{server}"
            );

            let report = observed(
                request(server, Depth::NetworkReachability),
                answered(pipe),
                Ended::Stopped,
            );
            assert_eq!(
                checked(&report, CheckId::TcpConnect).skip,
                Some(not_tcp_skip()),
                "{server}"
            );
            assert_eq!(report.exit_code(), 0, "{server}");
        }
    }

    /// A cancel received before the checks finish is never lost to one that
    /// finishes at once.
    #[test]
    fn a_cancel_already_received_wins() {
        for _ in 0..50 {
            for (server, depth) in [
                ("tcp:db01,1433", Depth::ConnectionInput),
                ("tcp:db01,", Depth::ConnectionInput),
                ("tcp:db01,", Depth::SessionValidation),
            ] {
                let report = run_until(request(server, depth), &|| true);
                assert_eq!(
                    report.execution_status,
                    ExecutionStatus::Canceled,
                    "{server} {depth:?}"
                );
            }
        }
    }

    /// A local failure (no sockets left) on the first address leaves the
    /// others untried: those say nothing, so the run is partial, not a
    /// network issue.
    #[test]
    fn a_local_failure_before_untried_addresses_is_partial() {
        let local = if cfg!(windows) { 10024 } else { 24 };
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[
                    (cs::HOST, "db01"),
                    (cs::ADDRESSES, "10.0.0.1, 10.0.0.2, 10.0.0.3"),
                ],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                2,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::OS_ERROR, &local.to_string()),
                    (cs::ERROR, "too many open sockets"),
                ],
            );
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(local))),
        );
        let tcp = checked(&report, CheckId::TcpConnect);
        let results: Vec<TcpResult> = tcp.attempts.iter().map(|a| a.result).collect();
        assert_eq!(
            results,
            [
                TcpResult::Failed,
                TcpResult::NotAttempted,
                TcpResult::NotAttempted
            ]
        );
        assert_eq!(tcp.coverage, Coverage::Inconclusive);
        assert_eq!(tcp.domain.as_ref().unwrap().primary, "client.platform");
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert_eq!(report.exit_code(), 3);
    }

    /// A pipe or shared memory that does not open, or does not answer in
    /// time, is the connection attempt's failure also when the diagnostic
    /// client cannot log in (a login method it does not model, a client
    /// certificate) and sqlcmd's own driver made no attempt: it is not hidden
    /// behind "login not evaluated", which is only for a transport that
    /// opened. Nothing is probed beyond the transport either way.
    #[test]
    fn a_transport_failure_is_reported_when_the_login_cannot_be_evaluated() {
        let pipe = r"\\.\pipe\SQLLocal\MSSQLSERVER";
        let named = r"\\db01\pipe\sql\query";
        let failures = || {
            [
                (
                    request(&format!(r"np:{named}"), Depth::ConnectionAttempt),
                    Stages::new().add(
                        Stage::Pipe,
                        Some(false),
                        0,
                        4,
                        &[
                            (cs::KIND, cs::KIND_NAMED_PIPE),
                            (cs::PIPE_PATH, named),
                            (cs::OS_ERROR, "2"),
                            (
                                cs::ERROR,
                                "The system cannot find the file specified. (os error 2)",
                            ),
                        ],
                    ),
                    Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(2))),
                    None,
                ),
                (
                    request("localhost", Depth::SessionValidation),
                    Stages::new().add(
                        Stage::Pipe,
                        None,
                        0,
                        900,
                        &[(cs::KIND, cs::KIND_SHARED_MEMORY), (cs::PIPE_PATH, pipe)],
                    ),
                    timed_out(),
                    Some("sharedMemory"),
                ),
            ]
        };
        for index in 0..2 {
            for (other, certificate) in [(true, false), (false, true), (true, true)] {
                let (given, stages, ended, transport) = failures().into_iter().nth(index).unwrap();
                let mut given = from_data_source(given);
                if other {
                    given.authentication = other_login();
                }
                given.client_certificate_set = certificate;
                let report = observed(given, stages, ended);
                let attempt = checked(&report, CheckId::ConnectionAttempt);
                assert!(attempt.coverage.failed(), "{transport:?}: {report:#?}");
                assert_eq!(attempt.field("transport"), transport, "{attempt:#?}");
                assert!(
                    report
                        .errors
                        .iter()
                        .any(|e| !e.superseded && e.check == CheckId::ConnectionAttempt),
                    "{transport:?}: {:#?}",
                    report.errors
                );
                assert_ne!(report.outcome, DiagnosticOutcome::Passed);
                // The transport opened is the other case: not evaluated.
                assert!(
                    !matches!(attempt.skip, Some(Skip::NotSupported(_))),
                    "{attempt:#?}"
                );
            }
        }
    }

    /// A pipe that is not there, with the real client: reachability fails
    /// with its error, and the run does not pass.
    #[cfg(windows)]
    #[test]
    fn a_missing_pipe_is_not_reachable() {
        let report = run(request(
            r"np:\\.\pipe\NoSuchDiagnosePipe\sql\query",
            Depth::NetworkReachability,
        ));
        let check = checked(&report, CheckId::TcpConnect);
        assert!(check.coverage.failed(), "{report:#?}");
        assert_eq!(check.field("transport"), Some("namedPipe"));
        assert!(report.errors.iter().any(|e| !e.superseded), "{report:#?}");
        assert_ne!(report.exit_code(), 0);
    }

    /// Without a prefix, a name that does not resolve sends the client on to
    /// the server's standard pipe; when that does not open either, the pipe's
    /// failure is the connection's, at the reachability depth too: TCP
    /// connect carries it, and the name lookup's failure stays as superseded
    /// evidence, not on the connection's path.
    #[cfg(windows)]
    #[test]
    fn a_failed_pipe_fallback_is_not_reachable() {
        let report = run(request(
            "pr729-no-such-host.invalid",
            Depth::NetworkReachability,
        ));
        let check = checked(&report, CheckId::TcpConnect);
        assert!(check.coverage.failed(), "{report:#?}");
        assert_eq!(check.field("transport"), Some("namedPipe"), "{check:#?}");
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.check == CheckId::TcpConnect && !e.superseded),
            "{:#?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::NameResolution)
                .all(|e| e.superseded),
            "{:#?}",
            report.errors
        );
        assert_eq!(
            checked(&report, CheckId::NameResolution).skip,
            Some(not_on_the_path_skip())
        );
        assert_ne!(report.outcome, DiagnosticOutcome::Passed);
        assert_ne!(report.exit_code(), 0);

        // At the default depth the connection attempt reports the pipe.
        let report = run(request(
            "pr729-no-such-host.invalid",
            Depth::SessionValidation,
        ));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(attempt.coverage.failed(), "{report:#?}");
        assert_eq!(
            attempt.field("transport"),
            Some("namedPipe"),
            "{attempt:#?}"
        );
        assert!(
            report.errors.iter().any(|e| !e.superseded),
            "{:#?}",
            report.errors
        );
        assert_ne!(report.outcome, DiagnosticOutcome::Passed);
    }

    /// The same through the stages, for a name that did not resolve and for
    /// a TCP connect that was refused: the pipe the protocol order then tried
    /// carries the failure, and what failed before it is superseded.
    #[test]
    fn a_failed_pipe_after_a_failed_tcp_path_carries_the_failure() {
        let pipe = r"\\db01\pipe\sql\query";
        let pipe_failed = (
            Stage::Pipe,
            Some(false),
            &[
                (cs::KIND, cs::KIND_NAMED_PIPE),
                (cs::PIPE_PATH, pipe),
                (cs::OS_ERROR, "53"),
                (cs::ERROR, "The network path was not found. (os error 53)"),
            ][..],
        );
        let not_found = Stages::new()
            .add(
                Stage::Dns,
                Some(false),
                0,
                5,
                &[
                    (cs::HOST, "db01"),
                    (cs::OS_ERROR, "11001"),
                    (cs::ERROR, "No such host is known."),
                ],
            )
            .add(pipe_failed.0, pipe_failed.1, 5, 9, pipe_failed.2);
        let refused = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                3,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::OS_ERROR, "10061"),
                    (cs::IO_KIND, "ConnectionRefused"),
                    (cs::ERROR, "refused"),
                ],
            )
            .add(pipe_failed.0, pipe_failed.1, 3, 9, pipe_failed.2);
        for (stages, earlier) in [
            (not_found, CheckId::NameResolution),
            (refused, CheckId::TcpConnect),
        ] {
            let report = observed(
                request("db01", Depth::NetworkReachability),
                stages,
                Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(53))),
            );
            let tcp: Vec<&Check> = report
                .checks
                .iter()
                .filter(|c| c.id == CheckId::TcpConnect)
                .collect();
            assert_eq!(tcp.len(), 1, "{:#?}", report.checks);
            assert_eq!(tcp[0].coverage, Coverage::Diagnosed, "{:#?}", tcp[0]);
            assert_eq!(tcp[0].field("transport"), Some("namedPipe"));
            assert_eq!(tcp[0].field("pipe"), Some(pipe));
            // The summaries the driver adds follow; the event is the os one.
            let current: Vec<&ErrorRecord> = report
                .errors
                .iter()
                .filter(|e| !e.superseded && e.source == "os")
                .collect();
            assert_eq!(current.len(), 1, "{:#?}", report.errors);
            assert_eq!(current[0].check, CheckId::TcpConnect);
            assert_eq!(current[0].os_error, Some(53));
            // Worded by the transport that ended the run, not as TCP.
            assert_eq!(
                current[0]
                    .text
                    .as_ref()
                    .map(|t| t.render("en-US"))
                    .as_deref(),
                Some("Named Pipes Provider: Could not open a connection to SQL Server [53]. ")
            );
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.check == earlier && e.superseded),
                "{:#?}",
                report.errors
            );
            assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
            assert_eq!(report.exit_code(), 1);
        }

        // At the default depth the connection attempt, over the pipe, carries
        // the failure; the TCP path's checks are still set aside: a name that
        // did not resolve does not decide the area, and a socket this computer
        // refused does not make the run partial.
        let tcp_path = |dns_ok: bool, tcp: Option<(&'static str, &'static str)>| {
            let mut stages = Stages::new().add(
                Stage::Dns,
                Some(dns_ok),
                0,
                1,
                if dns_ok {
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")][..]
                } else {
                    &[
                        (cs::HOST, "db01"),
                        (cs::OS_ERROR, "11001"),
                        (cs::ERROR, "No such host is known."),
                    ][..]
                },
            );
            if let Some((os_error, error)) = tcp {
                stages = stages.add(
                    Stage::Tcp,
                    Some(false),
                    1,
                    3,
                    &[
                        (cs::ADDRESS, "10.0.0.1"),
                        (cs::PORT, "1433"),
                        (cs::OS_ERROR, os_error),
                        (cs::ERROR, error),
                    ],
                );
            }
            stages.add(pipe_failed.0, pipe_failed.1, 5, 9, pipe_failed.2)
        };
        for (stages, earlier) in [
            (tcp_path(false, None), CheckId::NameResolution),
            (
                tcp_path(true, Some(("10013", "access denied"))),
                CheckId::TcpConnect,
            ),
        ] {
            let report = observed(
                request("db01", Depth::SessionValidation),
                stages,
                Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(53))),
            );
            assert_eq!(
                checked(&report, earlier).skip,
                Some(not_on_the_path_skip()),
                "{:#?}",
                report.checks
            );
            assert!(
                report
                    .errors
                    .iter()
                    .filter(|e| e.check == earlier)
                    .all(|e| e.superseded),
                "{:#?}",
                report.errors
            );
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(
                attempt.field("transport"),
                Some("namedPipe"),
                "{attempt:#?}"
            );
            assert_ne!(
                report.execution_status,
                ExecutionStatus::Partial,
                "{earlier:?}"
            );
            assert_ne!(report.exit_code(), 3, "{earlier:?}");
            assert!(
                report
                    .limitations
                    .iter()
                    .all(|l| !l.contains("did not let sqlcmd open"))
            );
        }
    }

    /// `np:host\instance` is diagnosed on its pipe: the text names the pipe
    /// the Browser listed, not the TCP port it also listed.
    #[test]
    fn a_pipe_instance_reads_as_its_pipe() {
        let pipe = r"\\db01\pipe\MSSQL$SQL2022\sql\query";
        let stages = || {
            Stages::new()
                .add(
                    Stage::InstanceLookup,
                    Some(true),
                    0,
                    3,
                    &[
                        (cs::SERVER, "db01"),
                        (cs::INSTANCE, "SQL2022"),
                        (cs::ADDRESSES, "10.0.0.1"),
                        (cs::PORT, "50001"),
                        (cs::PIPE_PATH, pipe),
                    ],
                )
                .add(Stage::Pipe, Some(true), 3, 5, &[(cs::PIPE_PATH, pipe)])
        };
        let report = observed(
            request(r"np:db01\SQL2022", Depth::NetworkReachability),
            stages(),
            Ended::Stopped,
        );
        let text = report::text(&report);
        assert!(
            text.contains(&format!(r"db01\SQL2022: pipe {pipe}")),
            "{text}"
        );
        assert!(!text.contains("port 50001"), "{text}");

        let report = observed(
            request(r"db01\SQL2022", Depth::EndpointResolution),
            stages(),
            Ended::Stopped,
        );
        let text = report::text(&report);
        assert!(text.contains(r"db01\SQL2022: port 50001"), "{text}");
    }

    /// A Browser answer for `db01\SQL2022` that lists a TCP port but no pipe.
    fn answered_with_a_port_only() -> Stages {
        Stages::new().add(
            Stage::InstanceLookup,
            Some(true),
            0,
            3,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::PORT, "50001"),
            ],
        )
    }

    /// `np:host\instance` whose Browser answer lists a TCP port but no pipe:
    /// the client has no pipe to open, as SNI has none (it never falls back
    /// to the instance's standard pipe). Instance resolution found no usable
    /// pipe, the checks after it are blocked, no port is asked for, and the
    /// error reads as SNI's error 28. At every depth: the client stops as
    /// soon as the answer leaves no transport.
    #[test]
    fn a_pipe_instance_whose_browser_lists_no_pipe_has_no_usable_pipe() {
        for depth in [Depth::EndpointResolution, Depth::SessionValidation] {
            let report = observed(
                request(r"np:db01\SQL2022", depth),
                answered_with_a_port_only(),
                Ended::Failed(Error::ConnectionError(
                    "Server doesn't support requested protocol".to_string(),
                )),
            );
            let lookup = checked(&report, CheckId::InstanceResolution);
            assert_eq!(
                lookup.coverage,
                Coverage::Diagnosed,
                "{depth:?}: {report:#?}"
            );
            assert_eq!(lookup.field("result"), Some("noTcpPort"));
            assert_eq!(lookup.field("pipe"), None, "{lookup:#?}");
            assert_eq!(lookup.field("pipeSource"), None);
            assert_eq!(lookup.field(REQUIRES), None);
            assert!(
                report.findings.iter().any(|f| f.text.render("en-US")
                    == "SQL Server Browser on db01 gave no usable pipe for instance SQL2022: \
                        it answered but listed no endpoint the client can use."),
                "{depth:?}: {:#?}",
                report.findings
            );
            let text = report::text(&report);
            assert!(text.contains(r"db01\SQL2022: no usable pipe"), "{text}");
            assert!(!text.contains("standard pipe"), "{text}");
            assert!(!text.contains("port 50001"), "{text}");
            assert!(
                error_lines(&text)[0].contains(
                    "SQL Server Network Interfaces: Server doesn't support requested protocol \
                     [xFFFFFFFF]."
                ),
                "{text}"
            );
            if depth == Depth::SessionValidation {
                assert_eq!(
                    checked(&report, CheckId::ConnectionAttempt).skip,
                    Some(Skip::BlockedBy(CheckId::InstanceResolution)),
                    "{report:#?}"
                );
            }
        }
    }

    /// A failure before any connect stage (a LocalDB instance that does not
    /// resolve) is carried by the deepest check, which names the target as
    /// given: the transport not attempted, or the instance not resolved.
    #[test]
    fn a_failure_before_any_stage_names_the_target() {
        let failed = || Ended::Failed(Error::ConnectionError("no such instance".to_string()));
        let report = observed(
            request(r"(localdb)\NoSuchInstance", Depth::NetworkReachability),
            Stages::new(),
            failed(),
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.field("transport"), Some("localDb"), "{check:#?}");
        assert_eq!(check.field("result"), Some("notAttempted"));
        assert_eq!(check.field("port"), None);
        let text = report::text(&report);
        assert!(text.contains("localDb: notAttempted"), "{text}");
        assert!(!text.contains("port :"), "{text}");
        let json = report::json(&report).unwrap();
        assert!(json.contains("\"transport\""), "{json}");

        let report = observed(
            request(r"(localdb)\NoSuchInstance", Depth::EndpointResolution),
            Stages::new(),
            failed(),
        );
        let check = checked(&report, CheckId::InstanceResolution);
        assert_eq!(
            check.field("instance"),
            Some("NoSuchInstance"),
            "{check:#?}"
        );
        assert!(check.field("host").is_some_and(|h| !h.is_empty()));
        assert_eq!(check.field("result"), Some("failed"));
        let text = report::text(&report);
        assert!(text.contains(r"\NoSuchInstance: "), "{text}");

        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            Stages::new(),
            failed(),
        );
        let check = checked(&report, CheckId::TcpConnect);
        assert_eq!(check.field("port"), Some("1433"), "{check:#?}");
        assert_eq!(check.field("result"), Some("notAttempted"));
        let text = report::text(&report);
        assert!(text.contains("port 1433: notAttempted"), "{text}");
    }

    /// Addresses left untried when this computer would not create a socket
    /// (too many open files) were not left by a spent time limit: their
    /// errors say only that the attempt ended first. After a timeout they
    /// still name the time limit.
    #[test]
    fn untried_addresses_name_the_time_limit_only_after_a_timeout() {
        let (emfile, timed_out_code) = if cfg!(windows) {
            ("10024", "10060")
        } else {
            ("24", "110")
        };
        let stages = |code: &str, kind: &str| {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1, 10.0.0.2")],
                )
                .add(
                    Stage::Tcp,
                    Some(false),
                    1,
                    2,
                    &[
                        (cs::ADDRESS, "10.0.0.1"),
                        (cs::PORT, "1433"),
                        (cs::OS_ERROR, code),
                        (cs::IO_KIND, kind),
                        (cs::ERROR, "failed"),
                    ],
                )
        };
        let untried = |report: &Report| {
            report
                .errors
                .iter()
                .find(|e| {
                    e.message
                        .render("en-US")
                        .starts_with("10.0.0.2:1433: not tried")
                })
                .unwrap_or_else(|| panic!("{:#?}", report.errors))
                .message
                .render("en-US")
        };
        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages(emfile, "Uncategorized"),
            Ended::Failed(Error::Io(std::io::Error::other("too many open files"))),
        );
        let message = untried(&report);
        assert_eq!(
            message,
            "10.0.0.2:1433: not tried: the connection attempt ended before it"
        );
        let pseudo = report
            .errors
            .iter()
            .map(|e| e.message.render("qps-ploc"))
            .find(|m| m.contains("10.0.0.2"))
            .unwrap();
        assert!(!pseudo.contains("ended before it"), "{pseudo}");

        let report = observed(
            request("tcp:db01,1433", Depth::NetworkReachability),
            stages(timed_out_code, "TimedOut"),
            timed_out(),
        );
        assert!(
            untried(&report).contains("time limit was spent on earlier addresses"),
            "{:#?}",
            report.errors
        );
    }

    /// `np:host\instance` is no protocol order: the client opens the pipe SQL
    /// Server Browser listed and nothing else, as SNI does (no fallback to
    /// the instance's standard pipe). That pipe's failure is the
    /// connection's, worded as the driver words it, with no finding about a
    /// transport moved past.
    #[test]
    fn a_pipe_instance_opens_only_the_pipe_the_browser_listed() {
        let listed = r"\\db01\pipe\MSSQL$SQL2022\listed";
        let stages = Stages::new()
            .add(
                Stage::InstanceLookup,
                Some(true),
                0,
                3,
                &[
                    (cs::SERVER, "db01"),
                    (cs::INSTANCE, "SQL2022"),
                    (cs::ADDRESSES, "10.0.0.1"),
                    (cs::PIPE_PATH, listed),
                ],
            )
            .add(
                Stage::Pipe,
                Some(false),
                3,
                5,
                &[
                    (cs::KIND, cs::KIND_NAMED_PIPE),
                    (cs::PIPE_PATH, listed),
                    (cs::OS_ERROR, "2"),
                    (cs::ERROR, "not found"),
                ],
            );
        let report = observed(
            request(r"np:db01\SQL2022", Depth::NetworkReachability),
            stages,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(2))),
        );
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Passed, "{report:#?}");
        assert_eq!(lookup.field("pipe"), Some(listed));
        assert_eq!(lookup.field("pipeSource"), Some("sqlBrowser"));
        let reachability = checked(&report, CheckId::TcpConnect);
        assert_eq!(
            reachability.field("pipe"),
            Some(listed),
            "{reachability:#?}"
        );
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.certainty != Certainty::Informational),
            "{:#?}",
            report.findings
        );
        assert!(
            report.errors.iter().all(|e| !e.superseded),
            "{:#?}",
            report.errors
        );
        let text = report::text(&report);
        assert!(!text.contains("standard pipe"), "{text}");
        assert!(
            error_lines(&text)[0]
                .contains("Named Pipes Provider: Could not open a connection to SQL Server [2]."),
            "{text}"
        );
    }

    /// SQL Server Browser's lookup has its own 2 s limit, which `-l` does
    /// not shorten: the client applies its login time limit only after the
    /// lookup. With `-l 1`, an answer at 1.5 s is accepted, and a lookup
    /// that gets none reports the 2 s it waited, as its message says.
    #[test]
    fn a_lookup_keeps_its_own_limit_under_a_shorter_time_limit() {
        let mut short = request(r"db01\SQL2022", Depth::EndpointResolution);
        short.login_timeout_seconds = 1;
        let answered = Stages::new().add(
            Stage::InstanceLookup,
            Some(true),
            0,
            1500,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::PORT, "50001"),
            ],
        );
        let report = observed(short.clone(), answered, Ended::Stopped);
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.coverage, Coverage::Passed, "{lookup:#?}");
        assert_eq!(lookup.field("port"), Some("50001"));
        assert_eq!(lookup.deadline_ms, Some(2000), "{lookup:#?}");
        assert_eq!(
            checked(&report, CheckId::NameResolution).deadline_ms,
            Some(2000)
        );

        let no_answer = Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            2000,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::ADDRESSES, "10.0.0.1"),
                (cs::RESULT, "noAnswer"),
            ],
        );
        let report = observed(short.clone(), no_answer, timed_out());
        let lookup = checked(&report, CheckId::InstanceResolution);
        assert_eq!(lookup.field("result"), Some("noAnswer"), "{lookup:#?}");
        assert_eq!(lookup.deadline_ms, Some(2000), "{lookup:#?}");

        // Resolving within the lookup has the same limit.
        let resolving_timed_out = Stages::new().add(
            Stage::InstanceLookup,
            Some(false),
            0,
            2000,
            &[
                (cs::SERVER, "db01"),
                (cs::INSTANCE, "SQL2022"),
                (cs::RESULT, "timedOut"),
            ],
        );
        let report = observed(short, resolving_timed_out, timed_out());
        let name = checked(&report, CheckId::NameResolution);
        assert_eq!(name.field("result"), Some("timedOut"), "{name:#?}");
        assert_eq!(name.deadline_ms, Some(2000));
        let record = report
            .errors
            .iter()
            .find(|e| e.check == CheckId::NameResolution && e.source != "client")
            .unwrap();
        assert_eq!(record.message.render("en-US"), "no answer within 2000 ms");
        let pseudo = record.message.render("qps-ploc");
        assert!(!pseudo.contains("no answer within"), "{pseudo}");
        assert!(pseudo.contains("2000"), "{pseudo}");
        let text = report::text(&report);
        assert!(!text.contains("within 1000 ms"), "{text}");
    }

    /// A TCP named instance without a port that fails before any stage has
    /// no port to report: SQL Server Browser would have given it, and it was
    /// not reached. The check names the instance instead, never a guessed
    /// 1433.
    #[test]
    fn a_named_instance_failing_before_any_stage_reports_no_port() {
        for server in [r"db01\INST", r"tcp:db01\INST"] {
            let report = observed(
                request(server, Depth::NetworkReachability),
                Stages::new(),
                Ended::Failed(Error::ConnectionError("failed".to_string())),
            );
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.field("port"), None, "{server}: {check:#?}");
            assert_eq!(check.field("instance"), Some("INST"), "{server}");
            assert_eq!(check.field("host"), Some("db01"), "{server}");
            assert_eq!(check.field("result"), Some("notAttempted"), "{server}");
            let text = report::text(&report);
            assert!(
                text.contains(r"db01\INST: notAttempted"),
                "{server}: {text}"
            );
            assert!(!text.contains("port 1433"), "{server}: {text}");
            assert!(!text.contains("port :"), "{server}: {text}");
            let json = report::json(&report).unwrap();
            assert!(!json.contains("\"1433\""), "{server}: {json}");
        }
        // With a port, or without an instance, the port is the client's.
        for (server, port) in [(r"tcp:db01\INST,50001", "50001"), ("tcp:db01", "1433")] {
            let report = observed(
                request(server, Depth::NetworkReachability),
                Stages::new(),
                Ended::Failed(Error::ConnectionError("failed".to_string())),
            );
            let check = checked(&report, CheckId::TcpConnect);
            assert_eq!(check.field("port"), Some(port), "{server}: {check:#?}");
        }
    }

    /// A login refused with no ticket cache claims no missing ticket beyond
    /// the cache looked for: without `KRB5CCNAME`, only the default file
    /// cache, as the limitation says.
    #[test]
    fn a_missing_ticket_cache_is_claimed_only_where_it_was_looked_for() {
        let (state, location) = ticket_cache_state(None, 1000, |_| false);
        assert_eq!((state, location.as_str()), ("notFound", "default"));
        let default = no_ticket_cache_finding(Some(&location)).render("en-US");
        assert!(
            default.starts_with("The default file Kerberos ticket cache"),
            "{default}"
        );
        assert!(
            default.contains("unless krb5.conf selects another cache"),
            "{default}"
        );
        let (state, location) = ticket_cache_state(Some("FILE:/tmp/cc"), 1000, |_| false);
        assert_eq!((state, location.as_str()), ("notFound", "KRB5CCNAME"));
        assert_eq!(
            no_ticket_cache_finding(Some(&location)).render("en-US"),
            "The Kerberos ticket cache KRB5CCNAME names was not found, so the integrated login \
             had no ticket to present."
        );
    }

    /// The session query's error quotes the client's or the server's text:
    /// its finding is flagged for review before sharing. The time limit's
    /// finding is sqlcmd's own.
    #[test]
    fn a_failed_session_query_is_flagged_for_review() {
        let failed = |error: Option<Error>| {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            input(&mut diagnosis).unwrap();
            diagnosis.session_failed(
                Check::new(CheckId::SessionValidation, Coverage::Passed),
                error,
            );
            diagnosis.finish(0, 0)
        };
        let review = |report: &Report| {
            let value: serde_json::Value =
                serde_json::from_str(&report::json(report).unwrap()).unwrap();
            value["reviewBeforeSharing"].clone()
        };
        let report = failed(Some(server_error(207, "Invalid column name 'sales'.")));
        let finding = report
            .findings
            .iter()
            .find(|f| f.check == CheckId::SessionValidation)
            .unwrap();
        assert!(finding.quotes_message, "{finding:#?}");
        let errors_note =
            "Review error messages before sharing: they may hold names sqlcmd cannot recognize.";
        // One note, as the text prints it: the errors' note covers the
        // finding quoting that error too.
        assert_eq!(review(&report), serde_json::json!([errors_note]));

        let report = failed(None);
        let finding = report
            .findings
            .iter()
            .find(|f| f.check == CheckId::SessionValidation)
            .unwrap();
        assert!(!finding.quotes_message, "{finding:#?}");
        assert_eq!(review(&report), serde_json::json!([errors_note]));
    }

    /// The session query's row, read without a server: the clock from days
    /// and milliseconds since the Unix epoch, none without both, and no probe
    /// without an edition.
    #[test]
    fn the_session_probe_is_read_from_its_row() {
        assert_eq!(
            probe_from_row(&[
                ColumnValues::Int(2),
                ColumnValues::Int(20_000),
                ColumnValues::Int(3_723_456),
            ]),
            Some(SessionProbe {
                engine_edition: 2,
                server_unix_ms: Some(20_000 * 86_400_000 + 3_723_456),
                auth_scheme: None,
            })
        );
        assert_eq!(
            probe_from_row(&[ColumnValues::Int(5), ColumnValues::Null]),
            Some(SessionProbe {
                engine_edition: 5,
                server_unix_ms: None,
                auth_scheme: None,
            })
        );
        assert_eq!(probe_from_row(&[ColumnValues::Null]), None);
        assert_eq!(probe_from_row(&[]), None);
    }

    fn text(value: &str) -> ColumnValues {
        ColumnValues::String(
            mssql_tds::datatypes::sql_string::SqlString::from_utf8_string(value.to_string()),
        )
    }

    /// The telemetry columns are read from where `EXTRA_COLUMNS` puts them: after
    /// the probe's three, as version, OS and architecture.
    #[test]
    fn the_server_properties_are_read_from_the_columns_after_the_probes() {
        let row = [
            ColumnValues::Int(2),
            ColumnValues::Int(20_000),
            ColumnValues::Int(3_723_456),
            text("17.0.5015.4"),
            text("windows"),
            text("x64"),
        ];
        assert_eq!(
            raw_server_info_from_row(&row, SESSION_PROBE_COLUMNS),
            Some(RawServerInfo {
                engine_edition: 2,
                product_version: Some("17.0.5015.4".to_string()),
                os: Some("windows".to_string()),
                arch: Some("x64".to_string()),
            })
        );
        // The same row selects the probe's own columns unchanged.
        assert_eq!(
            probe_from_row(&row).map(|probe| probe.engine_edition),
            Some(2)
        );
    }

    /// Azure SQL Database has no OS or architecture in `@@VERSION`, so they are
    /// `NULL` and come out absent while the rest is kept.
    #[test]
    fn null_os_and_architecture_are_absent_values() {
        let row = [
            ColumnValues::Int(5),
            ColumnValues::Int(20_000),
            ColumnValues::Int(1),
            text("12.0.2000.8"),
            ColumnValues::Null,
            ColumnValues::Null,
        ];
        assert_eq!(
            raw_server_info_from_row(&row, SESSION_PROBE_COLUMNS),
            Some(RawServerInfo {
                engine_edition: 5,
                product_version: Some("12.0.2000.8".to_string()),
                os: None,
                arch: None,
            })
        );
    }

    #[test]
    fn a_row_without_an_edition_or_telemetry_columns_gives_no_properties_it_cannot_read() {
        assert_eq!(raw_server_info_from_row(&[], SESSION_PROBE_COLUMNS), None);
        assert_eq!(
            raw_server_info_from_row(&[ColumnValues::Null], SESSION_PROBE_COLUMNS),
            None
        );
        // A probe row without the extra columns (telemetry off) has none to read.
        assert_eq!(
            raw_server_info_from_row(
                &[
                    ColumnValues::Int(2),
                    ColumnValues::Int(20_000),
                    ColumnValues::Int(1),
                ],
                SESSION_PROBE_COLUMNS
            ),
            Some(RawServerInfo {
                engine_edition: 2,
                ..RawServerInfo::default()
            })
        );
        // A string where a number is expected is not an edition.
        assert_eq!(
            raw_server_info_from_row(&[text("2")], SESSION_PROBE_COLUMNS),
            None
        );
    }

    /// Native sqlcmd's own driver query gives the edition; the version native
    /// appends is its own form (`SQL_DBMS_VER`), not `ProductVersion`, so only
    /// the edition is reported, whatever version is there.
    #[test]
    fn the_drivers_row_gives_only_the_edition() {
        let outcome = |row: Vec<Option<String>>, query_failed: bool| driver::DriverOutcome {
            connected: true,
            query_failed,
            row,
            ..driver::DriverOutcome::default()
        };
        let edition_only = Some(RawServerInfo {
            engine_edition: 2,
            ..RawServerInfo::default()
        });
        // With a version in either form, with none, and with the version NULL.
        assert_eq!(
            driver_server_info(&outcome(driver_row("TCP"), false)),
            edition_only
        );
        let mut dbms_ver = driver_row("TCP");
        dbms_ver[driver::column::VERSION] = Some("17.00.4085".to_string());
        assert_eq!(driver_server_info(&outcome(dbms_ver, false)), edition_only);
        let mut short = driver_row("TCP");
        short.truncate(driver::column::VERSION);
        assert_eq!(driver_server_info(&outcome(short, false)), edition_only);
        let mut null_version = driver_row("TCP");
        null_version[driver::column::VERSION] = None;
        assert_eq!(
            driver_server_info(&outcome(null_version, false)),
            edition_only
        );
        // A failed query, no row, or an edition that is not a number gives none.
        assert_eq!(driver_server_info(&outcome(driver_row("TCP"), true)), None);
        assert_eq!(driver_server_info(&outcome(Vec::new(), false)), None);
        let mut garbled = driver_row("TCP");
        garbled[driver::column::ENGINE_EDITION] = Some("two".to_string());
        assert_eq!(driver_server_info(&outcome(garbled, false)), None);
        let mut missing = driver_row("TCP");
        missing[driver::column::ENGINE_EDITION] = None;
        assert_eq!(driver_server_info(&outcome(missing, false)), None);
    }

    /// Through sqlcmd's own driver the diagnostic connection stops at the
    /// transport, so session validation does not run and the driver's row is
    /// the only place the server's properties are read. With telemetry on the
    /// edition is recorded from it, and the event goes out with it. The version
    /// native appends is its own form (`SQL_DBMS_VER`) and is not sent.
    #[test]
    fn a_connected_run_through_the_driver_reports_the_edition_only() {
        use crate::telemetry::tests::{TEST_CONNECTION_STRING, TestEnv, event_properties};
        use crate::telemetry::{Command, FlushOutcome, FormatUse, Invocation};

        let mut dbms_ver_row = driver_row("TCP");
        dbms_ver_row[driver::column::VERSION] = Some("17.00.4085".to_string());
        for (query_failed, row) in [(false, dbms_ver_row), (true, Vec::new())] {
            let guard = TestEnv::new(Some(TEST_CONNECTION_STRING));
            let requests = guard.capture_requests();
            crate::telemetry::record_usage(Invocation {
                version: Some("18.5"),
                command: Command::Diagnose,
                format: FormatUse::Json,
            });
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            let target = input(&mut diagnosis).unwrap();
            let (hook, _) = fake_driver(driver::DriverOutcome {
                connected: true,
                query_failed,
                row,
                ..driver::DriverOutcome::default()
            });
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(diagnosis.driver_attempt(hook, &target, None, &[]));

            assert_eq!(
                crate::telemetry::shutdown(Duration::from_secs(1)),
                FlushOutcome::Completed,
                "{query_failed}"
            );
            let properties = event_properties(&requests.try_recv().expect("one request"));
            assert_eq!(
                properties.contains_key("sqlcmdcli_engine_edition"),
                !query_failed
            );
            if !query_failed {
                assert_eq!(properties["sqlcmdcli_engine_edition"], "2");
            }
            // Neither the version in native's form, nor the OS or architecture
            // the row does not have.
            assert!(!properties.contains_key("sqlcmdcli_server_version"));
            assert!(!properties.contains_key("sqlcmdcli_server_os"));
            assert!(!properties.contains_key("sqlcmdcli_server_platform"));
            assert!(requests.try_recv().is_err(), "one event only");
        }
    }

    /// How a failed session query is classified: SQL Server's own error is
    /// diagnosed and about the server; a timeout, the network or the client
    /// leaves it inconclusive with the area undetermined, as for the
    /// connection attempt.
    #[test]
    fn a_failed_session_query_is_classified_by_its_error() {
        let failed = |error: Option<Error>| {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            input(&mut diagnosis).unwrap();
            diagnosis.session_failed(
                Check::new(CheckId::SessionValidation, Coverage::Passed),
                error,
            );
            let report = diagnosis.finish(0, 0);
            let check = checked(&report, CheckId::SessionValidation).clone();
            (check.coverage, check.domain)
        };
        assert_eq!(
            failed(Some(server_error(229, "The SELECT permission was denied."))),
            (
                Coverage::Diagnosed,
                Some(Domain::specific("target.sqlServer"))
            )
        );
        let network_or_server = Some(Domain::undetermined(&[
            "connectivity.network",
            "target.sqlServer",
        ]));
        assert_eq!(
            failed(None),
            (Coverage::Inconclusive, network_or_server.clone())
        );
        assert_eq!(
            failed(Some(Error::TimeoutError(
                mssql_tds::error::TimeoutErrorType::String("Timeout".to_string())
            ))),
            (Coverage::Inconclusive, network_or_server.clone())
        );
        // A lost connection names no source: the network or the server.
        assert_eq!(
            failed(Some(Error::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset
            )))),
            (Coverage::Inconclusive, network_or_server.clone())
        );
        assert_eq!(
            failed(Some(Error::ConnectionClosed(
                "Connection closed by server while reading TDS packet header".to_string()
            ))),
            (Coverage::Inconclusive, network_or_server)
        );
        assert_eq!(
            failed(Some(Error::ProtocolError("unexpected token".to_string()))),
            (
                Coverage::Inconclusive,
                Some(Domain::undetermined(&["client.driver", "target.sqlServer"]))
            )
        );
    }

    /// -K, -a and -H reach the diagnostic client as sqlcmd gives them to its
    /// driver; without them it keeps the client's defaults.
    #[test]
    fn the_connection_options_reach_the_diagnostic_client() {
        let defaults =
            Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionInput)).client_context();
        let client_defaults = ClientContext::default();
        assert_eq!(
            defaults.application_intent,
            LoginApplicationIntent::ReadWrite
        );
        assert_eq!(defaults.packet_size, client_defaults.packet_size);
        assert_eq!(defaults.workstation_id, client_defaults.workstation_id);

        let mut given = request("tcp:db01,1433", Depth::ConnectionInput);
        given.application_intent = ApplicationIntent::ReadOnly;
        given.packet_size = Some(8192);
        given.workstation_name = Some("WS01".to_string());
        let context = Diagnosis::new(given).client_context();
        assert_eq!(context.application_intent, LoginApplicationIntent::ReadOnly);
        assert_eq!(context.packet_size, 8192);
        assert_eq!(context.workstation_id, "WS01");
        assert_eq!(context.connect_retry_count, 0);
        let mut empty = request("tcp:db01,1433", Depth::ConnectionInput);
        empty.workstation_name = Some(String::new());
        assert_eq!(Diagnosis::new(empty).client_context().workstation_id, "");
    }

    /// A report for a connection whose server certificate was valid from
    /// `from_days` to `to_days` days from now (negative: ago), which names
    /// the server or not (`matches`), and which the TLS stack validated or not.
    fn certificate_report(from_days: i64, to_days: i64, matches: bool, validated: bool) -> Report {
        let now = unix_ms_now() / 1000;
        let day = 86_400;
        let (not_before, not_after) = (
            (now + from_days * day).to_string(),
            (now + to_days * day).to_string(),
        );
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(true), 3, 5, &[])
            .add(
                Stage::Certificate,
                Some(true),
                5,
                5,
                &[
                    (cs::SUBJECT, "CN=db01.contoso.com, O=Contoso"),
                    (cs::SAN, "db01.contoso.com, *.contoso.net"),
                    (cs::NOT_BEFORE, not_before.as_str()),
                    (cs::NOT_AFTER, not_after.as_str()),
                    (cs::EXPECTED_NAME, "db01"),
                    (cs::NAME_MATCHES, if matches { "true" } else { "false" }),
                    (
                        cs::CHAIN_VALIDATED,
                        if validated { "true" } else { "false" },
                    ),
                    (cs::NAME_VALIDATED, if validated { "true" } else { "false" }),
                ],
            )
            .add(Stage::Login, Some(true), 5, 20, &[]);
        observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Connected,
        )
    }

    fn finding_texts(report: &Report) -> Vec<String> {
        report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect()
    }

    /// A validity that begins before 1970 is shown as the date it is, not as
    /// the epoch.
    #[test]
    fn a_certificate_valid_from_before_1970_shows_its_real_date() {
        let report = certificate_report(-110_000, 200, true, true);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        let issued = attempt.field("certificateNotBefore").unwrap();
        assert!(issued.starts_with("17"), "{issued}");
        assert_eq!(attempt.field("certificateValidity"), Some("valid"));
    }

    /// A valid certificate that names the server is reported with when it
    /// expires and what it names; the names it carries are masked, and
    /// nothing is a finding.
    #[test]
    fn a_valid_certificate_is_reported_with_its_validity_and_name() {
        let report = certificate_report(-100, 200, true, true);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("certificateValidity"), Some("valid"));
        let days: i64 = attempt
            .field("certificateExpiresInDays")
            .unwrap()
            .parse()
            .unwrap();
        assert!((199..=200).contains(&days), "{days}");
        assert_eq!(attempt.field("certificateNameMatches"), Some("true"));
        assert_eq!(attempt.field("certificateChainValidated"), Some("true"));
        assert_eq!(attempt.field("certificateExpectedName"), Some("db01"));
        assert!(finding_texts(&report).is_empty(), "{:#?}", report.findings);

        let text = report::text(&report);
        assert!(text.contains("certificate valid until"), "{text}");
        assert!(text.contains("certificate names db01"), "{text}");
        assert!(text.contains("certificate subject certificate-1"), "{text}");
        assert!(!text.contains("Contoso"), "{text}");
        let json = report::json(&report).unwrap();
        assert!(!json.contains("Contoso"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let attempt = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == "connectionAttempt")
            .unwrap()
            .clone();
        assert_eq!(attempt["certificateNameMatches"], true, "{attempt}");
        assert_eq!(attempt["certificateValidity"], "valid");
        assert!(attempt["certificateExpiresInDays"].is_number(), "{attempt}");
        assert_eq!(attempt["certificateSubject"], "certificate-1");
    }

    /// An expired or not yet valid certificate is a finding, by this
    /// computer's clock; one that expires soon is mentioned.
    #[test]
    fn a_certificate_outside_its_validity_is_a_finding() {
        let expired = certificate_report(-400, -3, true, false);
        assert_eq!(
            checked(&expired, CheckId::ConnectionAttempt).field("certificateValidity"),
            Some("expired")
        );
        let findings = finding_texts(&expired);
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("The server certificate expired on ")
                    && f.contains("by this computer's clock")),
            "{findings:#?}"
        );
        let text = report::text(&expired);
        assert!(text.contains("certificate expired on"), "{text}");

        let early = certificate_report(5, 400, true, false);
        let findings = finding_texts(&early);
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("The server certificate is not valid before ")),
            "{findings:#?}"
        );

        let soon = certificate_report(-300, 10, true, true);
        let findings = finding_texts(&soon);
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("The server certificate expires on ")),
            "{findings:#?}"
        );
        let certainty = soon
            .findings
            .iter()
            .find(|f| {
                f.text
                    .render("en-US")
                    .starts_with("The server certificate expires on ")
            })
            .unwrap()
            .certainty;
        assert_eq!(certainty, Certainty::Informational);
    }

    /// A certificate that does not name the server is reported as a fact (it
    /// does not name it, and the connection did or did not validate that), not
    /// as a finding.
    #[test]
    fn a_certificate_that_does_not_name_the_server_is_reported_as_a_fact() {
        let accepted = certificate_report(-100, 200, false, false);
        let attempt = checked(&accepted, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("certificateNameMatches"), Some("false"));
        assert_eq!(attempt.field("certificateNameValidated"), Some("false"));
        assert!(
            finding_texts(&accepted).is_empty(),
            "{:#?}",
            accepted.findings
        );
        assert!(report::text(&accepted).contains("certificate does not name db01"));
    }

    /// A handshake the TLS stack rejected exposes no certificate: the failure
    /// keeps its typed category, and a limitation says the details are not
    /// available. A pinned certificate that did not match has been read.
    #[test]
    fn a_rejected_handshake_states_that_certificate_details_are_unavailable() {
        let rejected = |with_certificate: bool| {
            let now = unix_ms_now() / 1000;
            let (not_before, not_after) =
                ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
            let mut stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[]);
            if with_certificate {
                stages = stages.add(
                    Stage::Certificate,
                    Some(true),
                    4,
                    4,
                    &[
                        (cs::NOT_BEFORE, not_before.as_str()),
                        (cs::NOT_AFTER, not_after.as_str()),
                        (cs::EXPECTED_NAME, "db01"),
                        (cs::NAME_MATCHES, "true"),
                        (cs::CHAIN_VALIDATED, "false"),
                        (cs::NAME_VALIDATED, "false"),
                    ],
                );
            }
            stages = stages.add(Stage::Tls, Some(false), 3, 9, &[]);
            observed(
                request("tcp:db01,1433", Depth::ConnectionAttempt),
                stages,
                Ended::Failed(Error::CertificateMismatch),
            )
        };
        let unavailable = |report: &Report| {
            report.limitations.iter().any(|l| {
                l.render("en-US")
                    .starts_with("The server certificate's subject")
            })
        };
        let report = rejected(false);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("tlsFailure"), Some("trustChain"));
        assert_eq!(attempt.field("certificateValidity"), None);
        assert!(unavailable(&report), "{:#?}", report.limitations);

        let pinned = rejected(true);
        let attempt = checked(&pinned, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("tlsFailure"), Some("trustChain"));
        assert_eq!(attempt.field("certificateValidity"), Some("valid"));
        assert!(!unavailable(&pinned), "{:#?}", pinned.limitations);
    }

    /// The text report of a TLS failure whose certificate chain is not
    /// trusted is in plain words: no function name, status value or contract
    /// token, in the Connection attempt row, the finding or the errors; the
    /// JSON keeps its `tlsFailure` token, and its error record has the same
    /// plain words with the symbolic status as its code.
    #[test]
    fn an_untrusted_chain_is_reported_in_plain_words() {
        let raw = "TLS handshake failed for '127.0.0.1': InitializeSecurityContextW failed: \
                   SEC_E_UNTRUSTED_ROOT (status=0x80090325)";
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "127.0.0.1"), (cs::ADDRESSES, "127.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(false), 3, 8, &[(cs::ERROR, raw)]);
        let report = observed(
            request("tcp:127.0.0.1,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::TlsHandshakeError {
                source:
                    "InitializeSecurityContextW failed: SEC_E_UNTRUSTED_ROOT (status=0x80090325)"
                        .into(),
                expected_host: "127.0.0.1".to_string(),
            }),
        );
        let text = report::text(&report);
        assert!(
            text.contains("TLS failure: untrusted certificate chain"),
            "{text}"
        );
        assert!(
            text.contains(
                "[confirmed] The TLS handshake failed: the server's certificate chain was \
                 issued by an authority that is not trusted (SEC_E_UNTRUSTED_ROOT)."
            ),
            "{text}"
        );
        assert!(plain::leaks(&text).is_empty(), "{text}");
        assert!(!text.contains("trustChain"), "{text}");
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.contains("The TLS handshake failed"))
            .unwrap();
        assert!(!finding.quotes_message, "{finding:#?}");
        // Classification is unchanged.
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Classified);
        assert_eq!(attempt.field("tlsFailure"), Some("trustChain"));
        // The JSON keeps the token, and its error record has the plain words
        // the text report shows, with the symbolic status as its code.
        let json = report::json(&report).unwrap();
        assert!(json.contains("\"tlsFailure\": \"trustChain\""), "{json}");
        assert!(plain::leaks(&json).is_empty(), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let record = value["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["source"] == "tls")
            .unwrap();
        let reason = "the server's certificate chain was issued by an authority that is not \
                      trusted (SEC_E_UNTRUSTED_ROOT)";
        assert_eq!(record["message"], reason, "{record}");
        assert_eq!(record["code"], "SEC_E_UNTRUSTED_ROOT", "{record}");
        assert!(text.contains(reason), "{text}");
        let texts: Vec<&str> = value["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["text"].as_str())
            .collect();
        assert!(
            texts.iter().all(|t| plain::leaks(t).is_empty()),
            "{texts:?}"
        );
        eprintln!("{text}");
    }

    /// The failures of diagnose's own checks the reports' wording is tested
    /// with: TLS, certificate, operating system, client and security errors,
    /// several with the platform's function names and hex statuses in their
    /// text.
    fn client_failures() -> Vec<Error> {
        use mssql_tds::error::TimeoutErrorType;
        use mssql_tds::security::SecurityError;
        let tls = |text: &str| Error::TlsHandshakeError {
            source: text.into(),
            expected_host: "db01".to_string(),
        };
        let path = std::path::PathBuf::from("server.pem");
        vec![
            tls("InitializeSecurityContextW failed: SEC_E_UNTRUSTED_ROOT (status=0x80090325)"),
            tls("InitializeSecurityContextW failed: SEC_E_WRONG_PRINCIPAL (status=0x80090322)"),
            tls("InitializeSecurityContextW failed: CERT_E_EXPIRED (status=0x800B0101)"),
            tls("InitializeSecurityContextW failed: unsupported protocol"),
            tls("InitializeSecurityContextW failed: SEC_E_ALGORITHM_MISMATCH (status=0x80090331)"),
            tls("InitializeSecurityContextW failed: peer closed connection"),
            tls("InitializeSecurityContextW failed: SEC_E_INTERNAL_ERROR (status=0x80090304)"),
            tls("something odd inside Some(x)"),
            // macOS: a status the library shows by its number.
            tls("error code -67901"),
            Error::CertificateExpired,
            Error::CertificateMismatch,
            Error::NoServerCertificate,
            Error::CertificateNotFound { path: path.clone() },
            Error::CertificateFileIoError {
                path: path.clone(),
                error: "IO error: Access is denied. (os error 5)".into(),
            },
            Error::InvalidCertificateFormat { path },
            Error::Io(std::io::Error::from_raw_os_error(if cfg!(windows) {
                10054
            } else {
                104
            })),
            Error::TimeoutError(TimeoutErrorType::String("deadline has elapsed".into())),
            Error::ConnectionClosed("Some(unexpected EOF)".into()),
            Error::ConnectionError("Err(refused) Error::Odd".into()),
            Error::ProtocolError("Error::Odd".into()),
            Error::UsageError("Some(x)".into()),
            Error::Security(SecurityError::AcquireCredentialsFailed {
                code: 0x8009_030E,
                message:
                    "AcquireCredentialsHandleW failed: SEC_E_NO_CREDENTIALS (status=0x8009030E)"
                        .into(),
            }),
            Error::Security(SecurityError::InitContextFailed {
                code: 0x8009_0325,
                message: "InitializeSecurityContextW failed (status=0x80090325)".into(),
            }),
            Error::Security(SecurityError::LoadLibraryFailed("secur32.dll".into())),
            Error::Security(SecurityError::InternalError("gss_init_sec_context".into())),
            Error::Security(SecurityError::InvalidToken),
            Error::Io(std::io::Error::other(
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C50107",
            )),
            Error::Io(std::io::Error::other(
                "LocalDBGetInstanceInfo failed for instance 'typo' with error code: 0x89C50106",
            )),
            Error::Io(std::io::Error::other(
                "Failed to load sqluserinstance.dll from 'x'. Error: not found (0x8007007E)",
            )),
            Error::Io(std::io::Error::other(
                "QueryContextAttributesW(UNIQUE_BINDINGS) returned an empty buffer",
            )),
        ]
    }

    /// The report of a connection attempt that failed with `error`, at the
    /// handshake for a TLS failure and at the login for any other.
    fn report_of_failure(error: Error) -> Report {
        let tls_failed = is_tls_error(&error)
            || plain::TlsReason::of(&error)
                .and_then(plain::TlsReason::category)
                .is_some();
        let mut stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[]);
        stages = if tls_failed {
            stages.add(
                Stage::Tls,
                Some(false),
                3,
                8,
                &[(cs::ERROR, "x (os error 10054)")],
            )
        } else {
            stages.add(Stage::Tls, Some(true), 3, 5, &[]).add(
                Stage::Login,
                Some(false),
                5,
                6,
                &[(cs::ERROR, "IO error: x (os error 1)")],
            )
        };
        observed(
            request("tcp:db01,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(error),
        )
    }

    /// A certificate that is not yet valid (OpenSSL: "certificate verify
    /// failed ... certificate is not yet valid") is a validity failure in the
    /// finding, the row and the JSON alike, not an untrusted chain.
    #[test]
    fn a_not_yet_valid_certificate_is_a_validity_failure_everywhere() {
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "127.0.0.1"), (cs::ADDRESSES, "127.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(false), 3, 8, &[]);
        let report = observed(
            request("tcp:127.0.0.1,1433", Depth::ConnectionAttempt),
            stages,
            Ended::Failed(Error::TlsHandshakeError {
                source: "error:0A000086:SSL routines::certificate verify failed: (certificate is \
                         not yet valid)"
                    .into(),
                expected_host: "127.0.0.1".to_string(),
            }),
        );
        let text = report::text(&report);
        let row = text
            .lines()
            .find(|l| l.starts_with("  Connection attempt"))
            .unwrap();
        assert!(
            row.contains("TLS failure: certificate expired or not yet valid"),
            "{row}"
        );
        assert!(!text.contains("untrusted certificate chain"), "{text}");
        assert!(
            text.contains(
                "The TLS handshake failed: the server's certificate is outside its validity \
                 period (it has expired or is not yet valid)."
            ),
            "{text}"
        );
        let json = report::json(&report).unwrap();
        assert!(json.contains("\"tlsFailure\": \"expired\""), "{json}");
        assert!(!json.contains("trustChain"), "{json}");
    }

    /// The Connection attempt row follows the reason of a TLS failure:
    /// a pinned certificate that differs, or none presented, is not called an
    /// untrusted chain, though the JSON's `tlsFailure` category is the same
    /// `trustChain`; a real untrusted chain keeps its phrase.
    #[test]
    fn the_tls_row_follows_the_typed_reason_while_the_json_category_stays() {
        let row_of = |error: Error| {
            let stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "127.0.0.1"), (cs::ADDRESSES, "127.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Tls, Some(false), 3, 8, &[]);
            let report = observed(
                request("tcp:127.0.0.1,1433", Depth::ConnectionAttempt),
                stages,
                Ended::Failed(error),
            );
            let text = report::text(&report);
            let row = text
                .lines()
                .find(|l| l.starts_with("  Connection attempt"))
                .unwrap()
                .to_string();
            let json = report::json(&report).unwrap();
            assert!(json.contains("\"tlsFailure\": \"trustChain\""), "{json}");
            assert!(!json.contains("tlsRowReason"), "{json}");
            // The status's number, in either form, reaches no report.
            for rendered in [&text, &json] {
                // `leaks` finds the `error code -` form; the number is its
                // own check.
                assert!(!rendered.contains("-67901"), "{rendered}");
                assert!(plain::leaks(rendered).is_empty(), "{rendered}");
            }
            (row, text)
        };
        let validity_too_long = "The TLS handshake failed: the server's certificate is valid for \
                                 longer than this computer accepts \
                                 (errSecCertificateValidityPeriodTooLong).";
        let tls = |source: &str| Error::TlsHandshakeError {
            source: source.into(),
            expected_host: "127.0.0.1".to_string(),
        };
        for (error, phrase, finding) in [
            (
                Error::CertificateMismatch,
                "TLS failure: certificate differs from the certificate file",
                None,
            ),
            (
                Error::NoServerCertificate,
                "TLS failure: no server certificate presented",
                None,
            ),
            // macOS (CI text): the certificate's validity period is longer
            // than Apple's trust policy allows, by message and by number.
            (
                tls("The validity period in the certificate exceeds the maximum allowed."),
                "TLS failure: certificate valid for longer than allowed",
                Some(validity_too_long),
            ),
            (
                tls("error code -67901"),
                "TLS failure: certificate valid for longer than allowed",
                Some(validity_too_long),
            ),
        ] {
            let (row, text) = row_of(error);
            assert!(row.contains(phrase), "{row}");
            assert!(!text.contains("untrusted certificate chain"), "{text}");
            if let Some(finding) = finding {
                assert!(text.contains(finding), "{text}");
            }
        }
        let (row, _) = row_of(Error::TlsHandshakeError {
            source: "InitializeSecurityContextW failed: SEC_E_UNTRUSTED_ROOT (status=0x80090325)"
                .into(),
            expected_host: "127.0.0.1".to_string(),
        });
        assert!(
            row.contains("TLS failure: untrusted certificate chain"),
            "{row}"
        );
    }

    /// A certificate file that could not be read is worded with the operating
    /// system's reason in the text and the JSON, flagged for review.
    #[test]
    fn an_unreadable_certificate_file_is_reported_with_the_systems_reason() {
        let report = report_of_failure(Error::CertificateFileIoError {
            path: std::path::PathBuf::from("C:\\certs\\server.pem"),
            error: "IO error: Access is denied. (os error 5)".to_string(),
        });
        let sentence =
            "the server certificate file that was given could not be read: Access is denied";
        let text = report::text(&report);
        assert!(text.contains(sentence), "{text}");
        assert!(plain::leaks(&text).is_empty(), "{text}");
        assert!(!text.contains("server.pem"), "{text}");
        let json = report::json(&report).unwrap();
        assert!(plain::leaks(&json).is_empty(), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let record = value["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["source"] == "client")
            .unwrap_or_else(|| panic!("{json}"));
        assert_eq!(record["message"], sentence, "{record}");
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.contains(sentence))
            .unwrap_or_else(|| panic!("{:#?}", report.findings));
        assert!(finding.quotes_message, "{finding:#?}");
    }

    /// A LocalDB instance that does not start is worded in plain words in the
    /// finding, the Errors list and the JSON record, with the status's name as
    /// the record's code: no function name or hex code of the library
    /// (`sqlcmd diagnose -S "(localdb)\typo"`).
    #[test]
    fn a_localdb_start_failure_is_reported_in_plain_words() {
        for (raw, sentence, code) in [
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C50107",
                "the LocalDB instance does not exist; check the instance name",
                "LOCALDB_ERROR_UNKNOWN_INSTANCE",
            ),
            (
                "LocalDBStartInstance failed for instance 'typo' with error code: 0x89C5FFFF",
                "the LocalDB instance could not be started",
                "failed",
            ),
            // The instance name is the user's: the status is the trailing one.
            (
                "LocalDBStartInstance failed for instance 'error code: 0x89C50107' with error code: 0x89C5011B",
                "the LocalDB instance name contains invalid characters or is too long",
                "LOCALDB_ERROR_INVALID_INSTANCE_NAME",
            ),
            (
                "LocalDBGetInstanceInfo failed for instance 'x with error code: 0x89C50107' with error code: 0x89C5FFFF",
                "the LocalDB instance's information could not be read",
                "failed",
            ),
        ] {
            let report = report_of_failure(Error::Io(std::io::Error::other(raw)));
            let text = report::text(&report);
            assert!(plain::leaks(&text).is_empty(), "{text}");
            assert!(text.contains(sentence), "{text}");
            let finding = report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .find(|f| f.contains(sentence))
                .unwrap_or_else(|| panic!("{:#?}", report.findings));
            assert!(!finding.contains("0x"), "{finding}");
            let json = report::json(&report).unwrap();
            assert!(plain::leaks(&json).is_empty(), "{json}");
            assert!(!json.contains("0x89C5"), "{json}");
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            let record = value["errors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["source"] == "os")
                .unwrap_or_else(|| panic!("{json}"));
            assert_eq!(record["message"], sentence, "{record}");
            assert_eq!(record["code"], code, "{record}");
        }
    }

    /// No text report of a failure of diagnose's own checks shows the client
    /// library's internals, whatever the error: platform function names, hex
    /// statuses, Rust wrappers and type names.
    #[test]
    fn no_client_failure_leaks_internals_into_the_text_report() {
        for error in client_failures() {
            let label = format!("{error:?}");
            let report = report_of_failure(error);
            let text = report::text(&report);
            assert!(plain::leaks(&text).is_empty(), "{label}: {text}");
            for token in [
                "trustChain",
                "hostnameMismatch",
                "notEvaluated",
                "issueDetected",
            ] {
                assert!(!text.contains(token), "{label}: {token}\n{text}");
            }
            let json = report::json(&report).unwrap();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            for key in ["findings", "limitations"] {
                for entry in value[key].as_array().unwrap() {
                    let prose = entry.as_str().or_else(|| entry["text"].as_str()).unwrap();
                    assert!(plain::leaks(prose).is_empty(), "{label}: {key}: {prose}");
                }
            }
        }
    }

    /// No string anywhere in the JSON report of a failure of diagnose's own
    /// checks shows the client library's internals, and its error records
    /// have the plain words the text report uses for the error, a TLS record
    /// with the platform's symbolic status as its code.
    #[test]
    fn no_client_failure_leaks_internals_into_the_json_report() {
        for error in client_failures() {
            let label = format!("{error:?}");
            let status = is_tls_error(&error)
                .then(|| plain::symbolic_status(&error.to_string()))
                .flatten();
            let words = plain::error_text(&error).render("en-US");
            let report = report_of_failure(error);
            let json = report::json(&report).unwrap();
            assert!(plain::leaks(&json).is_empty(), "{label}: {json}");
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            let records = value["errors"].as_array().unwrap();
            assert!(!records.is_empty(), "{label}: {json}");
            for record in records {
                // The summaries the driver adds have a wording of their own.
                let own = matches!(record["source"].as_str(), Some("tls" | "sspi" | "gssapi"))
                    || (record["source"] == "client" && record["text"].is_null());
                if own && record["superseded"].as_bool() != Some(true) {
                    assert_eq!(record["message"], words.as_str(), "{label}: {record}");
                }
            }
            if let Some(status) = status {
                let record = records.iter().find(|e| e["source"] == "tls").unwrap();
                assert_eq!(record["code"], status.as_str(), "{label}: {record}");
            }
        }
    }

    /// The data source's ServerSPN, AttachDBFileName, ServerCertificate and
    /// IpAddressPreference reach the diagnostic client as the driver would
    /// use them (IPv4 first when none is given, as the driver does); without
    /// the others it keeps the client's defaults. Failover_Partner
    /// and TransparentNetworkIPResolution are not given to it.
    #[test]
    fn the_data_source_settings_reach_the_diagnostic_client() {
        let base = ClientContext::default();
        let defaults =
            Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionInput)).client_context();
        assert_eq!(defaults.server_spn, base.server_spn);
        assert_eq!(defaults.attach_db_file, base.attach_db_file);
        assert!(defaults.ipaddress_preference == TdsIpAddressPreference::IPv4First);
        assert_eq!(defaults.encryption_options.server_certificate, None);

        let mut given = request("tcp:db01,1433", Depth::ConnectionInput);
        given.server_spn = Some("MSSQLSvc/db01.contoso.com:1433".to_string());
        given.attach_db_file = Some("/data/sales.mdf".to_string());
        given.server_certificate = Some("/etc/ssl/server.pem".to_string());
        given.ip_address_preference = IpAddressPreference::IPv6First;
        given.failover_partner = Some("dbmirror".to_string());
        given.transparent_network_ip_resolution = Some(false);
        let context = Diagnosis::new(given).client_context();
        assert_eq!(
            context.server_spn.as_deref(),
            Some("MSSQLSvc/db01.contoso.com:1433")
        );
        assert_eq!(context.attach_db_file, "/data/sales.mdf");
        assert_eq!(
            context.encryption_options.server_certificate,
            Some(PathBuf::from("/etc/ssl/server.pem"))
        );
        assert!(context.ipaddress_preference == TdsIpAddressPreference::IPv6First);
        assert_eq!(context.failover_partner, base.failover_partner);
    }

    /// With Strict encryption the preliminary attempt's transport includes the
    /// handshake, so a pinned certificate it rejected there has still been
    /// seen: its details are added to the driver's check, the driver's result
    /// stays the result, and no login is made for them.
    #[test]
    fn a_certificate_a_strict_handshake_rejected_reaches_the_driver_check() {
        let now = unix_ms_now() / 1000;
        let (not_before, not_after) =
            ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
        let stages = Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
            )
            .add(
                Stage::Tcp,
                Some(false),
                1,
                5,
                &[
                    (cs::ADDRESS, "10.0.0.1"),
                    (cs::PORT, "1433"),
                    (cs::INCLUDES_TLS, "true"),
                ],
            )
            .add(
                Stage::Certificate,
                Some(true),
                4,
                4,
                &[
                    (cs::NOT_BEFORE, not_before.as_str()),
                    (cs::NOT_AFTER, not_after.as_str()),
                    (cs::EXPECTED_NAME, "db01"),
                    (cs::NAME_MATCHES, "true"),
                    (cs::CHAIN_VALIDATED, "false"),
                    (cs::NAME_VALIDATED, "false"),
                    (cs::PINNED, "true"),
                ],
            );
        let mut input = request("tcp:db01,1433", Depth::ConnectionAttempt);
        input.encrypt = Encrypt::Strict;
        input.server_certificate = Some("/etc/ssl/pinned.pem".to_string());
        let mut diagnosis = Diagnosis::new(input);
        let target = self::input(&mut diagnosis).unwrap();
        let (hook, calls) = fake_driver(open_driver_failure());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(diagnosis.observe(
                &target,
                stages.list,
                &Ended::Failed(Error::CertificateMismatch),
                10,
                None,
                Some(hook),
            ));
        assert_eq!(calls.lock().unwrap().len(), 1);
        let attempt = diagnosis
            .checks
            .iter()
            .find(|c| c.id == CheckId::ConnectionAttempt)
            .unwrap();
        assert_ne!(attempt.coverage, Coverage::Passed, "{attempt:#?}");
        assert_eq!(attempt.field("certificateValidity"), Some("valid"));
        assert_eq!(attempt.field("certificatePinned"), Some("true"));
    }

    /// With Strict encryption the preliminary transport included the
    /// handshake, so after a driver success no second handshake is made for
    /// the certificate: when the preliminary attempt saw one, it is added to
    /// the driver's check (`reused`); when it did not, nothing is.
    #[test]
    fn a_strict_driver_success_makes_no_second_handshake() {
        #[derive(Clone, Copy)]
        struct Case {
            depth: Depth,
            transport: Option<&'static str>,
            pipe_preliminary: bool,
            /// The preliminary attempt recorded a certificate; unpinned
            /// Network.framework records none for a Strict handshake.
            certificate: bool,
            /// The certificate ends up on the driver's check.
            reused: bool,
        }
        // Over a pipe or shared memory the TCP path is not sqlcmd's path: its
        // certificate does not count. Below the session validation depth the
        // driver reports no transport, and the preliminary attempt's decides.
        let tcp = Case {
            depth: Depth::SessionValidation,
            transport: Some("TCP"),
            pipe_preliminary: false,
            certificate: true,
            reused: true,
        };
        for Case {
            depth,
            transport,
            pipe_preliminary,
            certificate,
            reused,
        } in [
            tcp,
            Case {
                transport: Some("Named pipe"),
                reused: false,
                ..tcp
            },
            Case {
                depth: Depth::ConnectionAttempt,
                transport: None,
                ..tcp
            },
            Case {
                depth: Depth::ConnectionAttempt,
                transport: None,
                pipe_preliminary: true,
                reused: false,
                ..tcp
            },
            Case {
                certificate: false,
                reused: false,
                ..tcp
            },
        ] {
            let now = unix_ms_now() / 1000;
            let (not_before, not_after) =
                ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
            // A bare listener: any connection the run makes is in its accept
            // queue.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port().to_string();
            let transport_stages = if pipe_preliminary {
                Stages::new().add(
                    Stage::Pipe,
                    Some(true),
                    0,
                    5,
                    &[
                        (cs::KIND, cs::KIND_NAMED_PIPE),
                        (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                    ],
                )
            } else {
                Stages::new()
                    .add(
                        Stage::Dns,
                        Some(true),
                        0,
                        1,
                        &[(cs::HOST, "127.0.0.1"), (cs::ADDRESSES, "127.0.0.1")],
                    )
                    .add(
                        Stage::Tcp,
                        Some(true),
                        1,
                        5,
                        &[
                            (cs::ADDRESS, "127.0.0.1"),
                            (cs::PORT, port.as_str()),
                            (cs::INCLUDES_TLS, "true"),
                        ],
                    )
            };
            let stages = if certificate {
                transport_stages.add(
                    Stage::Certificate,
                    Some(true),
                    4,
                    4,
                    &[
                        (cs::NOT_BEFORE, not_before.as_str()),
                        (cs::NOT_AFTER, not_after.as_str()),
                        (cs::EXPECTED_NAME, "127.0.0.1"),
                        (cs::NAME_MATCHES, "true"),
                        (cs::CHAIN_VALIDATED, "true"),
                        (cs::NAME_VALIDATED, "true"),
                    ],
                )
            } else {
                transport_stages
            };
            let mut input = request(&format!("tcp:127.0.0.1,{port}"), depth);
            input.authentication = sql_login();
            input.encrypt = Encrypt::Strict;
            let (hook, calls) = fake_driver(driver::DriverOutcome {
                connected: true,
                row: transport.map(driver_row).unwrap_or_default(),
                ..driver::DriverOutcome::default()
            });
            input.driver = Some(hook.clone());
            let mut diagnosis = Diagnosis::new(input);
            let target = self::input(&mut diagnosis).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(diagnosis.observe(
                    &target,
                    stages.list,
                    &Ended::Stopped,
                    10,
                    None,
                    Some(hook),
                ));
            assert_eq!(calls.lock().unwrap().len(), 1);
            let attempt = diagnosis
                .checks
                .iter()
                .find(|c| c.id == CheckId::ConnectionAttempt)
                .unwrap();
            assert_eq!(
                attempt.field("certificateValidity"),
                reused.then_some("valid"),
                "{depth:?} {transport:?} pipe={pipe_preliminary} certificate={certificate}: {attempt:#?}"
            );
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{depth:?} {transport:?} pipe={pipe_preliminary} certificate={certificate}: no second handshake was made"
            );
        }
    }

    /// Where the driver reports no transport (it failed, its row has none or
    /// names another one), the preliminary attempt's own transport decides
    /// whether its certificate is on sqlcmd's path, so a pipe it ended on gets
    /// none and TCP does. The call sites are covered end to end by
    /// `a_strict_driver_success_makes_no_second_handshake`; this pins
    /// the rule itself.
    #[test]
    fn an_unknown_driver_transport_falls_back_to_the_preliminary_one() {
        let now = unix_ms_now() / 1000;
        let (not_before, not_after) =
            ((now - 86_400).to_string(), (now + 86_400 * 100).to_string());
        for (pipe, reused) in [(false, true), (true, false)] {
            let mut stages = Stages::new();
            stages = if pipe {
                stages.add(
                    Stage::Pipe,
                    Some(true),
                    0,
                    5,
                    &[
                        (cs::KIND, cs::KIND_NAMED_PIPE),
                        (cs::PIPE_PATH, r"\\db01\pipe\sql\query"),
                    ],
                )
            } else {
                stages.add(
                    Stage::Tcp,
                    Some(true),
                    0,
                    5,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
            };
            let stages = stages.add(
                Stage::Certificate,
                Some(true),
                4,
                4,
                &[
                    (cs::NOT_BEFORE, not_before.as_str()),
                    (cs::NOT_AFTER, not_after.as_str()),
                    (cs::EXPECTED_NAME, "db01"),
                    (cs::NAME_MATCHES, "true"),
                    (cs::CHAIN_VALIDATED, "true"),
                    (cs::NAME_VALIDATED, "true"),
                ],
            );
            let all: Vec<&Step> = stages.list.iter().collect();
            assert_eq!(on_the_tcp_path(None, &all), reused, "pipe={pipe}");
            // A reported transport still decides.
            assert!(!on_the_tcp_path(Some("namedPipe"), &all));
            assert!(on_the_tcp_path(Some("tcp"), &all));
        }
    }

    /// The driver's SPN is the one the data source gave, verbatim, not the
    /// one derived from the endpoint: its check shows it as the given
    /// ServerSPN.
    #[test]
    fn a_given_server_spn_is_kept_for_the_driver_check() {
        let mut given = request("tcp:db01,1433", Depth::ConnectionAttempt);
        given.authentication = Authentication::Integrated;
        given.server_spn = Some("MSSQLSvc/alias.contoso.com:1433".to_string());
        given.driver = Some(fake_driver(driver::DriverOutcome::default()).0);
        let mut diagnosis = Diagnosis::new(given);
        diagnosis
            .checks
            .push(Check::new(CheckId::ConnectionAttempt, Coverage::Passed));
        let endpoint = ("db01".to_string(), 1433);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(diagnosis.enrich_driver_check(0, Some(&endpoint), Duration::from_secs(8)));
        assert_eq!(
            diagnosis.spn.as_deref(),
            Some("MSSQLSvc/alias.contoso.com:1433")
        );
        assert_shows_the_given_server_spn(&diagnosis.finish(0, 0));
    }

    /// The driver's check shows the given ServerSPN once, as such, with the
    /// limitation that says so: the driver does not report its package, but
    /// it was given that SPN rather than forming its own.
    fn assert_shows_the_given_server_spn(report: &Report) {
        let attempt = checked(report, CheckId::ConnectionAttempt);
        let spns: Vec<&str> = attempt
            .fields
            .iter()
            .filter(|f| f.key == "spn")
            .map(|f| f.value.as_str())
            .collect();
        assert_eq!(spns, ["MSSQLSvc/alias.contoso.com:1433"], "{attempt:#?}");
        assert_eq!(
            attempt.field("spnSource"),
            Some("serverSpn"),
            "{attempt:#?}"
        );
        assert!(
            report.limitations.iter().any(|l| l.contains(
                "The SPN shown is the given ServerSPN, which sqlcmd's own connection is also \
                 given; sqlcmd's own connection does not report the package it negotiated."
            )),
            "{:#?}",
            report.limitations
        );
        assert!(
            !report
                .limitations
                .iter()
                .any(|l| l.contains("forms its own SPN")),
            "{:#?}",
            report.limitations
        );
        let text = report::text(report);
        assert!(
            text.contains("SPN MSSQLSvc/alias.contoso.com:1433 (ServerSPN)"),
            "{text}"
        );
    }

    /// A given ServerSPN stays on the driver's check after the diagnostic
    /// client logs in for evidence, after a refused ActiveDirectoryIntegrated
    /// login as after another failure: it is the driver's own SPN, not the
    /// one the diagnostic client's (mock) context recorded requesting.
    #[test]
    fn a_given_server_spn_stays_on_the_driver_check_after_an_evidence_login() {
        for (authentication, failure) in [
            (
                Authentication::EntraIntegrated,
                driver_failure("28000", 18456, "Login failed for user 'CONTOSO\\alice'."),
            ),
            (
                Authentication::Integrated,
                driver_failure(
                    "08S01",
                    0,
                    "TCP Provider: An existing connection was forcibly closed by the remote host.",
                ),
            ),
        ] {
            let server = EntraServer::start();
            let (hook, _) = fake_driver(failure);
            let mut request = server.request(Depth::ConnectionAttempt, authentication);
            request.driver = Some(hook);
            request.server_spn = Some("MSSQLSvc/alias.contoso.com:1433".to_string());
            let report = run_with(request, |diagnosis| {
                diagnosis.endpoint_classifier = remote_unless_redirected;
                diagnosis.security_context_provider = Some(std::sync::Arc::new(MockCredentials));
            });
            assert_eq!(
                checked(&report, CheckId::ConnectionAttempt).field("diagnosticClient"),
                Some("connected"),
                "{report:#?}"
            );
            assert_shows_the_given_server_spn(&report);
        }
    }

    /// After sqlcmd's own driver connected, the certificate the diagnostic
    /// client's handshake recorded is added to the driver's check, with a
    /// limitation that it is of a handshake of its own; without a
    /// certificate (the server does not encrypt) nothing is added.
    #[test]
    fn a_certificate_seen_after_a_driver_success_is_added_to_its_check() {
        let now = unix_ms_now() / 1000;
        let (not_before, not_after) = ((now - 86_400).to_string(), (now + 86_400 * 10).to_string());
        let handshake = |with_certificate: bool, redirected: bool| {
            let mut stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Tls, Some(true), 3, 5, &[]);
            if with_certificate {
                stages = stages.add(
                    Stage::Certificate,
                    Some(true),
                    5,
                    5,
                    &[
                        (cs::NOT_BEFORE, not_before.as_str()),
                        (cs::NOT_AFTER, not_after.as_str()),
                        (cs::EXPECTED_NAME, "db01"),
                        (cs::NAME_MATCHES, "true"),
                        (cs::CHAIN_VALIDATED, "true"),
                        (cs::NAME_VALIDATED, "true"),
                    ],
                );
            }
            let (hook, _) = fake_driver(driver::DriverOutcome::default());
            let mut given = request("tcp:db01,1433", Depth::ConnectionAttempt);
            given.driver = Some(hook);
            let mut diagnosis = Diagnosis::new(given);
            let mut attempt = Check::new(CheckId::ConnectionAttempt, Coverage::Passed);
            if redirected {
                attempt.fields.push(Field::plain("redirected", "true"));
            }
            diagnosis.checks.push(attempt);
            let all = stages.list.iter().collect::<Vec<_>>();
            diagnosis.certificate_from_steps(0, &all);
            diagnosis.phases_from_steps(0, &all);
            diagnosis
        };
        let seen = handshake(true, false);
        let check = &seen.checks[0];
        let phases: Vec<_> = check.subphases.iter().map(|s| s.stage).collect();
        assert_eq!(phases, [Stage::Prelogin, Stage::Tls]);
        assert!(
            seen.limitations.iter().any(|l| l
                .render("en-US")
                .starts_with("This evidence comes from diagnose's own connection")),
            "{:#?}",
            seen.limitations
        );
        assert_eq!(check.field("certificateValidity"), Some("valid"));
        assert_eq!(check.field("certificateNameMatches"), Some("true"));
        assert!(
            seen.findings.iter().any(|f| f
                .text
                .render("en-US")
                .starts_with("The server certificate expires on ")),
            "{:#?}",
            seen.findings
        );

        let none = handshake(false, false);
        assert_eq!(none.checks[0].field("certificateValidity"), None);

        // After a redirect the evidence is the backend's: the preliminary
        // certificate is the gateway's and is not attached.
        let redirected = handshake(true, true);
        assert_eq!(redirected.checks[0].field("certificateValidity"), None);
    }

    /// The handshake after a driver success never logs in: against a server
    /// that does not encrypt it stops after pre-login, adds nothing, and the
    /// driver's result stands.
    #[test]
    fn the_handshake_after_a_driver_success_does_not_log_in() {
        let server = EntraServer::start();
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let mut request = server.request(Depth::SessionValidation, sql_login());
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("certificateValidity"), None);
        // No TLS to time, so no phases are claimed.
        assert!(attempt.subphases.is_empty());
        std::thread::sleep(Duration::from_millis(300));
        let store = server.store.blocking_lock();
        // One connection reached pre-login, the handshake's, and none logged in.
        assert_eq!(store.all().len(), 1, "{:#?}", store.all());
        assert!(
            store.all().values().all(|c| !c.authenticated),
            "{:#?}",
            store.all()
        );
    }

    /// A request as a data source that was found shapes it: its login method
    /// and settings come from the data source `Prod`.
    fn from_data_source(mut given: Request) -> Request {
        given.dsn = Some(Dsn {
            name: "Prod".to_string(),
            status: DsnStatus::Found,
        });
        given.sources.authentication = Some(SettingOrigin::dsn("Prod"));
        given
    }

    fn other_login() -> Authentication {
        Authentication::Other {
            name: "ActiveDirectoryMsi".to_string(),
        }
    }

    fn has_limitation(report: &Report, id: &str) -> bool {
        report.limitations.iter().any(|l| l.id == Some(id))
    }

    /// The connections the mock server saw reach pre-login, once it has had
    /// time to record them.
    fn connections(server: &EntraServer) -> Vec<mssql_mock_tds::ConnectionInfo> {
        std::thread::sleep(Duration::from_millis(300));
        server
            .store
            .blocking_lock()
            .all()
            .values()
            .cloned()
            .collect()
    }

    /// A login method from outside the modeled ones is reported by name with
    /// its source, and diagnose neither logs in itself nor shapes the
    /// result: the driver's success is the success. Only the handshake that
    /// shows the certificate is made, and it never logs in.
    #[test]
    fn another_login_method_after_a_driver_success_makes_no_login_of_its_own() {
        let server = EntraServer::start();
        let (hook, calls) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let mut given = from_data_source(server.request(Depth::SessionValidation, other_login()));
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert!(
            has_limitation(&report, "diagnose.limitation.authentication_not_evaluated"),
            "{:#?}",
            report.limitations
        );
        let text = report::text(&report);
        assert!(
            text.contains(
                "The data source Prod sets Authentication=ActiveDirectoryMsi. diagnose does \
                 not test this login method itself: sqlcmd's own connection attempt shows"
            ),
            "{text}"
        );
        assert!(
            text.contains("Login:     ActiveDirectoryMsi: succeeded"),
            "{text}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&report::json(&report).unwrap()).unwrap();
        assert_eq!(
            json["login"],
            serde_json::json!({ "method": "ActiveDirectoryMsi", "outcome": "succeeded" })
        );
        assert_eq!(json["target"].get("user"), None, "{json}");
        let limitations = json["limitations"].as_array().unwrap();
        assert!(
            limitations.iter().any(|l| l
                .as_str()
                .unwrap()
                .contains("Authentication=ActiveDirectoryMsi")),
            "{limitations:?}"
        );
        assert!(
            connections(&server).iter().all(|c| !c.authenticated),
            "no login was made"
        );
    }

    /// A failed driver connection with such a method is the driver's result,
    /// quoted as it is: no login of the diagnostic client follows to compare
    /// with, as one does for a modeled method after a failure that is not a
    /// refused login. Only the handshake that stops before the login is made
    /// to the server, once TCP was reached.
    #[test]
    fn another_login_method_the_driver_failed_with_gets_no_evidence_login() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure(
            "08S01",
            0,
            "TCP Provider: An existing connection was forcibly closed by the remote host.",
        ));
        let mut given = from_data_source(server.request(Depth::SessionValidation, other_login()));
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), None, "{attempt:#?}");
        assert!(
            has_limitation(&report, "diagnose.limitation.authentication_not_evaluated"),
            "{:#?}",
            report.limitations
        );
        let seen = connections(&server);
        assert!(seen.iter().all(|c| !c.authenticated), "no login was made");
        assert_eq!(seen.len(), 1, "only the handshake: {seen:#?}");
    }

    /// A refused login with such a method is the driver's result, placed in
    /// the driver or the server, undetermined: the method's own area is not
    /// modeled. The method's debug form shows its name.
    #[test]
    fn a_refused_login_with_another_method_is_undetermined_between_driver_and_server() {
        assert_eq!(
            format!("{:?}", other_login()),
            r#"Other { name: "ActiveDirectoryMsi" }"#
        );
        let (_listener, server) = silent_listener();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'app'.",
        ));
        let mut given = from_data_source(request(&server, Depth::ConnectionAttempt));
        given.authentication = other_login();
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{attempt:#?}");
        assert_eq!(
            attempt.domain,
            Some(Domain::undetermined(&["client.driver", "target.sqlServer"]))
        );
    }

    /// Without sqlcmd's own driver nothing evaluates the login: the checks up
    /// to the transport run, the connection attempt is not supported, and the
    /// execution is partial. Nothing is sent on the transport.
    #[test]
    fn another_login_method_without_a_driver_is_not_evaluated() {
        let server = EntraServer::start();
        let report = run(from_data_source(
            server.request(Depth::SessionValidation, other_login()),
        ));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Skipped, "{report:#?}");
        assert!(
            matches!(attempt.skip, Some(Skip::NotSupported(_))),
            "{attempt:#?}"
        );
        assert_eq!(
            checked(&report, CheckId::SessionValidation).coverage,
            Coverage::Skipped
        );
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
        assert_eq!(
            checked(&report, CheckId::TcpConnect).coverage,
            Coverage::Passed,
            "{report:#?}"
        );
        assert!(has_limitation(
            &report,
            "diagnose.limitation.authentication_not_evaluated"
        ));
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert!(connections(&server).is_empty(), "nothing was sent");
    }

    /// A data source that sets a client certificate: the diagnostic client
    /// makes no handshake of its own, so no pre-login or TLS timing and no
    /// certificate is reported, and nothing reaches the server beyond the
    /// transport; the driver's success stands.
    #[test]
    fn a_client_certificate_after_a_driver_success_makes_no_handshake() {
        let outcome = || driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        };
        // Without it the handshake that shows the certificate reaches
        // pre-login.
        let control = EntraServer::start();
        let (hook, _) = fake_driver(outcome());
        let mut given = control.request(Depth::SessionValidation, sql_login());
        given.driver = Some(hook);
        run(given);
        assert_eq!(connections(&control).len(), 1);

        let server = EntraServer::start();
        let (hook, _) = fake_driver(outcome());
        let mut given = from_data_source(server.request(Depth::SessionValidation, sql_login()));
        given.client_certificate_set = true;
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(attempt.subphases.is_empty(), "{attempt:#?}");
        assert_eq!(attempt.field("certificateValidity"), None);
        assert!(
            has_limitation(&report, "diagnose.limitation.client_certificate"),
            "{:#?}",
            report.limitations
        );
        assert!(
            !has_limitation(
                &report,
                "diagnose.limitation.client_certificate_strict_transport"
            ),
            "only a strict transport makes a handshake"
        );
        let text = report::text(&report);
        assert!(
            text.contains(
                "The data source Prod sets ClientCertificate. diagnose cannot present a client \
                 certificate, so it did not run its own TLS check"
            ),
            "{text}"
        );
        assert!(connections(&server).is_empty(), "no handshake, no login");
    }

    /// With a client certificate no login of the diagnostic client follows a
    /// driver failure either: it would need the handshake. The driver's
    /// failure is the result.
    #[test]
    fn a_client_certificate_after_a_driver_failure_gets_no_evidence_login() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure(
            "08S01",
            0,
            "TCP Provider: An existing connection was forcibly closed by the remote host.",
        ));
        let mut given = from_data_source(server.request(Depth::SessionValidation, sql_login()));
        given.client_certificate_set = true;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), None, "{attempt:#?}");
        assert!(
            report.errors.iter().all(|e| !e.superseded),
            "{:#?}",
            report.errors
        );
        assert!(connections(&server).is_empty(), "no handshake, no login");
    }

    const REFUSED_LOGIN_PASSWORD: &str = "Refused-Pw-4711";

    /// A refused login or database request against `server`, as sqlcmd's own
    /// driver reports it.
    fn refused_request(server: &EntraServer, number: i32, encrypt: Encrypt) -> Request {
        let (sql_state, message) = if number == 4060 {
            (
                "42000",
                "Cannot open database \"nosuchdb\" requested by the login. The login failed.",
            )
        } else {
            ("28000", "Login failed for user 'sa'.")
        };
        let (hook, _) = fake_driver(driver_failure(sql_state, number, message));
        let mut given = server.request(
            Depth::ConnectionAttempt,
            Authentication::SqlPassword {
                user: "sa".to_string(),
                password: REFUSED_LOGIN_PASSWORD.to_string(),
            },
        );
        given.encrypt = encrypt;
        given.driver = Some(hook);
        given
    }

    /// A server that encrypts, when its test certificate has been generated,
    /// with the encryption its requests then ask for.
    fn server_for_refused_requests() -> (EntraServer, Encrypt) {
        match EntraServer::start_encrypting() {
            Some(server) => (server, Encrypt::Mandatory),
            None => (EntraServer::start(), Encrypt::Optional),
        }
    }

    /// What a refused login or database shows of the handshake diagnose made
    /// of its own, which stops before the login: the certificate and the
    /// pre-login and TLS times, when the server encrypts. Nothing was sent to
    /// log in with, and the password is not shown.
    fn assert_handshake_shown_without_a_login(report: &Report, server: &EntraServer) {
        let attempt = checked(report, CheckId::ConnectionAttempt);
        let seen = connections(server);
        assert!(seen.iter().all(|c| !c.authenticated), "{seen:#?}");
        let text = report::text(report);
        assert!(!text.contains(REFUSED_LOGIN_PASSWORD), "{text}");
        assert!(
            !report::json(report)
                .unwrap()
                .contains(REFUSED_LOGIN_PASSWORD)
        );
        if !test_certificate_present() {
            return;
        }
        let phases: Vec<_> = attempt.subphases.iter().map(|s| s.stage).collect();
        assert_eq!(phases, [Stage::Prelogin, Stage::Tls], "{attempt:#?}");
        assert_eq!(attempt.field("certificateValidity"), Some("valid"));
        assert!(
            has_limitation(report, "diagnose.limitation.diagnostic_client"),
            "{:#?}",
            report.limitations
        );
        assert!(
            text.contains("pre-login") && text.contains("certificate valid until"),
            "{text}"
        );
    }

    /// SQL Server refusing the login answered on the TCP path, so its
    /// pre-login and TLS evidently worked: the connection attempt shows the
    /// certificate and the times of a handshake of diagnose's own, as it does
    /// after a driver success. The result is the driver's, unchanged.
    #[test]
    fn a_refused_login_shows_the_handshake_of_its_own() {
        let (server, encrypt) = server_for_refused_requests();
        let report = run(refused_request(&server, 18456, encrypt));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain,
            Some(Domain::specific("security.authentication.sql"))
        );
        assert_eq!(attempt.field("diagnosticClient"), None, "{attempt:#?}");
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(report.exit_code(), 1);
        assert_eq!(report.errors.len(), 1, "{:#?}", report.errors);
        assert!(report.errors.iter().all(|e| !e.superseded));
        assert_handshake_shown_without_a_login(&report, &server);
    }

    /// The same for a database the server would not open, which comes after a
    /// login that worked: the classification and the finding, in diagnose's
    /// own words, are unchanged.
    #[test]
    fn a_missing_database_shows_the_handshake_of_its_own() {
        let (server, encrypt) = server_for_refused_requests();
        let report = run(refused_request(&server, 4060, encrypt));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(attempt.domain, Some(Domain::specific("target.sqlServer")));
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert_eq!(report.findings.len(), 1, "{:#?}", report.findings);
        assert!(
            report.findings[0]
                .text
                .render("en-US")
                .starts_with("SQL Server accepted the login but could not open the database"),
            "{:#?}",
            report.findings
        );
        assert_handshake_shown_without_a_login(&report, &server);
    }

    /// A failure that is not a server answer, from a login method diagnose
    /// does not model (so it makes no login of its own), still reads the
    /// certificate and the pre-login and TLS times with a handshake that
    /// stops before the login, once the TCP connection was reached. The
    /// driver's result is unchanged.
    #[test]
    fn a_login_method_diagnose_does_not_model_shows_the_handshake_of_its_own() {
        let (server, encrypt) = server_for_refused_requests();
        let (hook, _) = fake_driver(driver_failure("HYT00", 0, "Login timeout expired"));
        let mut given = from_data_source(server.request(Depth::ConnectionAttempt, other_login()));
        given.encrypt = encrypt;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
        assert_eq!(attempt.field("diagnosticClient"), None, "{attempt:#?}");
        assert!(handshake_findings(&report).is_empty(), "{report:#?}");
        let seen = connections(&server);
        assert!(seen.iter().all(|c| !c.authenticated), "{seen:#?}");
        if test_certificate_present() {
            let phases: Vec<_> = attempt.subphases.iter().map(|s| s.stage).collect();
            assert_eq!(phases, [Stage::Prelogin, Stage::Tls], "{attempt:#?}");
            assert_eq!(attempt.field("certificateValidity"), Some("valid"));
            assert!(
                has_limitation(&report, "diagnose.limitation.diagnostic_client"),
                "{:#?}",
                report.limitations
            );
        } else {
            assert_eq!(seen.len(), 1, "the handshake reached pre-login: {seen:#?}");
        }
    }

    /// The handshake of diagnose's own is not made with Strict encryption
    /// (the preliminary transport made it) or a client certificate (which
    /// the diagnostic client cannot present), and says nothing of failing.
    #[test]
    fn no_handshake_of_its_own_is_made_or_reported_failed_where_it_cannot_be() {
        let closing = ClosingListener::start();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let mut given = request(&closing.server, Depth::ConnectionAttempt);
        given.encrypt = Encrypt::Strict;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(attempt.subphases.is_empty(), "{attempt:#?}");
        assert!(handshake_findings(&report).is_empty(), "{report:#?}");

        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let mut given = from_data_source(request(&closing.server, Depth::ConnectionAttempt));
        given.client_certificate_set = true;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(attempt.subphases.is_empty(), "{attempt:#?}");
        assert_eq!(attempt.field("certificateValidity"), None);
        assert!(handshake_findings(&report).is_empty(), "{report:#?}");

        // Nor with the endpoint reached by the same server: a refused login
        // without encryption reaches pre-login once, but not with either.
        let control = EntraServer::start();
        run(refused_request(&control, 18456, Encrypt::Optional));
        let seen = connections(&control);
        assert_eq!(seen.len(), 1, "{seen:#?}");
        let server = EntraServer::start();
        let mut given = from_data_source(refused_request(&server, 18456, Encrypt::Optional));
        given.client_certificate_set = true;
        run(given);
        assert!(connections(&server).is_empty(), "no handshake, no login");
        let server = EntraServer::start();
        run(refused_request(&server, 18456, Encrypt::Strict));
        assert!(connections(&server).is_empty(), "no handshake of its own");
    }

    /// A TCP listener that accepts every connection and closes it at once:
    /// a server that does not speak TDS.
    struct ClosingListener {
        server: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ClosingListener {
        fn start() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let server = format!("tcp:127.0.0.1,{}", listener.local_addr().unwrap().port());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok(_) => {}
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self {
                server,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for ClosingListener {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// The texts of the findings that say a TLS handshake of diagnose's own
    /// did not complete.
    fn handshake_findings(report: &Report) -> Vec<String> {
        report
            .findings
            .iter()
            .filter(|f| {
                f.text
                    .id
                    .is_some_and(|id| id.starts_with("diagnose.finding.tls_handshake_of_diagnose"))
            })
            .map(|f| f.text.render("en-US"))
            .collect()
    }

    const HANDSHAKE_FAILED: &str = "A TLS handshake made by diagnose itself did not complete: ";
    const HANDSHAKE_TIMED_OUT: &str =
        "A TLS handshake made by diagnose itself did not complete within the time limit.";

    /// A refused login whose server then does not complete the handshake of
    /// diagnose's own: an informational finding with the reason, quoted and
    /// flagged for review; no certificate details; the driver's result,
    /// classification and exit code stay.
    #[test]
    fn a_refused_login_whose_handshake_of_its_own_fails_says_so() {
        let closing = ClosingListener::start();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let mut given = request(&closing.server, Depth::ConnectionAttempt);
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain,
            Some(Domain::specific("security.authentication.sql"))
        );
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(report.exit_code(), 1);
        assert!(attempt.subphases.is_empty(), "{attempt:#?}");
        assert_eq!(attempt.field("certificateValidity"), None);
        let said = handshake_findings(&report);
        assert_eq!(said.len(), 1, "{:#?}", report.findings);
        assert!(
            said[0].starts_with(HANDSHAKE_FAILED) && said[0].ends_with('.'),
            "{said:?}"
        );
        assert!(
            !said[0].contains("..") && !said[0].contains("sqlcmd's own"),
            "{said:?}"
        );
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.render("en-US") == said[0])
            .unwrap();
        assert_eq!(finding.certainty, Certainty::Informational);
        assert_eq!(finding.check, CheckId::ConnectionAttempt);
        assert!(finding.quotes_message);
        for internal in [
            "mssql-tds",
            "diagnostic client",
            "ODBC driver",
            "authoritative",
        ] {
            assert!(!said[0].contains(internal), "{said:?}");
        }
        // The driver's own finding and error are still there.
        assert!(
            report.findings.iter().any(|f| f
                .text
                .render("en-US")
                .starts_with("sqlcmd's connection to the server failed: Login failed")),
            "{:#?}",
            report.findings
        );
        assert_eq!(report.errors.len(), 1, "{:#?}", report.errors);
        assert_eq!(report.errors[0].source, "driver");
        eprintln!("{}", report::text(&report));
    }

    /// The same after a driver success: the handshake's failure is an
    /// informational finding, and the connected result stands.
    #[test]
    fn a_connected_driver_whose_handshake_of_its_own_fails_says_so() {
        let closing = ClosingListener::start();
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let mut given = request(&closing.server, Depth::SessionValidation);
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).coverage,
            Coverage::Passed
        );
        let said = handshake_findings(&report);
        assert_eq!(said.len(), 1, "{:#?}", report.findings);
        assert!(said[0].starts_with(HANDSHAKE_FAILED), "{said:?}");
        assert_eq!(report.exit_code(), 0);
        // The failed handshake is a finding only: it leaves no error record.
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
    }

    /// A handshake that is not answered within the time limit is said so in
    /// its own words, after a driver failure and a success alike.
    #[test]
    fn a_handshake_of_its_own_that_runs_out_of_time_says_so() {
        let (_listener, server) = silent_listener();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let mut refused = request(&server, Depth::ConnectionAttempt);
        refused.driver = Some(hook);
        let report = run(refused);
        assert_eq!(handshake_findings(&report), [HANDSHAKE_TIMED_OUT]);
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert!(
            report.errors.iter().all(|e| e.source == "driver"),
            "{:#?}",
            report.errors
        );
        let finding = report
            .findings
            .iter()
            .find(|f| f.text.render("en-US") == HANDSHAKE_TIMED_OUT)
            .unwrap();
        assert!(!finding.quotes_message);
        assert_eq!(finding.certainty, Certainty::Informational);

        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let mut connected = request(&server, Depth::SessionValidation);
        connected.driver = Some(hook);
        let report = run(connected);
        assert_eq!(handshake_findings(&report), [HANDSHAKE_TIMED_OUT]);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
    }

    /// When sqlcmd's own connection fails and diagnose's own login connects
    /// for evidence, the row shows the pre-login time as an ordinary row
    /// does, with no wrapper and no login time, and no finding compares the
    /// two connections; the JSON keeps every phase and no such finding.
    #[test]
    fn a_connected_evidence_login_reads_as_an_ordinary_row_without_a_comparison() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure("HYT00", 0, "Login timeout expired"));
        let mut given = server.request(Depth::ConnectionAttempt, sql_login());
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), Some("connected"));
        let text = report::text(&report);
        let row = text
            .lines()
            .find(|l| l.starts_with("  Connection attempt"))
            .unwrap();
        assert!(row.contains("pre-login"), "{row}");
        assert!(
            !row.contains("diagnose's own check") && !row.contains(", login"),
            "{row}"
        );
        assert!(
            attempt.subphases.iter().any(|s| s.stage == Stage::Login),
            "{attempt:#?}"
        );
        let json = report::json(&report).unwrap();
        for rendered in [&text, &json] {
            assert!(!rendered.contains("reached the same server"), "{rendered}");
            assert!(
                !rendered.contains("This difference does not establish"),
                "{rendered}"
            );
        }
        assert!(json.contains("\"phase\": \"login\""), "{json}");
        eprintln!("{text}");
    }

    /// When diagnose's own evidence login failed, its phases still read as an
    /// ordinary row's (no wrapper), and the Limitations say once that they
    /// come from diagnose's own connection; a run whose row has no detail of
    /// diagnose's own attempt has no such limitation.
    #[test]
    fn a_failed_evidence_login_reads_as_an_ordinary_row_with_the_attribution_once() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure("HYT00", 0, "Login timeout expired"));
        let mut given = server.request(Depth::ConnectionAttempt, sql_login());
        given.encrypt = Encrypt::Mandatory;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), Some("failed"));
        assert!(!attempt.subphases.is_empty(), "{attempt:#?}");
        let text = report::text(&report);
        let row = text
            .lines()
            .find(|l| l.starts_with("  Connection attempt"))
            .unwrap();
        assert!(
            row.contains("pre-login") && !row.contains("diagnose's own check"),
            "{row}"
        );
        let own: Vec<_> = report
            .limitations
            .iter()
            .filter(|l| l.id == Some("diagnose.limitation.diagnostic_client"))
            .collect();
        assert_eq!(own.len(), 1, "{:#?}", report.limitations);

        // A refused login without TLS shows nothing of diagnose's own
        // attempt: no such limitation.
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'sa'.",
        ));
        let plain_server = EntraServer::start();
        let mut given = plain_server.request(Depth::ConnectionAttempt, sql_login());
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(attempt.subphases.is_empty(), "{attempt:#?}");
        assert!(
            !has_limitation(&report, "diagnose.limitation.diagnostic_client"),
            "{:#?}",
            report.limitations
        );
    }

    /// The untrusted-chain run of a driver failure: diagnose's own login
    /// fails in TLS, and its row reads as an ordinary row's with the plain
    /// failure phrase, the Limitations saying once that the evidence is of
    /// diagnose's own connection. Needs the mock server's test certificate.
    #[test]
    fn an_untrusted_chain_after_a_driver_failure_reads_as_an_ordinary_row() {
        let Some(server) = EntraServer::start_encrypting() else {
            return;
        };
        let (hook, _) = fake_driver(driver_failure("HYT00", 0, "Login timeout expired"));
        let mut given = server.request(Depth::ConnectionAttempt, sql_login());
        given.encrypt = Encrypt::Mandatory;
        given.trust_server_certificate = false;
        given.driver = Some(hook);
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), Some("failed"));
        assert_eq!(attempt.field("failedPhase"), Some("tls"), "{attempt:#?}");
        let text = report::text(&report);
        let row = text
            .lines()
            .find(|l| l.starts_with("  Connection attempt"))
            .unwrap();
        // The library's text for the failed handshake is in the TLS phase's
        // details, which the debug output of the check shows: a platform
        // whose wording is not classified shows it here.
        // The mock server's test certificate is self-signed and issued for
        // 3650 days (`scripts/generate_mock_tds_server_certs.sh`). The other
        // platforms turn it down as an untrusted chain; macOS reports one
        // status only, and for this certificate it is the validity period,
        // which macOS limits to 825 days (398 for a certificate from a root
        // that ships with macOS). The macOS expectation holds only while the
        // script issues the certificate for more than 825 days.
        let phrase = if cfg!(target_os = "macos") {
            "; TLS failure: certificate valid for longer than allowed"
        } else {
            "; TLS failure: "
        };
        assert!(
            row.contains("TLS ") && row.contains("FAILED") && row.contains(phrase),
            "{row}\n{attempt:#?}"
        );
        assert!(!row.contains("diagnose's own check"), "{row}");
        let own = report
            .limitations
            .iter()
            .filter(|l| l.id == Some("diagnose.limitation.diagnostic_client"))
            .count();
        assert_eq!(own, 1, "{:#?}", report.limitations);
        // The evidence login's own errors are not recorded: the JSON lists
        // exactly the errors the text prints, the driver's, with no
        // superseded record, while the finding keeps the status.
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let listed = value["errors"].as_array().unwrap();
        let printed: Vec<&ErrorRecord> = report
            .errors
            .iter()
            .filter(|e| !e.superseded && (e.source != "driver" || e.printed.is_some()))
            .collect();
        assert!(!printed.is_empty(), "{:#?}", report.errors);
        assert_eq!(listed.len(), printed.len(), "{json}");
        for (record, error) in listed.iter().zip(&printed) {
            assert_eq!(record["source"], "driver", "{json}");
            assert!(record.get("superseded").is_none(), "{json}");
            assert_eq!(
                record["message"],
                error.message.render("en-US").as_str(),
                "{json}"
            );
            assert!(text.contains(&*error.message.render("en-US")), "{text}");
        }
        assert!(!json.contains("\"fromMessageText\""), "{json}");
        let finding = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .find(|f| f.starts_with("The TLS handshake failed"))
            .unwrap_or_else(|| panic!("{:#?}", report.findings));
        if cfg!(windows) {
            assert!(finding.contains("(SEC_E_UNTRUSTED_ROOT)"), "{finding}");
        }
        assert!(plain::leaks(&json).is_empty(), "{json}");
        eprintln!("{text}\n{json}");
    }

    /// A failed handshake of diagnose's own is not reported twice, nor when
    /// the diagnostic client's login already reported TLS for the check.
    #[test]
    fn a_failed_handshake_is_not_reported_twice() {
        // After a failure that is not a refused login, diagnose logs in
        // itself for evidence; that attempt shows the TLS, and no handshake
        // of its own is made.
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure("HYT00", 0, "Login timeout expired"));
        let mut given = server.request(Depth::ConnectionAttempt, sql_login());
        given.driver = Some(hook);
        let report = run(given);
        assert_eq!(
            checked(&report, CheckId::ConnectionAttempt).field("diagnosticClient"),
            Some("connected"),
            "{report:#?}"
        );
        assert!(handshake_findings(&report).is_empty(), "{report:#?}");

        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::ConnectionAttempt));
        diagnosis.finding(
            Certainty::Confirmed,
            CheckId::ConnectionAttempt,
            LocalizedText::new_with_args(
                "diagnose.finding.tls_handshake_failed",
                "The TLS handshake failed: reset",
                vec![LocalizedArg::text("error", "reset".to_string())],
            ),
        );
        diagnosis.own_handshake_failed(Some(LocalizedText::literal("reset")));
        diagnosis.own_handshake_failed(None);
        assert_eq!(diagnosis.findings.len(), 1, "{:#?}", diagnosis.findings);
    }

    /// Without a driver, a client certificate stops the diagnostic client
    /// before pre-login too, and the login is not evaluated.
    #[test]
    fn a_client_certificate_without_a_driver_is_not_evaluated() {
        let server = EntraServer::start();
        let mut given = from_data_source(server.request(Depth::SessionValidation, sql_login()));
        given.client_certificate_set = true;
        let report = run(given);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert!(
            matches!(attempt.skip, Some(Skip::NotSupported(_))),
            "{attempt:#?}"
        );
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
        assert!(has_limitation(
            &report,
            "diagnose.limitation.client_certificate"
        ));
        assert!(connections(&server).is_empty(), "nothing was sent");
    }

    /// The limitations are stated once the checks they concern are asked for:
    /// a login method at the connection attempt, a client certificate there
    /// too, or at the network checks when strict encryption makes opening
    /// the transport a handshake.
    #[test]
    fn the_limitations_follow_the_depth() {
        const AUTH: &str = "diagnose.limitation.authentication_not_evaluated";
        const CERT: &str = "diagnose.limitation.client_certificate";
        const STRICT: &str = "diagnose.limitation.client_certificate_strict_transport";
        let found = |depth, encrypt, other: bool, cert: bool| {
            let mut given = from_data_source(request("tcp:db01,1433", depth));
            given.encrypt = encrypt;
            given.client_certificate_set = cert;
            if other {
                given.authentication = other_login();
            }
            let mut diagnosis = Diagnosis::new(given);
            diagnosis.unmodeled_login_limitations();
            [AUTH, CERT, STRICT]
                .into_iter()
                .filter(|id| diagnosis.limitations.iter().any(|l| l.id == Some(*id)))
                .collect::<Vec<_>>()
        };
        use Depth::*;
        use Encrypt::*;
        for depth in [ConnectionInput, EndpointResolution, NetworkReachability] {
            assert_eq!(found(depth, Mandatory, true, true), Vec::<&str>::new());
        }
        assert_eq!(
            found(NetworkReachability, Strict, true, true),
            [CERT, STRICT]
        );
        assert_eq!(found(ConnectionAttempt, Mandatory, true, false), [AUTH]);
        assert_eq!(found(ConnectionAttempt, Mandatory, false, true), [CERT]);
        assert_eq!(
            found(SessionValidation, Strict, true, true),
            [AUTH, CERT, STRICT]
        );
        assert_eq!(
            found(SessionValidation, Mandatory, false, false),
            Vec::<&str>::new()
        );
    }

    /// A login method that does not come from a data source is still named,
    /// without the data source in its limitation.
    #[test]
    fn a_login_method_without_a_data_source_is_still_named() {
        let mut given = request("tcp:db01,1433", Depth::ConnectionAttempt);
        given.authentication = other_login();
        let mut diagnosis = Diagnosis::new(given);
        diagnosis.unmodeled_login_limitations();
        assert_eq!(
            diagnosis.limitations[0].render("en-US"),
            "The login method is ActiveDirectoryMsi. diagnose does not test it itself: sqlcmd's own connection attempt shows whether it works."
        );
    }

    /// A report of an integrated login over a driver connection that
    /// succeeded on `server` over `transport` (the driver's `Net_transport`).
    fn local_integrated_report(server: &str, transport: &str) -> Report {
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row(transport),
            ..driver::DriverOutcome::default()
        });
        let mut given = request(server, Depth::SessionValidation);
        given.authentication = Authentication::Integrated;
        given.driver = Some(hook);
        run_with(given, |diagnosis| diagnosis.windows = true)
    }

    const KERBEROS_ONLY: [&str; 6] = [
        "diagnose.limitation.spn_is_diagnostic_clients",
        "diagnose.limitation.spn_is_server_spn",
        "diagnose.limitation.kerberos_spn_not_proof",
        "diagnose.limitation.kerberos_cache_unverified",
        "diagnose.limitation.kerberos_cache_not_checked",
        "diagnose.limitation.clock_offset_not_kdc_time",
    ];

    /// An integrated login whose endpoint is this computer over shared
    /// memory, or the loopback over TCP, involves no SPN, ticket cache or KDC:
    /// none is shown, nor the limitations about them, nor one about the
    /// clock (a skew matters only to Kerberos). The clock comparison and its
    /// evidence and session validation stay.
    #[test]
    fn a_local_integrated_login_shows_no_kerberos_evidence() {
        for (server, transport) in [
            ("localhost", "Shared memory"),
            (".", "Shared memory"),
            ("tcp:localhost,1433", "TCP"),
            ("tcp:127.0.0.1,1433", "TCP"),
            ("tcp:[::1],1433", "TCP"),
        ] {
            let report = local_integrated_report(server, transport);
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            for key in ["spn", "spnSource", "kerberosTicketCache"] {
                assert_eq!(attempt.field(key), None, "{server}: {attempt:#?}");
            }
            for id in KERBEROS_ONLY {
                assert!(!has_limitation(&report, id), "{server}: {id}");
            }
            assert!(
                !has_limitation(&report, "diagnose.limitation.clock_offset_not_kdc_time"),
                "{server}: {:#?}",
                report.limitations
            );
            let session = checked(&report, CheckId::SessionValidation);
            assert_eq!(session.coverage, Coverage::Passed, "{server}: {session:#?}");
            assert!(session.field("clockOffsetMs").is_some(), "{session:#?}");
            for rendered in [report::text(&report), report::json(&report).unwrap()] {
                for absent in [
                    "SPN",
                    "spn",
                    "ticket cache",
                    "KDC",
                    "Kerberos encryption",
                    "keeps its time",
                ] {
                    assert!(!rendered.contains(absent), "{server}: {absent}: {rendered}");
                }
            }
        }
    }

    /// A failed driver attempt to this computer shows no Kerberos evidence,
    /// and neither does one that succeeded: the removed "package not reported"
    /// limitation is stated for neither.
    #[test]
    fn a_failed_local_driver_attempt_has_no_kerberos_evidence() {
        // A port nothing listens on: no login of the diagnostic client follows.
        for server in ["tcp:127.0.0.1,1", "tcp:localhost,1"] {
            let (hook, _) = fake_driver(driver_failure("HY000", 0, "Cannot generate SSPI context"));
            let mut given = request(server, Depth::ConnectionAttempt);
            given.authentication = Authentication::Integrated;
            given.driver = Some(hook);
            let report = run_with(given, |diagnosis| diagnosis.windows = true);
            assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
            for id in KERBEROS_ONLY
                .into_iter()
                .chain(["diagnose.limitation.driver_package_not_reported"])
            {
                assert!(!has_limitation(&report, id), "{server}: {id}");
            }
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.field("spn"), None, "{server}: {attempt:#?}");
            let report = local_integrated_report(server, "TCP");
            assert!(!has_limitation(
                &report,
                "diagnose.limitation.driver_package_not_reported"
            ));
        }
    }

    /// A remote endpoint keeps the Kerberos evidence and limitations, as does
    /// a SQL login's report its own (none of them).
    #[test]
    fn a_remote_integrated_login_keeps_its_kerberos_evidence() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let mut given = server.request(Depth::SessionValidation, Authentication::Integrated);
        given.driver = Some(hook);
        let report = run_with(given, |diagnosis| {
            diagnosis.endpoint_classifier = remote_unless_redirected;
            diagnosis.ticket_cache = Some(|| ("found", "KRB5CCNAME".to_string()));
        });
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("spnSource"), Some("derived"), "{attempt:#?}");
        assert!(attempt.field("spn").is_some());
        assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
        for id in [
            "diagnose.limitation.spn_is_diagnostic_clients",
            "diagnose.limitation.kerberos_spn_not_proof",
            "diagnose.limitation.clock_offset_not_kdc_time",
        ] {
            assert!(
                has_limitation(&report, id),
                "{id}: {:#?}",
                report.limitations
            );
        }
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            row: driver_row("Shared memory"),
            ..driver::DriverOutcome::default()
        });
        let mut sql = request("localhost", Depth::SessionValidation);
        sql.driver = Some(hook);
        let report = run_with(sql, |diagnosis| diagnosis.windows = true);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("spn"), None);
        for id in KERBEROS_ONLY {
            assert!(!has_limitation(&report, id), "{id}");
        }
    }

    /// Which endpoints are local, from the transport the driver reported or,
    /// when it reported none, the one the client goes to first. This
    /// computer's own name is local over shared memory only.
    #[test]
    fn only_shared_memory_and_the_loopback_are_local_endpoints() {
        let own = mssql_tds::connection::this_computer_name().unwrap_or_else(|| "myhost".into());
        for (server, windows, reported, local) in [
            ("localhost", true, Some("sharedMemory"), true),
            ("localhost", true, None, true),
            (own.as_str(), true, None, true),
            (own.as_str(), true, Some("sharedMemory"), true),
            (own.as_str(), true, Some("tcp"), false),
            (own.as_str(), false, None, false),
            ("tcp:localhost,1433", true, None, true),
            // Off Windows a loopback login still uses Kerberos (GSSAPI forms
            // an SPN for it): only Windows' fallback to NTLM is a local login.
            ("tcp:localhost,1433", false, Some("tcp"), false),
            ("tcp:127.0.0.1,1433", false, None, false),
            ("localhost,1433", false, None, false),
            ("localhost,1433", true, None, true),
            ("tcp:127.0.0.2,1433", true, Some("tcp"), true),
            ("tcp:(local),1433", true, Some("tcp"), true),
            ("tcp:db01,1433", true, Some("tcp"), false),
            ("db01", true, None, false),
            (r"np:\\.\pipe\sql\query", true, Some("namedPipe"), false),
            (r"np:\\.\pipe\sql\query", true, None, false),
            ("(localdb)\\MSSQLLocalDB", true, None, false),
        ] {
            let mut diagnosis = Diagnosis::new(request(server, Depth::SessionValidation));
            diagnosis.windows = windows;
            input(&mut diagnosis).unwrap();
            assert_eq!(
                classify_endpoint(diagnosis.windows, diagnosis.target.as_ref(), reported, &[]),
                local,
                "{server} windows={windows} reported={reported:?}"
            );
        }
    }

    /// The host of the latest redirect that named a host and a port is the
    /// last of `redirect_hops`; a redirect without a port is none.
    #[test]
    fn the_last_redirect_host_is_the_last_hop_named() {
        let stages = Stages::new()
            .add(
                Stage::Login,
                Some(true),
                0,
                2,
                &[(cs::REDIRECTED, "true"), (cs::HOST, "a"), (cs::PORT, "1")],
            )
            .add(
                Stage::Login,
                Some(true),
                2,
                4,
                &[(cs::REDIRECTED, "true"), (cs::HOST, "b"), (cs::PORT, "2")],
            )
            .add(
                Stage::Login,
                Some(true),
                4,
                6,
                &[(cs::REDIRECTED, "true"), (cs::HOST, "no-port")],
            );
        let all: Vec<&Step> = stages.list.iter().collect();
        assert_eq!(redirect_hops(&all), ["a:1", "b:2"]);
        assert_eq!(last_redirect_host(stages.list.iter()), Some("b"));
        assert_eq!(last_redirect_host(std::iter::empty()), None);
    }

    /// After a routing redirect the login is of the endpoint the redirect
    /// named, not of the target the run started from: a loopback target
    /// redirected to a remote host keeps the Kerberos evidence, and a remote
    /// one redirected to the loopback (on Windows) does not.
    #[test]
    fn a_redirect_decides_the_endpoint_the_login_is_of() {
        let redirected = |to: &str| {
            Stages::new()
                .add(
                    Stage::Tcp,
                    Some(true),
                    0,
                    1,
                    &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
                )
                .add(
                    Stage::Login,
                    Some(true),
                    1,
                    3,
                    &[(cs::REDIRECTED, "true"), (cs::HOST, to), (cs::PORT, "1433")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    3,
                    4,
                    &[(cs::ADDRESS, "10.0.0.5"), (cs::PORT, "1433")],
                )
        };
        for (server, to, windows, local) in [
            ("tcp:localhost,1433", "db02.contoso.com", true, false),
            ("tcp:localhost,1433", "127.0.0.1", true, true),
            ("tcp:db01,1433", "localhost", true, true),
            ("tcp:db01,1433", "localhost", false, false),
        ] {
            let stages = redirected(to);
            let all: Vec<&Step> = stages.list.iter().collect();
            let mut diagnosis = Diagnosis::new(request(server, Depth::ConnectionAttempt));
            diagnosis.windows = windows;
            input(&mut diagnosis).unwrap();
            assert_eq!(
                classify_endpoint(
                    diagnosis.windows,
                    diagnosis.target.as_ref(),
                    Some("tcp"),
                    &all
                ),
                local,
                "{server} -> {to} windows={windows}"
            );
            // The test classifier is the real one once a redirect names the
            // endpoint, and a remote one before.
            assert_eq!(
                remote_unless_redirected(
                    diagnosis.windows,
                    diagnosis.target.as_ref(),
                    Some("tcp"),
                    &all
                ),
                local
            );
            assert!(!remote_unless_redirected(
                diagnosis.windows,
                diagnosis.target.as_ref(),
                Some("tcp"),
                &[]
            ));
        }

        // The Kerberos evidence of the redirected login is kept.
        let stages = redirected("db02.contoso.com");
        let all: Vec<&Step> = stages.list.iter().collect();
        let mut given = request("tcp:localhost,1433", Depth::ConnectionAttempt);
        given.authentication = Authentication::Integrated;
        let (hook, _) = fake_driver(driver_failure("HY000", 0, "Cannot generate SSPI context"));
        let mut diagnosis = Diagnosis::new(given);
        diagnosis.windows = true;
        diagnosis.ticket_cache = Some(|| ("found", "KRB5CCNAME".to_string()));
        let target = input(&mut diagnosis).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(diagnosis.driver_attempt(hook, &target, None, &all));
        let report = diagnosis.finish(0, 0);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
        assert!(has_limitation(
            &report,
            "diagnose.limitation.kerberos_spn_not_proof"
        ));
    }

    /// A refused-by-transport driver connection is followed by a login of the
    /// diagnostic client, which a routing redirect can send to another
    /// endpoint than the one the driver's check was first classified for. The
    /// Kerberos evidence follows the final endpoint, both ways: a gateway
    /// redirecting to the loopback (Windows) leaves none, though the driver's
    /// check had it before the redirect was known; a loopback target
    /// redirected to another host gets it.
    #[test]
    fn the_kerberos_evidence_follows_the_endpoint_an_evidence_redirect_ends_on() {
        kerberos_evidence_after_an_evidence_redirect(None);
    }

    /// The same with an explicit `ServerSPN`, which the driver is given too:
    /// where Kerberos applies at the end it is shown with its source
    /// (`serverSpn`) and its limitation, also when the enrichment before the
    /// redirect had skipped a local endpoint.
    #[test]
    fn a_given_server_spn_follows_the_endpoint_an_evidence_redirect_ends_on() {
        kerberos_evidence_after_an_evidence_redirect(Some("MSSQLSvc/alias.contoso.com:1433"));
    }

    fn kerberos_evidence_after_an_evidence_redirect(server_spn: Option<&'static str>) {
        const REMOTE_KERBEROS: [&str; 2] = [
            "diagnose.limitation.spn_is_diagnostic_clients",
            "diagnose.limitation.kerberos_spn_not_proof",
        ];
        let failing = || {
            fake_driver(driver_failure(
                "08S01",
                0,
                "TCP Provider: An existing connection was forcibly closed by the remote host.",
            ))
            .0
        };
        let prepare = |diagnosis: &mut Diagnosis| {
            diagnosis.windows = true;
            diagnosis.security_context_provider = Some(std::sync::Arc::new(MockCredentials));
            diagnosis.ticket_cache = Some(|| ("found", "KRB5CCNAME".to_string()));
        };

        // Remote gateway, loopback backend: nothing of Kerberos is shown.
        let backend = EntraServer::start();
        let gateway = EntraServer::start_redirecting_to(Some(backend.port));
        let mut given = gateway.request(Depth::ConnectionAttempt, Authentication::Integrated);
        given.driver = Some(failing());
        given.server_spn = server_spn.map(str::to_string);
        let report = run_with(given, |diagnosis| {
            prepare(diagnosis);
            diagnosis.security_context_provider = Some(std::sync::Arc::new(NtlmFallback));
            diagnosis.endpoint_classifier = remote_unless_redirected;
        });
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{report:#?}");
        assert_eq!(
            attempt.field("diagnosticClient"),
            Some("connected"),
            "{report:#?}"
        );
        for key in ["spn", "spnSource", "kerberosTicketCache"] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
        for id in REMOTE_KERBEROS.into_iter().chain(KERBEROS_ONLY) {
            assert!(
                !has_limitation(&report, id),
                "{id}: {:#?}",
                report.limitations
            );
        }

        // Loopback target, remote backend (named so it is not the loopback,
        // though it reaches it): the evidence is shown.
        let backend = EntraServer::start();
        let gateway = EntraServer::start_redirecting_to_host("localhost.", backend.port);
        let mut given = gateway.request(Depth::ConnectionAttempt, Authentication::Integrated);
        given.driver = Some(failing());
        given.server_spn = server_spn.map(str::to_string);
        let report = run_with(given, prepare);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{attempt:#?}");
        assert_eq!(attempt.field("diagnosticClient"), Some("connected"));
        match server_spn {
            None => {
                assert_eq!(attempt.field("spnSource"), Some("diagnosticClient"));
                assert!(attempt.field("spn").is_some(), "{attempt:#?}");
            }
            Some(given) => {
                assert_eq!(
                    attempt.field("spnSource"),
                    Some("serverSpn"),
                    "{attempt:#?}"
                );
                assert_eq!(attempt.field("spn"), Some(given), "{attempt:#?}");
                assert!(
                    has_limitation(&report, "diagnose.limitation.spn_is_server_spn"),
                    "{:#?}",
                    report.limitations
                );
            }
        }
        assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
        for id in REMOTE_KERBEROS {
            if server_spn.is_some() && id == "diagnose.limitation.spn_is_diagnostic_clients" {
                continue;
            }
            assert!(
                has_limitation(&report, id),
                "{id}: {:#?}",
                report.limitations
            );
        }
    }

    /// A Windows login to this computer asks for its SPN first and retries
    /// without it only after a failure: the Kerberos evidence of a login to
    /// the loopback follows what that login's own security context shows. One
    /// that negotiated Kerberos with the SPN keeps the SPN, the ticket cache
    /// and the limitations; one that ended on NTLM, or retried without the SPN
    /// (the observed case), shows none.
    #[test]
    fn a_loopback_login_shows_kerberos_evidence_only_when_it_used_the_spn() {
        let login_ended = |details: &[(&'static str, &str)], ended: Ended| {
            let mut given = request("tcp:localhost,1433", Depth::ConnectionAttempt);
            given.authentication = Authentication::Integrated;
            let stages = Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "localhost"), (cs::ADDRESSES, "127.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "127.0.0.1"), (cs::PORT, "1433")],
                )
                .add(Stage::Prelogin, Some(true), 2, 3, &[])
                .add(Stage::Login, Some(true), 3, 4, details);
            observed_with(given, stages, ended, |diagnosis| {
                diagnosis.ticket_cache = Some(|| ("found", "KRB5CCNAME".to_string()));
            })
        };
        let login = |details: &[(&'static str, &str)]| login_ended(details, Ended::Connected);
        let spn = (cs::SPN, "MSSQLSvc/localhost:1433");
        let kerberos = [
            spn,
            (cs::PACKAGE, "Negotiate"),
            (cs::NEGOTIATED_PACKAGE, "Kerberos"),
            (cs::NEGOTIATION_COMPLETE, "true"),
        ];
        let report = login(&kerberos);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("spn"), Some("MSSQLSvc/localhost:1433"));
        assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
        assert!(has_limitation(
            &report,
            "diagnose.limitation.kerberos_spn_not_proof"
        ));

        for suppressed in [
            vec![
                spn,
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "NTLM"),
                (cs::NEGOTIATION_COMPLETE, "true"),
            ],
            vec![
                spn,
                (cs::PACKAGE, "Negotiate"),
                (cs::NEGOTIATED_PACKAGE, "NTLM"),
                (cs::NEGOTIATION_COMPLETE, "true"),
                (cs::SPN_RETRY, "true"),
            ],
        ] {
            let report = login(&suppressed);
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            for key in ["spn", "spnSource", "kerberosTicketCache"] {
                assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
            }
            assert!(!has_limitation(
                &report,
                "diagnose.limitation.kerberos_spn_not_proof"
            ));
        }

        // A security context that cannot be made records only the package
        // asked for, no SPN: nothing shows the login used one.
        let report = login_ended(
            &[(cs::PACKAGE, "Negotiate")],
            Ended::Failed(Error::Security(
                mssql_tds::security::SecurityError::AcquireCredentialsFailed {
                    code: 0x8009_030E,
                    message: "No credentials are available in the security package".to_string(),
                },
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        for key in ["spn", "spnSource", "kerberosTicketCache"] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
        assert!(!has_limitation(
            &report,
            "diagnose.limitation.kerberos_spn_not_proof"
        ));

        // The same evidence after sqlcmd's own connection: the evidence login
        // that negotiated Kerberos with the SPN shows it, whatever the
        // endpoint.
        let mut diagnosis = Diagnosis::new(request("tcp:localhost,1433", Depth::ConnectionAttempt));
        diagnosis.windows = true;
        input(&mut diagnosis).unwrap();
        diagnosis.spn = Some("MSSQLSvc/localhost:1433".to_string());
        diagnosis.login_security = Some(kerberos::LoginSecurity {
            package: "Negotiate".to_string(),
            negotiated: Some(("Kerberos".to_string(), true)),
            retried_without_spn: false,
        });
        assert!(diagnosis.login_used_spn());
        // Only the package recorded: no SPN, so nothing to show.
        diagnosis.spn = None;
        assert!(!diagnosis.login_used_spn());
        diagnosis.spn = Some("MSSQLSvc/localhost:1433".to_string());
        diagnosis
            .login_security
            .as_mut()
            .unwrap()
            .retried_without_spn = true;
        assert!(!diagnosis.login_used_spn());
        diagnosis.login_security = None;
        assert!(!diagnosis.login_used_spn());
    }

    /// A `ServerSPN` the data source gives is only for a login that uses an
    /// SPN: with SQL authentication, or Microsoft Entra, after a driver
    /// failure the evidence login's report stays as it was, with no `spn`.
    #[test]
    fn a_given_server_spn_is_not_shown_for_a_login_without_an_spn() {
        for authentication in [sql_login(), entra_password()] {
            let name = authentication.name().to_string();
            let server = EntraServer::start();
            let (hook, _) = fake_driver(driver_failure(
                "08S01",
                0,
                "TCP Provider: An existing connection was forcibly closed by the remote host.",
            ));
            let mut given = server.request(Depth::ConnectionAttempt, authentication);
            given.driver = Some(hook);
            given.server_spn = Some("MSSQLSvc/alias.contoso.com:1433".to_string());
            let report = run_with(given, |diagnosis| {
                diagnosis.windows = true;
                diagnosis.endpoint_classifier = remote_unless_redirected;
            });
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert!(attempt.field("diagnosticClient").is_some(), "{name}");
            for key in ["spn", "spnSource"] {
                assert_eq!(attempt.field(key), None, "{name} {key}: {attempt:#?}");
            }
            assert!(
                !has_limitation(&report, "diagnose.limitation.spn_is_server_spn"),
                "{name}: {:#?}",
                report.limitations
            );
        }
    }

    /// The settings are reported with where they came from, a file path only
    /// with local detail, and the two the diagnostic client does not model
    /// state that limitation.
    #[test]
    fn the_data_source_settings_are_reported_with_their_sources() {
        let given = |local_detail: bool| {
            let mut given = request("127.0.0.1", Depth::EndpointResolution);
            given.local_detail = local_detail;
            given.server_spn = Some("MSSQLSvc/db01.contoso.com:1433".to_string());
            given.attach_db_file = Some("/data/sales.mdf".to_string());
            given.server_certificate = Some("/etc/ssl/server.pem".to_string());
            given.failover_partner = Some("dbmirror".to_string());
            given.ip_address_preference = IpAddressPreference::IPv6First;
            given.transparent_network_ip_resolution = Some(false);
            let dsn = || Some(SettingOrigin::dsn("Prod"));
            given.sources.server_spn = dsn();
            given.sources.attach_db_file = dsn();
            given.sources.server_certificate = dsn();
            given.sources.failover_partner = dsn();
            given.sources.ip_address_preference = dsn();
            given.sources.transparent_network_ip_resolution = dsn();
            given.dsn = Some(Dsn {
                name: "Prod".to_string(),
                status: DsnStatus::NoServer,
            });
            run(given)
        };
        let report = given(false);
        let text = report::text(&report);
        for expected in [
            "; SPN MSSQLSvc/db01.contoso.com:1433",
            "; database file file-1",
            "; server certificate file file-2",
            "; failover partner dbmirror",
            "; IP address preference IPv6First",
            "; transparent network IP resolution disabled",
            "SPN from DSN Prod",
            "failover partner from DSN Prod",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        for path in ["/data/sales.mdf", "/etc/ssl/server.pem"] {
            assert!(!text.contains(path), "{path}: {text}");
        }
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let target = &value["target"];
        assert_eq!(target["serverSpn"], "MSSQLSvc/db01.contoso.com:1433");
        assert_eq!(target["attachDbFile"], "file-1");
        assert_eq!(target["serverCertificate"], "file-2");
        assert_eq!(target["failoverPartner"], "dbmirror");
        assert_eq!(target["ipAddressPreference"], "IPv6First");
        assert_eq!(target["transparentNetworkIpResolution"], "disabled");
        let limitations: Vec<String> = report
            .limitations
            .iter()
            .map(|l| l.render("en-US"))
            .collect();
        assert!(
            limitations.iter().any(|l| l.contains("Failover_Partner")),
            "{limitations:#?}"
        );
        // The driver's default is TNIR on, so a disabled setting makes the two
        // clients alike: only an enabled one is a difference to state.
        assert!(
            limitations
                .iter()
                .all(|l| !l.contains("TransparentNetworkIPResolution")),
            "{limitations:#?}"
        );
        let mut enabled = request("127.0.0.1", Depth::EndpointResolution);
        enabled.transparent_network_ip_resolution = Some(true);
        assert!(
            run(enabled)
                .limitations
                .iter()
                .any(|l| l.render("en-US").contains("TransparentNetworkIPResolution")),
        );

        let revealed = report::text(&given(true));
        assert!(revealed.contains("/data/sales.mdf"), "{revealed}");
        assert!(revealed.contains("/etc/ssl/server.pem"), "{revealed}");
    }

    /// -A is a dedicated administrator connection: sqlcmd puts `admin:`
    /// before the server, so it is checked on port 1434 as `admin:` is. A
    /// data source (-D) names the server itself, which sqlcmd leaves as it is.
    #[test]
    fn the_dedicated_admin_option_connects_as_admin() {
        let mut dac = request("127.0.0.1", Depth::NetworkReachability);
        dac.dedicated_admin = true;
        let report = run(dac);
        assert_eq!(
            checked(&report, CheckId::ConnectionInput).field("protocol"),
            Some("admin")
        );
        assert_eq!(report.target.as_ref().unwrap().protocol, Protocol::Admin);
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(tcp.field("port"), Some("1434"), "{report:#?}");
        assert!(tcp.attempts.iter().all(|a| a.port == 1434));
        // The report names the server as it was given.
        assert_eq!(report.request.server, "127.0.0.1");

        let mut from_dsn = request("127.0.0.1", Depth::ConnectionInput);
        from_dsn.dedicated_admin = true;
        from_dsn.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        let mut diagnosis = Diagnosis::new(from_dsn);
        let target = input(&mut diagnosis).unwrap();
        assert_ne!(target.protocol, Protocol::Admin);
        assert_eq!(diagnosis.client_server, "127.0.0.1");
        let report = diagnosis.finish(0, 0);
        assert!(!report::text(&report).contains("; dedicated administrator connection"));
        let value: serde_json::Value =
            serde_json::from_str(&report::json(&report).unwrap()).unwrap();
        assert!(value["target"].get("dedicatedAdminConnection").is_none());
    }

    /// -M connects over TCP only: a server without a prefix is checked over
    /// TCP, as the client connects to it, on every platform; a prefix is kept.
    #[test]
    fn multi_subnet_failover_connects_over_tcp_only() {
        for windows in [true, false] {
            let mut msf = request("db01", Depth::ConnectionInput);
            msf.multi_subnet_failover = true;
            let mut diagnosis = Diagnosis::new(msf);
            diagnosis.windows = windows;
            let target = input(&mut diagnosis).unwrap();
            assert_eq!(target.protocol, Protocol::Tcp);
            assert_eq!(diagnosis.client_server, "tcp:db01");
            assert_eq!(diagnosis.checks[0].field("protocol"), Some("tcp"));
        }
        let mut msf = request("tcp:db01,1433", Depth::ConnectionInput);
        msf.multi_subnet_failover = true;
        let mut diagnosis = Diagnosis::new(msf);
        input(&mut diagnosis).unwrap();
        assert_eq!(diagnosis.client_server, "tcp:db01,1433");
        // Without -M the protocol order is the client's.
        let mut diagnosis = Diagnosis::new(request(" db01 ", Depth::ConnectionInput));
        diagnosis.windows = true;
        input(&mut diagnosis).unwrap();
        assert_eq!(diagnosis.client_server, "db01");
        assert_eq!(diagnosis.checks[0].field("protocol"), Some("auto"));
    }

    /// The diagnostic client does not connect to every address at once as
    /// -M does: once it connects, a limitation says so, worded for its
    /// evidence only when sqlcmd's own driver made the attempt with -M.
    #[test]
    fn multi_subnet_failover_is_a_limitation_of_the_diagnostic_client() {
        let msf = |depth: Depth| {
            let mut msf = request("tcp:127.0.0.1,1", depth);
            msf.multi_subnet_failover = true;
            msf
        };
        let has = |report: &Report, id: &str| report.limitations.iter().any(|l| l.id == Some(id));
        let plain = "diagnose.limitation.multi_subnet_failover";
        let evidence = "diagnose.limitation.multi_subnet_failover_evidence";

        let report = run(msf(Depth::EndpointResolution));
        assert!(!has(&report, plain) && !has(&report, evidence));
        let report = run(msf(Depth::NetworkReachability));
        assert!(has(&report, plain), "{:#?}", report.limitations);
        let report = run(request("tcp:127.0.0.1,1", Depth::NetworkReachability));
        assert!(!has(&report, plain));

        let mut with_driver = msf(Depth::ConnectionAttempt);
        let (hook, _) = fake_driver(driver_failure(
            "08001",
            0,
            "TCP Provider: No connection could be made because the target machine actively \
             refused it.",
        ));
        with_driver.driver = Some(hook);
        let report = run(with_driver);
        assert!(has(&report, evidence), "{:#?}", report.limitations);
        assert!(!has(&report, plain));
    }

    /// The connection options are reported with the other settings: in the
    /// text's depth line, in JSON's `target` (left out at their defaults),
    /// and where each came from.
    #[test]
    fn the_connection_options_are_reported_with_their_sources() {
        let mut given = request("tcp:db01,1433", Depth::ConnectionInput);
        given.application_intent = ApplicationIntent::ReadOnly;
        given.multi_subnet_failover = true;
        given.packet_size = Some(8192);
        given.workstation_name = Some("WS01".to_string());
        given.sources = SettingSources {
            application_intent: Some(SettingOrigin::command_line("-K")),
            multi_subnet_failover: Some(SettingOrigin::command_line("-M")),
            packet_size: Some(SettingOrigin::environment("SQLCMDPACKETSIZE")),
            workstation_name: Some(SettingOrigin::environment("SQLCMDWORKSTATION")),
            ..SettingSources::default()
        };
        let report = run(given);
        let text = report::text(&report);
        assert!(
            text.contains(
                "; read-only application intent; MultiSubnetFailover; packet size 8192 bytes; \
                 workstation WS01\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "application intent from -K, MultiSubnetFailover from -M, packet size from \
                 SQLCMDPACKETSIZE, workstation name from SQLCMDWORKSTATION\n"
            ),
            "{text}"
        );
        let json = |report: &Report| -> serde_json::Value {
            serde_json::from_str(&report::json(report).unwrap()).unwrap()
        };
        let value = json(&report);
        assert_eq!(value["target"]["applicationIntent"], "readOnly");
        assert_eq!(value["target"]["multiSubnetFailover"], true);
        assert_eq!(value["target"]["packetSize"], 8192);
        assert_eq!(value["target"]["workstationName"], "WS01");
        assert!(value["target"].get("dedicatedAdminConnection").is_none());
        assert_eq!(
            value["checks"][0]["sources"]["packetSize"],
            serde_json::json!({ "source": "environment", "name": "SQLCMDPACKETSIZE" })
        );

        let mut dac = request("db01", Depth::ConnectionInput);
        dac.dedicated_admin = true;
        let report = run(dac);
        assert!(
            report::text(&report).contains("; dedicated administrator connection\n"),
            "{}",
            report::text(&report)
        );
        let value = json(&report);
        assert_eq!(value["target"]["dedicatedAdminConnection"], true);
        assert_eq!(value["target"]["server"], "db01");

        let value = json(&run(request("tcp:db01,1433", Depth::ConnectionInput)));
        for key in [
            "applicationIntent",
            "multiSubnetFailover",
            "packetSize",
            "dedicatedAdminConnection",
            "workstationName",
        ] {
            assert!(value["target"].get(key).is_none(), "{key}: {value}");
        }
    }

    /// MultiSubnetFailover connects only over TCP: the client, as the ODBC
    /// driver, refuses it with named pipes, shared memory or the dedicated
    /// administrator connection, so connection input fails before any
    /// network call, and nothing after it runs, sqlcmd's own driver
    /// connection included.
    #[test]
    fn multi_subnet_failover_without_tcp_fails_connection_input() {
        let (hook, calls) = fake_driver(driver::DriverOutcome::default());
        let refused = |server: &str, dedicated_admin: bool, transport: &str| {
            let mut msf = request(server, Depth::SessionValidation);
            msf.multi_subnet_failover = true;
            msf.dedicated_admin = dedicated_admin;
            msf.driver = Some(hook.clone());
            let report = run_on(msf, true);
            let input = checked(&report, CheckId::ConnectionInput);
            assert_eq!(input.coverage, Coverage::Diagnosed, "{server}: {report:#?}");
            assert_eq!(input.field("error"), Some("multiSubnetFailoverNeedsTcp"));
            assert_eq!(
                input.domain,
                Some(Domain::specific("client.inputConfiguration"))
            );
            let finding = &report.findings[0];
            assert_eq!(finding.certainty, Certainty::Confirmed);
            assert_eq!(
                finding.text.render("en-US"),
                format!(
                    "-M (MultiSubnetFailover) connects only over TCP, and the client refuses it \
                     with {transport}, so no connection is made."
                )
            );
            assert_eq!(
                report.errors[0].code.as_deref(),
                Some("multiSubnetFailoverNeedsTcp")
            );
            assert!(
                report
                    .checks
                    .iter()
                    .skip(1)
                    .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
                "{report:#?}"
            );
            assert_eq!(report.outcome, DiagnosticOutcome::IssueDetected);
            report
        };
        refused("np:db01", false, "named pipes");
        refused("\\\\db01\\pipe\\sql\\query", false, "named pipes");
        refused("lpc:.", false, "shared memory");
        refused(
            "admin:db01",
            false,
            "the dedicated administrator connection",
        );
        refused("db01", true, "the dedicated administrator connection");
        assert!(calls.lock().unwrap().is_empty());

        // A data source that sets it is named.
        let mut from_dsn = request("np:db01", Depth::ConnectionInput);
        from_dsn.multi_subnet_failover = true;
        from_dsn.dsn = Some(Dsn {
            name: "SalesDsn".to_string(),
            status: DsnStatus::Found,
        });
        from_dsn.sources.multi_subnet_failover = Some(SettingOrigin::dsn("SalesDsn"));
        let report = run_on(from_dsn, true);
        assert_eq!(
            report.findings[0].text.render("en-US"),
            "The DSN SalesDsn sets MultiSubnetFailover=Yes, which connects only over TCP, and \
             the client refuses it with named pipes, so no connection is made."
        );
        let text = report::text(&report);
        assert!(text.contains("multiSubnetFailoverNeedsTcp"), "{text}");

        // Over TCP, and without -M, the same servers pass.
        let mut tcp = request("tcp:db01,1433", Depth::ConnectionInput);
        tcp.multi_subnet_failover = true;
        assert_eq!(run_on(tcp, true).checks[0].coverage, Coverage::Passed);
        for server in ["np:db01", "lpc:.", "admin:db01"] {
            let report = run_on(request(server, Depth::ConnectionInput), true);
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{server}");
        }
    }

    /// -A puts `admin:` before the server as sqlcmd gives it to its driver;
    /// where that does not make a dedicated administrator connection,
    /// connection input says so: with -D (the data source names the
    /// server), a server with a protocol prefix, a pipe path, or a port.
    #[test]
    fn dedicated_admin_combinations_are_reported_at_connection_input() {
        let with_admin = |server: &str, dsn: bool| {
            let mut dac = request(server, Depth::ConnectionInput);
            dac.dedicated_admin = true;
            if dsn {
                dac.dsn = Some(Dsn {
                    name: "SalesDsn".to_string(),
                    status: DsnStatus::Found,
                });
            }
            run_on(dac, true)
        };
        let informational = |report: &Report| -> Vec<String> {
            report
                .findings
                .iter()
                .filter(|f| f.certainty == Certainty::Informational)
                .map(|f| f.text.render("en-US"))
                .collect()
        };

        let report = with_admin("db01", true);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        assert_ne!(report.checks[0].field("protocol"), Some("admin"));
        assert_eq!(
            informational(&report),
            [
                "-A is ignored with -D: the DSN SalesDsn names the server, and sqlcmd does not \
              make the connection a dedicated administrator connection."
            ]
        );

        let report = with_admin("tcp:db01", false);
        assert_eq!(report.checks[0].coverage, Coverage::Passed);
        assert_eq!(report.checks[0].field("protocol"), Some("admin"));
        assert_eq!(report.checks[0].field("host"), Some("tcp:db01"));
        assert_eq!(
            informational(&report),
            [
                "With -A sqlcmd puts admin: before the server given to -S, which already has the \
              protocol prefix tcp:, so the client takes that prefix as part of the server name."
            ]
        );

        let report = with_admin("\\\\db01\\pipe\\sql\\query", false);
        assert_eq!(report.checks[0].field("protocol"), Some("namedPipe"));
        assert_eq!(
            informational(&report),
            [
                "With -A sqlcmd puts admin: before the server given to -S, which is a pipe path, \
              so the client opens the named pipe, not a dedicated administrator connection."
            ]
        );

        let report = with_admin("db01,1433", false);
        assert_eq!(report.checks[0].coverage, Coverage::Diagnosed);
        assert_eq!(report.checks[0].field("error"), Some("portNotAllowed"));
        assert_eq!(
            informational(&report),
            [
                "With -A sqlcmd puts admin: before the server given to -S, which has a port; the \
              dedicated administrator connection takes none, so the client refuses it."
            ]
        );

        assert!(informational(&with_admin("db01", false)).is_empty());
        assert!(
            informational(&run_on(request("tcp:db01", Depth::ConnectionInput), true)).is_empty()
        );
    }

    /// The operating system's codes for a reset, an aborted connection and
    /// a broken pipe, on this platform.
    fn loss_codes() -> (i32, i32, i32) {
        if cfg!(windows) {
            (10054, 10053, 109)
        } else if cfg!(target_os = "macos") {
            (54, 53, 32)
        } else {
            (104, 103, 32)
        }
    }

    /// Session validation that failed with `error`, as reported.
    fn session_failed_with(error: Error) -> Report {
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        input(&mut diagnosis).unwrap();
        diagnosis.session_failed(
            Check::new(CheckId::SessionValidation, Coverage::Passed),
            Some(error),
        );
        diagnosis.finish(0, 0)
    }

    /// A connection lost during the session query is classified by how it
    /// ended (closed, reset, aborted, broken pipe, or any other
    /// communication failure), with the operating system's code kept, also
    /// from beneath a wrapper. It is inconclusive between the network and
    /// the server, names neither as its source, and notes that a loss can
    /// be intermittent; the login completed and the client made no retry.
    #[test]
    fn a_lost_session_connection_is_classified_by_how_it_ended() {
        use std::io::{Error as IoError, ErrorKind};
        let (reset, aborted, broken_pipe) = loss_codes();
        let cases: Vec<(Error, &str, Option<i32>)> = vec![
            (
                Error::Io(IoError::from(ErrorKind::UnexpectedEof)),
                "closed",
                None,
            ),
            (
                Error::ConnectionClosed(
                    "Connection closed by server while reading TDS packet header".to_string(),
                ),
                "closed",
                None,
            ),
            (
                Error::Io(IoError::from(ErrorKind::ConnectionReset)),
                "reset",
                None,
            ),
            (
                Error::Io(IoError::from_raw_os_error(reset)),
                "reset",
                Some(reset),
            ),
            (
                Error::Io(IoError::from_raw_os_error(aborted)),
                "aborted",
                Some(aborted),
            ),
            (
                Error::Io(IoError::from(ErrorKind::BrokenPipe)),
                "brokenPipe",
                None,
            ),
            (
                Error::Io(IoError::from_raw_os_error(broken_pipe)),
                "brokenPipe",
                Some(broken_pipe),
            ),
            // A TLS stream's wrapper keeps the original cause inside.
            (
                Error::Io(IoError::other(IoError::from_raw_os_error(reset))),
                "reset",
                Some(reset),
            ),
            (
                Error::Io(IoError::other("the stream failed")),
                "communicationFailure",
                None,
            ),
        ];
        for (error, loss, os_error) in cases {
            let what = format!("{error:?}");
            let report = session_failed_with(error);
            let check = checked(&report, CheckId::SessionValidation);
            assert_eq!(check.coverage, Coverage::Inconclusive, "{what}");
            assert_eq!(
                check.domain,
                Some(Domain::undetermined(&[
                    "connectivity.network",
                    "target.sqlServer"
                ])),
                "{what}"
            );
            assert_eq!(check.field("transportLoss"), Some(loss), "{what}");
            assert_eq!(
                check.field("osError").map(str::to_string),
                os_error.map(|c| c.to_string()),
                "{what}"
            );
            assert_eq!(check.field("loginCompleted"), Some("true"));
            assert_eq!(check.field("lastSuccessfulOperation"), Some("login"));
            assert_eq!(check.field("retries"), Some("0"));
            // The error keeps its own words and the original code.
            let errors: Vec<_> = report
                .errors
                .iter()
                .filter(|e| e.check == CheckId::SessionValidation)
                .collect();
            assert_eq!(errors.len(), 1, "{what}");
            assert_eq!(errors[0].os_error, os_error, "{what}");
            let finding = report
                .findings
                .iter()
                .find(|f| f.check == CheckId::SessionValidation)
                .unwrap();
            assert_eq!(finding.certainty, Certainty::Confirmed);
            assert!(!finding.quotes_message, "{what}");
            assert_eq!(
                finding.text.render("en-US"),
                format!(
                    "The session was opened, but its connection was lost during a minimal query \
                     ({loss}); the evidence does not show which side, or which device between \
                     them, ended it."
                )
            );
            for named in [
                "SQL Server",
                "server",
                "firewall",
                "load balancer",
                "client",
            ] {
                assert!(!finding.text.contains(named), "{what}: {named}");
            }
            assert!(
                report
                    .limitations
                    .iter()
                    .any(|l| l.id == Some("diagnose.limitation.transport_loss_intermittent")),
                "{what}"
            );
        }

        // SQL Server's own error is no transport loss.
        let report = session_failed_with(server_error(229, "The SELECT permission was denied."));
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(check.field("transportLoss"), None);
        assert_eq!(check.field("lastSuccessfulOperation"), Some("login"));
        assert!(
            report
                .limitations
                .iter()
                .all(|l| l.id != Some("diagnose.limitation.transport_loss_intermittent"))
        );
    }

    /// The session fields in the text and JSON reports: in JSON always
    /// (`loginCompleted` a boolean, `retries` and `osError` numbers); in
    /// text only when the query failed.
    #[test]
    fn the_session_transport_evidence_is_reported() {
        let (reset, _, _) = loss_codes();
        let report = session_failed_with(Error::Io(std::io::Error::from_raw_os_error(reset)));
        let text = report::text(&report);
        assert!(
            text.contains(&format!(
                "login completed; last successful operation: login; retries: 0; transport loss: \
                 reset (OS error {reset})"
            )),
            "{text}"
        );
        let session_of = |report: &Report| -> serde_json::Value {
            let value: serde_json::Value =
                serde_json::from_str(&report::json(report).unwrap()).unwrap();
            value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["check"] == "sessionValidation")
                .unwrap()
                .clone()
        };
        let session = session_of(&report);
        assert_eq!(session["loginCompleted"], true);
        assert_eq!(session["lastSuccessfulOperation"], "login");
        assert_eq!(session["retries"], 0);
        assert_eq!(session["transportLoss"], "reset");
        assert_eq!(session["osError"], reset);
        let value: serde_json::Value =
            serde_json::from_str(&report::json(&report).unwrap()).unwrap();
        assert_eq!(value["specialistDomain"]["primary"], "undetermined");
        assert_eq!(
            value["specialistDomain"]["candidates"],
            serde_json::json!(["connectivity.network", "target.sqlServer"])
        );

        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        input(&mut diagnosis).unwrap();
        diagnosis.session_probed(
            Check::new(CheckId::SessionValidation, Coverage::Passed),
            &SessionProbe {
                engine_edition: 2,
                server_unix_ms: None,
                auth_scheme: None,
            },
            0,
            0,
        );
        let report = diagnosis.finish(0, 0);
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(check.coverage, Coverage::Passed);
        assert_eq!(check.field("lastSuccessfulOperation"), None);
        assert_eq!(check.field("retries"), Some("0"));
        assert!(!report::text(&report).contains("login completed"));
        let session = session_of(&report);
        assert!(session.get("loginCompleted").is_none());
        assert!(session.get("lastSuccessfulOperation").is_none());
        assert!(session.get("transportLoss").is_none());
    }

    #[test]
    fn session_query_errors_exclude_login_information_records() {
        let mut outcome = driver_failure("42000", 50000, "actual query error");
        outcome.connected = true;
        outcome.query_failed = true;
        outcome.records.insert(
            0,
            driver::DriverRecord {
                sql_state: "01000".to_string(),
                native_error: 5701,
                severity: Some(0),
                state: Some(1),
                message: "Changed database context".to_string(),
                ..driver::DriverRecord::default()
            },
        );
        outcome.connect_record_count = 1;
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        input(&mut diagnosis).unwrap();
        diagnosis.driver_session(&outcome, unix_ms_now());
        let report = diagnosis.finish(0, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].number, Some(50000));
        let rendered = report::text(&report);
        assert!(rendered.contains("actual query error"), "{rendered}");
        assert!(!rendered.contains("Changed database context"), "{rendered}");
        outcome.records[1].severity = None;
        outcome.records[1].sql_state = "08S01".to_string();
        let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
        input(&mut diagnosis).unwrap();
        diagnosis.driver_session(&outcome, unix_ms_now());
        assert_eq!(
            checked(&diagnosis.finish(0, 0), CheckId::SessionValidation).coverage,
            Coverage::Inconclusive
        );
    }

    /// Session validation through sqlcmd's own driver: only SQLSTATE 08S01
    /// shows a lost connection. Server errors identify the server; other
    /// driver failures leave the driver, server or network open.
    #[test]
    fn a_driver_session_query_failure_is_classified_by_its_records() {
        let session = |outcome: driver::DriverOutcome| {
            let mut diagnosis = Diagnosis::new(request("tcp:db01,1433", Depth::SessionValidation));
            input(&mut diagnosis).unwrap();
            diagnosis.driver_session(&outcome, unix_ms_now());
            diagnosis.finish(0, 0)
        };
        let failed = |sql_state: &str, native_error: i32, severity: Option<i32>| {
            let mut outcome = driver_failure(sql_state, native_error, "the query failed");
            outcome.connected = true;
            outcome.query_failed = true;
            outcome.records[0].severity = severity;
            session(outcome)
        };
        let network_or_server = Some(Domain::undetermined(&[
            "connectivity.network",
            "target.sqlServer",
        ]));

        let report = failed("08S01", 0, None);
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(check.coverage, Coverage::Inconclusive);
        assert_eq!(check.domain, network_or_server);
        assert_eq!(check.field("transportLoss"), Some("communicationFailure"));
        assert_eq!(check.field("osError"), None);
        assert_eq!(check.field("loginCompleted"), Some("true"));
        assert_eq!(check.field("lastSuccessfulOperation"), Some("login"));
        assert_eq!(check.field("retries"), None);
        assert_eq!(report.errors[0].sql_state.as_deref(), Some("08S01"));
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.text.contains("its connection was lost") && !f.quotes_message),
            "{:#?}",
            report.findings
        );
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.id == Some("diagnose.limitation.transport_loss_intermittent"))
        );

        // SQL Server's error, even with 08S01 after it, is the server's.
        let mut outcome = driver_failure("HY000", 596, "Cannot continue the execution");
        outcome.connected = true;
        outcome.query_failed = true;
        outcome.records[0].severity = Some(21);
        outcome.records.push(driver::DriverRecord {
            sql_state: "08S01".to_string(),
            message: "Communication link failure".to_string(),
            ..driver::DriverRecord::default()
        });
        let report = session(outcome);
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(
            (check.coverage, check.domain.clone()),
            (
                Coverage::Diagnosed,
                Some(Domain::specific("target.sqlServer"))
            )
        );
        assert_eq!(check.field("transportLoss"), None);

        let classified = |report: Report| {
            let check = checked(&report, CheckId::SessionValidation).clone();
            let no_loss = check.field("transportLoss").is_none();
            (check.coverage, check.domain, no_loss)
        };
        assert_eq!(
            classified(failed("42000", 229, Some(14))),
            (
                Coverage::Diagnosed,
                Some(Domain::specific("target.sqlServer")),
                true
            )
        );
        assert_eq!(
            classified(failed("HYT00", 0, None)),
            (Coverage::Inconclusive, network_or_server, true)
        );
        assert_eq!(
            classified(failed("HY000", 0, None)),
            (
                Coverage::Inconclusive,
                Some(Domain::undetermined(&["client.driver", "target.sqlServer"])),
                true
            )
        );

        // A passed query through the driver: the login and the query
        // succeeded; the driver's retries are not seen.
        let report = session(driver::DriverOutcome {
            connected: true,
            row: driver_row("TCP"),
            ..driver::DriverOutcome::default()
        });
        let check = checked(&report, CheckId::SessionValidation);
        assert_eq!(check.coverage, Coverage::Passed);
        assert_eq!(check.field("lastSuccessfulOperation"), None);
        assert_eq!(check.field("retries"), None);
    }

    /// Runs `sql` on `client` and returns the first column of its first row
    /// when it is an `int`.
    async fn first_int(client: &mut TdsClient, sql: String) -> Result<Option<i32>, Error> {
        let mut result = client.execute(sql, ()).await?;
        let mut value = None;
        loop {
            match result {
                StatementResult::Rows => {
                    while let Some(row) = client.next_row().await? {
                        if let (None, Some(ColumnValues::Int(v))) = (value, row.first()) {
                            value = Some(*v);
                        }
                    }
                }
                StatementResult::NoRows { .. } => {}
                StatementResult::End => break,
            }
            result = client.advance().await?;
        }
        Ok(value)
    }

    /// A live server, when `MSSQL_SQLCMD_DIAGNOSTICS_SERVER` names one: a
    /// session that a second connection ends (`KILL`) before its minimal
    /// query loses its connection during that query. It is a transport loss,
    /// inconclusive between the network and the server, with one error, and
    /// the diagnostic client does not reconnect: the session stays lost.
    #[test]
    fn a_live_session_ended_from_another_connection_is_a_transport_loss() {
        let Ok(server) = std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_SERVER") else {
            return;
        };
        let mut live = request(&server, Depth::SessionValidation);
        live.authentication = Authentication::SqlPassword {
            user: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_USER").unwrap_or_default(),
            password: std::env::var("MSSQL_SQLCMD_DIAGNOSTICS_PASSWORD").unwrap_or_default(),
        };
        live.login_timeout_seconds = 15;
        // As a diagnosis runs: one at a time, with its connect-stage
        // subscriber, so these connections leave no other run's spans
        // unrecorded.
        let _only = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut diagnosis = Diagnosis::new(live);
        let subscriber = tracing_subscriber::registry()
            .with(diagnosis.recorder.clone().with_filter(ConnectStagesOnly));
        let _default = tracing::subscriber::set_default(subscriber);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            diagnosis.connection_input().await.unwrap();
            let server = diagnosis.client_server.clone();
            let provider = TdsConnectionProvider::new();
            let mut session = provider
                .create_client(diagnosis.client_context(), &server, None)
                .await
                .unwrap();
            let spid = first_int(&mut session, "SELECT CONVERT(int, @@SPID)".to_string())
                .await
                .unwrap()
                .unwrap();
            let mut other = provider
                .create_client(diagnosis.client_context(), &server, None)
                .await
                .unwrap();
            first_int(&mut other, format!("KILL {spid}")).await.unwrap();
            // KILL returns before the session is gone.
            for _ in 0..100 {
                let left = first_int(
                    &mut other,
                    format!(
                        "SELECT CONVERT(int, COUNT(*)) FROM sys.dm_exec_sessions \
                         WHERE session_id = {spid}"
                    ),
                )
                .await
                .unwrap();
                if left == Some(0) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let _ = other.close_connection().await;

            diagnosis.session_validation(&mut session).await;
            // No session recovery: the connection stays lost.
            assert!(
                first_int(&mut session, "SELECT 1".to_string())
                    .await
                    .is_err()
            );
            let report = diagnosis.finish(0, 0);
            let check = checked(&report, CheckId::SessionValidation);
            assert_eq!(check.coverage, Coverage::Inconclusive, "{report:#?}");
            assert_eq!(
                check.domain,
                Some(Domain::undetermined(&[
                    "connectivity.network",
                    "target.sqlServer"
                ]))
            );
            assert!(
                matches!(
                    check.field("transportLoss"),
                    Some("closed" | "reset" | "aborted" | "brokenPipe" | "communicationFailure")
                ),
                "{report:#?}"
            );
            assert_eq!(check.field("retries"), Some("0"));
            assert_eq!(
                report
                    .errors
                    .iter()
                    .filter(|e| e.check == CheckId::SessionValidation)
                    .count(),
                1,
                "{report:#?}"
            );
        });
    }

    fn entra_password() -> Authentication {
        Authentication::EntraPassword {
            user: "alice@contoso.com".to_string(),
            password: "Sentinel-Pa55word".to_string(),
        }
    }

    fn entra_access_token(file: &entra::testing::TempFile) -> Authentication {
        Authentication::EntraAccessToken {
            file: file.0.to_string_lossy().into_owned(),
        }
    }

    /// Microsoft Entra authentication (`-G`): each method sqlcmd selects, as
    /// it names it in `--format json`, from `-G`, without its password or
    /// token file.
    #[test]
    fn entra_methods_are_named_as_sqlcmd_names_them() {
        let token = entra::testing::file_with(&entra::testing::utf16le("token"));
        let token_name = token.0.file_name().unwrap().to_string_lossy().into_owned();
        let cases = [
            (
                entra_password(),
                "ActiveDirectoryPassword",
                Some("alice@contoso.com"),
            ),
            (
                entra_access_token(&token),
                "ActiveDirectoryAccessToken",
                None,
            ),
            (
                Authentication::EntraIntegrated,
                "ActiveDirectoryIntegrated",
                None,
            ),
        ];
        for (authentication, name, user) in cases {
            assert!(authentication.is_entra());
            assert_eq!(authentication.name(), name);
            assert_eq!(authentication.user(), user);
            assert!(!format!("{authentication:?}").contains("Sentinel"));
            assert!(!format!("{authentication:?}").contains(&token_name));
            let mut entra = request("tcp:db01.database.windows.net,1433", Depth::ConnectionInput);
            entra.authentication = authentication;
            entra.sources.authentication = Some(SettingOrigin::command_line("-G"));
            let report = run(entra);
            assert_eq!(report.checks[0].coverage, Coverage::Passed, "{name}");
            assert_eq!(report.exit_code(), 0, "{name}");
            let text = report::text(&report);
            let login = match user {
                Some(_) => format!("{name} login user-1;"),
                None => format!("{name} login;"),
            };
            assert!(text.contains(&login), "{text}");
            assert!(text.contains("authentication from -G"), "{text}");
            let json = report::json(&report).unwrap();
            for rendered in [&text, &json] {
                assert!(!rendered.contains("Sentinel"), "{rendered}");
                assert!(!rendered.contains(&token_name), "{rendered}");
            }
        }
        assert!(!sql_login().is_entra());
        assert!(!Authentication::Integrated.is_entra());
    }

    /// An access token file sqlcmd could not send is a connection input
    /// issue: nothing after connection input runs, and the file is not
    /// named.
    #[test]
    fn an_access_token_file_sqlcmd_cannot_send_is_a_connection_input_issue() {
        let odd = entra::testing::file_with(b"abc");
        let max = usize::try_from(entra::ACCESS_TOKEN_FILE_MAX).unwrap();
        let large = entra::testing::file_with(&vec![0x41; max + 2]);
        let missing = std::env::temp_dir().join("mssql-sqlcmd-no-such-token-file");
        // A directory is a file sqlcmd cannot read.
        let directory = entra::testing::directory();
        let cases = [
            (
                missing,
                "accessTokenFileNotFound",
                "The access token file given with -P was not found.",
            ),
            (
                odd.0.clone(),
                "accessTokenFileNotUtf16",
                "The access token file given with -P is not UTF-16LE text, the form sqlcmd \
                 expects for the token.",
            ),
            (
                large.0.clone(),
                "accessTokenFileTooLarge",
                "The access token file given with -P is 1048578 bytes, more than the 1048576 \
                 bytes sqlcmd reads.",
            ),
            (
                directory.0.clone(),
                "accessTokenFileUnreadable",
                "The access token file given with -P could not be read: ",
            ),
        ];
        for (file, code, finding) in cases {
            let mut entra = request("tcp:db01,1433", Depth::SessionValidation);
            entra.authentication = Authentication::EntraAccessToken {
                file: file.to_string_lossy().into_owned(),
            };
            let report = run(entra);
            assert_eq!(report.checks[0].id, CheckId::ConnectionInput);
            assert_eq!(report.checks[0].coverage, Coverage::Diagnosed, "{code}");
            assert_eq!(report.checks[0].field("error"), Some(code));
            assert_eq!(
                report.checks[0].domain,
                Some(Domain::specific("client.inputConfiguration"))
            );
            assert!(report.checks.len() > 1);
            assert!(
                report.checks[1..]
                    .iter()
                    .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
                "{code}: {:#?}",
                report.checks
            );
            assert_eq!(report.errors.len(), 1, "{:#?}", report.errors);
            assert_eq!(report.errors[0].code.as_deref(), Some(code));
            let rendered = report.findings[0].text.render("en-US");
            assert!(rendered.starts_with(finding), "{rendered}");
            assert_eq!(report.exit_code(), 1, "{code}");
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            let json = report::json(&report).unwrap();
            assert!(!json.contains(&name), "{json}");
            assert!(!report::text(&report).contains(&name));
        }
    }

    /// [`run_until`] on a thread of its own, canceled once `cancel_after` has
    /// passed: the report and the time it took. A run that blocks fails the
    /// test after ten seconds instead of hanging it.
    #[cfg(unix)]
    fn run_on_a_thread(request: Request, cancel_after: Option<Duration>) -> (Report, Duration) {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let report = run_until(request, &|| {
                cancel_after.is_some_and(|after| started.elapsed() > after)
            });
            let _ = sender.send((report, started.elapsed()));
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the run did not end within 10 s")
    }

    /// An access token file that does not give its token (here a pipe no one
    /// writes to; or a share that does not answer) gets the check's time
    /// limit, which its time counts: connection input is inconclusive, and
    /// nothing after it runs.
    #[cfg(unix)]
    #[test]
    fn a_token_file_that_does_not_answer_gets_the_time_limit() {
        let fifo = entra::testing::Fifo::new();
        let mut entra = request("tcp:db01,1433", Depth::SessionValidation);
        entra.authentication = Authentication::EntraAccessToken {
            file: fifo.0.to_string_lossy().into_owned(),
        };
        entra.login_timeout_seconds = 1;
        let (report, took) = run_on_a_thread(entra, None);
        assert!(took < Duration::from_secs(5), "{took:?}");
        let input = checked(&report, CheckId::ConnectionInput);
        assert_eq!(input.coverage, Coverage::Inconclusive, "{report:#?}");
        assert_eq!(input.field("error"), Some("accessTokenFileTimedOut"));
        assert_eq!(input.deadline_ms, Some(1000));
        assert!(input.duration_ms.is_some_and(|ms| ms >= 1000), "{input:#?}");
        assert!(
            report.checks[1..]
                .iter()
                .all(|c| c.skip == Some(Skip::BlockedBy(CheckId::ConnectionInput))),
            "{:#?}",
            report.checks
        );
        assert_eq!(
            report.findings[0].text.render("en-US"),
            "The access token file given with -P was not read within the 1 s time limit."
        );
        assert_eq!(
            report.errors[0].code.as_deref(),
            Some("accessTokenFileTimedOut")
        );
        assert_eq!(report.outcome, DiagnosticOutcome::Inconclusive);
        assert_eq!(report.exit_code(), 2);
        let name = fifo.0.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!report::json(&report).unwrap().contains(&name));
    }

    /// A cancel is seen while the access token file is read.
    #[cfg(unix)]
    #[test]
    fn a_cancel_is_seen_while_the_token_file_is_read() {
        let fifo = entra::testing::Fifo::new();
        let mut entra = request("tcp:db01,1433", Depth::SessionValidation);
        entra.authentication = Authentication::EntraAccessToken {
            file: fifo.0.to_string_lossy().into_owned(),
        };
        entra.login_timeout_seconds = 60;
        let (report, took) = run_on_a_thread(entra, Some(Duration::from_millis(200)));
        assert!(took < Duration::from_secs(5), "{took:?}");
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        assert_eq!(
            checked(&report, CheckId::ConnectionInput).skip,
            Some(Skip::Canceled),
            "{report:#?}"
        );
        assert_eq!(report.exit_code(), 4);
    }

    fn entra_attempt_stages() -> Stages {
        Stages::new()
            .add(
                Stage::Dns,
                Some(true),
                0,
                1,
                &[
                    (cs::HOST, "db01.database.windows.net"),
                    (cs::ADDRESSES, "10.0.0.1"),
                ],
            )
            .add(
                Stage::Tcp,
                Some(true),
                1,
                2,
                &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
            )
            .add(Stage::Prelogin, Some(true), 2, 3, &[])
            .add(Stage::Tls, Some(true), 3, 5, &[])
            .add(Stage::Login, Some(false), 5, 6, &[])
    }

    /// The server ending a Microsoft Entra login is its rejection: the stage
    /// the client can see. A database the server would not open after the
    /// login is not.
    #[test]
    fn a_server_that_ends_an_entra_login_rejects_it() {
        let mut entra = request(
            "tcp:db01.database.windows.net,1433",
            Depth::ConnectionAttempt,
        );
        entra.authentication = entra_password();
        let report = observed(
            entra.clone(),
            entra_attempt_stages(),
            Ended::Failed(server_error(
                18456,
                "Login failed for user '<token-identified principal>'.",
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed);
        assert_eq!(
            attempt.domain,
            Some(Domain::specific("security.authentication.entra"))
        );
        assert_eq!(attempt.field("entraStage"), Some("serverRejection"));
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        assert_eq!(report.exit_code(), 1);

        let report = observed(
            entra,
            entra_attempt_stages(),
            Ended::Failed(server_error(
                4060,
                "Cannot open database \"sales\" requested by the login.",
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("entraStage"), None);
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
    }

    /// With sqlcmd's own driver connection, SQL Server ending a Microsoft Entra
    /// login is its rejection too, for either method; the same refusal of a SQL
    /// login is not an Entra stage.
    #[test]
    fn with_sqlcmds_driver_a_server_that_ends_an_entra_login_rejects_it() {
        const TOKEN: &str = "eyJ0eXAiOiJKV1QifQ.eyJhdWQiOiJzcWwifQ.Sentinel-signature";
        let file = entra::testing::file_with(&entra::testing::utf16le(TOKEN));
        let (_listener, server) = silent_listener();
        let refused = || {
            driver_failure(
                "28000",
                18456,
                "Login failed for user '<token-identified principal>'.",
            )
        };
        for authentication in [entra_password(), entra_access_token(&file)] {
            let (hook, _) = fake_driver(refused());
            let mut request = request(&server, Depth::ConnectionAttempt);
            request.authentication = authentication;
            request.driver = Some(hook);
            let report = run(request);
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
            assert_eq!(
                attempt.domain,
                Some(Domain::specific("security.authentication.entra"))
            );
            assert_eq!(attempt.field("entraStage"), Some("serverRejection"));
            assert_eq!(report.authentication, Some(AuthOutcome::Failed));
        }
        let (hook, _) = fake_driver(refused());
        let mut sql = request(&server, Depth::ConnectionAttempt);
        sql.driver = Some(hook);
        let report = run(sql);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("entraStage"), None);
    }

    /// [`run`], with the diagnosis `prepare`d first.
    fn run_with(request: Request, prepare: impl FnOnce(&mut Diagnosis)) -> Report {
        let _only = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct InProgress;
        impl Drop for InProgress {
            fn drop(&mut self) {
                end_run();
            }
        }
        begin_run();
        let _in_progress = InProgress;
        run_prepared(request, &cancel_requested, prepare)
    }

    /// An SSPI/GSSAPI context that cannot be made: the client's integrated
    /// login fails at once, whatever this computer's own credentials.
    struct NoCredentials;

    impl mssql_tds::security::SecurityContextProvider for NoCredentials {
        fn create_context(
            &self,
            _config: &mssql_tds::security::IntegratedAuthConfig,
            _server: &str,
            _port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            Err(
                mssql_tds::security::SecurityError::AcquireCredentialsFailed {
                    code: 0x8009_030E,
                    message: "No credentials are available in the security package".to_string(),
                },
            )
        }
    }

    /// With sqlcmd's own driver connection, an ActiveDirectoryIntegrated login
    /// that succeeds passes. ODBC Driver 18 does not show whether it used
    /// Microsoft Entra or Windows authentication (Kerberos elsewhere): the
    /// report says so, and claims neither.
    #[test]
    fn with_sqlcmds_driver_an_integrated_entra_login_passes_without_showing_its_choice() {
        let (hook, _) = fake_driver(driver::DriverOutcome {
            connected: true,
            ..driver::DriverOutcome::default()
        });
        let mut request = request("tcp:nosuchhost.invalid,1433", Depth::ConnectionAttempt);
        request.authentication = Authentication::EntraIntegrated;
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(report.outcome, DiagnosticOutcome::Passed, "{report:#?}");
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("authenticationUsed"), None, "{attempt:#?}");
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.render("en-US").starts_with("sqlcmd does not say whether")),
            "{:#?}",
            report.limitations
        );
        let json = report::json(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["login"],
            serde_json::json!({ "method": "ActiveDirectoryIntegrated", "outcome": "succeeded" })
        );
    }

    /// sqlcmd's driver failing to get a Microsoft Entra token (FA004) is a
    /// failed token acquisition: the login is Microsoft Entra, and the
    /// driver's error does not tell its credential and token requests apart.
    #[test]
    fn a_driver_that_gets_no_entra_token_failed_to_acquire_it() {
        for (authentication, used) in [
            (Authentication::EntraIntegrated, Some("entra")),
            (entra_password(), None),
        ] {
            let (hook, _) = fake_driver(driver_failure(
                "FA004",
                0,
                "Failed to authenticate the user '' in Entra ID (Authentication option is \
                 'ActiveDirectoryIntegrated'). Error code 0xCAA2000C; state 10",
            ));
            let mut request = request("tcp:nosuchhost.invalid,1433", Depth::ConnectionAttempt);
            request.authentication = authentication;
            request.driver = Some(hook);
            let report = run(request);
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
            assert_eq!(attempt.domain, Some(Domain::specific(ENTRA_DOMAIN)));
            assert_eq!(attempt.field("entraStage"), Some("tokenAcquisition"));
            assert_eq!(attempt.field("authenticationUsed"), used);
            assert_eq!(report.authentication, Some(AuthOutcome::Failed));
            assert_eq!(report.exit_code(), 1);
            assert!(
                report
                    .limitations
                    .iter()
                    .any(|l| l.render("en-US").contains("(FA004)")),
                "{:#?}",
                report.limitations
            );
        }
    }

    /// A cancel during the diagnostic client's attempt keeps what the driver's
    /// own error showed: that it could not get a Microsoft Entra token (FA004),
    /// and so that the ActiveDirectoryIntegrated login used Microsoft Entra.
    #[test]
    fn a_cancel_during_evidence_keeps_what_the_drivers_error_showed() {
        let (_listener, server) = silent_listener();
        let canceled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = canceled.clone();
        let mut request = request(&server, Depth::ConnectionAttempt);
        request.authentication = Authentication::EntraIntegrated;
        request.driver = Some(driver::DriverHook::new(move |_, _| {
            seen.store(true, Ordering::SeqCst);
            driver_failure(
                "FA004",
                0,
                "Failed to authenticate the user '' in Entra ID (Authentication option is \
                 'ActiveDirectoryIntegrated'). Error code 0xCAA2000C; state 10",
            )
        }));
        let report = run_until(request, &|| canceled.load(Ordering::SeqCst));
        assert_eq!(report.execution_status, ExecutionStatus::Canceled);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.domain,
            Some(Domain::specific(ENTRA_DOMAIN)),
            "{report:#?}"
        );
        assert_eq!(attempt.field("entraStage"), Some("tokenAcquisition"));
        assert_eq!(attempt.field("authenticationUsed"), Some("entra"));
    }

    /// With sqlcmd's own driver connection, a refused ActiveDirectoryIntegrated
    /// login whose choice between Microsoft Entra and Windows authentication
    /// nothing showed is in either area, and no Microsoft Entra stage is
    /// claimed.
    #[test]
    fn a_refused_integrated_entra_login_whose_choice_is_unknown_is_in_either_area() {
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'CONTOSO\\alice'.",
        ));
        let mut request = request("tcp:nosuchhost.invalid,1433", Depth::ConnectionAttempt);
        request.authentication = Authentication::EntraIntegrated;
        request.driver = Some(hook);
        let report = run(request);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Diagnosed, "{report:#?}");
        assert_eq!(
            attempt.domain,
            Some(Domain::undetermined(&[ENTRA_DOMAIN, INTEGRATED_DOMAIN]))
        );
        assert_eq!(attempt.field("entraStage"), None);
        assert_eq!(attempt.field("authenticationUsed"), None);
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
    }

    /// With sqlcmd's own driver connection, a refused ActiveDirectoryIntegrated
    /// login is tried by the diagnostic client too: it sends no password, and
    /// the server's pre-login answer shows the driver's choice. Over a
    /// connection that is not encrypted that is Windows authentication
    /// (Kerberos elsewhere), whatever the answer, and the login's Kerberos
    /// evidence follows.
    #[test]
    fn the_diagnostic_client_shows_how_sqlcmds_driver_chose() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'CONTOSO\\alice'.",
        ));
        let mut request = server.request(Depth::ConnectionAttempt, Authentication::EntraIntegrated);
        request.driver = Some(hook);
        let report = run_with(request, |diagnosis| {
            diagnosis.endpoint_classifier = remote_unless_redirected;
            diagnosis.security_context_provider = Some(std::sync::Arc::new(NoCredentials));
        });
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.domain,
            Some(Domain::specific(INTEGRATED_DOMAIN)),
            "{report:#?}"
        );
        assert_eq!(attempt.field("fedAuthRequired"), Some("true"));
        assert_eq!(attempt.field("entraStage"), None);
        assert_eq!(attempt.field("authenticationUsed"), None);
        assert!(attempt.field("spn").is_some(), "{attempt:#?}");
        let findings: Vec<String> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            findings.iter().any(|f| f.starts_with(
                "A separate connection made by diagnose found that the server does not require \
                 Microsoft Entra"
            )),
            "{findings:#?}"
        );
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));
    }

    /// With sqlcmd's own driver connection, SQL Server's 18452 for an
    /// `ActiveDirectoryIntegrated` login the diagnostic client found to use
    /// SSPI is, as with `-E`, not one cause.
    #[test]
    fn a_driver_18452_for_an_integrated_login_that_chose_sspi_is_not_one_cause() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18452,
            "Login failed. The login is from an untrusted domain and cannot be used with \
             Integrated authentication.",
        ));
        let mut request = server.request(Depth::ConnectionAttempt, Authentication::EntraIntegrated);
        request.driver = Some(hook);
        let report = run_with(request, |diagnosis| {
            diagnosis.security_context_provider = Some(std::sync::Arc::new(NoCredentials));
        });
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.text.render("en-US").starts_with(
                    "A separate connection made by diagnose found that the server does not"
                )),
            "{:#?}",
            report.findings
        );
        assert!(
            report.limitations.iter().any(|l| l.contains("18452")),
            "{:#?}",
            report.limitations
        );
    }

    /// An SSPI/GSSAPI context the client's integrated login completes with:
    /// mssql-tds records the SPN it requested.
    struct MockCredentials;

    impl mssql_tds::security::SecurityContextProvider for MockCredentials {
        fn create_context(
            &self,
            _config: &mssql_tds::security::IntegratedAuthConfig,
            _server: &str,
            _port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            Ok(Box::new(
                mssql_tds::security::mock::MockSecurityContext::single_round(b"t".to_vec()),
            ))
        }
    }

    /// A provider whose context ends on NTLM after retrying without its SPN,
    /// as a Windows login to this computer does when the SPN fails.
    struct NtlmFallback;

    impl mssql_tds::security::SecurityContextProvider for NtlmFallback {
        fn create_context(
            &self,
            _config: &mssql_tds::security::IntegratedAuthConfig,
            _server: &str,
            _port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            Ok(Box::new(
                mssql_tds::security::mock::MockSecurityContext::single_round(b"t".to_vec())
                    .with_package_name("Negotiate".to_string())
                    .with_negotiation(mssql_tds::security::Negotiation {
                        package: Some("NTLM".to_string()),
                        complete: true,
                        retried_without_spn: true,
                    }),
            ))
        }
    }

    /// [`MockCredentials`], except at the port given: there, as with
    /// [`NoCredentials`], no context can be made.
    struct NoCredentialsAt(u16);

    impl mssql_tds::security::SecurityContextProvider for NoCredentialsAt {
        fn create_context(
            &self,
            config: &mssql_tds::security::IntegratedAuthConfig,
            server: &str,
            port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            if port == self.0 {
                NoCredentials.create_context(config, server, port)
            } else {
                MockCredentials.create_context(config, server, port)
            }
        }
    }

    /// [`NoCredentialsAt`], from a provider that names the package it asks
    /// for: NTLM, as one built on the `sspi` crate might off Windows.
    struct NtlmNoCredentialsAt(u16);

    impl mssql_tds::security::SecurityContextProvider for NtlmNoCredentialsAt {
        fn create_context(
            &self,
            config: &mssql_tds::security::IntegratedAuthConfig,
            server: &str,
            port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            NoCredentialsAt(self.0).create_context(config, server, port)
        }

        fn requested_package(
            &self,
            _config: &mssql_tds::security::IntegratedAuthConfig,
        ) -> Option<String> {
            Some("NTLM".to_string())
        }
    }

    /// Diagnoses an integrated login that a routing redirect sends to another
    /// server, with the security context provider `at` returns for that
    /// server's port.
    fn routed_to_no_context(
        at: impl FnOnce(u16) -> std::sync::Arc<dyn mssql_tds::security::SecurityContextProvider>,
    ) -> Report {
        let destination = EntraServer::start();
        let gateway = EntraServer::start_routing(Some(destination.port));
        let provider = at(destination.port);
        run_with(
            gateway.request(Depth::ConnectionAttempt, Authentication::Integrated),
            |diagnosis| diagnosis.security_context_provider = Some(provider),
        )
    }

    /// An integrated login that a routing redirect sends to a server where its
    /// security context cannot be made shows the package its provider asked
    /// for there, recorded before the context was made, on every platform,
    /// and nothing of the gateway's login: neither its context's package (the
    /// mock's `Mock`) nor its SPN.
    #[test]
    fn a_routed_login_whose_context_cannot_be_made_shows_the_package_asked_for() {
        let report = routed_to_no_context(|port| std::sync::Arc::new(NtlmNoCredentialsAt(port)));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{report:#?}");
        assert_eq!(
            attempt.field("securityPackage"),
            Some("NTLM"),
            "{attempt:#?}"
        );
        for key in [
            "spn",
            "spnSource",
            "negotiatedPackage",
            "negotiationComplete",
        ] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
    }

    /// A provider that names no package has none reported for a context it
    /// cannot make, not the built-in context's: it need not use that package.
    #[test]
    fn a_provider_that_names_no_package_shows_none_for_a_context_it_cannot_make() {
        let report = routed_to_no_context(|port| std::sync::Arc::new(NoCredentialsAt(port)));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{report:#?}");
        for key in [
            "securityPackage",
            "spn",
            "spnSource",
            "negotiatedPackage",
            "negotiationComplete",
        ] {
            assert_eq!(attempt.field(key), None, "{key}: {attempt:#?}");
        }
    }

    /// A provider that names the package it asks for only once the sender
    /// of its receiver is dropped (or after 30 s); its context is the mock's.
    struct PackageThatBlocks(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

    impl mssql_tds::security::SecurityContextProvider for PackageThatBlocks {
        fn create_context(
            &self,
            config: &mssql_tds::security::IntegratedAuthConfig,
            server: &str,
            port: u16,
        ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
        {
            MockCredentials.create_context(config, server, port)
        }

        fn requested_package(
            &self,
            _config: &mssql_tds::security::IntegratedAuthConfig,
        ) -> Option<String> {
            let _ = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(Duration::from_secs(30));
            Some("NTLM".to_string())
        }
    }

    /// A provider that blocks naming the package it asks for does not hold up
    /// the diagnosis: naming it runs off the runtime's thread, as making the
    /// context does, so the connection attempt's time limit still ends the
    /// attempt, and a cancel the run. It reports no package.
    #[test]
    fn a_provider_that_blocks_naming_its_package_keeps_the_time_limit_and_cancel() {
        for cancel_after in [None, Some(Duration::from_millis(300))] {
            let server = EntraServer::start();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let provider: std::sync::Arc<dyn mssql_tds::security::SecurityContextProvider> =
                std::sync::Arc::new(PackageThatBlocks(std::sync::Mutex::new(blocked)));
            let mut integrated =
                server.request(Depth::ConnectionAttempt, Authentication::Integrated);
            integrated.login_timeout_seconds = 1;
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let started = Instant::now();
                let report = run_prepared(
                    integrated,
                    &|| cancel_after.is_some_and(|after| started.elapsed() > after),
                    |diagnosis| diagnosis.security_context_provider = Some(provider),
                );
                let _ = sender.send((report, started.elapsed()));
            });
            let (report, took) = receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the run did not end within 10 s");
            drop(release);
            assert!(took < Duration::from_secs(5), "{took:?}");
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(attempt.field("securityPackage"), None, "{attempt:#?}");
            if cancel_after.is_some() {
                assert_eq!(
                    report.execution_status,
                    ExecutionStatus::Canceled,
                    "{report:#?}"
                );
            } else {
                assert_ne!(attempt.coverage, Coverage::Passed, "{attempt:#?}");
            }
        }
    }

    /// With sqlcmd's own driver connection, a refused ActiveDirectoryIntegrated
    /// login that the diagnostic client follows through a routing redirect to
    /// a server where its SSPI context cannot be made shows no SPN: neither
    /// the one it requested at the gateway nor one made for the gateway's
    /// endpoint.
    #[test]
    fn a_routed_driver_check_shows_no_spn_made_for_the_gateway() {
        let destination = EntraServer::start();
        let gateway = EntraServer::start_routing(Some(destination.port));
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'CONTOSO\\alice'.",
        ));
        let mut request =
            gateway.request(Depth::ConnectionAttempt, Authentication::EntraIntegrated);
        request.driver = Some(hook);
        let failing = destination.port;
        let report = run_with(request, |diagnosis| {
            diagnosis.security_context_provider =
                Some(std::sync::Arc::new(NoCredentialsAt(failing)));
        });
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("diagnosticClient"),
            Some("failed"),
            "{report:#?}"
        );
        assert_eq!(attempt.field("spn"), None, "{attempt:#?}");
        let findings: Vec<String> = report
            .findings
            .iter()
            .map(|f| f.text.render("en-US"))
            .collect();
        assert!(
            findings.iter().any(|f| f.starts_with(
                "A separate connection made by diagnose found that the server does not require \
                 Microsoft Entra"
            )),
            "{findings:#?}"
        );
    }

    /// When the diagnostic client logs a refused ActiveDirectoryIntegrated
    /// login in with Windows authentication (Kerberos elsewhere), the driver's
    /// check shows the SPN the client requested and the login's Kerberos
    /// evidence, each once.
    #[test]
    fn the_driver_check_shows_the_spn_the_diagnostic_client_requested_once() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(driver_failure(
            "28000",
            18456,
            "Login failed for user 'CONTOSO\\alice'.",
        ));
        let mut request = server.request(Depth::ConnectionAttempt, Authentication::EntraIntegrated);
        request.driver = Some(hook);
        let report = run_with(request, |diagnosis| {
            diagnosis.endpoint_classifier = remote_unless_redirected;
            diagnosis.security_context_provider = Some(std::sync::Arc::new(MockCredentials));
        });
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("diagnosticClient"),
            Some("connected"),
            "{report:#?}"
        );
        let count = |key: &str| attempt.fields.iter().filter(|f| f.key == key).count();
        assert_eq!(count("spn"), 1, "{attempt:#?}");
        assert!(
            attempt
                .field("spn")
                .is_some_and(|spn| spn.starts_with("MSSQLSvc/")),
            "{attempt:#?}"
        );
        assert_eq!(count("kerberosTicketCache"), 1, "{attempt:#?}");
        assert_eq!(attempt.field("authenticationUsed"), None);
    }

    /// With sqlcmd's own driver connection, the ticket cache of a refused
    /// ActiveDirectoryIntegrated login that the diagnostic client logs in with
    /// Windows authentication (Kerberos elsewhere) is looked for once, by that
    /// login: the driver's check shows what it found, whether the client
    /// requested an SPN or, with no SSPI context made, one is made for the
    /// endpoint.
    #[test]
    fn the_driver_check_shows_the_ticket_cache_the_diagnostic_client_looked_for() {
        static LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let lookup: fn() -> (&'static str, String) = || {
            LOOKUPS.fetch_add(1, Ordering::SeqCst);
            ("found", "KRB5CCNAME".to_string())
        };
        let providers: [(
            std::sync::Arc<dyn mssql_tds::security::SecurityContextProvider>,
            &str,
        ); 2] = [
            (std::sync::Arc::new(MockCredentials), "connected"),
            (std::sync::Arc::new(NoCredentials), "failed"),
        ];
        for (provider, client) in providers {
            LOOKUPS.store(0, Ordering::SeqCst);
            let server = EntraServer::start();
            let (hook, _) = fake_driver(driver_failure(
                "28000",
                18456,
                "Login failed for user 'CONTOSO\\alice'.",
            ));
            let mut request =
                server.request(Depth::ConnectionAttempt, Authentication::EntraIntegrated);
            request.driver = Some(hook);
            let report = run_with(request, |diagnosis| {
                diagnosis.endpoint_classifier = remote_unless_redirected;
                diagnosis.security_context_provider = Some(provider);
                diagnosis.ticket_cache = Some(lookup);
            });
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(
                attempt.field("diagnosticClient"),
                Some(client),
                "{report:#?}"
            );
            assert_eq!(LOOKUPS.load(Ordering::SeqCst), 1, "{attempt:#?}");
            let count = |key: &str| attempt.fields.iter().filter(|f| f.key == key).count();
            assert_eq!(count("kerberosTicketCache"), 1, "{attempt:#?}");
            assert_eq!(attempt.field("kerberosTicketCache"), Some("found"));
            assert!(
                attempt
                    .field("spn")
                    .is_some_and(|spn| spn.starts_with("MSSQLSvc")),
                "{attempt:#?}"
            );
        }
    }

    /// The diagnostic client logs an ActiveDirectoryIntegrated login in as the
    /// ODBC driver does: with Windows authentication (Kerberos elsewhere) when
    /// the server does not require Microsoft Entra, its failure then in that
    /// area; otherwise with Microsoft Entra, up to the server's request for a
    /// token. It reports the server's answer and its choice.
    #[test]
    fn the_diagnostic_client_chooses_as_the_odbc_driver_does() {
        let stages = |required: &'static str, chose: &'static str| {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01.contoso.com"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(
                    Stage::Prelogin,
                    Some(true),
                    2,
                    3,
                    &[(cs::FED_AUTH_REQUIRED, required)],
                )
                .add(
                    Stage::Login,
                    Some(false),
                    3,
                    4,
                    &[(cs::AUTHENTICATION, chose)],
                )
        };
        let mut integrated = request("tcp:db01.contoso.com,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::EntraIntegrated;

        let report = observed(
            integrated.clone(),
            stages("false", cs::AUTHENTICATION_SSPI),
            Ended::Failed(server_error(
                18456,
                "Login failed for user 'CONTOSO\\alice'.",
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.domain,
            Some(Domain::specific(INTEGRATED_DOMAIN)),
            "{attempt:#?}"
        );
        assert_eq!(attempt.field("fedAuthRequired"), Some("false"));
        assert_eq!(
            attempt.field("authenticationUsed"),
            Some(IntegratedChoice::Sspi.name())
        );
        assert_eq!(attempt.field("entraStage"), None);
        assert_eq!(report.authentication, Some(AuthOutcome::Failed));

        let report = observed_with(
            integrated,
            stages("true", cs::AUTHENTICATION_ENTRA),
            Ended::Failed(Error::UsageError("no token".to_string())),
            |diagnosis| diagnosis.token_request = entra::TokenRequest::already_made(),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Skipped, "{attempt:#?}");
        assert_eq!(attempt.field("fedAuthRequired"), Some("true"));
        assert_eq!(attempt.field("authenticationUsed"), Some("entra"));
        assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
        assert_eq!(report.execution_status, ExecutionStatus::Partial);
    }

    /// A routed `ActiveDirectoryIntegrated` login chooses again where it was
    /// sent, so the connection attempt reports the pre-login answer, the
    /// choice and the SPN of that connection, never the gateway's, and
    /// neither when that connection ended before the server answered or
    /// before it requested an SPN.
    #[test]
    fn a_routed_integrated_login_reports_the_choice_made_where_it_was_sent() {
        let refused = if cfg!(windows) {
            10061
        } else if cfg!(target_os = "macos") {
            61
        } else {
            111
        };
        // The gateway does not require Microsoft Entra, so its login used
        // SSPI, requesting its SPN, and it routed the login to node7.
        let gateway = || {
            Stages::new()
                .add(
                    Stage::Dns,
                    Some(true),
                    0,
                    1,
                    &[(cs::HOST, "db01.contoso.com"), (cs::ADDRESSES, "10.0.0.1")],
                )
                .add(
                    Stage::Tcp,
                    Some(true),
                    1,
                    2,
                    &[(cs::ADDRESS, "10.0.0.1"), (cs::PORT, "1433")],
                )
                .add(
                    Stage::Prelogin,
                    Some(true),
                    2,
                    3,
                    &[(cs::FED_AUTH_REQUIRED, "false")],
                )
                .add(
                    Stage::Login,
                    None,
                    3,
                    6,
                    &[
                        (cs::AUTHENTICATION, cs::AUTHENTICATION_SSPI),
                        (cs::SPN, "MSSQLSvc/db01.contoso.com:1433"),
                        (cs::REDIRECTED, "true"),
                    ],
                )
                .add(
                    Stage::Dns,
                    Some(true),
                    7,
                    8,
                    &[(cs::HOST, "node7.contoso.com"), (cs::ADDRESSES, "10.0.0.9")],
                )
        };
        let mut integrated = request("tcp:db01.contoso.com,1433", Depth::ConnectionAttempt);
        integrated.authentication = Authentication::EntraIntegrated;

        let routed = gateway()
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(
                Stage::Prelogin,
                Some(true),
                9,
                10,
                &[(cs::FED_AUTH_REQUIRED, "true")],
            )
            .add(Stage::Tls, Some(true), 11, 12, &[])
            .add(
                Stage::Login,
                Some(true),
                10,
                20,
                &[(cs::AUTHENTICATION, cs::AUTHENTICATION_ENTRA)],
            );
        let report = observed(integrated.clone(), routed, Ended::Connected);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{attempt:#?}");
        assert_eq!(attempt.field("fedAuthRequired"), Some("true"));
        assert_eq!(attempt.field("authenticationUsed"), Some("entra"));

        let refused_route = gateway().add(
            Stage::Tcp,
            Some(false),
            8,
            9,
            &[
                (cs::ADDRESS, "10.0.0.9"),
                (cs::PORT, "11000"),
                (cs::OS_ERROR, &refused.to_string()),
                (cs::ERROR, "Connection refused"),
            ],
        );
        let report = observed(
            integrated.clone(),
            refused_route,
            Ended::Failed(Error::Io(std::io::Error::from_raw_os_error(refused))),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{attempt:#?}");
        assert_eq!(attempt.field("fedAuthRequired"), None, "{attempt:#?}");
        assert_eq!(attempt.field("authenticationUsed"), None, "{attempt:#?}");

        // node7 does not require Microsoft Entra either, and the login there
        // failed to create its SSPI context, before it requested an SPN.
        let sspi_failed = gateway()
            .add(
                Stage::Tcp,
                Some(true),
                8,
                9,
                &[(cs::ADDRESS, "10.0.0.9"), (cs::PORT, "11000")],
            )
            .add(
                Stage::Prelogin,
                Some(true),
                9,
                10,
                &[(cs::FED_AUTH_REQUIRED, "false")],
            )
            .add(
                Stage::Login,
                Some(false),
                10,
                11,
                &[
                    (cs::AUTHENTICATION, cs::AUTHENTICATION_SSPI),
                    (cs::ERROR, "No credentials are available"),
                ],
            );
        let report = observed(
            integrated,
            sspi_failed,
            Ended::Failed(Error::Security(
                mssql_tds::security::SecurityError::AcquireCredentialsFailed {
                    code: 0x8009_030E,
                    message: "No credentials are available in the security package".to_string(),
                },
            )),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("redirected"), Some("true"), "{attempt:#?}");
        assert_eq!(
            attempt.field("authenticationUsed"),
            Some(IntegratedChoice::Sspi.name())
        );
        assert_eq!(attempt.field("spn"), None, "{attempt:#?}");
    }

    /// When the server asked for a token diagnose does not acquire, the
    /// connection attempt keeps the phases it went through and says why it
    /// stopped there.
    #[test]
    fn a_token_request_keeps_the_phases_the_attempt_went_through() {
        let mut entra = request(
            "tcp:db01.database.windows.net,1433",
            Depth::SessionValidation,
        );
        entra.authentication = entra_password();
        let report = observed_with(
            entra,
            entra_attempt_stages(),
            Ended::Failed(Error::UsageError("no token".to_string())),
            |diagnosis| diagnosis.token_request = entra::TokenRequest::already_made(),
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Skipped);
        let phases: Vec<Stage> = attempt.subphases.iter().map(|p| p.stage).collect();
        assert_eq!(phases, [Stage::Prelogin, Stage::Tls]);
        assert_eq!(
            checked(&report, CheckId::SessionValidation).skip,
            Some(Skip::BlockedBy(CheckId::ConnectionAttempt))
        );
        let text = report::text(&report);
        assert!(
            text.contains(
                "pre-login 1 ms, TLS 2 ms; sqlcmd diagnose does not acquire Microsoft Entra tokens yet"
            ),
            "{text}"
        );
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
    }

    /// Where the test certificate of the mock server is, once
    /// `scripts/generate_mock_tds_server_certs.*` has generated it: a PKCS#12
    /// file on Windows, PEM files elsewhere.
    fn test_certificates() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("mssql-tds")
            .join("tests")
            .join("test_certificates")
    }

    fn test_certificate_present() -> bool {
        let directory = test_certificates();
        if cfg!(windows) {
            directory.join("identity.pfx").exists()
        } else {
            directory.join("valid_cert.pem").exists() && directory.join("key.pem").exists()
        }
    }

    /// A mock server that encrypts the session with the test certificate.
    async fn encrypting_mock_server() -> mssql_mock_tds::MockTdsServer {
        let directory = test_certificates();
        #[cfg(windows)]
        let identity = mssql_mock_tds::load_identity_from_file(
            directory.join("identity.pfx").to_str().unwrap(),
            "",
        )
        .unwrap();
        #[cfg(not(windows))]
        let identity = mssql_mock_tds::create_test_identity(
            &std::fs::read(directory.join("valid_cert.pem")).unwrap(),
            &std::fs::read(directory.join("key.pem")).unwrap(),
        )
        .unwrap();
        mssql_mock_tds::MockTdsServer::new_with_tls("127.0.0.1:0", Some(identity))
            .await
            .unwrap()
    }

    /// A mock TDS server on its own thread, which answers a Microsoft Entra
    /// login with the token it carries, or else asks for one. It has no TLS
    /// unless started encrypting: requests to it encrypt only if the server
    /// requires it (`-No`).
    struct EntraServer {
        port: u16,
        store: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl EntraServer {
        fn start() -> Self {
            Self::start_with(None, "127.0.0.1", false)
        }

        /// [`start`](Self::start), with the server encrypting the session with
        /// the test certificate `scripts/generate_mock_tds_server_certs.*`
        /// makes; `None` when it has not been generated.
        fn start_encrypting() -> Option<Self> {
            test_certificate_present().then(|| Self::start_with(None, "127.0.0.1", true))
        }

        /// [`start`](Self::start), routing every login with Enhanced Routing
        /// to the server on 127.0.0.1 at `port`, when one is given.
        fn start_routing(to: Option<u16>) -> Self {
            Self::start_with(to.map(|port| (port, true)), "127.0.0.1", false)
        }

        /// A server that sends every login to `redirect_to` on this host,
        /// as an Azure SQL gateway does, or answers it when `None`.
        fn start_redirecting_to(redirect_to: Option<u16>) -> Self {
            Self::start_with(redirect_to.map(|port| (port, false)), "127.0.0.1", false)
        }

        /// [`start_redirecting_to`](Self::start_redirecting_to), naming the
        /// backend as `host`, which must reach the loopback.
        fn start_redirecting_to_host(host: &'static str, port: u16) -> Self {
            Self::start_with(Some((port, false)), host, false)
        }

        /// `redirect_to` is the port to send logins to, at `host`, and whether
        /// the redirection is Enhanced Routing; `encrypting` makes the server
        /// encrypt the session.
        fn start_with(
            redirect_to: Option<(u16, bool)>,
            host: &'static str,
            encrypting: bool,
        ) -> Self {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let server = match redirect_to {
                        Some((port, true)) => {
                            mssql_mock_tds::MockTdsServer::new_with_redirection_config(
                                "127.0.0.1:0",
                                mssql_mock_tds::RedirectionConfig::enhanced(host, port, "routed"),
                            )
                            .await
                            .unwrap()
                        }
                        Some((port, false)) => mssql_mock_tds::MockTdsServer::new_with_redirection(
                            "127.0.0.1:0",
                            host,
                            port,
                        )
                        .await
                        .unwrap(),
                        None if encrypting => encrypting_mock_server().await,
                        None => mssql_mock_tds::MockTdsServer::new("127.0.0.1:0")
                            .await
                            .unwrap(),
                    };
                    ready_tx
                        .send((server.local_addr().port(), server.connection_store()))
                        .unwrap();
                    let _ = server.run_with_shutdown(shutdown_rx).await;
                });
            });
            let (port, store) = ready_rx.recv().unwrap();
            Self {
                port,
                store,
                shutdown: Some(shutdown_tx),
                thread: Some(thread),
            }
        }

        fn request(&self, depth: Depth, authentication: Authentication) -> Request {
            let mut entra = request(&format!("tcp:127.0.0.1,{}", self.port), depth);
            entra.encrypt = Encrypt::Optional;
            entra.authentication = authentication;
            entra
        }

        /// The logins the server recorded, once there are `count` of them.
        fn logins(&self, count: usize) -> Vec<mssql_mock_tds::ConnectionInfo> {
            for _ in 0..100 {
                let logins: Vec<_> = self.store.blocking_lock().all().values().cloned().collect();
                if logins.len() >= count {
                    return logins;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the server did not record {count} logins");
        }
    }

    impl Drop for EntraServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A login the server redirects is followed, and the report names the
    /// endpoint it was sent to and the connect to it, from a real client
    /// against a gateway that redirects to a backend.
    #[test]
    fn a_real_redirect_is_named_in_the_report() {
        let backend = EntraServer::start();
        let gateway = EntraServer::start_redirecting_to(Some(backend.port));
        let report = run(gateway.request(
            Depth::ConnectionAttempt,
            Authentication::SqlPassword {
                user: "sa".to_string(),
                password: "x".to_string(),
            },
        ));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Passed, "{:#?}", report.checks);
        assert_eq!(attempt.field("redirected"), Some("true"));
        assert_eq!(
            attempt.field("redirectTarget"),
            Some(format!("127.0.0.1:{}", backend.port).as_str())
        );
        assert_eq!(attempt.field("redirectTcp"), Some("connected"));
        let tcp = checked(&report, CheckId::TcpConnect);
        assert_eq!(
            tcp.attempts[0].port, gateway.port,
            "the TCP check is of the gateway"
        );
    }

    /// An access token is sent as sqlcmd sends it, the token file's bytes,
    /// and is never shown.
    #[test]
    fn an_access_token_is_sent_as_sqlcmd_sends_it_and_never_shown() {
        const TOKEN: &str = "eyJ0eXAiOiJKV1QifQ.eyJhdWQiOiJzcWwifQ.Sentinel-signature";
        let file = entra::testing::file_with(&entra::testing::utf16le(TOKEN));
        let server = EntraServer::start();
        let report = run(server.request(Depth::ConnectionAttempt, entra_access_token(&file)));
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.coverage, Coverage::Passed, "{:#?}", report.checks);
        assert_eq!(report.authentication, Some(AuthOutcome::Succeeded));
        assert_eq!(report.exit_code(), 0);
        let logins = server.logins(1);
        assert_eq!(
            logins[0].received_token.as_deref(),
            Some(std::fs::read(&file.0).unwrap().as_slice())
        );
        let text = report::text(&report);
        let json = report::json(&report).unwrap();
        for rendered in [&text, &json] {
            assert!(!rendered.contains("Sentinel"), "{rendered}");
            assert!(!rendered.contains("eyJ0eXAi"), "{rendered}");
        }
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["login"],
            serde_json::json!({ "method": "ActiveDirectoryAccessToken", "outcome": "succeeded" })
        );
    }

    /// A Microsoft Entra method that needs a credential provider for its
    /// token goes as far as the server's request for one: the login is not
    /// evaluated, the execution is partial, and no token, password or user
    /// name is shown.
    #[test]
    fn an_entra_login_that_needs_a_token_stops_at_the_servers_request() {
        let server = EntraServer::start();
        let methods = [entra_password()];
        for authentication in methods.clone() {
            let method = authentication.name().to_string();
            let report = run(server.request(Depth::SessionValidation, authentication));
            let attempt = checked(&report, CheckId::ConnectionAttempt);
            assert_eq!(
                attempt.coverage,
                Coverage::Skipped,
                "{method}: {:#?}",
                report.checks
            );
            assert!(
                matches!(attempt.skip, Some(Skip::NotSupported(_))),
                "{method}"
            );
            assert!(
                attempt
                    .subphases
                    .iter()
                    .any(|p| p.stage == Stage::Prelogin && p.ok == Some(true)),
                "{method}: {attempt:#?}"
            );
            assert!(attempt.subphases.iter().all(|p| p.stage != Stage::Login));
            assert_eq!(
                checked(&report, CheckId::SessionValidation).skip,
                Some(Skip::BlockedBy(CheckId::ConnectionAttempt))
            );
            assert_eq!(report.authentication, Some(AuthOutcome::NotEvaluated));
            assert_eq!(report.execution_status, ExecutionStatus::Partial);
            assert_eq!(report.outcome, DiagnosticOutcome::NotEvaluated);
            assert_eq!(report.exit_code(), 3);
            assert!(report.errors.is_empty(), "{:#?}", report.errors);
            let findings: Vec<String> = report
                .findings
                .iter()
                .map(|f| f.text.render("en-US"))
                .collect();
            assert_eq!(
                findings,
                ["The server asked for a Microsoft Entra token; the login was not evaluated."]
            );
            let limitation = format!(
                "sqlcmd diagnose does not acquire Microsoft Entra tokens yet: with {method} it \
                 checks the connection up to the server's request for a token, and the login is \
                 not evaluated."
            );
            assert!(
                report
                    .limitations
                    .iter()
                    .any(|l| l.render("en-US") == limitation),
                "{:#?}",
                report.limitations
            );
            let text = report::text(&report);
            assert!(
                text.contains("sqlcmd diagnose does not acquire Microsoft Entra tokens yet"),
                "{text}"
            );
            let json = report::json(&report).unwrap();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            let check = value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["check"] == "connectionAttempt")
                .unwrap();
            assert_eq!(check["status"], "skipped", "{json}");
            assert_eq!(check["reason"], "notSupported", "{json}");
            assert_eq!(check["phases"][0]["phase"], "prelogin", "{json}");
            assert_eq!(value["login"]["outcome"], "notEvaluated", "{json}");
            assert_eq!(value["executionStatus"], "partial", "{json}");
            for rendered in [&text, &json] {
                assert!(!rendered.contains("Sentinel"), "{rendered}");
                assert!(!rendered.contains("alice@contoso.com"), "{rendered}");
            }
        }
        // Each login asked for a token from the server, and carried none.
        for login in server.logins(methods.len()) {
            assert!(login.fedauth_workflow.is_some(), "{login:#?}");
            assert_eq!(login.received_token, None, "{login:#?}");
        }
    }

    /// A driver failure that leaves the cause open, after the transport
    /// opened, so `mssql-tds` logs in too, for evidence.
    fn open_driver_failure() -> driver::DriverOutcome {
        driver_failure("08001", 0, "Client unable to establish connection")
    }

    /// With sqlcmd's own driver connection, the attempt that stops at the
    /// transport does not take the access token: the evidence login after the
    /// driver's failure sends it.
    #[test]
    fn the_evidence_login_after_sqlcmds_driver_sends_the_access_token() {
        const TOKEN: &str = "eyJ0eXAiOiJKV1QifQ.eyJhdWQiOiJzcWwifQ.Sentinel-signature";
        let file = entra::testing::file_with(&entra::testing::utf16le(TOKEN));
        let server = EntraServer::start();
        let (hook, calls) = fake_driver(open_driver_failure());
        let mut request = server.request(Depth::ConnectionAttempt, entra_access_token(&file));
        request.driver = Some(hook);
        let report = run(request);
        assert_eq!(calls.lock().unwrap().len(), 1);
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(
            attempt.field("diagnosticClient"),
            Some("connected"),
            "{report:#?}"
        );
        assert_eq!(
            server.logins(1)[0].received_token.as_deref(),
            Some(std::fs::read(&file.0).unwrap().as_slice())
        );
    }

    /// With sqlcmd's own driver connection, the driver logs in with Microsoft
    /// Entra itself. The evidence login, which stops at the server's request
    /// for a token, gives its phases and does not make the run partial or say
    /// the login was not evaluated.
    #[test]
    fn with_sqlcmds_driver_an_entra_password_login_is_the_drivers() {
        let server = EntraServer::start();
        let (hook, _) = fake_driver(open_driver_failure());
        let mut request = server.request(Depth::ConnectionAttempt, entra_password());
        request.driver = Some(hook);
        let report = run(request);
        assert_ne!(
            report.execution_status,
            ExecutionStatus::Partial,
            "{report:#?}"
        );
        let attempt = checked(&report, CheckId::ConnectionAttempt);
        assert_eq!(attempt.field("diagnosticClient"), Some("failed"));
        assert!(
            attempt.subphases.iter().any(|p| p.stage == Stage::Prelogin),
            "{attempt:#?}"
        );
        let text = report::text(&report);
        assert!(!text.contains("Microsoft Entra token"), "{text}");
        assert_eq!(server.logins(1)[0].received_token, None);
    }
}
