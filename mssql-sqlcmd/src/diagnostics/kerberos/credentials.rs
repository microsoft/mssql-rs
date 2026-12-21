// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The caller's own Kerberos credentials, read where its Kerberos library or
//! Windows keeps them, without asking a KDC for anything: whose they are,
//! whether a ticket-granting ticket is valid, expired or absent, and the
//! service ticket for the SPN, with the encryption types each ticket has.
//!
//! Only the caller's own: a credentials cache is the one its Kerberos library
//! uses (`KRB5CCNAME`, else the configured default), and a logon session is
//! the process's. No key is read, and no ticket is requested, renewed or
//! removed. A ticket's encryption types are its own, not every type its
//! account allows.

use std::time::{SystemTime, UNIX_EPOCH};

use super::super::redact::Category;
use super::super::{CheckId, ErrorRecord, Field, LocalizedArg, LocalizedText};
use super::ber::{element, field, integer};
use super::{hex, krb5_error_name};

/// Where the credentials are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Store {
    /// A credentials cache (Linux, macOS).
    #[cfg_attr(not(unix), allow(dead_code))]
    Cache {
        /// Its type as the Kerberos library names it (`FILE`, `DIR`, `KCM`,
        /// `KEYRING`), when known.
        kind: Option<String>,
        /// The file it is, for a `FILE` or `DIR` cache.
        path: Option<String>,
        /// Whether `KRB5CCNAME` named it, rather than the configured default.
        named: bool,
    },
    /// The process's logon session (Windows), which keeps the tickets it
    /// gets, with what Windows said of it.
    #[cfg_attr(not(windows), allow(dead_code))]
    LogonSession(Option<Logon>),
}

/// The Windows logon session the process runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Logon {
    /// Its `SECURITY_LOGON_TYPE`.
    pub(crate) kind: u32,
    /// The package that authenticated it: `Kerberos`, `NTLM`, `CloudAP`...
    pub(crate) package: String,
    /// `DOMAIN\user`.
    pub(crate) account: String,
    /// The DNS name of its account's domain, else its UPN's suffix; empty
    /// for a local account. Of a network-only session (`runas /netonly`),
    /// the account that started it, not the one its network credentials
    /// are.
    pub(crate) domain: String,
}

/// `SECURITY_LOGON_TYPE`'s `NewCredentials` (`runas /netonly`).
pub(crate) const NEW_CREDENTIALS_LOGON: u32 = 9;

/// What the ticket-granting ticket, or the cache it would be in, came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// A ticket-granting ticket that had not expired.
    Valid,
    /// One that had.
    Expired,
    /// One flagged invalid: postdated, and not validated yet.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    NotYetValid,
    /// The cache, or the logon session, held none.
    NoTicket,
    /// There was no cache.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NoCache,
    /// The cache, or the logon session's tickets, could not be read.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    Unreadable,
    /// No Kerberos library to read the cache with.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unavailable,
    /// The cache is not read on this platform (macOS).
    #[cfg_attr(not(unix), allow(dead_code))]
    NotRead,
    /// The cache is a thread keyring (`KEYRING:thread:`), which only the
    /// thread that holds it can read: not the one reading the credentials.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ThreadKeyring,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Expired => "expired",
            Self::NotYetValid => "notYetValid",
            Self::NoTicket | Self::NoCache => "absent",
            Self::Unreadable => "unreadable",
            Self::Unavailable => "unavailable",
            Self::NotRead | Self::ThreadKeyring => "notChecked",
        }
    }
}

/// The ticket flag (RFC 4120) a KDC sets on a postdated ticket until it is
/// validated: a service rejects the ticket while it is set. MIT krb5's
/// `TKT_FLG_INVALID` and Windows' `KERB_TICKET_FLAGS_invalid` alike.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(crate) const TICKET_FLAG_INVALID: u32 = 0x0100_0000;

/// A ticket, without its key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ticket {
    /// When it ends, in seconds since the Unix epoch.
    pub(crate) ends: Option<i64>,
    /// Whether it had ended when it was read.
    pub(crate) expired: bool,
    /// Whether it is flagged invalid ([`TICKET_FLAG_INVALID`]).
    pub(crate) invalid: bool,
    /// Its own encryption type: the type of its service's key.
    pub(crate) encryption: Option<i32>,
    /// Its session key's encryption type.
    pub(crate) session_key: Option<i32>,
    /// The version of the service key it is encrypted with.
    pub(crate) key_version: Option<u32>,
}

impl Ticket {
    /// Whether a login can present it: neither ended nor flagged invalid.
    pub(crate) fn usable(&self) -> bool {
        !self.expired && !self.invalid
    }
}

/// A ticket as a cache or logon session lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(crate) struct Listed {
    /// The principal it is for, `name@REALM`.
    pub(crate) client: String,
    /// Its service's principal, `service/host[:port]@REALM`.
    pub(crate) server: String,
    pub(crate) ticket: Ticket,
}

/// Why the credentials could not be read: the code, and the words of what
/// gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The Kerberos library's error code.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Krb5 { code: i32, message: Option<String> },
    /// The NTSTATUS a Windows LSA call that lists the logon session's tickets
    /// ended with.
    #[cfg_attr(not(windows), allow(dead_code))]
    Lsa { status: i32 },
    /// The system error that kept the thread reading them from taking on the
    /// identity of the thread the login ran on (Windows).
    Identity { code: i32 },
}

impl Failure {
    /// The code that says the most, as its symbolic name or in hex; a
    /// system error, labeled as the report labels the operating system's.
    fn code(&self) -> LocalizedText {
        let system_error_label = |code: i32| {
            LocalizedText::new(
                "diagnose.error_id.system_error",
                format!("system error {code}"),
                vec![("number", code.to_string())],
            )
        };
        match self {
            Self::Krb5 { code, .. } if system_error(*code) => system_error_label(*code),
            Self::Identity { code } => system_error_label(*code),
            Self::Krb5 { code, .. } => LocalizedText::literal(
                krb5_error_name(*code).map_or_else(|| hex(*code), str::to_string),
            ),
            Self::Lsa { status } => LocalizedText::literal(
                ntstatus_name(*status).map_or_else(|| hex(*status), str::to_string),
            ),
        }
    }
}

/// The NTSTATUS values a ticket or logon-session query can end with.
const NTSTATUS: &[(i32, &str)] = &[
    (0xC000_0022_u32 as i32, "STATUS_ACCESS_DENIED"),
    (0xC000_005F_u32 as i32, "STATUS_NO_SUCH_LOGON_SESSION"),
    (0xC000_009A_u32 as i32, "STATUS_INSUFFICIENT_RESOURCES"),
    (0xC000_00BB_u32 as i32, "STATUS_NOT_SUPPORTED"),
    (0xC000_00FE_u32 as i32, "STATUS_NO_SUCH_PACKAGE"),
];

fn ntstatus_name(status: i32) -> Option<&'static str> {
    NTSTATUS
        .iter()
        .find(|(code, _)| *code == status)
        .map(|(_, name)| *name)
}

/// The caller's Kerberos credentials, as they were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) store: Store,
    pub(crate) state: State,
    /// Whose they are: the cache's principal or, on Windows, the
    /// ticket-granting ticket's client.
    pub(crate) principal: Option<String>,
    pub(crate) tgt: Option<Ticket>,
    /// The service ticket for the SPN, when an SPN was known: `Some(None)`
    /// when none was found.
    pub(crate) service_ticket: Option<Option<Ticket>>,
    /// Whether, with none found for a host-based SPN (`service@host`), a
    /// ticket for the same service on another host name was: the Kerberos
    /// library can canonicalize such an SPN's host name before asking.
    pub(crate) service_ticket_for_another_host: bool,
    /// Whether, with no valid one for the SPN itself, a valid ticket for its
    /// service on another host name was cached, which the login may have used
    /// after canonicalizing the host name.
    pub(crate) valid_ticket_for_another_host: bool,
    /// Whether, with the ticket-granting ticket shown not usable, a usable
    /// one for another realm was cached: a login to a server in that realm
    /// can get its service ticket with it.
    pub(crate) usable_tgt_for_another_realm: bool,
    /// Whether, with no SPN known and the ticket-granting ticket shown not
    /// usable, a usable ticket for SQL Server's service was cached, which
    /// the login may have used.
    pub(crate) usable_service_ticket_spn_unknown: bool,
    /// Whether, with the ticket-granting ticket shown not usable, a usable
    /// ticket for SQL Server's service (`MSSQLSvc`) was cached, whatever its
    /// host or port: a login whose SPN is not known, such as sqlcmd's own
    /// driver's, may have presented it.
    pub(crate) usable_service_ticket: bool,
    /// The other caches with a principal in the collection this cache is the
    /// primary one of (`DIR`, `KCM`, `KEYRING`): for a login that does not
    /// name its credentials, the Kerberos library can choose one of those
    /// for the server instead.
    pub(crate) other_caches: usize,
    /// Why the collection's other caches could not all be listed: any of
    /// them may hold the credentials the library chose.
    pub(crate) collection_failure: Option<Failure>,
    pub(crate) failure: Option<Failure>,
}

impl Credentials {
    /// Nothing read from `store` but `state`.
    pub(crate) fn new(store: Store, state: State) -> Self {
        Self {
            store,
            state,
            principal: None,
            tgt: None,
            service_ticket: None,
            service_ticket_for_another_host: false,
            valid_ticket_for_another_host: false,
            usable_tgt_for_another_realm: false,
            usable_service_ticket_spn_unknown: false,
            usable_service_ticket: false,
            other_caches: 0,
            collection_failure: None,
            failure: None,
        }
    }

    /// Credentials not read because the thread reading them could not take
    /// on the identity of the thread the login ran on: `code`, the system
    /// error that kept it.
    pub(crate) fn not_read_as_caller(logon_session: bool, code: i32) -> Self {
        let store = if logon_session {
            Store::LogonSession(None)
        } else {
            Store::Cache {
                kind: None,
                path: None,
                named: false,
            }
        };
        let mut credentials = Self::new(store, State::Unreadable);
        credentials.failure = Some(Failure::Identity { code });
        credentials
    }

