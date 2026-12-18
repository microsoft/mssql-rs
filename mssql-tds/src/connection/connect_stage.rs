// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tracing spans for the stages of opening a connection.
//!
//! Each stage of a connection attempt is a span under the [`TARGET`] target,
//! named after the stage. The span is created when the stage starts and closed
//! when it ends. Just before closing, a stage that succeeded records
//! [`OK`]` = true` and one that failed records [`OK`]` = false`, with what the
//! failure was ([`OS_ERROR`], [`ERROR`], ...). A span that closes without
//! [`OK`] was abandoned: the attempt was canceled, or a time limit around the
//! stage dropped it; it neither succeeded nor failed. A stage can run more
//! than once per connection (a TCP connect per resolved address, a second
//! attempt after a redirect or on the next transport).
//!
//! The spans record facts, not interpretations; connection diagnostics read
//! them with a `tracing` layer. Without a subscriber that enables the target,
//! the spans are disabled and cost nothing. The spans are never entered, so
//! events logged during a stage are not attributed to it.

use std::net::SocketAddr;

/// Target of every connect-stage span.
pub const TARGET: &str = "mssql_tds::connect";

/// Name resolution of the server host. Fields: [`HOST`]; [`ADDRESSES`], the
/// addresses found, in the order they are tried, comma-separated (IPv6 ones
/// with their scope, `fe80::1%12`, when they have one); [`SOURCE`], where
/// they came from; on failure [`OS_ERROR`] and [`ERROR`]. Resolving to no
/// address fails without either. When the resolver fails and the DNS cache
/// supplies the addresses, [`SOURCE`] is [`SOURCE_FALLBACK_CACHE`] and
/// [`OS_ERROR`], [`IO_KIND`] and [`ERROR`] record the resolver's error, but
/// the stage succeeds.
pub const DNS: &str = "dns";

/// A TCP connect. Fields: [`ADDRESS`], the address tried (IPv6 with its
/// scope when it has one), and [`PORT`]; on failure [`OS_ERROR`],
/// [`IO_KIND`], [`ERROR`], and [`TIMED_OUT`] when the attempt's own time
/// limit ran out. With MultiSubnetFailover, one span covers resolving the
/// host and racing every address ([`ADDRESS`] is the one that answered
/// first), and no `dns` span is opened; it records [`SOURCE`] as `dns` does
/// once the host resolved. When the DNS cache supplied the addresses, the
/// resolver's error is in [`RESOLVER_OS_ERROR`], [`RESOLVER_IO_KIND`] and
/// [`RESOLVER_ERROR`], so [`OS_ERROR`], [`IO_KIND`] and [`ERROR`] describe
/// only the connect. A diagnostic connection that asks for every
/// address also connects to the addresses after the one that answered, each
/// in a span of its own. On macOS, a Strict (TDS 8.0) connect negotiates TLS
/// too, so its span covers the handshake, and an address that rejects the
/// handshake was reached: its span succeeds and the connect ends.
/// [`INCLUDES_TLS`] distinguishes this combined attempt from a TCP-only connect;
/// its timeout does not establish whether TCP was accepted.
pub const TCP: &str = "tcp";

/// The SQL Server Browser lookup of a named instance. Fields: [`SERVER`],
/// [`INSTANCE`], [`ADDRESSES`] once the server is resolved; [`REQUEST`] when
/// the Browser is asked for something other than the instance's endpoints;
/// on success [`PORT`] and/or [`PIPE`], what the Browser listed for the
/// instance (with [`REQUEST_DAC`], [`PORT`] is the dedicated administrator
/// connection's); on failure [`RESULT`], a stable code:
/// `nameResolutionFailed`, `noAddresses`, `socketFailed`, `sendFailed`,
/// `receiveFailed`, `noAnswer`, `timedOut`, `invalidResponse`, or
/// [`NO_ENDPOINT`]; and [`OS_ERROR`] and [`ERROR`] when there are.
pub const INSTANCE_LOOKUP: &str = "instance_lookup";

/// Opening a named pipe, the pipe shared memory uses, or a LocalDB
/// instance's pipe. Fields: [`KIND`] ([`KIND_NAMED_PIPE`],
/// [`KIND_SHARED_MEMORY`] or [`KIND_LOCALDB`]), [`PIPE`], the pipe's path; on
/// failure [`OS_ERROR`] and [`ERROR`].
pub const PIPE: &str = "pipe";

/// The PRELOGIN exchange. Fields: [`ENCRYPTION`], what was negotiated;
/// [`FED_AUTH_REQUIRED`], the server's answer to whether federated
/// authentication (Microsoft Entra) is required; on failure [`OS_ERROR`] and
/// [`ERROR`].
pub const PRELOGIN: &str = "prelogin";

/// The TLS handshake. On failure: [`OS_ERROR`] and [`ERROR`]. On macOS, a
/// Strict (TDS 8.0) handshake runs within its [`TCP`] stage; the `tls` span
/// that follows that stage records the handshake's result and takes no time.
pub const TLS: &str = "tls";

/// LOGIN7 and the server's response, up to a successful login. Fields:
/// [`REDIRECTED`] when the server routed the login elsewhere, with [`HOST`]
/// and [`PORT`] naming where it sent the client; with integrated
/// authentication, [`PACKAGE`], [`SPN`] once the security context is made,
/// and, once it reports them, [`NEGOTIATED_PACKAGE`],
/// [`NEGOTIATION_COMPLETE`] and [`SPN_RETRY`]; [`AUTHENTICATION`] when the
/// client chose how an `ActiveDirectoryIntegrated` login authenticates; on
/// failure [`OS_ERROR`] and [`ERROR`].
pub const LOGIN: &str = "login";

/// The field the login stage records, as `true`, when the server ended the
/// login with a routing redirect: the client then connects again to the
/// server it names, so the stage ended without failing. It closes without
/// [`OK`]. The stage's [`HOST`] and [`PORT`] are then the server and port
/// the redirect names, not the ones the login was sent to.
pub const REDIRECTED: &str = "redirected";

/// The field a stage records when it ends: `true` when it succeeded, `false`
/// when it failed. A stage that closes without it was abandoned.
pub const OK: &str = "ok";