    /// The realm of credentials a Kerberos bind can use: a valid
    /// ticket-granting ticket's principal's; from a Windows logon session,
    /// its principal's whatever the ticket's state, as Windows gets the
    /// tickets a bind needs, or, with no ticket, its account's domain. A
    /// network-only session (`runas /netonly`) has none without a ticket:
    /// Windows reports the account that started it, and its network
    /// credentials are another's.
    pub(crate) fn bindable_realm(&self) -> Option<&str> {
        match &self.store {
            Store::LogonSession(logon) => self
                .principal
                .as_deref()
                .and_then(principal_realm)
                .or_else(|| {
                    logon
                        .as_ref()
                        .filter(|logon| logon.kind != NEW_CREDENTIALS_LOGON)
                        .map(|logon| logon.domain.as_str())
                        .filter(|domain| !domain.is_empty())
                }),
            Store::Cache { .. } if self.state == State::Valid => {
                principal_realm(self.principal.as_deref()?)
            }
            Store::Cache { .. } => None,
        }
    }

    /// Whether the realm of the credentials a bind would use cannot be
    /// known: a network-only logon session's (`runas /netonly`) before
    /// Windows got a ticket for them.
    pub(crate) fn realm_unknown(&self) -> bool {
        matches!(&self.store, Store::LogonSession(Some(logon)) if logon.kind == NEW_CREDENTIALS_LOGON)
            && self.bindable_realm().is_none()
    }

    /// Whether the cache is not read on this platform (macOS).
    pub(crate) fn not_read(&self) -> bool {
        self.state == State::NotRead
    }