/// The host name resolved.
pub const HOST: &str = "host";
/// The addresses a name resolved to, comma-separated.
pub const ADDRESSES: &str = "addresses";
/// Where a resolution's addresses came from: [`SOURCE_RESOLVER`] or
/// [`SOURCE_FALLBACK_CACHE`].
pub const SOURCE: &str = "source";
/// The address a TCP connect tried.
pub const ADDRESS: &str = "address";
/// A TCP port: the one connected to, or the one SQL Server Browser listed.
pub const PORT: &str = "port";
/// The server SQL Server Browser was asked on.
pub const SERVER: &str = "server";
/// The named instance looked up.
pub const INSTANCE: &str = "instance";
/// A pipe's path.
pub const PIPE_PATH: &str = "pipe";
/// What a pipe is for.
pub const KIND: &str = "kind";
/// The negotiated encryption.
pub const ENCRYPTION: &str = "encryption";
/// `true` when the server's pre-login answer requires federated
/// authentication (Microsoft Entra).
pub const FED_AUTH_REQUIRED: &str = "fed_auth_required";
/// How an `ActiveDirectoryIntegrated` login authenticated when the client
/// chose, as the ODBC driver does: [`AUTHENTICATION_SSPI`] or
/// [`AUTHENTICATION_ENTRA`].
pub const AUTHENTICATION: &str = "authentication";
/// [`AUTHENTICATION`] of a login made with SSPI (Kerberos off Windows).
pub const AUTHENTICATION_SSPI: &str = "sspi";
/// [`AUTHENTICATION`] of a login made with Microsoft Entra.
pub const AUTHENTICATION_ENTRA: &str = "entra";
/// The SPN integrated authentication requested, in the form the platform
/// takes (SSPI's `service/host:port`, GSSAPI's `service@host`).
pub const SPN: &str = "spn";
/// The security package integrated authentication asked for: SSPI's
/// `Negotiate`, `Kerberos` or `NTLM`, GSSAPI's `Kerberos`, or a custom
/// context provider's. It is recorded before the security context is made,
/// so a context that cannot be made still shows it (a custom provider's only
/// when it names one, with `SecurityContextProvider::requested_package`); one
/// that is made then names its own.
pub const PACKAGE: &str = "package";
/// The package the security context reports negotiating: Negotiate's choice
/// (`Kerberos` or `NTLM`) with SSPI, the mechanism GSSAPI used. While
/// [`NEGOTIATION_COMPLETE`] is `false`, the one being tried.
pub const NEGOTIATED_PACKAGE: &str = "negotiated_package";
/// Whether the security context reports its negotiation complete.
pub const NEGOTIATION_COMPLETE: &str = "negotiation_complete";
/// `true` when the security context gave up the SPN and retried without one,
/// which lets Negotiate fall back to NTLM (Windows, loopback only).
pub const SPN_RETRY: &str = "spn_retry";
/// The operating system's error code, as an integer.
pub const OS_ERROR: &str = "os_error";
/// The `std::io::ErrorKind` of a failed I/O operation, as `Debug` prints it.
pub const IO_KIND: &str = "io_kind";
/// `true` when a TCP connect ran out of its own time limit.
pub const TIMED_OUT: &str = "timed_out";
/// `true` when the TCP stage includes TLS negotiation in its time budget.
pub const INCLUDES_TLS: &str = "includes_tls";
/// The text of the error a stage failed with.
pub const ERROR: &str = "error";
/// On a MultiSubnetFailover [`TCP`] stage whose addresses came from the DNS
/// cache: the resolver's operating-system error code, kept apart from
/// [`OS_ERROR`], which describes the connect.
pub const RESOLVER_OS_ERROR: &str = "resolver_os_error";
/// Like [`RESOLVER_OS_ERROR`]: the resolver error's `std::io::ErrorKind`.
pub const RESOLVER_IO_KIND: &str = "resolver_io_kind";
/// Like [`RESOLVER_OS_ERROR`]: the resolver error's text.
pub const RESOLVER_ERROR: &str = "resolver_error";
/// The stable code of a failed instance lookup.
pub const RESULT: &str = "result";
/// What an [`INSTANCE_LOOKUP`] asked SQL Server Browser for, when not the
/// instance's endpoints: [`REQUEST_DAC`].
pub const REQUEST: &str = "request";

/// [`REQUEST`] for a named instance's dedicated administrator connection
/// port (SSRP's CLNT_UCAST_DAC).
pub const REQUEST_DAC: &str = "dac";

/// [`KIND`] of a named pipe given or found.
pub const KIND_NAMED_PIPE: &str = "namedPipe";
/// [`KIND`] of the pipe shared memory uses.
pub const KIND_SHARED_MEMORY: &str = "sharedMemory";
/// [`KIND`] of a LocalDB instance's pipe.
pub const KIND_LOCALDB: &str = "localDb";

/// [`RESULT`] of an instance lookup that SQL Server Browser answered without
/// an endpoint the client can use.
pub const NO_ENDPOINT: &str = "noEndpoint";

/// [`SOURCE`] of addresses the resolver answered with.
pub const SOURCE_RESOLVER: &str = "resolver";
/// [`SOURCE`] of addresses the DNS cache supplied because the resolver failed:
/// ones an earlier login's server allowed caching for this host.
pub const SOURCE_FALLBACK_CACHE: &str = "fallbackCache";

/// An address as the stages record it: the IP, with its IPv6 scope when it
/// has one (`fe80::1%12`), without the port.
pub(crate) struct ScopedIp<'a>(pub(crate) &'a SocketAddr);

impl std::fmt::Display for ScopedIp<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            SocketAddr::V6(v6) if v6.scope_id() != 0 => write!(f, "{}%{}", v6.ip(), v6.scope_id()),
            address => write!(f, "{}", address.ip()),
        }
    }
}

/// The addresses as [`ADDRESSES`] lists them.
pub(crate) fn address_list(addresses: &[SocketAddr]) -> String {
    addresses
        .iter()
        .map(|address| ScopedIp(address).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Records that `stage` failed with the I/O error `error`.
pub(crate) fn record_io_error(stage: &tracing::Span, error: &std::io::Error) {
    if stage.is_disabled() {
        return;
    }
    record_io_error_fields(stage, error);
    stage.record(OK, false);
}

/// Records that the resolver failed with `error` and `stage` resolved with
/// the DNS cache's addresses instead; the stage records how it ends itself.
pub(crate) fn record_dns_fallback(stage: &tracing::Span, error: &std::io::Error) {
    if stage.is_disabled() {
        return;
    }
    record_io_error_fields(stage, error);
    stage.record(SOURCE, SOURCE_FALLBACK_CACHE);
}

/// [`record_dns_fallback`] for a MultiSubnetFailover [`TCP`] stage, which
/// resolves and connects in one span: the resolver's error goes in the
/// `resolver_*` fields, so a connect that fails afterwards records its own
/// error without the resolver's leaking into it.
pub(crate) fn record_resolver_fallback(stage: &tracing::Span, error: &std::io::Error) {
    if stage.is_disabled() {
        return;
    }
    if let Some(code) = error.raw_os_error() {
        stage.record(RESOLVER_OS_ERROR, code);
    }
    stage.record(RESOLVER_IO_KIND, tracing::field::debug(error.kind()));
    stage.record(RESOLVER_ERROR, tracing::field::display(error));
    stage.record(SOURCE, SOURCE_FALLBACK_CACHE);
}

fn record_io_error_fields(stage: &tracing::Span, error: &std::io::Error) {
    if let Some(code) = error.raw_os_error() {
        stage.record(OS_ERROR, code);
    }
    stage.record(IO_KIND, tracing::field::debug(error.kind()));
    stage.record(ERROR, tracing::field::display(error));
}

/// Records that `stage` failed with `error`.
pub(crate) fn record_error(stage: &tracing::Span, error: &crate::error::Error) {
    if stage.is_disabled() {
        return;
    }
    if let crate::error::Error::Io(io) = error {
        record_io_error(stage, io);
        return;
    }
    stage.record(ERROR, tracing::field::display(error));
    stage.record(OK, false);
}

/// The certificate the server presented in the TLS handshake, as far as the
/// TLS stack gave it up: recorded after a handshake that completed, whether
/// the stack validated it or the connection accepted it unvalidated, and when a
/// pinned certificate (`ServerCertificate`) is compared. A handshake the stack
/// rejected before it exposed the certificate has no such stage. Fields:
/// [`SUBJECT`], [`SAN`], [`NOT_BEFORE`] and [`NOT_AFTER`] (the validity, in
/// seconds since the Unix epoch), [`EXPECTED_NAME`] (the name the certificate
/// had to carry), [`NAME_MATCHES`] (whether it carries it), [`CHAIN_VALIDATED`]
/// and [`NAME_VALIDATED`] (whether the TLS stack checked the trust chain and the
/// name, or the connection accepted any), [`PINNED`] (a pinned certificate is
/// compared instead, which checks neither), and [`OK`]: `false` when the
/// certificate could not be read. It opens and closes at once.
pub const CERTIFICATE: &str = "certificate";
/// The certificate's subject distinguished name.
pub const SUBJECT: &str = "subject";
/// The DNS names and IP addresses of the certificate's subject alternative
/// name, comma-separated.
pub const SAN: &str = "san";
/// The start of the certificate's validity, in seconds since the Unix epoch.
pub const NOT_BEFORE: &str = "not_before";
/// The end of the certificate's validity, in seconds since the Unix epoch.
pub const NOT_AFTER: &str = "not_after";
/// The name the certificate had to carry: the server's, or `-F`'s.
pub const EXPECTED_NAME: &str = "expected_name";
/// `true` when the certificate names [`EXPECTED_NAME`], whether or not the
/// connection checked it.
pub const NAME_MATCHES: &str = "name_matches";
/// `true` when the TLS stack validated the certificate's trust chain.
pub const CHAIN_VALIDATED: &str = "chain_validated";
/// `true` when the TLS stack validated that the certificate names the server.
pub const NAME_VALIDATED: &str = "name_validated";
/// `true` when the connection compares the certificate to a pinned one
/// (`ServerCertificate`) instead of validating its chain and name.
pub const PINNED: &str = "pinned";

/// What the TLS stack checked of the certificate it was given, for the
/// `certificate` stage.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CertificateChecks {
    /// The stack validated the trust chain.
    pub(crate) chain_validated: bool,
    /// The stack validated that the certificate names the server.
    pub(crate) name_validated: bool,
    /// A pinned certificate (`ServerCertificate`) is compared instead.
    pub(crate) pinned: bool,
}

/// The `certificate` stage for the certificate the server presents, to be
/// validated against the name it keeps. Disabled (and so cheap) unless
/// something listens: check [`CertificateStage::is_disabled`] before fetching
/// the certificate, then give it to [`CertificateStage::record`].
pub(crate) struct CertificateStage<'a> {
    span: tracing::Span,
    expected_name: &'a str,
}