    /// From the tickets listed: the ticket-granting ticket for the client's
    /// own realm, else one for another realm, and the service ticket for
    /// `spn`. Where several match, a usable one before others, and the one
    /// that ends last. A cache's tickets for another client than its
    /// principal are not the ones a login as that principal presents.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    pub(crate) fn read_tickets(&mut self, tickets: &[Listed], spn: Option<&str>) {
        let own: Vec<Listed>;
        let tickets = match self.principal.as_deref() {
            Some(principal) => {
                own = tickets
                    .iter()
                    .filter(|t| t.client == principal)
                    .cloned()
                    .collect();
                own.as_slice()
            }
            None => tickets,
        };
        let realm = self
            .principal
            .as_deref()
            .or_else(|| tickets.first().map(|t| t.client.as_str()))
            .and_then(|principal| principal.rsplit_once('@'))
            .map(|(_, realm)| realm.to_string());
        let own_realm = |t: &Listed| {
            tgs_realm(&t.server)
                .zip(realm.as_deref())
                .is_some_and(|(granted, own)| same_name(granted, own))
        };
        let tgs = |t: &Listed| tgs_realm(&t.server).is_some();
        let tgt = last(tickets, |t| own_realm(t) && t.ticket.usable())
            .or_else(|| last(tickets, own_realm))
            .or_else(|| last(tickets, |t| tgs(t) && t.ticket.usable()))
            .or_else(|| last(tickets, tgs));
        self.usable_tgt_for_another_realm = tgt.is_some_and(|t| !t.ticket.usable())
            && tickets.iter().any(|t| tgs(t) && t.ticket.usable());
        self.usable_service_ticket = tgt.is_none_or(|t| !t.ticket.usable())
            && tickets
                .iter()
                .any(|t| for_sql_server(&t.server) && t.ticket.usable());
        self.usable_service_ticket_spn_unknown = spn.is_none() && self.usable_service_ticket;
        match tgt {
            Some(tgt) => {
                if self.principal.is_none() {
                    self.principal = Some(tgt.client.clone());
                }
                self.tgt = Some(tgt.ticket);
                self.state = if tgt.ticket.expired {
                    State::Expired
                } else if tgt.ticket.invalid {
                    State::NotYetValid
                } else {
                    State::Valid
                };
            }
            None => self.state = State::NoTicket,
        }
        if let Some(spn) = spn {
            let found = last(tickets, |t| names_spn(&t.server, spn) && t.ticket.usable())
                .or_else(|| last(tickets, |t| names_spn(&t.server, spn)))
                .map(|t| t.ticket);
            let elsewhere: Vec<&Listed> = tickets
                .iter()
                .filter(|t| for_another_host(&t.server, spn))
                .collect();
            self.service_ticket_for_another_host = found.is_none() && !elsewhere.is_empty();
            self.valid_ticket_for_another_host = elsewhere.iter().any(|t| t.ticket.usable());
            self.service_ticket = Some(found);
        }
    }

    /// The check's fields. `kerberosTicketCache` keeps what it reported
    /// before the credentials were read: whether a cache was `found` or
    /// `notFound`, `unverified` when it could not be read, `notChecked` where
    /// it is not read, and `notApplicable` on Windows.
    pub(crate) fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        match &self.store {
            Store::Cache { kind, path, named } => {
                fields.push(Field::plain(
                    "kerberosTicketCache",
                    match self.state {
                        State::NoCache => "notFound",
                        State::Unreadable | State::Unavailable => "unverified",
                        State::NotRead | State::ThreadKeyring => "notChecked",
                        State::Valid | State::Expired | State::NotYetValid | State::NoTicket => {
                            "found"
                        }
                    },
                ));
                fields.push(Field::plain(
                    "kerberosCredentialsSource",
                    if *named { "KRB5CCNAME" } else { "defaultCache" },
                ));
                if let Some(kind) = kind {
                    fields.push(Field::plain("kerberosCacheType", kind.clone()));
                }
                if let Some(path) = path {
                    fields.push(Field::identifier(
                        "kerberosCache",
                        path.clone(),
                        Category::Path,
                    ));
                }
            }
            Store::LogonSession(logon) => {
                fields.push(Field::plain("kerberosTicketCache", "notApplicable"));
                fields.push(Field::plain("kerberosCredentialsSource", "logonSession"));
                if let Some(logon) = logon {
                    fields.push(Field::plain("logonType", logon_type_name(logon.kind)));
                    fields.push(Field::plain("logonPackage", logon.package.clone()));
                    if !logon.account.is_empty() {
                        fields.push(Field::identifier(
                            "logonAccount",
                            logon.account.clone(),
                            Category::User,
                        ));
                    }
                }
            }
        }
        fields.push(Field::plain("ticketGrantingTicket", self.state.name()));
        if let Some(principal) = &self.principal {
            fields.push(Field::identifier(
                "kerberosPrincipal",
                principal.clone(),
                Category::User,
            ));
        }
        if let Some(tgt) = &self.tgt {
            if let Some(ends) = tgt.ends {
                fields.push(Field::plain("tgtEndTime", utc_text(ends)));
            }
            encryption_fields(&mut fields, tgt, "tgtEncryptionType", "tgtSessionKeyType");
        }
        if let Some(service) = &self.service_ticket {
            fields.push(Field::plain(
                "serviceTicket",
                if service.is_some() {
                    "found"
                } else {
                    "notFound"
                },
            ));
            if let Some(ticket) = service {
                encryption_fields(
                    &mut fields,
                    ticket,
                    "serviceTicketEncryptionType",
                    "serviceTicketSessionKeyType",
                );
                if let Some(version) = ticket.key_version {
                    fields.push(Field::plain("serviceTicketKeyVersion", version.to_string()));
                }
            }
        }
        fields
    }

    /// What the credentials could not show.
    pub(crate) fn limitations(&self) -> Vec<LocalizedText> {
        let mut limitations = Vec::new();
        let logon_session = matches!(self.store, Store::LogonSession(_));
        match self.state {
            State::Unreadable => {
                let code = self
                    .failure
                    .as_ref()
                    .map_or_else(|| LocalizedText::literal("unknown"), Failure::code);
                limitations.push(LocalizedText::new_with_args(
                    "diagnose.limitation.kerberos_credentials_unreadable",
                    format!(
                        "The Kerberos credentials could not be read ({}), so whether a valid \
                         ticket was available is not known.",
                        code.render("en-US")
                    ),
                    vec![LocalizedArg::localized_text("code", &code)],
                ));
            }
            State::Unavailable => limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_library_unavailable",
                "The Kerberos library could not be loaded, so the credentials cache was not read.",
                vec![],
            )),
            State::NotRead => limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_cache_not_read",
                "The Kerberos credentials cache is not read on this platform, so whether a valid \
                 ticket was available is not known.",
                vec![],
            )),
            State::ThreadKeyring => limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_thread_keyring_not_read",
                "The Kerberos credentials cache is a thread keyring, which only the thread that \
                 holds it can read, and diagnose reads the credentials on a thread of its own, so \
                 whether a valid ticket was available is not known.",
                vec![],
            )),
            State::Valid
            | State::Expired
            | State::NotYetValid
            | State::NoTicket
            | State::NoCache => {}
        }
        if self.other_caches > 0 {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_cache_collection",
                "The Kerberos credentials shown are those of the primary cache of a collection \
                 that holds other caches: the Kerberos library can choose one of those for the \
                 server, so which credentials the login used is not known.",
                vec![],
            ));
        }
        if let Some(failure) = &self.collection_failure {
            let code = failure.code();
            limitations.push(LocalizedText::new_with_args(
                "diagnose.limitation.kerberos_cache_collection_unlisted",
                format!(
                    "The other caches of the Kerberos credentials cache collection could not all \
                     be listed ({}): the Kerberos library can choose one of those for the \
                     server, so which credentials the login used is not known.",
                    code.render("en-US")
                ),
                vec![LocalizedArg::localized_text("code", &code)],
            ));
        }
        if logon_session && matches!(self.state, State::NoTicket | State::Expired) {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_tickets_on_demand",
                "Windows requests Kerberos tickets when they are needed, with the logon \
                 session's credentials: a logon session without a valid ticket-granting ticket \
                 cached can still get one.",
                vec![],
            ));
        }
        if let Store::LogonSession(Some(logon)) = &self.store
            && logon.kind == NEW_CREDENTIALS_LOGON
        {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_new_credentials_logon",
                "The process runs in a NewCredentials logon session (runas /netonly): the logon \
                 account shown is the local one, and network logins use the credentials given \
                 for the network.",
                vec![],
            ));
        }
        if self.usable_tgt_for_another_realm {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_tgt_for_another_realm",
                "The cache holds a valid ticket-granting ticket for another realm, which a login \
                 to a server in that realm can use: the client's own ticket-granting ticket not \
                 being valid does not show that the login had no Kerberos credentials.",
                vec![],
            ));
        }
        if self.usable_service_ticket_spn_unknown {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_spn_unknown_service_ticket",
                "The SPN the login requested is not known, and the cache holds a valid service \
                 ticket, which the login may have used: the client not having a valid \
                 ticket-granting ticket does not show that the login had no Kerberos \
                 credentials.",
                vec![],
            ));
        }
        if self.service_ticket_for_another_host {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_spn_host_canonicalized",
                "The cache holds a ticket for the SPN's service on another host name: the \
                 Kerberos library can canonicalize a host-based SPN's host name \
                 (dns_canonicalize_hostname and rdns in krb5.conf), so the SPN's service ticket \
                 may be that one.",
                vec![],
            ));
        }
        let encryption_shown = self
            .tgt
            .iter()
            .chain(self.service_ticket.iter().flatten())
            .any(|t| t.encryption.is_some() || t.session_key.is_some());
        if encryption_shown {
            limitations.push(LocalizedText::new(
                "diagnose.limitation.kerberos_etypes_of_tickets",
                "The encryption types shown are those of the tickets found; they do not show \
                 every type the account, the service or the KDC allows.",
                vec![],
            ));
        }
        limitations
    }

    /// The error-chain records of a read that failed, or of a collection
    /// whose other caches could not all be listed: the Kerberos library's own
    /// words, or, for the Windows LSA, what did not happen, with its status
    /// as the code.
    pub(crate) fn records(&self, check: CheckId) -> Vec<ErrorRecord> {
        self.failure
            .iter()
            .chain(&self.collection_failure)
            .map(|failure| match failure {
                Failure::Krb5 { code, message } => kerberos_record(check, *code, message),
                Failure::Lsa { status } => {
                    let mut record = ErrorRecord::new("lsa", check, String::new());
                    record.message = LocalizedText::new(
                        "diagnose.error.lsa_tickets_not_returned",
                        "Windows did not return the logon session's Kerberos tickets.",
                        vec![],
                    );
                    record.code = ntstatus_name(*status).map(str::to_string);
                    record.native_error = Some(*status);
                    record
                }
                Failure::Identity { code } => {
                    // The read's own record, labeled by its system error: an
                    // `os` record on the attempt would read as the
                    // connection's I/O failing.
                    let mut record = ErrorRecord::new("kerberos", check, String::new());
                    record.message = LocalizedText::new(
                        "diagnose.error.kerberos_caller_identity",
                        "The Kerberos credentials could not be read as the client the calling \
                         thread impersonates.",
                        vec![],
                    );
                    record.os_error = Some(*code);
                    record
                }
            })
            .collect()
    }

    /// [`Self::missing_ticket_finding`] for a login whose SPN is not known,
    /// such as sqlcmd's own driver's, which forms its own: any valid ticket
    /// for SQL Server's service cached may be the one it presented.
    pub(crate) fn missing_ticket_finding_spn_unknown(&self) -> Option<LocalizedText> {
        if self.usable_service_ticket {
            return None;
        }
        self.missing_ticket_finding()
    }

    /// The finding, confirmed, when a credentials cache held no valid
    /// ticket-granting ticket, so a login had no Kerberos credentials to
    /// present; `None` for a logon session, whose tickets Windows gets when
    /// needed, or when a ticket the login may have used instead was cached: a
    /// valid service ticket for the SPN, or for its service on another host
    /// name the SPN's may have been canonicalized to, or, with no SPN known,
    /// for any service, or a valid ticket-granting ticket for another realm;
    /// or the collection holds other caches the library can choose for the
    /// server, or could not all be listed.
    pub(crate) fn missing_ticket_finding(&self) -> Option<LocalizedText> {
        let Store::Cache { named, .. } = &self.store else {
            return None;
        };
        if matches!(self.service_ticket, Some(Some(ticket)) if ticket.usable())
            || self.valid_ticket_for_another_host
            || self.usable_service_ticket_spn_unknown
            || self.usable_tgt_for_another_realm
            || self.other_caches > 0
            || self.collection_failure.is_some()
        {
            return None;
        }
        let text = match self.state {
            State::NoCache if *named => LocalizedText::new(
                "diagnose.finding.kerberos_named_cache_not_found",
                "The Kerberos credentials cache KRB5CCNAME names does not exist, so the \
                 integrated login had no Kerberos credentials to present.",
                vec![],
            ),
            State::NoCache => LocalizedText::new(
                "diagnose.finding.kerberos_cache_not_found",
                "This user has no Kerberos credentials cache, so the integrated login had no \
                 Kerberos credentials to present.",
                vec![],
            ),
            State::NoTicket => LocalizedText::new(
                "diagnose.finding.kerberos_no_tgt",
                "This user's Kerberos credentials cache holds no ticket-granting ticket, so the \
                 integrated login had no Kerberos credentials to present.",
                vec![],
            ),
            State::Expired => match self.tgt.and_then(|t| t.ends) {
                Some(ends) => {
                    let ends = utc_text(ends);
                    LocalizedText::new(
                        "diagnose.finding.kerberos_tgt_expired_at",
                        format!(
                            "The ticket-granting ticket in this user's Kerberos credentials \
                             cache expired at {ends}, so the integrated login had no valid \
                             Kerberos credentials to present."
                        ),
                        vec![("ends", ends)],
                    )
                }
                None => LocalizedText::new(
                    "diagnose.finding.kerberos_tgt_expired",
                    "The ticket-granting ticket in this user's Kerberos credentials cache had \
                     expired, so the integrated login had no valid Kerberos credentials to \
                     present.",
                    vec![],
                ),
            },
            State::NotYetValid => LocalizedText::new(
                "diagnose.finding.kerberos_tgt_not_yet_valid",
                "The ticket-granting ticket in this user's Kerberos credentials cache is \
                 postdated and not yet validated (kinit -v), so the integrated login had no \
                 valid Kerberos credentials to present.",
                vec![],
            ),
            State::Valid
            | State::Unreadable
            | State::Unavailable
            | State::NotRead
            | State::ThreadKeyring => return None,
        };
        Some(text)
    }

    /// The finding when the service ticket for the SPN is encrypted with, or
    /// its session key uses, a type Kerberos has deprecated (RFC 6649,
    /// RFC 8429): DES, triple DES or RC4. It says which of the two does.
    pub(crate) fn deprecated_encryption_finding(&self) -> Option<LocalizedText> {
        let ticket = self.service_ticket.flatten()?;
        let deprecated = |etype: Option<i32>| {
            etype
                .filter(|etype| matches!(etype, 1 | 2 | 3 | 5 | 7 | 16 | 23 | 24))
                .map(encryption_type_name)
        };
        Some(
            match (
                deprecated(ticket.encryption),
                deprecated(ticket.session_key),
            ) {
                (None, None) => return None,
                (Some(encryption), None) => LocalizedText::new(
                    "diagnose.finding.kerberos_service_ticket_deprecated_etype",
                    format!(
                        "The service ticket for the SPN is encrypted with {encryption}, an \
                         encryption type Kerberos has deprecated."
                    ),
                    vec![("encryption", encryption)],
                ),
                (None, Some(session_key)) => LocalizedText::new(
                    "diagnose.finding.kerberos_session_key_deprecated_etype",
                    format!(
                        "The session key of the service ticket for the SPN uses {session_key}, \
                         an encryption type Kerberos has deprecated."
                    ),
                    vec![("session_key", session_key)],
                ),
                (Some(encryption), Some(session_key)) => LocalizedText::new(
                    "diagnose.finding.kerberos_service_ticket_and_session_key_deprecated_etype",
                    format!(
                        "The service ticket for the SPN is encrypted with {encryption} and its \
                         session key uses {session_key}; Kerberos has deprecated both."
                    ),
                    vec![("encryption", encryption), ("session_key", session_key)],
                ),
            },
        )
    }
}

/// The keys of the fields [`Credentials::fields`] and [`not_checked_fields`]
/// put on a check.
pub(crate) const FIELD_KEYS: [&str; 16] = [
    "kerberosTicketCache",
    "kerberosCredentialsSource",
    "kerberosCacheType",
    "kerberosCache",
    "logonType",
    "logonPackage",
    "logonAccount",
    "ticketGrantingTicket",
    "kerberosPrincipal",
    "tgtEndTime",
    "tgtEncryptionType",
    "tgtSessionKeyType",
    "serviceTicket",
    "serviceTicketEncryptionType",
    "serviceTicketSessionKeyType",
    "serviceTicketKeyVersion",
];

/// The fields when the credentials could not be read within the time
/// limit: a logon session's (Windows) or a cache's.
pub(crate) fn not_checked_fields(logon_session: bool) -> Vec<Field> {
    vec![
        Field::plain(
            "kerberosTicketCache",
            if logon_session {
                "notApplicable"
            } else {
                "notChecked"
            },
        ),
        Field::plain("ticketGrantingTicket", "notChecked"),
    ]
}

/// The limitation when the credentials could not be read within the time
/// limit.
pub(crate) fn not_checked_limitation() -> LocalizedText {
    LocalizedText::new(
        "diagnose.limitation.kerberos_cache_not_checked",
        "The Kerberos credentials could not be read within the time limit.",
        vec![],
    )
}