/// Opens the `certificate` stage for a certificate that has to name
/// `expected_name`.
pub(crate) fn certificate_stage(
    expected_name: &str,
    checks: CertificateChecks,
) -> CertificateStage<'_> {
    let span = tracing::info_span!(
        target: TARGET,
        CERTIFICATE,
        subject = tracing::field::Empty,
        san = tracing::field::Empty,
        not_before = tracing::field::Empty,
        not_after = tracing::field::Empty,
        expected_name = %expected_name,
        name_matches = tracing::field::Empty,
        chain_validated = checks.chain_validated,
        name_validated = checks.name_validated,
        pinned = checks.pinned,
        ok = tracing::field::Empty
    );
    CertificateStage {
        span,
        expected_name,
    }
}

impl CertificateStage<'_> {
    /// Whether nothing listens, so the certificate need not be fetched.
    pub(crate) fn is_disabled(&self) -> bool {
        self.span.is_disabled()
    }

    /// Records what the DER certificate `der` says.
    pub(crate) fn record(&self, der: &[u8]) {
        if self.is_disabled() {
            return;
        }
        let Some(certificate) =
            crate::connection::transport::certificate_validator::CertificateSummary::from_der(der)
        else {
            self.record_unreadable();
            return;
        };
        self.span.record(SUBJECT, certificate.subject.as_str());
        self.span.record(SAN, certificate.names_list().as_str());
        self.span.record(NOT_BEFORE, certificate.not_before);
        self.span.record(NOT_AFTER, certificate.not_after);
        self.span
            .record(NAME_MATCHES, certificate.names(self.expected_name));
        self.span.record(OK, true);
    }

    /// Records that the handshake completed but the certificate could not be
    /// fetched or read.
    pub(crate) fn record_unreadable(&self) {
        self.span.record(OK, false);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! A subscriber that records the connect stages, for the tests that pin
    //! the stage names and fields.

    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Metadata, Subscriber};

    /// A stage as recorded: its name and every field it recorded, as text.
    #[derive(Clone, Debug)]
    pub(crate) struct Recorded {
        pub(crate) name: &'static str,
        pub(crate) fields: BTreeMap<&'static str, String>,
        pub(crate) closed: bool,
    }

    impl Recorded {
        pub(crate) fn field(&self, name: &str) -> Option<&str> {
            self.fields.get(name).map(String::as_str)
        }
    }

    struct Fields<'a>(&'a mut BTreeMap<&'static str, String>);

    impl Visit for Fields<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name(), value.to_string());
        }
    }

    /// Records every connect-stage span, in creation order.
    #[derive(Clone, Default)]
    pub(crate) struct StageLog {
        spans: Arc<Mutex<Vec<Recorded>>>,
    }

    impl StageLog {
        pub(crate) fn stages(&self) -> Vec<Recorded> {
            self.spans.lock().unwrap().clone()
        }

        /// The stages named `name`.
        pub(crate) fn named(&self, name: &str) -> Vec<Recorded> {
            self.stages()
                .into_iter()
                .filter(|s| s.name == name)
                .collect()
        }
    }

    impl Subscriber for StageLog {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.is_span() && metadata.target() == super::TARGET
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let mut fields = BTreeMap::new();
            attrs.record(&mut Fields(&mut fields));
            let mut spans = self.spans.lock().unwrap();
            spans.push(Recorded {
                name: attrs.metadata().name(),
                fields,
                closed: false,
            });
            Id::from_u64(spans.len() as u64)
        }

        fn record(&self, span: &Id, values: &Record<'_>) {
            let mut spans = self.spans.lock().unwrap();
            let index = usize::try_from(span.into_u64()).unwrap() - 1;
            values.record(&mut Fields(&mut spans[index].fields));
        }

        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}

        fn try_close(&self, span: Id) -> bool {
            let mut spans = self.spans.lock().unwrap();
            let index = usize::try_from(span.into_u64()).unwrap() - 1;
            spans[index].closed = true;
            true
        }
    }

    #[test]
    fn an_io_failure_records_what_the_operating_system_said() {
        let log = StageLog::default();
        tracing::subscriber::with_default(log.clone(), || {
            let stage = tracing::info_span!(
                target: super::TARGET,
                super::TCP,
                address = "::1",
                port = 1433u16,
                ok = tracing::field::Empty,
                os_error = tracing::field::Empty,
                io_kind = tracing::field::Empty,
                timed_out = tracing::field::Empty,
                error = tracing::field::Empty
            );
            super::record_io_error(&stage, &std::io::Error::from_raw_os_error(10061));
        });
        let tcp = &log.named(super::TCP)[0];
        assert_eq!(tcp.field(super::OK), Some("false"));
        assert_eq!(tcp.field(super::OS_ERROR), Some("10061"));
        assert!(tcp.field(super::IO_KIND).is_some());
        assert!(tcp.field(super::ERROR).is_some());
        assert!(tcp.closed);
    }

    /// A MultiSubnetFailover stage that resolved from the DNS cache and then
    /// failed to connect: the connect's error is the stage's, and the
    /// resolver's stays in its own fields.
    #[test]
    fn a_failed_parallel_connect_keeps_the_resolver_error_apart() {
        let log = StageLog::default();
        tracing::subscriber::with_default(log.clone(), || {
            let stage = tracing::info_span!(
                target: super::TARGET,
                super::TCP,
                address = tracing::field::Empty,
                port = 1433u16,
                source = tracing::field::Empty,
                os_error = tracing::field::Empty,
                io_kind = tracing::field::Empty,
                error = tracing::field::Empty,
                resolver_os_error = tracing::field::Empty,
                resolver_io_kind = tracing::field::Empty,
                resolver_error = tracing::field::Empty,
                ok = tracing::field::Empty
            );
            super::record_resolver_fallback(&stage, &std::io::Error::from_raw_os_error(11001));
            super::record_error(
                &stage,
                &crate::error::Error::ConnectionError("all parallel attempts failed".into()),
            );
        });
        let tcp = &log.named(super::TCP)[0];
        assert_eq!(tcp.field(super::OK), Some("false"));
        assert_eq!(tcp.field(super::SOURCE), Some(super::SOURCE_FALLBACK_CACHE));
        assert_eq!(tcp.field(super::RESOLVER_OS_ERROR), Some("11001"));
        assert!(tcp.field(super::RESOLVER_IO_KIND).is_some());
        assert!(tcp.field(super::RESOLVER_ERROR).is_some());
        assert_eq!(
            tcp.field(super::OS_ERROR),
            None,
            "the resolver's code leaked"
        );
        assert_eq!(
            tcp.field(super::IO_KIND),
            None,
            "the resolver's kind leaked"
        );
        let error = tcp.field(super::ERROR).expect("the connect's error");
        assert!(error.contains("all parallel attempts failed"), "{error}");
    }

    #[test]
    fn a_scoped_address_keeps_its_scope() {
        let scoped: std::net::SocketAddr = "[fe80::1%12]:1433".parse().unwrap();
        assert_eq!(super::ScopedIp(&scoped).to_string(), "fe80::1%12");
        let plain: std::net::SocketAddr = "10.0.0.1:1433".parse().unwrap();
        assert_eq!(
            super::address_list(&[plain, scoped]),
            "10.0.0.1, fe80::1%12"
        );
    }

    /// The server's certificate is a stage of its own, with what it names and
    /// when it is valid, and whether the TLS stack checked it; an unreadable
    /// one fails the stage; and with nothing listening it costs nothing.
    #[test]
    fn the_certificate_stage_records_what_the_certificate_says() {
        use crate::connection::transport::certificate_validator::tests::TEST_CERTIFICATE;

        let log = StageLog::default();
        tracing::subscriber::with_default(log.clone(), || {
            let checks = |chain_validated, name_validated, pinned| super::CertificateChecks {
                chain_validated,
                name_validated,
                pinned,
            };
            super::certificate_stage("db01.contoso.com", checks(true, false, true))
                .record(TEST_CERTIFICATE);
            super::certificate_stage("db02.contoso.com", checks(false, false, false))
                .record(TEST_CERTIFICATE);
            super::certificate_stage("db01.contoso.com", checks(true, true, true))
                .record(b"not a certificate");
            // A certificate the stack did not give up is recorded as unread.
            super::certificate_stage("db01.contoso.com", checks(true, true, false))
                .record_unreadable();
        });
        let stages = log.named(super::CERTIFICATE);
        assert_eq!(stages.len(), 4, "{stages:#?}");
        let named = &stages[0];
        assert_eq!(named.field(super::OK), Some("true"), "{named:#?}");
        assert!(
            named
                .field(super::SUBJECT)
                .unwrap()
                .contains("CN=db01.contoso.com")
        );
        assert_eq!(
            named.field(super::SAN),
            Some("db01.contoso.com, *.wild.example.net, 10.1.2.3")
        );
        assert_eq!(named.field(super::NOT_BEFORE), Some("1577836800"));
        assert_eq!(named.field(super::NOT_AFTER), Some("1893456000"));
        assert_eq!(named.field(super::EXPECTED_NAME), Some("db01.contoso.com"));
        assert_eq!(named.field(super::NAME_MATCHES), Some("true"));
        assert_eq!(named.field(super::CHAIN_VALIDATED), Some("true"));
        assert_eq!(named.field(super::NAME_VALIDATED), Some("false"));
        assert_eq!(named.field(super::PINNED), Some("true"));
        assert_eq!(stages[1].field(super::NAME_MATCHES), Some("false"));
        assert_eq!(stages[2].field(super::OK), Some("false"));
        assert_eq!(stages[2].field(super::SUBJECT), None);
        assert_eq!(stages[3].field(super::OK), Some("false"));

        // Whatever is listening, an unreadable certificate is not a panic.
        super::certificate_stage(
            "db01.contoso.com",
            super::CertificateChecks {
                chain_validated: true,
                name_validated: true,
                pinned: false,
            },
        )
        .record(b"not a certificate");
    }
}