/// The ticket among `tickets` that `matching` takes and that ends last.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn last(tickets: &[Listed], matching: impl Fn(&Listed) -> bool) -> Option<&Listed> {
    tickets
        .iter()
        .filter(|t| matching(t))
        .max_by_key(|t| t.ticket.ends.unwrap_or(i64::MIN))
}

fn encryption_fields(
    fields: &mut Vec<Field>,
    ticket: &Ticket,
    encryption: &'static str,
    session_key: &'static str,
) {
    if let Some(etype) = ticket.encryption {
        fields.push(Field::plain(encryption, encryption_type_name(etype)));
    }
    if let Some(etype) = ticket.session_key {
        fields.push(Field::plain(session_key, encryption_type_name(etype)));
    }
}

fn kerberos_record(check: CheckId, code: i32, message: &Option<String>) -> ErrorRecord {
    let mut record = ErrorRecord::new("kerberos", check, String::new());
    if system_error(code) {
        record.os_error = Some(code);
    } else {
        record.code = krb5_error_name(code).map(str::to_string);
        record.native_error = Some(code);
    }
    record.message = match message.as_deref().filter(|m| !m.is_empty()) {
        Some(message) => LocalizedText::literal(message),
        None => {
            let code = krb5_error_name(code).map_or_else(|| hex(code), str::to_string);
            LocalizedText::new(
                "diagnose.error.kerberos_status",
                format!("Kerberos error {code}"),
                vec![("code", code)],
            )
        }
    };
    record
}

/// The realm a principal (`name@REALM`) names, if any.
pub(crate) fn principal_realm(principal: &str) -> Option<&str> {
    principal
        .rsplit_once('@')
        .map(|(_, realm)| realm)
        .filter(|realm| !realm.is_empty())
}

/// Whether a Kerberos library code is a system error (`errno`) it passed
/// on, not one of its own error tables, whose codes are far from zero.
fn system_error(code: i32) -> bool {
    (1..0x1_0000).contains(&code)
}

/// Whether a Kerberos library code from reading a cache's principal means
/// there is no cache.
#[cfg(target_os = "linux")]
pub(crate) fn no_cache(code: i32) -> bool {
    matches!(code, super::KRB5_FCC_NOFILE | super::KRB5_CC_NOTFOUND)
}

/// The realm a ticket-granting service principal grants tickets for: the
/// second of its two components, `krbtgt/REALM@...`, as RFC 4120 names the
/// service and MIT krb5 takes it (`IS_TGS_PRINC`). A third component, after
/// a `/` that no `\` escapes, makes another service's principal; a `/` in
/// the realm's own name, which the library escapes when it writes the name
/// (`krbtgt/C=US\/O=OSF`), does not. `krbtgt` compares as the platform's
/// library compares names: MIT krb5 takes those bytes alone, so a
/// `KRBTGT/...` ticket is a service ticket to it; Windows ignores case.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn tgs_realm(server: &str) -> Option<&str> {
    let name = server.rsplit_once('@').map_or(server, |(name, _)| name);
    let (service, realm) = name.split_once('/')?;
    (same_name(service, "krbtgt") && !realm.is_empty() && !separates_components(realm))
        .then_some(realm)
}

/// Whether `part` of a name, as the Kerberos library writes it, holds a
/// component separator: a `/` that no `\` escapes.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn separates_components(part: &str) -> bool {
    let mut escaped = false;
    part.chars().any(|c| {
        let separator = c == '/' && !escaped;
        escaped = c == '\\' && !escaped;
        separator
    })
}

/// Whether `server`, a ticket's service principal, is SQL Server's service
/// (`MSSQLSvc/...`), whatever its host or port: the SPN a login to SQL
/// Server forms is, when none is given.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn for_sql_server(server: &str) -> bool {
    server
        .split_once('/')
        .is_some_and(|(service, _)| same_name(service, "MSSQLSvc"))
}

/// Whether two parts of Kerberos names are the same to the platform's
/// Kerberos library, which finds the tickets a login presents: to Windows',
/// ignoring case; to MIT krb5's, byte for byte, as it compares principals.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn same_name(one: &str, other: &str) -> bool {
    if cfg!(windows) {
        one.eq_ignore_ascii_case(other)
    } else {
        one == other
    }
}

/// Whether `server`, a ticket's service principal, is the one `spn` names:
/// `service/host[:port]` as it is, or a host-based `service@host[:port]` as the
/// Kerberos library turns it into a principal, the host in lower case with
/// the port or instance suffix unchanged. A realm the SPN names must be the
/// ticket's; without one, any realm matches. Names compare as the platform's
/// library compares them.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(crate) fn names_spn(server: &str, spn: &str) -> bool {
    let (server, server_realm) = server.rsplit_once('@').unwrap_or((server, ""));
    let (spn, realm) = if spn.contains('/') {
        let (name, realm) = spn.rsplit_once('@').unwrap_or((spn, ""));
        (name.to_string(), realm)
    } else {
        match spn.split_once('@') {
            Some((service, host)) => {
                let (host, trailer) = host_and_trailer(host);
                (
                    format!("{service}/{}{trailer}", host.to_ascii_lowercase()),
                    "",
                )
            }
            None => (spn.to_string(), ""),
        }
    };
    same_name(server, &spn) && (realm.is_empty() || same_name(server_realm, realm))
}

/// Whether `server`, a ticket's service principal, is for the service a
/// host-based `spn` names, on another host name with the same port or instance
/// suffix, if any. MIT krb5's sn2princ.c canonicalize_princ retains that trailer.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn for_another_host(server: &str, spn: &str) -> bool {
    let Some((service, host)) = spn
        .split_once('@')
        .filter(|(service, _)| !service.contains('/'))
    else {
        return false;
    };
    let (host, trailer) = host_and_trailer(host);
    let name = server.rsplit_once('@').map_or(server, |(name, _)| name);
    name.split_once('/').is_some_and(|(other, other_host)| {
        let (other_host, other_trailer) = host_and_trailer(other_host);
        !other_host.contains('/')
            && same_name(other_trailer, trailer)
            && same_name(other, service)
            && !same_name(other_host, &host.to_ascii_lowercase())
    })
}

/// MIT krb5 sn2princ.c split_trailer: one colon with a nonempty trailer,
/// never an IPv6 address.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn host_and_trailer(host: &str) -> (&str, &str) {
    match host.split_once(':') {
        Some((name, trailer)) if !trailer.is_empty() && !trailer.contains(':') => {
            host.split_at(name.len())
        }
        _ => (host, ""),
    }
}

/// A Kerberos encryption type as IANA names it, else its number.
pub(crate) fn encryption_type_name(etype: i32) -> String {
    match etype {
        1 => "des-cbc-crc",
        2 => "des-cbc-md4",
        3 => "des-cbc-md5",
        5 => "des3-cbc-md5",
        7 => "des3-cbc-sha1",
        16 => "des3-cbc-sha1-kd",
        17 => "aes128-cts-hmac-sha1-96",
        18 => "aes256-cts-hmac-sha1-96",
        19 => "aes128-cts-hmac-sha256-128",
        20 => "aes256-cts-hmac-sha384-192",
        23 => "rc4-hmac",
        24 => "rc4-hmac-exp",
        25 => "camellia128-cts-cmac",
        26 => "camellia256-cts-cmac",
        other => return other.to_string(),
    }
    .to_string()
}

/// A `SECURITY_LOGON_TYPE`'s name, else its number.
fn logon_type_name(kind: u32) -> String {
    match kind {
        2 => "interactive",
        3 => "network",
        4 => "batch",
        5 => "service",
        6 => "proxy",
        7 => "unlock",
        8 => "networkCleartext",
        NEW_CREDENTIALS_LOGON => "newCredentials",
        10 => "remoteInteractive",
        11 => "cachedInteractive",
        12 => "cachedRemoteInteractive",
        13 => "cachedUnlock",
        other => return other.to_string(),
    }
    .to_string()
}

/// A credentials field's value in plain words, for the text report; the JSON
/// report keeps the value itself (`notYetValid`). `None` for a value without
/// words of its own: a logon type Windows added later, shown as its number.
pub(crate) fn value_words(key: &str, value: &str) -> Option<LocalizedText> {
    let (id, english) = match (key, value) {
        ("ticketGrantingTicket", "valid") => ("diagnose.tgt_state.valid", "valid"),
        ("ticketGrantingTicket", "expired") => ("diagnose.tgt_state.expired", "expired"),
        ("ticketGrantingTicket", "notYetValid") => {
            ("diagnose.tgt_state.not_yet_valid", "not yet valid")
        }
        ("ticketGrantingTicket", "absent") => ("diagnose.tgt_state.absent", "not found"),
        ("ticketGrantingTicket", "unreadable") => {
            ("diagnose.tgt_state.unreadable", "could not be read")
        }
        ("ticketGrantingTicket", "unavailable") => (
            "diagnose.tgt_state.unavailable",
            "not checked (no Kerberos library)",
        ),
        ("ticketGrantingTicket", "notChecked") => ("diagnose.tgt_state.not_checked", "not checked"),
        ("serviceTicket", "found") => ("diagnose.service_ticket_state.found", "found"),
        ("serviceTicket", "notFound") => ("diagnose.service_ticket_state.not_found", "not found"),
        ("logonType", "interactive") => ("diagnose.logon_type.interactive", "interactive"),
        ("logonType", "network") => ("diagnose.logon_type.network", "network"),
        ("logonType", "batch") => ("diagnose.logon_type.batch", "batch"),
        ("logonType", "service") => ("diagnose.logon_type.service", "service"),
        ("logonType", "proxy") => ("diagnose.logon_type.proxy", "proxy"),
        ("logonType", "unlock") => ("diagnose.logon_type.unlock", "unlock"),
        ("logonType", "networkCleartext") => {
            ("diagnose.logon_type.network_cleartext", "network cleartext")
        }
        ("logonType", "newCredentials") => {
            ("diagnose.logon_type.new_credentials", "new credentials")
        }
        ("logonType", "remoteInteractive") => (
            "diagnose.logon_type.remote_interactive",
            "remote interactive",
        ),
        ("logonType", "cachedInteractive") => (
            "diagnose.logon_type.cached_interactive",
            "cached interactive",
        ),
        ("logonType", "cachedRemoteInteractive") => (
            "diagnose.logon_type.cached_remote_interactive",
            "cached remote interactive",
        ),
        ("logonType", "cachedUnlock") => ("diagnose.logon_type.cached_unlock", "cached unlock"),
        _ => return None,
    };
    Some(LocalizedText::new(id, english, vec![]))
}

/// The time now, in seconds since the Unix epoch.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `seconds` since the Unix epoch as an RFC 3339 UTC time,
/// `2026-11-20T08:15:00Z`.
pub(crate) fn utc_text(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    // Days to a civil date: Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time / 60 % 60,
        time % 60
    )
}

/// A Kerberos ticket's own encryption type and the version of the service
/// key it is encrypted with, from its DER encoding (RFC 4120 5.3):
/// `Ticket ::= [APPLICATION 1] SEQUENCE { tkt-vno [0], realm [1], sname [2],
/// enc-part [3] EncryptedData }` and `EncryptedData ::= SEQUENCE { etype [0]
/// Int32, kvno [1] UInt32 OPTIONAL, cipher [2] OCTET STRING }`. The cipher
/// is not read.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn ticket_encryption(der: &[u8]) -> Option<(i32, Option<u32>)> {
    let (ticket, _) = element(der, 0x61)?;
    let (fields, _) = element(ticket, 0x30)?;
    let (encrypted, _) = element(field(fields, 0xA3)?, 0x30)?;
    let etype = i32::try_from(integer(field(encrypted, 0xA0)?)?).ok()?;
    let key_version = field(encrypted, 0xA1)
        .and_then(integer)
        .and_then(|v| u32::try_from(v).ok());
    Some((etype, key_version))
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::ber::{number, tlv as der};

    fn int(value: i64) -> Vec<u8> {
        number(0x02, value)
    }

    /// A ticket as a KDC encodes it, with a cipher of `cipher_len` bytes.
    fn ticket(etype: i64, kvno: Option<i64>, cipher_len: usize) -> Vec<u8> {
        let mut encrypted = der(0xA0, &int(etype));
        if let Some(kvno) = kvno {
            encrypted.extend(der(0xA1, &int(kvno)));
        }
        encrypted.extend(der(0xA2, &der(0x04, &vec![0x5A; cipher_len])));
        let mut fields = der(0xA0, &int(5));
        fields.extend(der(0xA1, &der(0x1B, b"EXAMPLE.LOCAL")));
        fields.extend(der(0xA2, &der(0x30, b"")));
        fields.extend(der(0xA3, &der(0x30, &encrypted)));
        der(0x61, &der(0x30, &fields))
    }

    #[test]
    fn a_tickets_encryption_type_and_key_version_are_read_from_its_encoding() {
        assert_eq!(
            ticket_encryption(&ticket(18, Some(2), 16)),
            Some((18, Some(2)))
        );
        assert_eq!(ticket_encryption(&ticket(23, None, 16)), Some((23, None)));
        // A cipher long enough for a multi-byte length, and a key version
        // that UInt32 encodes with a leading zero.
        assert_eq!(
            ticket_encryption(&ticket(17, Some(0xFFFF_FFFF), 300)),
            Some((17, Some(0xFFFF_FFFF)))
        );
        // Windows numbers some types below zero.
        assert_eq!(
            ticket_encryption(&ticket(-128, None, 8)),
            Some((-128, None))
        );
    }

    #[test]
    fn a_malformed_ticket_has_no_encryption_type() {
        let good = ticket(18, Some(2), 16);
        for end in 0..good.len() {
            assert_eq!(ticket_encryption(&good[..end]), None, "cut at {end}");
        }
        assert_eq!(ticket_encryption(&der(0x30, &good)), None);
        assert_eq!(
            ticket_encryption(&[0x61, 0x84, 0xFF, 0xFF, 0xFF, 0xFF]),
            None
        );
    }

    #[test]
    fn times_are_shown_in_utc() {
        assert_eq!(utc_text(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_text(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_text(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(utc_text(2_147_483_648), "2038-01-19T03:14:08Z");
        assert_eq!(utc_text(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn a_service_ticket_is_matched_to_the_spn_in_either_form() {
        let server = "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL";
        assert!(names_spn(server, "MSSQLSvc/sql.example.local:1433"));
        assert!(names_spn(
            server,
            "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL"
        ));
        assert!(!names_spn(server, "MSSQLSvc/sql.example.local:1434"));
        assert!(!names_spn(server, "MSSQLSvc@sql.example.local"));
        // A realm the SPN names is the ticket's own.
        assert!(!names_spn(
            server,
            "MSSQLSvc/sql.example.local:1433@OTHER.LOCAL"
        ));
        // Case is as the platform's library takes it: Windows' ignores it,
        // MIT krb5's compares names as they are.
        assert_eq!(
            names_spn(server, "mssqlsvc/SQL.example.local:1433"),
            cfg!(windows)
        );
        assert_eq!(
            names_spn(server, "MSSQLSvc/sql.example.local:1433@example.local"),
            cfg!(windows)
        );
        // A portless host-based name becomes `service/host`, the host in
        // lower case, as the library puts it in the principal.
        let host_based = "MSSQLSvc/sql.example.local@EXAMPLE.LOCAL";
        assert!(names_spn(host_based, "MSSQLSvc@sql.example.local"));
        assert!(names_spn(host_based, "MSSQLSvc@SQL.Example.Local"));
        assert!(!names_spn(host_based, "MSSQLSvc@sql"));
        assert_eq!(
            names_spn(host_based, "mssqlsvc@sql.example.local"),
            cfg!(windows)
        );
        assert_eq!(
            names_spn(
                "MSSQLSvc/SQL.example.local@EXAMPLE.LOCAL",
                "MSSQLSvc@sql.example.local"
            ),
            cfg!(windows)
        );
    }

    /// Names in another case are the same only to Windows' library. To MIT
    /// krb5's, a ticket for the SPN in another case is not its ticket, even
    /// ending later, and does not serve for a missing ticket-granting
    /// ticket; nor is a ticket-granting ticket for the client's realm in
    /// another case its own realm's. A host-based SPN's host is the same in
    /// any case: the library puts it in lower case.
    #[test]
    fn names_in_another_case_are_the_same_only_on_windows() {
        let spn = "MSSQLSvc/sql:1433";
        let exact = listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 150, false, 18);
        let other_case = listed("mssqlsvc/sql:1433@EXAMPLE.LOCAL", 300, false, 23);
        let mut both = cache(false);
        both.read_tickets(&[exact, other_case.clone()], Some(spn));
        assert_eq!(
            both.service_ticket.flatten().and_then(|t| t.ends),
            Some(if cfg!(windows) { 300 } else { 150 })
        );

        let mut only_other_case = cache(false);
        only_other_case.read_tickets(std::slice::from_ref(&other_case), Some(spn));
        assert_eq!(
            only_other_case.service_ticket.flatten().is_some(),
            cfg!(windows)
        );
        assert_eq!(
            only_other_case.missing_ticket_finding().is_some(),
            !cfg!(windows)
        );

        let mut realms = cache(false);
        realms.principal = Some("testuser@EXAMPLE.LOCAL".to_string());
        realms.read_tickets(
            &[
                listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18),
                listed("krbtgt/example.local@example.local", 200, false, 18),
            ],
            None,
        );
        assert_eq!(
            realms.state,
            if cfg!(windows) {
                State::Valid
            } else {
                State::Expired
            }
        );

        let mut host = cache(false);
        host.read_tickets(
            &[listed(
                "MSSQLSvc/sql.example.local@EXAMPLE.LOCAL",
                200,
                false,
                18,
            )],
            Some("MSSQLSvc@SQL.Example.Local"),
        );
        assert!(host.service_ticket.flatten().is_some(), "{host:#?}");
        assert!(!host.valid_ticket_for_another_host, "{host:#?}");
    }

    fn listed(server: &str, ends: i64, expired: bool, etype: i32) -> Listed {
        Listed {
            client: "testuser@EXAMPLE.LOCAL".to_string(),
            server: server.to_string(),
            ticket: Ticket {
                ends: Some(ends),
                expired,
                invalid: false,
                encryption: Some(etype),
                session_key: Some(etype),
                key_version: None,
            },
        }
    }

    #[test]
    fn a_port_qualified_service_ticket_serves_the_derived_spn_without_a_tgt() {
        let spn = crate::diagnostics::platform_spn("MSSQLSvc/sql.example.local:1433");
        let mut read = cache(false);
        read.read_tickets(
            &[listed(
                "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
                200,
                false,
                18,
            )],
            Some(&spn),
        );
        assert_eq!(read.tgt, None);
        assert_eq!(
            read.service_ticket.flatten().and_then(|t| t.ends),
            Some(200)
        );
        assert_eq!(read.missing_ticket_finding(), None);
    }

    #[test]
    fn host_based_service_tickets_lowercase_only_the_host() {
        for (spn, server) in [
            ("MSSQLSvc@SQL:1433", "MSSQLSvc/sql:1433@EXAMPLE.LOCAL"),
            (
                "MSSQLSvc@SQL:INSTANCE",
                "MSSQLSvc/sql:INSTANCE@EXAMPLE.LOCAL",
            ),
            (
                "MSSQLSvc@FE80::AB:1433",
                "MSSQLSvc/fe80::ab:1433@EXAMPLE.LOCAL",
            ),
        ] {
            assert!(names_spn(server, spn), "{spn}");
        }
    }

    #[test]
    fn canonicalized_service_tickets_require_the_same_suffix() {
        for (spn, server, usable) in [
            (
                "MSSQLSvc@sql:1433",
                "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
                true,
            ),
            (
                "MSSQLSvc@sql:INSTANCE",
                "MSSQLSvc/sql.example.local:INSTANCE@EXAMPLE.LOCAL",
                true,
            ),
            (
                "MSSQLSvc@sql:1433",
                "MSSQLSvc/sql.example.local:1434@EXAMPLE.LOCAL",
                false,
            ),
            (
                "MSSQLSvc@sql:1433",
                "MSSQLSvc/sql.example.local@EXAMPLE.LOCAL",
                false,
            ),
            (
                "MSSQLSvc@sql",
                "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
                false,
            ),
            (
                "MSSQLSvc@sql:INSTANCE",
                "MSSQLSvc/sql.example.local:other@EXAMPLE.LOCAL",
                false,
            ),
            (
                "MSSQLSvc@sql:1433",
                "MSSQLSvc/sql.example.local/extra:1433@EXAMPLE.LOCAL",
                false,
            ),
        ] {
            let mut read = cache(false);
            read.read_tickets(&[listed(server, 200, false, 18)], Some(spn));
            assert_eq!(
                read.valid_ticket_for_another_host, usable,
                "{spn}: {server}"
            );
            assert_eq!(
                read.missing_ticket_finding().and_then(|text| text.id),
                if usable {
                    None
                } else {
                    Some("diagnose.finding.kerberos_no_tgt")
                },
                "{spn}: {server}"
            );
        }
    }

    /// A FILE cache as MIT krb5's library reads it, listing its tickets.
    fn cache(named: bool) -> Credentials {
        Credentials::new(
            Store::Cache {
                kind: Some("FILE".to_string()),
                path: Some("/tmp/krb5cc_1000".to_string()),
                named,
            },
            State::NoTicket,
        )
    }

    #[test]
    fn the_tgt_is_the_latest_for_the_clients_own_realm() {
        let mut credentials = cache(false);
        credentials.principal = Some("testuser@EXAMPLE.LOCAL".to_string());
        credentials.read_tickets(
            &[
                listed("krbtgt/OTHER.LOCAL@EXAMPLE.LOCAL", 300, false, 23),
                listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18),
                listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 200, false, 17),
                listed("MSSQLSvc/sql.example.local@EXAMPLE.LOCAL", 150, false, 18),
            ],
            Some("MSSQLSvc@sql.example.local"),
        );
        assert_eq!(credentials.state, State::Valid);
        assert_eq!(credentials.tgt.and_then(|t| t.encryption), Some(17));
        assert_eq!(
            credentials.service_ticket.flatten().and_then(|t| t.ends),
            Some(150)
        );

        let mut expired = cache(false);
        expired.read_tickets(
            &[listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18)],
            None,
        );
        assert_eq!(expired.state, State::Expired);
        assert_eq!(
            expired.principal.as_deref(),
            Some("testuser@EXAMPLE.LOCAL"),
            "without a cache principal, the TGT's client"
        );
        assert_eq!(expired.service_ticket, None, "no SPN, no service ticket");

        let mut none = cache(false);
        none.read_tickets(
            &[listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 150, false, 18)],
            Some("MSSQLSvc/sql:1433"),
        );
        assert_eq!(none.state, State::NoTicket);
        assert!(none.service_ticket.flatten().is_some());

        // To MIT krb5, `KRBTGT/...` is no ticket-granting ticket: it leaves
        // the cache without one, and the finding stands. Windows ignores case.
        let mut upper = cache(false);
        upper.principal = Some("testuser@EXAMPLE.LOCAL".to_string());
        upper.read_tickets(
            &[listed("KRBTGT/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 200, false, 18)],
            None,
        );
        let (state, finding) = if cfg!(windows) {
            (State::Valid, false)
        } else {
            (State::NoTicket, true)
        };
        assert_eq!(upper.state, state, "{upper:#?}");
        assert_eq!(
            upper.missing_ticket_finding().is_some(),
            finding,
            "{upper:#?}"
        );

        // The ticket-granting service has two components: a third, after a
        // `/` no `\` escapes, makes a service ticket, and the finding stands.
        // A realm whose name holds an escaped `/` is still one component.
        let mut three = cache(false);
        three.principal = Some("testuser@EXAMPLE.LOCAL".to_string());
        three.read_tickets(
            &[listed(
                "krbtgt/OTHER.LOCAL/extra@EXAMPLE.LOCAL",
                200,
                false,
                18,
            )],
            None,
        );
        assert_eq!(three.state, State::NoTicket, "{three:#?}");
        assert!(three.missing_ticket_finding().is_some(), "{three:#?}");
        let mut x500 = cache(false);
        x500.principal = Some(r"testuser@C=US\/O=OSF".to_string());
        let mut tgt = listed(r"krbtgt/C=US\/O=OSF@C=US\/O=OSF", 200, false, 18);
        tgt.client = r"testuser@C=US\/O=OSF".to_string();
        x500.read_tickets(&[tgt], None);
        assert_eq!(x500.state, State::Valid, "{x500:#?}");
        let mut escaped_escape = cache(false);
        escaped_escape.read_tickets(
            &[listed(r"krbtgt/A\\/B@EXAMPLE.LOCAL", 200, false, 18)],
            None,
        );
        assert_eq!(escaped_escape.state, State::NoTicket, "{escaped_escape:#?}");
    }

    fn value<'a>(fields: &'a [Field], key: &str) -> Option<&'a str> {
        fields
            .iter()
            .find(|f| f.key == key)
            .map(|f| f.value.as_str())
    }

    #[test]
    fn a_caches_fields_keep_the_ticket_cache_state_it_had() {
        for (state, cache_state, credentials) in [
            (State::Valid, "found", "valid"),
            (State::Expired, "found", "expired"),
            (State::NoTicket, "found", "absent"),
            (State::NoCache, "notFound", "absent"),
            (State::Unreadable, "unverified", "unreadable"),
            (State::Unavailable, "unverified", "unavailable"),
            (State::NotRead, "notChecked", "notChecked"),
            (State::ThreadKeyring, "notChecked", "notChecked"),
        ] {
            let mut read = cache(false);
            read.state = state;
            let fields = read.fields();
            assert_eq!(
                value(&fields, "kerberosTicketCache"),
                Some(cache_state),
                "{state:?}"
            );
            assert_eq!(value(&fields, "ticketGrantingTicket"), Some(credentials));
            assert_eq!(
                value(&fields, "kerberosCredentialsSource"),
                Some("defaultCache")
            );
            assert_eq!(value(&fields, "kerberosCacheType"), Some("FILE"));
        }
        let fields = cache(true).fields();
        assert_eq!(
            value(&fields, "kerberosCredentialsSource"),
            Some("KRB5CCNAME")
        );
        let path = fields.iter().find(|f| f.key == "kerberosCache").unwrap();
        assert_eq!(path.category, Some(Category::Path));
    }

    #[test]
    fn a_logon_sessions_fields_say_what_logged_it_on() {
        let mut read = Credentials::new(
            Store::LogonSession(Some(Logon {
                kind: 2,
                package: "Kerberos".to_string(),
                account: r"CONTOSO\alice".to_string(),
                domain: "contoso.com".to_string(),
            })),
            State::Valid,
        );
        read.principal = Some("alice@CONTOSO.COM".to_string());
        read.tgt = Some(Ticket {
            ends: Some(1_700_000_000),
            expired: false,
            invalid: false,
            encryption: Some(18),
            session_key: Some(18),
            key_version: None,
        });
        read.service_ticket = Some(Some(Ticket {
            encryption: Some(23),
            session_key: Some(18),
            key_version: Some(4),
            ..Ticket::default()
        }));
        let fields = read.fields();
        let shown: Vec<(&str, &str)> = fields.iter().map(|f| (f.key, f.value.as_str())).collect();
        assert_eq!(
            shown,
            [
                ("kerberosTicketCache", "notApplicable"),
                ("kerberosCredentialsSource", "logonSession"),
                ("logonType", "interactive"),
                ("logonPackage", "Kerberos"),
                ("logonAccount", r"CONTOSO\alice"),
                ("ticketGrantingTicket", "valid"),
                ("kerberosPrincipal", "alice@CONTOSO.COM"),
                ("tgtEndTime", "2023-11-14T22:13:20Z"),
                ("tgtEncryptionType", "aes256-cts-hmac-sha1-96"),
                ("tgtSessionKeyType", "aes256-cts-hmac-sha1-96"),
                ("serviceTicket", "found"),
                ("serviceTicketEncryptionType", "rc4-hmac"),
                ("serviceTicketSessionKeyType", "aes256-cts-hmac-sha1-96"),
                ("serviceTicketKeyVersion", "4"),
            ]
        );
        for key in ["logonAccount", "kerberosPrincipal"] {
            let field = fields.iter().find(|f| f.key == key).unwrap();
            assert_eq!(field.category, Some(Category::User), "{key}");
        }
    }

    fn ids(texts: &[LocalizedText]) -> Vec<&'static str> {
        texts.iter().filter_map(|t| t.id).collect()
    }

    #[test]
    fn what_could_not_be_read_is_a_limitation() {
        let mut unreadable = cache(false);
        unreadable.state = State::Unreadable;
        unreadable.failure = Some(Failure::Krb5 {
            code: super::super::KRB5_FCC_PERM,
            message: None,
        });
        let limitations = unreadable.limitations();
        assert_eq!(
            ids(&limitations),
            ["diagnose.limitation.kerberos_credentials_unreadable"]
        );
        assert!(limitations[0].contains("(KRB5_FCC_PERM)"));

        let mut missing = cache(false);
        missing.state = State::Unavailable;
        assert_eq!(
            ids(&missing.limitations()),
            ["diagnose.limitation.kerberos_library_unavailable"]
        );

        let mut not_read = cache(false);
        not_read.state = State::NotRead;
        assert_eq!(
            ids(&not_read.limitations()),
            ["diagnose.limitation.kerberos_cache_not_read"]
        );

        let windows = Credentials::new(
            Store::LogonSession(Some(Logon {
                kind: NEW_CREDENTIALS_LOGON,
                package: "Negotiate".to_string(),
                account: String::new(),
                domain: String::new(),
            })),
            State::NoTicket,
        );
        assert_eq!(
            ids(&windows.limitations()),
            [
                "diagnose.limitation.kerberos_tickets_on_demand",
                "diagnose.limitation.kerberos_new_credentials_logon",
            ]
        );
    }

    #[test]
    fn encryption_types_and_canonicalized_hosts_carry_their_limits() {
        let tgt = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 200, false, 18);
        let mut read = cache(false);
        read.read_tickets(std::slice::from_ref(&tgt), Some("MSSQLSvc@sql"));
        assert_eq!(read.service_ticket, Some(None));
        assert_eq!(
            ids(&read.limitations()),
            ["diagnose.limitation.kerberos_etypes_of_tickets"],
            "no ticket for the service at all: nothing was canonicalized"
        );
        // The library asked for the host's canonical name.
        let canonical = listed("MSSQLSvc/sql.example.local@EXAMPLE.LOCAL", 200, false, 18);
        read.read_tickets(&[tgt, canonical], Some("MSSQLSvc@sql"));
        assert_eq!(read.service_ticket, Some(None));
        assert_eq!(
            ids(&read.limitations()),
            [
                "diagnose.limitation.kerberos_spn_host_canonicalized",
                "diagnose.limitation.kerberos_etypes_of_tickets",
            ]
        );
        let mut ported = cache(false);
        ported.read_tickets(&[], Some("MSSQLSvc/sql:1433"));
        assert!(ported.limitations().is_empty());
    }

    #[test]
    fn a_cache_without_a_valid_tgt_is_a_finding_a_logon_session_is_not() {
        let finding = |state: State, named: bool| {
            let mut read = cache(named);
            read.state = state;
            read.missing_ticket_finding().and_then(|text| text.id)
        };
        assert_eq!(
            finding(State::NoCache, true),
            Some("diagnose.finding.kerberos_named_cache_not_found")
        );
        assert_eq!(
            finding(State::NoCache, false),
            Some("diagnose.finding.kerberos_cache_not_found")
        );
        assert_eq!(
            finding(State::NoTicket, false),
            Some("diagnose.finding.kerberos_no_tgt")
        );
        assert_eq!(
            finding(State::Expired, false),
            Some("diagnose.finding.kerberos_tgt_expired")
        );
        for state in [
            State::Valid,
            State::Unreadable,
            State::Unavailable,
            State::NotRead,
            State::ThreadKeyring,
        ] {
            assert_eq!(finding(state, false), None, "{state:?}");
        }

        let mut expired = cache(false);
        expired.read_tickets(
            &[listed(
                "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL",
                1_700_000_000,
                true,
                18,
            )],
            None,
        );
        let text = expired.missing_ticket_finding().unwrap();
        assert!(text.contains("expired at 2023-11-14T22:13:20Z"), "{text:?}");

        // A valid service ticket for the SPN serves without a TGT.
        let mut served = cache(false);
        served.read_tickets(
            &[listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 200, false, 18)],
            Some("MSSQLSvc/sql:1433"),
        );
        assert_eq!(served.missing_ticket_finding(), None);

        let windows = Credentials::new(Store::LogonSession(None), State::NoTicket);
        assert_eq!(windows.missing_ticket_finding(), None);
    }

    /// A cache without a valid ticket-granting ticket does not show that a
    /// login had no credentials when it may have used others: a valid ticket
    /// for a host-based SPN's service on the host name the library can
    /// canonicalize the SPN's to, or another cache's in the collection.
    #[test]
    fn credentials_the_login_may_have_used_instead_rule_out_the_finding() {
        let tgt = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18);
        let canonical =
            |expired| listed("MSSQLSvc/sql.example.local@EXAMPLE.LOCAL", 200, expired, 18);
        for (tickets, finding) in [
            (vec![canonical(false)], None),
            (vec![tgt.clone(), canonical(false)], None),
            (
                vec![canonical(true)],
                Some("diagnose.finding.kerberos_no_tgt"),
            ),
            (
                vec![tgt.clone(), canonical(true)],
                Some("diagnose.finding.kerberos_tgt_expired_at"),
            ),
        ] {
            let mut read = cache(false);
            read.read_tickets(&tickets, Some("MSSQLSvc@sql"));
            assert_eq!(
                read.missing_ticket_finding().and_then(|text| text.id),
                finding,
                "{tickets:#?}"
            );
        }
        // A service principal with a port is asked for as it is.
        let mut ported = cache(false);
        ported.read_tickets(
            &[listed(
                "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
                200,
                false,
                18,
            )],
            Some("MSSQLSvc/sql:1433"),
        );
        assert_eq!(
            ported.missing_ticket_finding().and_then(|text| text.id),
            Some("diagnose.finding.kerberos_no_tgt")
        );
        // A portless host-based SPN is asked for on the host name or
        // its canonical one: a valid ticket for the service with a port, or
        // with another component, is not one the login could have used.
        for server in [
            "MSSQLSvc/sql:1433@EXAMPLE.LOCAL",
            "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
            "MSSQLSvc/sql.example.local/extra@EXAMPLE.LOCAL",
        ] {
            let mut read = cache(false);
            read.read_tickets(&[listed(server, 200, false, 18)], Some("MSSQLSvc@sql"));
            assert!(!read.valid_ticket_for_another_host, "{server}: {read:#?}");
            assert_eq!(
                read.missing_ticket_finding().and_then(|text| text.id),
                Some("diagnose.finding.kerberos_no_tgt"),
                "{server}"
            );
        }

        let mut primary = cache(false);
        primary.read_tickets(&[tgt], None);
        assert!(primary.missing_ticket_finding().is_some());
        primary.other_caches = 1;
        assert_eq!(primary.missing_ticket_finding(), None);
        assert_eq!(
            ids(&primary.limitations()),
            [
                "diagnose.limitation.kerberos_cache_collection",
                "diagnose.limitation.kerberos_etypes_of_tickets",
            ]
        );
    }

    /// A postdated ticket-granting ticket that is not validated yet cannot be
    /// presented: its state says so, and it is the finding, unless a usable
    /// one is cached too. Nor does such a service ticket serve.
    #[test]
    fn a_postdated_tgt_is_not_yet_valid() {
        let mut postdated = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 300, false, 18);
        postdated.ticket.invalid = true;
        let mut read = cache(false);
        read.read_tickets(std::slice::from_ref(&postdated), None);
        assert_eq!(read.state, State::NotYetValid);
        assert_eq!(
            value(&read.fields(), "ticketGrantingTicket"),
            Some("notYetValid")
        );
        assert_eq!(
            read.missing_ticket_finding().and_then(|text| text.id),
            Some("diagnose.finding.kerberos_tgt_not_yet_valid")
        );
        // A usable one comes first, though it ends sooner.
        let current = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 200, false, 17);
        read.read_tickets(&[postdated, current], None);
        assert_eq!(read.state, State::Valid);
        assert_eq!(read.tgt.and_then(|t| t.encryption), Some(17));

        let mut service = listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 200, false, 18);
        service.ticket.invalid = true;
        let mut served = cache(false);
        served.read_tickets(&[service], Some("MSSQLSvc/sql:1433"));
        assert_eq!(
            served.missing_ticket_finding().and_then(|text| text.id),
            Some("diagnose.finding.kerberos_no_tgt")
        );
    }

    /// A usable ticket-granting ticket for another realm gets a login to a
    /// server in that realm its service ticket: with the client's own not
    /// usable, that one is shown, and the finding is not drawn. Without the
    /// client's own realm's, a usable one comes first, though it ends sooner.
    #[test]
    fn a_usable_tgt_for_another_realm_rules_out_the_finding() {
        let own_expired = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18);
        let other = |ends, expired| listed("krbtgt/OTHER.LOCAL@EXAMPLE.LOCAL", ends, expired, 18);
        let mut read = cache(false);
        read.read_tickets(&[own_expired.clone(), other(200, false)], None);
        assert_eq!(read.state, State::Expired, "the client's own is shown");
        assert!(read.missing_ticket_finding().is_none());
        assert!(
            ids(&read.limitations())
                .contains(&"diagnose.limitation.kerberos_tgt_for_another_realm"),
            "{:?}",
            ids(&read.limitations())
        );
        // One for another realm that is not usable either rules nothing out.
        read.read_tickets(&[own_expired, other(150, true)], None);
        assert!(read.missing_ticket_finding().is_some());
        assert!(
            !ids(&read.limitations())
                .contains(&"diagnose.limitation.kerberos_tgt_for_another_realm")
        );

        let mut postdated = other(300, false);
        postdated.ticket.invalid = true;
        let mut foreign = cache(false);
        foreign.read_tickets(
            &[
                postdated,
                listed("krbtgt/THIRD.LOCAL@EXAMPLE.LOCAL", 200, false, 17),
            ],
            None,
        );
        assert_eq!(foreign.state, State::Valid);
        assert_eq!(foreign.tgt.and_then(|t| t.encryption), Some(17));
    }

    /// With no SPN known, a usable service ticket in the cache may be the
    /// one the login used: the finding is not drawn, and a limitation says
    /// why. A known SPN decides which ticket counts, and a cache without a
    /// usable one still gets the finding.
    #[test]
    fn an_unknown_spn_with_a_usable_service_ticket_rules_out_the_finding() {
        let unknown = "diagnose.limitation.kerberos_spn_unknown_service_ticket";
        let expired = listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18);
        let service = |expired| listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 200, expired, 18);
        let read = |tickets: &[Listed], spn: Option<&str>| {
            let mut read = cache(false);
            read.read_tickets(tickets, spn);
            read
        };
        let served = read(&[expired.clone(), service(false)], None);
        assert!(served.missing_ticket_finding().is_none());
        assert!(ids(&served.limitations()).contains(&unknown));

        let another = read(
            &[expired.clone(), service(false)],
            Some("MSSQLSvc/other:1433"),
        );
        assert!(another.missing_ticket_finding().is_some());
        assert!(!ids(&another.limitations()).contains(&unknown));
        // A login whose SPN is not known, though the read's is (sqlcmd's own
        // driver), may have presented any usable ticket for SQL Server's
        // service.
        assert!(another.missing_ticket_finding_spn_unknown().is_none());
        // A ticket for another service than SQL Server's is not one a login
        // to SQL Server presented.
        let web = listed("HTTP/web@EXAMPLE.LOCAL", 200, false, 18);
        let elsewhere = read(&[expired.clone(), web.clone()], None);
        assert!(elsewhere.missing_ticket_finding().is_some());
        assert!(!ids(&elsewhere.limitations()).contains(&unknown));
        let elsewhere = read(&[expired.clone(), web], Some("MSSQLSvc/other:1433"));
        assert!(elsewhere.missing_ticket_finding_spn_unknown().is_some());
        let ended = read(&[expired, service(true)], None);
        assert!(ended.missing_ticket_finding().is_some());
        assert!(ended.missing_ticket_finding_spn_unknown().is_some());
        assert!(!ids(&ended.limitations()).contains(&unknown));
    }

    /// A cache can hold tickets for another client than its principal: they
    /// are not the ones a login as the principal presents. Where the
    /// principal is not known before the tickets are (a Windows logon
    /// session), every ticket counts.
    #[test]
    fn another_clients_tickets_are_not_the_principals() {
        let bobs = |server: &str| Listed {
            client: "bob@EXAMPLE.LOCAL".to_string(),
            ..listed(server, 300, false, 18)
        };
        let tickets = [
            bobs("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL"),
            bobs("MSSQLSvc/sql:1433@EXAMPLE.LOCAL"),
            listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 17),
        ];
        let mut read = cache(false);
        read.principal = Some("testuser@EXAMPLE.LOCAL".to_string());
        read.read_tickets(&tickets, Some("MSSQLSvc/sql:1433"));
        assert_eq!(read.state, State::Expired);
        assert_eq!(read.tgt.and_then(|t| t.encryption), Some(17));
        assert_eq!(read.service_ticket, Some(None));
        assert!(read.missing_ticket_finding().is_some());

        let mut unknown = cache(false);
        unknown.read_tickets(&tickets[..2], Some("MSSQLSvc/sql:1433"));
        assert_eq!(unknown.state, State::Valid);
        assert_eq!(unknown.principal.as_deref(), Some("bob@EXAMPLE.LOCAL"));
    }

    /// A collection whose other caches could not all be listed may hold the
    /// credentials the library chose: no finding, a limitation with the
    /// code, and its record in the error chain.
    #[test]
    fn a_collection_not_listed_whole_rules_out_the_finding() {
        let mut read = cache(false);
        read.read_tickets(
            &[listed("krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL", 100, true, 18)],
            None,
        );
        assert!(read.missing_ticket_finding().is_some());
        read.collection_failure = Some(Failure::Krb5 {
            code: super::super::KRB5_CC_IO,
            message: Some("Credentials cache I/O operation failed".to_string()),
        });
        assert!(read.missing_ticket_finding().is_none());
        let limitations = read.limitations();
        let unlisted = limitations
            .iter()
            .find(|l| l.id == Some("diagnose.limitation.kerberos_cache_collection_unlisted"))
            .expect("a limitation");
        assert!(unlisted.contains("(KRB5_CC_IO)"), "{unlisted:?}");
        let records = read.records(CheckId::ConnectionAttempt);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].code.as_deref(), Some("KRB5_CC_IO"));
    }

    #[test]
    fn a_service_ticket_with_a_deprecated_type_is_a_finding() {
        let with = |encryption: i32, session_key: i32| {
            let mut ticket = listed("MSSQLSvc/sql:1433@EXAMPLE.LOCAL", 200, false, encryption);
            ticket.ticket.session_key = Some(session_key);
            let mut read = cache(false);
            read.read_tickets(&[ticket], Some("MSSQLSvc/sql:1433"));
            read.deprecated_encryption_finding()
        };
        let finding = |encryption: i32, session_key: i32| {
            let found = with(encryption, session_key).unwrap();
            (found.id.unwrap(), found.render("en-US"))
        };
        // The ticket's own type, with an AES session key.
        let (id, rc4) = finding(23, 18);
        assert_eq!(
            id,
            "diagnose.finding.kerberos_service_ticket_deprecated_etype"
        );
        assert!(rc4.contains("encrypted with rc4-hmac,"), "{rc4}");
        assert!(!rc4.contains("session key"), "{rc4}");
        assert!(with(3, 18).is_some());
        // RFC 8429's triple DES types, with and without a key derivation.
        for (etype, name) in [
            (5, "des3-cbc-md5"),
            (7, "des3-cbc-sha1"),
            (16, "des3-cbc-sha1-kd"),
        ] {
            let (_, found) = finding(etype, 18);
            assert!(
                found.contains(&format!("encrypted with {name},")),
                "{found}"
            );
        }
        // An AES ticket whose session key is RC4 or triple DES.
        for (etype, name) in [(23, "rc4-hmac"), (16, "des3-cbc-sha1-kd")] {
            let (id, found) = finding(18, etype);
            assert_eq!(id, "diagnose.finding.kerberos_session_key_deprecated_etype");
            assert!(
                found.starts_with(&format!(
                    "The session key of the service ticket for the SPN uses {name},"
                )),
                "{found}"
            );
        }
        // Both, of one type or two.
        let (id, both) = finding(23, 23);
        assert_eq!(
            id,
            "diagnose.finding.kerberos_service_ticket_and_session_key_deprecated_etype"
        );
        assert!(
            both.contains("encrypted with rc4-hmac and its session key uses rc4-hmac;"),
            "{both}"
        );
        let (_, mixed) = finding(16, 23);
        assert!(
            mixed.contains("encrypted with des3-cbc-sha1-kd and its session key uses rc4-hmac;"),
            "{mixed}"
        );
        assert_eq!(with(18, 18), None);
        assert_eq!(with(17, 18), None);
    }

    #[test]
    fn a_failed_read_keeps_its_codes() {
        let mut read = cache(false);
        read.state = State::Unreadable;
        read.failure = Some(Failure::Krb5 {
            code: super::super::KRB5_FCC_PERM,
            message: Some(
                "Credentials cache permissions incorrect (filename: /tmp/cc)".to_string(),
            ),
        });
        let records = read.records(CheckId::ConnectionAttempt);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source, "kerberos");
        assert_eq!(records[0].code.as_deref(), Some("KRB5_FCC_PERM"));
        assert_eq!(records[0].native_error, Some(super::super::KRB5_FCC_PERM));
        assert!(records[0].message.contains("(filename: /tmp/cc)"));

        // A system error the library passed on is the operating system's.
        read.failure = Some(Failure::Krb5 {
            code: 1,
            message: Some("Operation not permitted".to_string()),
        });
        let records = read.records(CheckId::ConnectionAttempt);
        assert_eq!(
            (
                records[0].os_error,
                records[0].native_error,
                records[0].code.as_deref()
            ),
            (Some(1), None, None)
        );
        // Labeled as the report labels the operating system's errors, in
        // the locale's words: the label is a catalog message of its own.
        let limitation = &read.limitations()[0];
        assert!(limitation.contains("(system error 1)"), "{limitation:?}");
        assert_eq!(
            limitation.render("qps-ploc").matches("[!!! ").count(),
            2,
            "{}",
            limitation.render("qps-ploc")
        );

        // What did not happen, in plain words; the status is the code.
        read.failure = Some(Failure::Lsa {
            status: 0xC000_005F_u32 as i32,
        });
        let records = read.records(CheckId::ConnectionAttempt);
        assert_eq!(records[0].source, "lsa");
        assert_eq!(
            records[0].code.as_deref(),
            Some("STATUS_NO_SUCH_LOGON_SESSION")
        );
        assert_eq!(
            records[0].message.render("en-US"),
            "Windows did not return the logon session's Kerberos tickets."
        );
        assert!(read.limitations()[0].contains("(STATUS_NO_SUCH_LOGON_SESSION)"));

        assert!(cache(false).records(CheckId::ConnectionAttempt).is_empty());
    }

    /// Every state and logon type the credentials give has plain words for
    /// the text report; a logon type without a name of its own has none.
    #[test]
    fn every_value_the_credentials_give_has_plain_words() {
        let states = [
            State::Valid,
            State::Expired,
            State::NotYetValid,
            State::NoTicket,
            State::NoCache,
            State::Unreadable,
            State::Unavailable,
            State::NotRead,
            State::ThreadKeyring,
        ];
        let mut values: Vec<(&str, String)> = states
            .iter()
            .map(|state| ("ticketGrantingTicket", state.name().to_string()))
            .collect();
        values.extend(
            not_checked_fields(false)
                .into_iter()
                .chain(not_checked_fields(true))
                .filter(|f| f.key == "ticketGrantingTicket")
                .map(|f| ("ticketGrantingTicket", f.value)),
        );
        values.extend(["found", "notFound"].map(|v| ("serviceTicket", v.to_string())));
        values.extend((2..=13).map(|kind| ("logonType", logon_type_name(kind))));
        for (key, value) in &values {
            assert!(value_words(key, value).is_some(), "{key}={value}");
        }
        assert_eq!(value_words("logonType", &logon_type_name(14)), None);
    }
}
