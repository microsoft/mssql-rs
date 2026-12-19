// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A minimal LDAP client (RFC 4511) for one read-only search, off Windows:
//! the realm's directory servers found through DNS (RFC 2782), a SASL
//! GSSAPI bind (RFC 4752) with the user's own Kerberos credentials and the
//! security layer the server offers (sealed, else signed), then the search.
//! Every read and write is bounded by the lookup's deadline.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use mssql_tds::security::{GssapiContext, SecurityContext, SecurityError};

use super::ber;
use super::credentials::principal_realm;
use super::spn_lookup::{Account, AccountKind, Failure, Lookup, Query, Scope, refusal};

/// The most a message, or a protected buffer, may take: far more than one
/// search's answer needs.
const MAX_MESSAGE: usize = 16 << 20;

/// The most servers of each kind tried.
const SERVERS_PER_KIND: usize = 3;

/// The least time a connection to one server is given, however many are
/// left to try: far more than a reachable server takes.
const MIN_CONNECT: Duration = Duration::from_secs(1);

/// The attributes read from an account.
const ATTRIBUTES: [&str; 3] = [
    "sAMAccountName",
    "objectClass",
    "msDS-SupportedEncryptionTypes",
];

/// A directory server, and how much of the directory it searches.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Server {
    host: String,
    port: u16,
    scope: Scope,
    /// The search base: the whole forest (`""`) on a global catalog, the
    /// domain's naming context on a domain controller.
    base: String,
}

/// Looks the SPN up in the directory of the client's realm.
pub(super) fn lookup(query: Query) -> Lookup {
    let realm = query.realm.clone().or_else(|| {
        query
            .credentials_unread
            .then(default_credentials_realm)
            .flatten()
    });
    let Some(realm) = realm.as_deref() else {
        return Lookup::NoCredentials;
    };
    look_up_in(&realm.to_ascii_lowercase(), &query, DIRECTORY)
}

/// How SRV records are found, by a deadline: DNS, or a test's.
type Resolve = fn(&str, Instant) -> Vec<Srv>;

/// How a connection is bound: a SASL GSSAPI bind, or a test's.
type Bind = fn(&mut Connection, &str) -> Result<(), Lookup>;

/// How a server's addresses are found: the system's resolver, or a test's.
type Addresses = fn(&str, u16) -> std::io::Result<Vec<SocketAddr>>;

/// How the directory is reached: where its servers are, their addresses,
/// and how a connection to one is bound.
#[derive(Clone, Copy)]
struct Directory {
    resolve: Resolve,
    addresses: Addresses,
    bind: Bind,
}

/// The directory as DNS lists its servers and the system resolves their
/// names, bound with GSSAPI.
const DIRECTORY: Directory = Directory {
    resolve: srv,
    addresses: system_addresses,
    bind: Connection::bind,
};

/// The addresses the system's resolver finds for `host`.
fn system_addresses(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    (host, port).to_socket_addrs().map(Iterator::collect)
}

/// Looks the SPN up on the first of `servers` that takes the connection.
/// Each connection, the server's name found included, has an equal share of
/// the time left among the servers still to try, these and `after` more, so
/// that one whose name does not resolve or whose port is filtered leaves
/// time for the next; the bind and search have all that is left.
fn lookup_on(servers: &[Server], after: usize, query: &Query, directory: Directory) -> Lookup {
    let mut unreachable = None;
    for (tried, server) in servers.iter().enumerate() {
        let Some(left) = left(query.deadline) else {
            break;
        };
        let share = connect_share(left, servers.len() - tried + after);
        let connect_by = Instant::now() + share;
        match Connection::connect(server, directory.addresses, connect_by, query.deadline) {
            Ok(mut connection) => return connection.lookup(server, query, directory),
            Err(failure) => unreachable = Some(failure),
        }
    }
    Lookup::NoDirectory(unreachable)
}

/// What of `left` a connection may take with `servers` still to try, this
/// one included: an equal share, `MIN_CONNECT` at least, never more than
/// `left`.
fn connect_share(left: Duration, servers: usize) -> Duration {
    let servers = u32::try_from(servers.max(1)).unwrap_or(u32::MAX);
    (left / servers).max(MIN_CONNECT).min(left)
}

/// The realm of the default credentials as GSSAPI finds them for the bind,
/// which uses them: where the cache is not read (macOS). Finding them is
/// part of the lookup, which asks a KDC for the directory's ticket anyway.
fn default_credentials_realm() -> Option<String> {
    let principal = mssql_tds::security::unix::default_principal_name().ok()?;
    principal_realm(&principal).map(str::to_string)
}

/// Looks the SPN up in the directory of `domain`, a DNS name, as DNS lists
/// its servers: Active Directory's own records, which no other directory
/// has, so that an empty answer means that no account has the SPN. Its
/// global catalogs are searched first, as only they cover the forest (only
/// a forest's root domain has their records: a child domain's controllers
/// name the forest whose are searched, [`Connection::lookup`]); its domain
/// controllers when no catalog takes the connection. Their records are
/// asked for only then, so that DNS that does not answer for them keeps no
/// catalog from being searched; the catalogs' connections leave them their
/// share of the time.
fn look_up_in(domain: &str, query: &Query, directory: Directory) -> Lookup {
    let catalogs = global_catalogs(domain, directory.resolve, query.deadline);
    let unreachable = match lookup_on(&catalogs, SERVERS_PER_KIND, query, directory) {
        Lookup::NoDirectory(unreachable) => unreachable,
        looked_up => return looked_up,
    };
    let controllers = domain_controllers(domain, directory.resolve, query.deadline);
    match lookup_on(&controllers, 0, query, directory) {
        Lookup::NoDirectory(None) => Lookup::NoDirectory(unreachable),
        looked_up => looked_up,
    }
}

/// The domain controllers `resolve` lists for `domain`, a DNS name, by `by`,
/// the first few: each searches its domain.
fn domain_controllers(domain: &str, resolve: Resolve, by: Instant) -> Vec<Server> {
    let naming_context = domain
        .split('.')
        .filter(|label| !label.is_empty())
        .map(|label| format!("DC={label}"))
        .collect::<Vec<_>>()
        .join(",");
    resolve(&format!("_ldap._tcp.dc._msdcs.{domain}"), by)
        .into_iter()
        .take(SERVERS_PER_KIND)
        .map(|record| Server {
            host: record.target,
            port: record.port,
            scope: Scope::Domain,
            base: naming_context.clone(),
        })
        .collect()
}

/// The global catalogs `resolve` lists, by `by`, for the forest whose root
/// domain is `forest` (a DNS name): only the forest's root has their
/// records.
fn global_catalogs(forest: &str, resolve: Resolve, by: Instant) -> Vec<Server> {
    catalog_servers(resolve(&format!("_gc._tcp.{forest}"), by))
}

/// The global catalogs `records` list, the first few.
fn catalog_servers(records: Vec<Srv>) -> Vec<Server> {
    records
        .into_iter()
        .take(SERVERS_PER_KIND)
        .map(|record| Server {
            host: record.target,
            port: record.port,
            scope: Scope::Forest,
            base: String::new(),
        })
        .collect()
}

/// What `work` comes to if it is done by `deadline`, else `None`. It may
/// block for longer, on DNS or a KDC: it runs on a thread of its own, which
/// is left to finish alone.
fn finished_by<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let left = left(deadline)?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("sqlcmd-diagnose-ldap".to_string())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .ok()?;
    receiver.recv_timeout(left).ok()
}

/// The DNS name of a domain's naming context (`DC=contoso,DC=com`), if it
/// is one.
fn dns_name(naming_context: &str) -> Option<String> {
    let labels = naming_context
        .split(',')
        .map(|component| {
            let (attribute, label) = component.trim().split_once('=')?;
            (attribute.trim().eq_ignore_ascii_case("DC") && !label.trim().is_empty())
                .then(|| label.trim().to_ascii_lowercase())
        })
        .collect::<Option<Vec<_>>>()?;
    (!labels.is_empty()).then(|| labels.join("."))
}

/// An SRV record (RFC 2782).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Srv {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

/// The SRV records DNS has for `name`, in the order to try them: by
/// priority, then the heaviest first, asked for in the process's turn at
/// the resolver if it comes by `deadline` ([`resolver_turn`]).
fn srv(name: &str, deadline: Instant) -> Vec<Srv> {
    srv_with(res_query(), name, deadline)
}

/// [`srv`], asked of `query`: the resolver's `res_query`, or a test's.
fn srv_with(query: Option<ResQuery>, name: &str, deadline: Instant) -> Vec<Srv> {
    let (Some(query), Ok(name)) = (query, std::ffi::CString::new(name)) else {
        return Vec::new();
    };
    let Some(_turn) = resolver_turn(deadline) else {
        return Vec::new();
    };
    let mut answer = vec![0u8; 4096];
    loop {
        // SAFETY: `answer` holds `len` writable bytes and `name` is a C string.
        let length = unsafe {
            query(
                name.as_ptr(),
                1,  // C_IN
                33, // T_SRV
                answer.as_mut_ptr(),
                c_int::try_from(answer.len()).unwrap_or(c_int::MAX),
            )
        };
        let Ok(length) = usize::try_from(length) else {
            return Vec::new();
        };
        if length > answer.len() && answer.len() < 65_536 {
            answer.resize(65_536, 0);
            continue;
        }
        return srv_records(&answer[..length.min(answer.len())]).unwrap_or_default();
    }
}

type ResQuery = unsafe extern "C" fn(*const c_char, c_int, c_int, *mut u8, c_int) -> c_int;

/// The process's turn at the resolver, which a query holds while it runs,
/// one left to finish alone past its lookup's time included: Apple's
/// libresolv shares its state (`_res`) across threads for a program built
/// for macOS before 15.4, as sqlcmd is (glibc's is per thread, and musl
/// keeps none), and a later diagnosis's query must not run beside one still
/// running. It is waited for until `deadline` at most: a query whose time
/// has run out by then is not asked, so that none outlives, waiting, the
/// lookup that wanted it.
fn resolver_turn(deadline: Instant) -> Option<ResolverTurn> {
    let mut busy = RESOLVER_BUSY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let left = left(deadline)?;
        if !*busy {
            break;
        }
        busy = RESOLVER_FREED
            .wait_timeout(busy, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    *busy = true;
    Some(ResolverTurn)
}

/// Whether a query has the resolver's turn, and the signal that it gave it
/// up.
static RESOLVER_BUSY: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
static RESOLVER_FREED: std::sync::Condvar = std::sync::Condvar::new();

/// A query's turn at the resolver, given up when dropped.
struct ResolverTurn;

impl Drop for ResolverTurn {
    fn drop(&mut self) {
        *RESOLVER_BUSY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        RESOLVER_FREED.notify_one();
    }
}

/// The resolver's `res_query`: libc's own (glibc 2.34 and later, musl), else
/// the resolver library's, loaded at run time.
fn res_query() -> Option<ResQuery> {
    static QUERY: OnceLock<Option<ResQuery>> = OnceLock::new();
    *QUERY.get_or_init(|| {
        const NAMES: [&CStr; 3] = [c"res_query", c"__res_query", c"res_9_query"];
        #[cfg(target_os = "macos")]
        const LIBRARY: &CStr = c"/usr/lib/libresolv.9.dylib";
        #[cfg(not(target_os = "macos"))]
        const LIBRARY: &CStr = c"libresolv.so.2";
        let find = |handle: *mut c_void| {
            NAMES.iter().find_map(|name| {
                // SAFETY: a valid handle and a C string.
                let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
                // SAFETY: the resolver's res_query, of this signature.
                (!symbol.is_null())
                    .then(|| unsafe { std::mem::transmute::<*mut c_void, ResQuery>(symbol) })
            })
        };
        find(libc::RTLD_DEFAULT).or_else(|| {
            // SAFETY: a constant library name; the handle stays open for
            // the process's life.
            let handle =
                unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            (!handle.is_null()).then(|| find(handle)).flatten()
        })
    })
}

/// The SRV records of a DNS answer (RFC 1035 4.1), in the order to try them.
fn srv_records(message: &[u8]) -> Option<Vec<Srv>> {
    let count = |at: usize| {
        Some(u16::from_be_bytes([
            *message.get(at)?,
            *message.get(at + 1)?,
        ]))
    };
    let questions = count(4)?;
    let answers = count(6)?;
    let mut at = 12;
    for _ in 0..questions {
        at = skip_name(message, at)? + 4;
    }
    let mut records = Vec::new();
    for _ in 0..answers {
        at = skip_name(message, at)?;
        let kind = count(at)?;
        let length = usize::from(count(at + 8)?);
        let data = at + 10;
        if message.len() < data + length {
            return None;
        }
        if kind == 33 && length >= 7 {
            let target = read_name(message, data + 6)?;
            if !target.is_empty() {
                records.push(Srv {
                    priority: count(data)?,
                    weight: count(data + 2)?,
                    port: count(data + 4)?,
                    target,
                });
            }
        }
        at = data + length;
    }
    records.sort_by_key(|r| (r.priority, std::cmp::Reverse(r.weight)));
    Some(records)
}

/// Where the name at `at` ends.
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *message.get(at)?;
        match length {
            0 => return Some(at + 1),
            l if l & 0xC0 == 0xC0 => return Some(at + 2),
            l => at += 1 + usize::from(l),
        }
    }
}

/// The name at `at`, following compression pointers, without the root's
/// trailing dot.
fn read_name(message: &[u8], mut at: usize) -> Option<String> {
    let mut labels: Vec<String> = Vec::new();
    for _ in 0..128 {
        let length = *message.get(at)?;
        match length {
            0 => return Some(labels.join(".")),
            l if l & 0xC0 == 0xC0 => {
                at = (usize::from(l & 0x3F) << 8) | usize::from(*message.get(at + 1)?);
            }
            l => {
                let label = message.get(at + 1..at + 1 + usize::from(l))?;
                labels.push(String::from_utf8_lossy(label).into_owned());
                at += 1 + usize::from(l);
            }
        }
    }
    None
}

/// An LDAP message's operation, as far as the lookup reads it.
#[derive(Debug, PartialEq, Eq)]
enum Operation {
    Bind {
        result: LdapResult,
        server_credentials: Option<Vec<u8>>,
    },
    Entry(Vec<(String, Vec<String>)>),
    Done(LdapResult),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LdapResult {
    code: u32,
    message: String,
}

impl LdapResult {
    fn failure(self) -> Failure {
        Failure::Ldap {
            code: self.code,
            message: Some(self.message),
        }
    }
}

/// An LDAP message's id and operation.
fn parse_message(pdu: &[u8]) -> Option<(i64, Operation)> {
    let (content, _) = ber::element(pdu, 0x30)?;
    let id = ber::integer(content)?;
    let (_, _, rest) = ber::next(content)?;
    let (tag, operation, _) = ber::next(rest)?;
    let operation = match tag {
        0x61 => {
            let (result, rest) = ldap_result(operation)?;
            Operation::Bind {
                result,
                server_credentials: ber::field(rest, 0x87).map(<[u8]>::to_vec),
            }
        }
        0x64 => Operation::Entry(attributes(operation)?),
        0x65 => Operation::Done(ldap_result(operation)?.0),
        _ => Operation::Other,
    };
    Some((id, operation))
}

/// An LDAPResult's code and diagnostic message, and what follows them.
fn ldap_result(operation: &[u8]) -> Option<(LdapResult, &[u8])> {
    let code = u32::try_from(ber::tagged_integer(operation, 0x0A)?).ok()?;
    let (_, _, rest) = ber::next(operation)?;
    let (_, rest) = ber::element(rest, 0x04)?;
    let (message, rest) = ber::element(rest, 0x04)?;
    Some((
        LdapResult {
            code,
            message: String::from_utf8_lossy(message).into_owned(),
        },
        rest,
    ))
}

/// A search entry's attributes and their values.
fn attributes(entry: &[u8]) -> Option<Vec<(String, Vec<String>)>> {
    let (_, rest) = ber::element(entry, 0x04)?;
    let (mut list, _) = ber::element(rest, 0x30)?;
    let mut attributes = Vec::new();
    while !list.is_empty() {
        let (attribute, rest) = ber::element(list, 0x30)?;
        let (name, values) = ber::element(attribute, 0x04)?;
        let (mut values, _) = ber::element(values, 0x31)?;
        let mut read = Vec::new();
        while !values.is_empty() {
            let (value, rest) = ber::element(values, 0x04)?;
            read.push(String::from_utf8_lossy(value).into_owned());
            values = rest;
        }
        attributes.push((String::from_utf8_lossy(name).into_owned(), read));
        list = rest;
    }
    Some(attributes)
}

/// An account from a search entry's attributes.
fn account(attributes: &[(String, Vec<String>)]) -> Account {
    let values = |name: &str| {
        attributes
            .iter()
            .find(|(attribute, _)| attribute.eq_ignore_ascii_case(name))
            .map_or(&[][..], |(_, values)| values.as_slice())
    };
    Account {
        name: values("sAMAccountName")
            .first()
            .cloned()
            .unwrap_or_default(),
        kind: AccountKind::of(values("objectClass")),
        // A signed 32-bit number in the directory.
        encryption_types: values("msDS-SupportedEncryptionTypes")
            .first()
            .and_then(|value| value.trim().parse::<i64>().ok())
            .map(|value| value as u32),
    }
}

/// A SASL bind request with GSSAPI's `credentials`.
fn bind_request(credentials: &[u8]) -> Vec<u8> {
    let mut sasl = ber::tlv(0x04, b"GSSAPI");
    sasl.extend(ber::tlv(0x04, credentials));
    let mut content = ber::number(0x02, 3);
    content.extend(ber::tlv(0x04, b""));
    content.extend(ber::tlv(0xA3, &sasl));
    ber::tlv(0x60, &content)
}

/// A subtree search of `base` for the accounts whose `attribute` is
/// `value`, two at most, within `seconds`.
fn search_request(base: &str, attribute: &str, value: &str, seconds: i64) -> Vec<u8> {
    let mut content = ber::tlv(0x04, base.as_bytes());
    content.extend(ber::number(0x0A, 2)); // wholeSubtree
    content.extend(ber::number(0x0A, 0)); // neverDerefAliases
    content.extend(ber::number(0x02, 2)); // more than one is all that matters
    content.extend(ber::number(0x02, seconds));
    content.extend(ber::tlv(0x01, &[0x00])); // typesOnly: FALSE
    let mut assertion = ber::tlv(0x04, attribute.as_bytes());
    assertion.extend(ber::tlv(0x04, value.as_bytes()));
    content.extend(ber::tlv(0xA3, &assertion)); // equalityMatch
    let attributes: Vec<u8> = ATTRIBUTES
        .iter()
        .flat_map(|attribute| ber::tlv(0x04, attribute.as_bytes()))
        .collect();
    content.extend(ber::tlv(0x30, &attributes));
    ber::tlv(0x63, &content)
}

/// A read of the server's RootDSE (RFC 4512) for the naming context of its
/// forest's root domain (Active Directory's `rootDomainNamingContext`),
/// within `seconds`.
fn root_dse_request(seconds: i64) -> Vec<u8> {
    let mut content = ber::tlv(0x04, b"");
    content.extend(ber::number(0x0A, 0)); // baseObject
    content.extend(ber::number(0x0A, 0)); // neverDerefAliases
    content.extend(ber::number(0x02, 1));
    content.extend(ber::number(0x02, seconds));
    content.extend(ber::tlv(0x01, &[0x00])); // typesOnly: FALSE
    content.extend(ber::tlv(0x87, b"objectClass")); // present
    content.extend(ber::tlv(
        0x30,
        &ber::tlv(0x04, ROOT_DOMAIN_NAMING_CONTEXT.as_bytes()),
    ));
    ber::tlv(0x63, &content)
}

/// The RootDSE attribute naming the forest's root domain.
const ROOT_DOMAIN_NAMING_CONTEXT: &str = "rootDomainNamingContext";

/// The security layer RFC 4752 lets the client choose from the server's
/// offer: confidentiality, when the established context provides it, else
/// integrity; the largest buffer the server takes (RFC 4752 3.1); and the
/// reply that chooses the layer, with the largest buffer the client takes
/// (64 KiB) and no authorization identity. An offer of neither is refused:
/// an answer that is not signed could be anyone's. So is one of a layer the
/// server takes no buffer on.
fn choose_layer(offer: &[u8], confidentiality: bool) -> Option<(bool, usize, [u8; 4])> {
    let &[layers, high, middle, low] = offer else {
        return None;
    };
    let largest = usize::from(high) << 16 | usize::from(middle) << 8 | usize::from(low);
    let (chosen, seal) = if layers & 4 != 0 && confidentiality {
        (4, true)
    } else if layers & 2 != 0 {
        (2, false)
    } else {
        return None;
    };
    (largest > 0).then_some((seal, largest, [chosen, 0x01, 0x00, 0x00]))
}

/// What a security layer needs of the established context: GSSAPI's wrap
/// and unwrap, each saying whether the message was sealed.
trait Protect {
    fn wrap(&mut self, seal: bool, message: &[u8]) -> Result<(Vec<u8>, bool), SecurityError>;
    fn unwrap(&mut self, token: &[u8]) -> Result<(Vec<u8>, bool), SecurityError>;
}

impl Protect for GssapiContext {
    fn wrap(&mut self, seal: bool, message: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
        GssapiContext::wrap(self, seal, message)
    }

    fn unwrap(&mut self, token: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
        GssapiContext::unwrap(self, token)
    }
}

/// The security layer a bind established: messages are signed, and sealed
/// when `seal`, each one: a message on a sealed layer that the context did
/// not seal is refused, sent or received. What is sent goes in buffers the
/// server takes: `per_buffer` bytes of it in each at most, which the
/// context wraps in no more than `largest_buffer` (RFC 4752 3.1).
struct Layer {
    context: Box<dyn Protect>,
    seal: bool,
    per_buffer: usize,
    largest_buffer: usize,
}

/// One connection to a directory server.
struct Connection {
    stream: TcpStream,
    deadline: Instant,
    /// The bind's security layer, once established; the bind's own
    /// messages go without one.
    layer: Option<Layer>,
    /// What was read (and unwrapped) but not yet taken as a message.
    received: Vec<u8>,
    /// What was read of the layer's next buffer, while it is not whole yet.
    wrapped: Vec<u8>,
    next_id: i64,
}

impl Connection {
    /// Connects to `server` by `connect_by`, its addresses as `addresses`
    /// finds them by then too: on a thread of their own, as a resolver can
    /// block for longer. The connection's reads and writes are bounded by
    /// `deadline`.
    fn connect(
        server: &Server,
        addresses: Addresses,
        connect_by: Instant,
        deadline: Instant,
    ) -> Result<Self, Failure> {
        let (host, port) = (server.host.clone(), server.port);
        let addresses = finished_by(connect_by, move || addresses(&host, port))
            .ok_or_else(|| os_failure(timed_out()))?
            .map_err(os_failure)?;
        let mut last = None;
        for address in addresses {
            let Some(left) = left(connect_by) else {
                break;
            };
            match TcpStream::connect_timeout(&address, left) {
                Ok(stream) => {
                    return Ok(Self {
                        stream,
                        deadline,
                        layer: None,
                        received: Vec::new(),
                        wrapped: Vec::new(),
                        next_id: 1,
                    });
                }
                Err(error) => last = Some(os_failure(error)),
            }
        }
        Err(last.unwrap_or_else(|| os_failure(timed_out())))
    }

    /// Binds, then searches for the SPN, and says what it came to. On a
    /// domain controller of a domain that is not its forest's root, a
    /// global catalog of the forest is searched first, as only it covers
    /// the forest; the domain, when none completes the search. That detour,
    /// from reading the root's name and finding its catalogs to their
    /// search, has half the time left when it starts: the domain's own
    /// search, on this connection already bound, keeps the other half,
    /// whatever the detour comes to. The catalogs are searched on a thread
    /// of their own, as their names, binds and searches can block past it.
    fn lookup(&mut self, server: &Server, query: &Query, directory: Directory) -> Lookup {
        let looked_up = (directory.bind)(self, &server.host).and_then(|()| {
            let detour = query.deadline - left(query.deadline).unwrap_or_default() / 2;
            if let Some(catalogs) = self.forest_catalogs(server, directory.resolve, detour) {
                let forest = Query {
                    deadline: detour,
                    ..query.clone()
                };
                let searched =
                    finished_by(detour, move || lookup_on(&catalogs, 0, &forest, directory));
                if let Some(found @ Lookup::Searched { .. }) = searched {
                    return Ok(found);
                }
            }
            self.search(server, "servicePrincipalName", &query.spn)
        });
        let _ = self.send(&[0x42, 0x00]); // UnbindRequest, as far as time allows
        looked_up.unwrap_or_else(|lookup| lookup)
    }

    /// On a domain controller (`server`), the global catalogs of its
    /// domain's forest when its domain is not the forest's root, as its
    /// RootDSE names the root: a child domain has none under its own name.
    /// `None` on a global catalog, for a forest's root domain, or when the
    /// root could not be read. The root is read, and its catalogs' records
    /// found, by `by`.
    fn forest_catalogs(
        &mut self,
        server: &Server,
        resolve: Resolve,
        by: Instant,
    ) -> Option<Vec<Server>> {
        if server.scope != Scope::Domain {
            return None;
        }
        let deadline = std::mem::replace(&mut self.deadline, by);
        let root = self.root_domain_naming_context();
        self.deadline = deadline;
        let root = root?;
        if root.eq_ignore_ascii_case(&server.base) {
            return None;
        }
        let name = format!("_gc._tcp.{}", dns_name(&root)?);
        let records = finished_by(by, move || resolve(&name, by)).unwrap_or_default();
        Some(catalog_servers(records))
    }

    /// The naming context of the forest's root domain, as the server's
    /// RootDSE gives it.
    fn root_domain_naming_context(&mut self) -> Option<String> {
        let seconds = left(self.deadline)
            .map_or(1, |left| i64::try_from(left.as_secs()).unwrap_or(i64::MAX))
            .clamp(1, i64::from(i32::MAX));
        let id = self.send(&root_dse_request(seconds)).ok()?;
        let mut root = None;
        loop {
            match self.receive(id).ok()? {
                Operation::Entry(attributes) => {
                    root = root.or_else(|| {
                        attributes
                            .into_iter()
                            .find(|(name, _)| name.eq_ignore_ascii_case(ROOT_DOMAIN_NAMING_CONTEXT))
                            .and_then(|(_, values)| values.into_iter().next())
                    });
                }
                Operation::Done(result) => return root.filter(|_| result.code == 0),
                Operation::Other | Operation::Bind { .. } => {}
            }
        }
    }

    /// A SASL GSSAPI bind, as RFC 4752 runs it. It succeeds only once the
    /// server proved itself (mutual authentication) and a signed or sealed
    /// layer was agreed, so that the search's answer is the server's.
    fn bind(&mut self, host: &str) -> Result<(), Lookup> {
        let mut context = GssapiContext::for_ldap(host).map_err(security_failure)?;
        let mut token = context.generate_token(None).map_err(security_failure)?.data;
        for _ in 0..8 {
            let id = self.send(&bind_request(&token)).map_err(Lookup::Failed)?;
            let (result, credentials) = match self.receive(id).map_err(Lookup::Failed)? {
                Operation::Bind {
                    result,
                    server_credentials,
                } => (result, server_credentials.unwrap_or_default()),
                _ => return Err(Lookup::Failed(protocol_failure())),
            };
            match result.code {
                // Success before then is not trusted.
                0 => return Err(Lookup::Failed(protocol_failure())),
                14 if !context.is_complete() => {
                    token = context
                        .generate_token(Some(&credentials))
                        .map_err(security_failure)?
                        .data;
                }
                14 => {
                    let (offer, _) = context.unwrap(&credentials).map_err(security_failure)?;
                    let (seal, largest_buffer, reply) =
                        choose_layer(&offer, context.confidentiality())
                            .ok_or_else(|| Lookup::Failed(protocol_failure()))?;
                    let per_buffer = context
                        .wrap_size_limit(seal, largest_buffer)
                        .map_err(security_failure)?;
                    let (wrapped, _) = context.wrap(false, &reply).map_err(security_failure)?;
                    let id = self.send(&bind_request(&wrapped)).map_err(Lookup::Failed)?;
                    match self.receive(id).map_err(Lookup::Failed)? {
                        Operation::Bind { result, .. } if result.code == 0 => {
                            self.establish(Layer {
                                context: Box::new(context),
                                seal,
                                per_buffer,
                                largest_buffer,
                            })
                            .map_err(Lookup::Failed)?;
                            return Ok(());
                        }
                        Operation::Bind { result, .. } => return Err(ldap_failure(result)),
                        _ => return Err(Lookup::Failed(protocol_failure())),
                    }
                }
                _ => return Err(ldap_failure(result)),
            }
        }
        Err(Lookup::Failed(protocol_failure()))
    }

    /// Puts `layer` in place once the bind completed: every message after
    /// the final bind response is protected by it, so anything already read
    /// past that response, unprotected, fails the lookup rather than being
    /// taken as the directory's.
    fn establish(&mut self, layer: Layer) -> Result<(), Failure> {
        if !self.received.is_empty() {
            return Err(protocol_failure());
        }
        self.layer = Some(layer);
        Ok(())
    }

    /// Searches for the accounts whose `attribute` is `value`.
    fn search(&mut self, server: &Server, attribute: &str, value: &str) -> Result<Lookup, Lookup> {
        let seconds = left(self.deadline)
            .map_or(1, |left| i64::try_from(left.as_secs()).unwrap_or(i64::MAX))
            .clamp(1, i64::from(i32::MAX));
        let id = self
            .send(&search_request(&server.base, attribute, value, seconds))
            .map_err(Lookup::Failed)?;
        let mut accounts = Vec::new();
        loop {
            match self.receive(id).map_err(Lookup::Failed)? {
                Operation::Entry(attributes) => {
                    accounts.push(account(&attributes));
                    // More than one is all that matters: the size limit's
                    // end, or a server that ignores it, is not read.
                    if accounts.len() == 2 {
                        return Ok(Lookup::Searched {
                            scope: server.scope,
                            accounts,
                        });
                    }
                }
                Operation::Done(result) => {
                    return match result.code {
                        0 => Ok(Lookup::Searched {
                            scope: server.scope,
                            accounts,
                        }),
                        _ => Err(ldap_failure(result)),
                    };
                }
                // Continuation references point outside what is searched.
                Operation::Other | Operation::Bind { .. } => {}
            }
        }
    }

    /// Sends `operation` as a message, protected when a layer was
    /// established; its id.
    fn send(&mut self, operation: &[u8]) -> Result<i64, Failure> {
        let id = self.next_id;
        self.next_id += 1;
        let mut content = ber::number(0x02, id);
        content.extend_from_slice(operation);
        let message = ber::tlv(0x30, &content);
        let bytes = match &mut self.layer {
            None => message,
            Some(layer) => {
                // In as many buffers as the server needs, each one it takes,
                // all made before any is sent.
                if layer.per_buffer == 0 {
                    return Err(protocol_failure());
                }
                let mut framed = Vec::new();
                for part in message.chunks(layer.per_buffer) {
                    let (token, sealed) = layer
                        .context
                        .wrap(layer.seal, part)
                        .map_err(Failure::Security)?;
                    if layer.seal && !sealed {
                        return Err(not_sealed());
                    }
                    if token.len() > layer.largest_buffer {
                        return Err(protocol_failure());
                    }
                    framed.extend(
                        u32::try_from(token.len())
                            .map_err(|_| protocol_failure())?
                            .to_be_bytes(),
                    );
                    framed.extend(token);
                }
                framed
            }
        };
        let left = left(self.deadline).ok_or_else(|| os_failure(timed_out()))?;
        self.stream
            .set_write_timeout(Some(left))
            .and_then(|()| self.stream.write_all(&bytes))
            .map_err(os_failure)?;
        Ok(id)
    }

    /// The next message answering `id`; others, such as a notice of
    /// disconnection (id 0), are passed over.
    fn receive(&mut self, id: i64) -> Result<Operation, Failure> {
        loop {
            let length = ber::framed_length(&self.received).map_err(|()| protocol_failure())?;
            match length {
                Some(length) if length > MAX_MESSAGE => return Err(protocol_failure()),
                Some(length) if self.received.len() >= length => {
                    let message: Vec<u8> = self.received.drain(..length).collect();
                    let (found, operation) =
                        parse_message(&message).ok_or_else(protocol_failure)?;
                    if found == id {
                        return Ok(operation);
                    }
                }
                _ => self.fill()?,
            }
        }
    }

    /// Reads more of the stream: a protected buffer, unwrapped, or what the
    /// socket has.
    fn fill(&mut self) -> Result<(), Failure> {
        let more = match &mut self.layer {
            Some(layer) => {
                // The buffer's length, then the buffer, kept as they come: a
                // read that runs out of time partway leaves the rest to the
                // next, so what follows is still read in step.
                let token = loop {
                    let whole = match self.wrapped.first_chunk::<4>() {
                        Some(length) => match u32::from_be_bytes(*length) as usize {
                            length if length <= MAX_MESSAGE => 4 + length,
                            _ => return Err(protocol_failure()),
                        },
                        None => 4,
                    };
                    let have = self.wrapped.len();
                    if have == whole {
                        break std::mem::take(&mut self.wrapped).split_off(4);
                    }
                    let mut buffer = vec![0u8; (whole - have).min(16 << 10)];
                    let read = read(&mut self.stream, self.deadline, &mut buffer)?;
                    self.wrapped.extend_from_slice(&buffer[..read]);
                };
                let (message, sealed) = layer.context.unwrap(&token).map_err(Failure::Security)?;
                if layer.seal && !sealed {
                    return Err(not_sealed());
                }
                message
            }
            None => {
                // Only up to the end of the message under way, its header a
                // byte at a time: what follows the final bind response is the
                // security layer's (RFC 4422, 3.7), which `unwrap` checks.
                let wanted =
                    match ber::framed_length(&self.received).map_err(|()| protocol_failure())? {
                        Some(length) => length.saturating_sub(self.received.len()),
                        None => 1,
                    }
                    .clamp(1, 16 << 10);
                let mut buffer = vec![0u8; wanted];
                let read = read(&mut self.stream, self.deadline, &mut buffer)?;
                buffer.truncate(read);
                buffer
            }
        };
        if self.received.len() + more.len() > MAX_MESSAGE {
            return Err(protocol_failure());
        }
        self.received.extend(more);
        Ok(())
    }
}

/// Reads what `stream` has by `deadline`; a closed stream is a failure.
fn read(stream: &mut TcpStream, deadline: Instant, buffer: &mut [u8]) -> Result<usize, Failure> {
    let left = left(deadline).ok_or_else(|| os_failure(timed_out()))?;
    stream.set_read_timeout(Some(left)).map_err(os_failure)?;
    match stream.read(buffer).map_err(os_failure)? {
        0 => Err(closed()),
        read => Ok(read),
    }
}

/// The time left before `deadline`, if any.
fn left(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

fn timed_out() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::TimedOut)
}

fn os_failure(error: std::io::Error) -> Failure {
    Failure::Os {
        code: error.raw_os_error(),
        message: error.to_string(),
    }
}

/// The server closed the connection: LDAP clients' `LDAP_SERVER_DOWN`, as
/// Windows LDAP reports the same.
fn closed() -> Failure {
    Failure::Ldap {
        code: 0x51,
        message: None,
    }
}

/// A message that does not decode as LDAP: LDAP's own protocolError.
fn protocol_failure() -> Failure {
    Failure::Ldap {
        code: 2,
        message: None,
    }
}

/// A message the context did not seal on a sealed layer: GSSAPI's own
/// failure to give the protection agreed.
fn not_sealed() -> Failure {
    Failure::Security(SecurityError::GssapiError {
        major: 14 << 16, // GSS_S_BAD_QOP
        minor: 0,
        message: "A message on the sealed security layer was not sealed".to_string(),
    })
}

fn ldap_failure(result: LdapResult) -> Lookup {
    if refusal(result.code) {
        Lookup::Refused(result.failure())
    } else {
        Lookup::Failed(result.failure())
    }
}

/// A GSSAPI failure binding: no credentials to bind with, or the bind's own
/// failure.
fn security_failure(error: SecurityError) -> Lookup {
    match &error {
        SecurityError::GssapiError { major, .. } if (major >> 16) & 0xFF == 7 => {
            Lookup::NoCredentials
        }
        SecurityError::NoCredentials | SecurityError::CredentialsExpired => Lookup::NoCredentials,
        _ => Lookup::Failed(Failure::Security(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Connection {
        /// A connection to `server`, whose name the system resolves.
        fn open(server: &Server, connect_by: Instant, deadline: Instant) -> Result<Self, Failure> {
            Self::connect(server, system_addresses, connect_by, deadline)
        }
    }

    /// A DNS answer for `_gc._tcp.example.local` with `records` (priority,
    /// weight, port, target), the targets compressed against the question
    /// where they can be.
    fn answer(records: &[(u16, u16, u16, &str)]) -> Vec<u8> {
        let mut message = vec![0x12, 0x34, 0x81, 0x80, 0, 1];
        message.extend((records.len() as u16).to_be_bytes());
        message.extend([0, 0, 0, 0]);
        let name = |name: &str| {
            let mut encoded = Vec::new();
            for label in name.split('.').filter(|label| !label.is_empty()) {
                encoded.push(label.len() as u8);
                encoded.extend(label.as_bytes());
            }
            encoded.push(0);
            encoded
        };
        message.extend(name("_gc._tcp.example.local"));
        message.extend([0, 33, 0, 1]);
        for (priority, weight, port, target) in records {
            message.extend([0xC0, 12, 0, 33, 0, 1, 0, 0, 0x0E, 0x10]);
            // `dc.example.local` points into the question's `example.local`.
            let target = match target.strip_suffix(".example.local") {
                Some(host) => {
                    let mut encoded = vec![host.len() as u8];
                    encoded.extend(host.as_bytes());
                    encoded.extend([0xC0, 12 + 9]);
                    encoded
                }
                None => name(target),
            };
            message.extend(((6 + target.len()) as u16).to_be_bytes());
            message.extend(priority.to_be_bytes());
            message.extend(weight.to_be_bytes());
            message.extend(port.to_be_bytes());
            message.extend(target);
        }
        message
    }

    #[test]
    fn srv_records_are_read_in_the_order_to_try_them() {
        let message = answer(&[
            (10, 5, 3268, "dc2.example.local"),
            (0, 10, 3268, "dc1.example.local"),
            (0, 90, 3268, "dc3.other.example"),
            (0, 0, 0, "."),
        ]);
        let targets: Vec<(String, u16)> = srv_records(&message)
            .unwrap()
            .into_iter()
            .map(|r| (r.target, r.port))
            .collect();
        assert_eq!(
            targets,
            [
                ("dc3.other.example".to_string(), 3268),
                ("dc1.example.local".to_string(), 3268),
                ("dc2.example.local".to_string(), 3268),
            ],
            "no service ('.') is not a server"
        );
        for end in 0..message.len() {
            let _ = srv_records(&message[..end]);
        }
        // A target that points to itself is not followed forever.
        let mut looped = vec![0, 0, 0x81, 0x80, 0, 0, 0, 1, 0, 0, 0, 0];
        looped.extend([
            0xC0, 12, 0, 33, 0, 1, 0, 0, 0, 60, 0, 8, 0, 0, 0, 0, 0x0C, 0x8C,
        ]);
        looped.extend([0xC0, 30]);
        assert_eq!(srv_records(&looped), None);
    }

    fn result(tag: u8, code: i64, message: &str, extra: &[u8]) -> Vec<u8> {
        let mut content = ber::number(0x0A, code);
        content.extend(ber::tlv(0x04, b""));
        content.extend(ber::tlv(0x04, message.as_bytes()));
        content.extend_from_slice(extra);
        ber::tlv(tag, &content)
    }

    fn message(id: i64, operation: &[u8]) -> Vec<u8> {
        let mut content = ber::number(0x02, id);
        content.extend_from_slice(operation);
        ber::tlv(0x30, &content)
    }

    /// One query at a time at the resolver in the process: a query left to
    /// finish alone past its lookup's time, as a diagnosis that ran out of
    /// time leaves it, keeps a later diagnosis's waiting until it is done,
    /// rather than running beside it. A later one whose deadline comes
    /// first, or has passed, is never asked.
    #[test]
    fn a_query_left_running_keeps_a_later_one_waiting_until_its_deadline() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        static RUNNING: AtomicBool = AtomicBool::new(false);
        assert!(resolver_turn(Instant::now()).is_none());
        let (holding, held) = std::sync::mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(100);
        let left_behind = finished_by(deadline, move || {
            let Some(_turn) = resolver_turn(Instant::now() + Duration::from_secs(10)) else {
                return;
            };
            RUNNING.store(true, SeqCst);
            let _ = holding.send(());
            std::thread::sleep(Duration::from_secs(1));
            RUNNING.store(false, SeqCst);
        });
        assert!(left_behind.is_none());
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        let asked = Instant::now();
        assert!(resolver_turn(asked + Duration::from_millis(200)).is_none());
        assert!(asked.elapsed() < Duration::from_millis(800));
        let turn = resolver_turn(Instant::now() + Duration::from_secs(10));
        assert!(turn.is_some());
        assert!(!RUNNING.load(SeqCst));
    }

    /// `srv` asks the resolver in the process's turn, holding it while it
    /// asks, and does not ask at all when another holds the turn past its
    /// deadline.
    #[test]
    fn srv_asks_in_its_turn_and_never_past_its_deadline() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        static IN_TURN: AtomicBool = AtomicBool::new(false);
        // A resolver that reads none of its arguments: a safe function, which
        // the resolver's unsafe signature takes.
        extern "C" fn query(_: *const c_char, _: c_int, _: c_int, _: *mut u8, _: c_int) -> c_int {
            ASKED.fetch_add(1, SeqCst);
            let busy = *RESOLVER_BUSY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            IN_TURN.store(busy, SeqCst);
            -1
        }
        let in_time = Instant::now() + Duration::from_secs(10);
        assert!(srv_with(Some(query), "_gc._tcp.contoso.com", in_time).is_empty());
        assert_eq!(ASKED.load(SeqCst), 1);
        assert!(IN_TURN.load(SeqCst));

        let (holding, held) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _turn = resolver_turn(Instant::now() + Duration::from_secs(10));
            let _ = holding.send(());
            std::thread::sleep(Duration::from_millis(500));
        });
        held.recv().unwrap();
        let by = Instant::now() + Duration::from_millis(100);
        assert!(srv_with(Some(query), "_gc._tcp.contoso.com", by).is_empty());
        assert_eq!(ASKED.load(SeqCst), 1);
        holder.join().unwrap();
    }

    #[test]
    fn responses_are_read_as_a_server_sends_them() {
        let bind = message(1, &result(0x61, 14, "", &ber::tlv(0x87, b"token")));
        assert_eq!(
            parse_message(&bind),
            Some((
                1,
                Operation::Bind {
                    result: LdapResult {
                        code: 14,
                        message: String::new()
                    },
                    server_credentials: Some(b"token".to_vec()),
                }
            ))
        );
        let refused = message(
            2,
            &result(0x65, 8, "00002028: integrity checking required", &[]),
        );
        assert_eq!(
            parse_message(&refused),
            Some((
                2,
                Operation::Done(LdapResult {
                    code: 8,
                    message: "00002028: integrity checking required".to_string()
                })
            ))
        );
        let attribute = |name: &str, values: &[&str]| {
            let mut content = ber::tlv(0x04, name.as_bytes());
            let values: Vec<u8> = values
                .iter()
                .flat_map(|v| ber::tlv(0x04, v.as_bytes()))
                .collect();
            content.extend(ber::tlv(0x31, &values));
            ber::tlv(0x30, &content)
        };
        let mut attributes = attribute("sAMAccountName", &["SQL$"]);
        attributes.extend(attribute("objectClass", &["top", "user", "computer"]));
        attributes.extend(attribute("msDS-SupportedEncryptionTypes", &["28"]));
        let mut entry = ber::tlv(0x04, b"CN=SQL,CN=Computers,DC=example,DC=local");
        entry.extend(ber::tlv(0x30, &attributes));
        let Some((3, Operation::Entry(read))) = parse_message(&message(3, &ber::tlv(0x64, &entry)))
        else {
            panic!("an entry");
        };
        assert_eq!(
            account(&read),
            Account {
                name: "SQL$".to_string(),
                kind: AccountKind::Computer,
                encryption_types: Some(28),
            }
        );
        assert_eq!(parse_message(&bind[..bind.len() - 1]), None);
    }

    #[test]
    fn requests_are_encoded_as_rfc_4511_gives_them() {
        let bind = bind_request(b"tok");
        assert_eq!(
            bind,
            [
                0x60, 0x14, 0x02, 0x01, 0x03, 0x04, 0x00, 0xA3, 0x0D, 0x04, 0x06, b'G', b'S', b'S',
                b'A', b'P', b'I', 0x04, 0x03, b't', b'o', b'k'
            ]
        );
        let search = search_request("", "servicePrincipalName", "MSSQLSvc/sql:1433", 8);
        let (content, rest) = ber::element(&search, 0x63).unwrap();
        assert!(rest.is_empty());
        assert_eq!(ber::element(content, 0x04).unwrap().0, b"");
        let filter = ber::field(content, 0xA3).unwrap();
        let (attribute, value) = ber::element(filter, 0x04).unwrap();
        assert_eq!(attribute, b"servicePrincipalName");
        assert_eq!(ber::element(value, 0x04).unwrap().0, b"MSSQLSvc/sql:1433");
    }

    #[test]
    fn the_strongest_layer_offered_is_chosen_and_none_is_refused() {
        assert_eq!(
            choose_layer(&[0x07, 0x00, 0x10, 0x00], true),
            Some((true, 0x1000, [0x04, 0x01, 0x00, 0x00]))
        );
        // The largest buffer the server takes, in network byte order.
        assert_eq!(
            choose_layer(&[0x03, 0x01, 0x02, 0x03], true),
            Some((false, 0x01_0203, [0x02, 0x01, 0x00, 0x00]))
        );
        // Neither signed nor sealed: refused.
        assert_eq!(choose_layer(&[0x01, 0, 0, 0], true), None);
        assert_eq!(choose_layer(&[0x00, 0, 0, 0], true), None);
        assert_eq!(choose_layer(&[0x07, 0, 0], true), None);
        // A layer the server takes no buffer on: refused.
        assert_eq!(choose_layer(&[0x07, 0, 0, 0], true), None);
        // Sealing only when the context provides confidentiality.
        assert_eq!(
            choose_layer(&[0x07, 0x00, 0x10, 0x00], false),
            Some((false, 0x1000, [0x02, 0x01, 0x00, 0x00]))
        );
        assert_eq!(choose_layer(&[0x04, 0x00, 0x10, 0x00], false), None);
    }

    /// An established context that wraps and unwraps a message as it is,
    /// saying it sealed it when `seals`.
    struct Fake {
        seals: bool,
    }

    impl Protect for Fake {
        fn wrap(&mut self, _: bool, message: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
            Ok((message.to_vec(), self.seals))
        }

        fn unwrap(&mut self, token: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
            Ok((token.to_vec(), self.seals))
        }
    }

    /// A layer with `context`, sealed when `seal`, on which the server takes
    /// buffers of any size.
    fn layer(context: impl Protect + 'static, seal: bool) -> Layer {
        Layer {
            context: Box::new(context),
            seal,
            per_buffer: 16 << 10,
            largest_buffer: usize::MAX,
        }
    }

    /// A connection to a server on this computer, and the server's end of
    /// it, which the test reads and writes as the server.
    fn connected() -> (Connection, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Server {
            host: "127.0.0.1".to_string(),
            port: listener.local_addr().unwrap().port(),
            scope: Scope::Domain,
            base: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let connection = Connection::open(&server, deadline, deadline).unwrap();
        let (stream, _) = listener.accept().unwrap();
        (connection, stream)
    }

    /// A server on this computer that sends `bytes` as soon as it accepts,
    /// then holds the connection until the client is done.
    fn sending_server(bytes: Vec<u8>) -> Server {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.write_all(&bytes);
            let mut buffer = [0u8; 4096];
            while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
        });
        Server {
            host: address.ip().to_string(),
            port: address.port(),
            scope: Scope::Domain,
            base: String::new(),
        }
    }

    /// Every message on a sealed layer is sealed: one the context did not
    /// seal fails the lookup, sent or received, and none is taken. A signed
    /// layer takes messages that are not sealed.
    #[test]
    fn a_sealed_layer_takes_no_message_the_context_did_not_seal() {
        let done = message(1, &result(0x65, 0, "", &[]));
        let mut framed = u32::try_from(done.len()).unwrap().to_be_bytes().to_vec();
        framed.extend(&done);
        let connect = |seals: bool, seal: bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut connection =
                Connection::open(&sending_server(framed.clone()), deadline, deadline).unwrap();
            connection.layer = Some(layer(Fake { seals }, seal));
            connection
        };
        let gssapi_major = |failure: Failure| match failure {
            Failure::Security(SecurityError::GssapiError { major, .. }) => Some(major),
            _ => None,
        };

        let mut unsealed = connect(false, true);
        assert_eq!(
            unsealed.send(&[0x42, 0x00]).map_err(gssapi_major),
            Err(Some(14 << 16))
        );
        assert_eq!(
            unsealed.receive(1).map_err(gssapi_major),
            Err(Some(14 << 16))
        );

        let mut sealed = connect(true, true);
        assert!(sealed.send(&[0x42, 0x00]).is_ok());
        assert!(matches!(sealed.receive(1), Ok(Operation::Done(_))));

        let mut signed = connect(false, false);
        assert!(signed.send(&[0x42, 0x00]).is_ok());
        assert!(matches!(signed.receive(1), Ok(Operation::Done(_))));
    }

    /// An established context whose tokens carry its own mark, as a real
    /// one's carry its signature: it unwraps only those.
    struct Marking;

    impl Protect for Marking {
        fn wrap(&mut self, _: bool, message: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
            Ok(([&b"MIC:"[..], message].concat(), false))
        }

        fn unwrap(&mut self, token: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
            token
                .strip_prefix(b"MIC:")
                .map(|message| (message.to_vec(), false))
                .ok_or(SecurityError::InvalidToken)
        }
    }

    /// The final bind response with an unprotected answer behind it, sent
    /// together as a tampered stream would: the answer is the security
    /// layer's to check, so it is read only once the layer is in place, and
    /// refused, whether framed as a layer's buffer or not. Anything read
    /// past the bind response before then refuses the layer itself.
    #[test]
    fn nothing_after_the_final_bind_response_is_taken_unprotected() {
        let forged = message(3, &result(0x65, 0, "", &[]));
        let mut framed = u32::try_from(forged.len()).unwrap().to_be_bytes().to_vec();
        framed.extend(&forged);
        let deadline = Instant::now() + Duration::from_secs(10);
        for after in [forged.clone(), framed] {
            let mut stream = message(2, &result(0x61, 0, "", &[]));
            stream.extend(&after);
            let mut connection =
                Connection::open(&sending_server(stream), deadline, deadline).unwrap();
            assert!(matches!(
                connection.receive(2),
                Ok(Operation::Bind { result, .. }) if result.code == 0
            ));
            connection.establish(layer(Marking, false)).unwrap();
            assert!(connection.receive(3).is_err());
        }

        let mut over_read =
            Connection::open(&sending_server(Vec::new()), deadline, deadline).unwrap();
        over_read.received = forged;
        assert!(over_read.establish(layer(Marking, false)).is_err());
        assert!(over_read.layer.is_none());
    }

    /// A protected answer the deadline cuts off, in its length or in its
    /// buffer, is read on by the next read from where it stopped: what
    /// follows a read that ran out of time is still read in step.
    #[test]
    fn a_protected_answer_cut_off_by_the_deadline_is_read_on_where_it_stopped() {
        let done = message(3, &result(0x65, 0, "", &[]));
        let token = [&b"MIC:"[..], &done].concat();
        let mut framed = u32::try_from(token.len()).unwrap().to_be_bytes().to_vec();
        framed.extend(&token);
        for at in [2, 6] {
            let (mut connection, mut stream) = connected();
            connection.layer = Some(layer(Marking, false));
            stream.write_all(&framed[..at]).unwrap();
            connection.deadline = Instant::now() + Duration::from_millis(300);
            assert!(connection.receive(3).is_err());
            assert_eq!(connection.wrapped.len(), at);
            stream.write_all(&framed[at..]).unwrap();
            connection.deadline = Instant::now() + Duration::from_secs(5);
            assert!(matches!(
                connection.receive(3),
                Ok(Operation::Done(result)) if result.code == 0
            ));
        }
    }

    /// A message larger than the server's buffers is sent in as many as it
    /// needs, each one the server takes (RFC 4752 3.1). One the context
    /// cannot wrap within them is not sent at all.
    #[test]
    fn a_message_is_sent_in_buffers_the_server_takes() {
        let operation = search_request(
            "DC=contoso,DC=com",
            "servicePrincipalName",
            "MSSQLSvc/sql.contoso.com:1433",
            5,
        );
        let (mut connection, mut stream) = connected();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Of each token, the context's mark takes four bytes.
        connection.layer = Some(Layer {
            per_buffer: 32,
            largest_buffer: 36,
            ..layer(Marking, false)
        });
        let id = connection.send(&operation).unwrap();
        let mut sent = ber::number(0x02, id);
        sent.extend(&operation);
        let sent = ber::tlv(0x30, &sent);
        let mut received: Vec<u8> = Vec::new();
        let mut buffers = 0;
        while received.len() < sent.len() {
            let mut length = [0u8; 4];
            stream.read_exact(&mut length).unwrap();
            let length = u32::from_be_bytes(length) as usize;
            assert!(length <= 36, "{length}");
            let mut token = vec![0u8; length];
            stream.read_exact(&mut token).unwrap();
            received.extend(token.strip_prefix(b"MIC:").unwrap());
            buffers += 1;
        }
        assert_eq!(received, sent);
        assert_eq!(buffers, sent.len().div_ceil(32));

        // Wrapped larger than the server takes, or with no room for any of
        // the message: nothing is sent.
        for (per_buffer, largest_buffer) in [(32, 35), (0, 36)] {
            connection.layer = Some(Layer {
                per_buffer,
                largest_buffer,
                ..layer(Marking, false)
            });
            assert!(connection.send(&operation).is_err());
        }
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(stream.read(&mut [0u8; 1]).is_err());
    }

    /// A server on this computer that reads one message and answers it with
    /// `answer`, then holds the connection until the client is done.
    fn answering_server(answer: Vec<u8>) -> Server {
        conversing_server(vec![answer])
    }

    /// A server on this computer that answers each message it reads with
    /// the next of `answers`, then holds the connection until the client is
    /// done.
    fn conversing_server(answers: Vec<Vec<u8>>) -> Server {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            for answer in answers {
                loop {
                    if let Ok(Some(length)) = ber::framed_length(&request)
                        && request.len() >= length
                    {
                        request.drain(..length);
                        break;
                    }
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let _ = stream.write_all(&answer);
            }
            while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
        });
        Server {
            host: address.ip().to_string(),
            port: address.port(),
            scope: Scope::Domain,
            base: String::new(),
        }
    }

    /// A search's answer of message `id`: an account named `name`, then the
    /// search's end.
    fn account_answer(id: i64, name: &str) -> Vec<u8> {
        let mut answer = account_entry(id, name);
        answer.extend(message(id, &result(0x65, 0, "", &[])));
        answer
    }

    /// A search's entry, of message `id`: an account named `name`.
    fn account_entry(id: i64, name: &str) -> Vec<u8> {
        let mut attribute = ber::tlv(0x04, b"sAMAccountName");
        attribute.extend(ber::tlv(0x31, &ber::tlv(0x04, name.as_bytes())));
        let mut entry = ber::tlv(0x04, b"");
        entry.extend(ber::tlv(0x30, &ber::tlv(0x30, &attribute)));
        message(id, &ber::tlv(0x64, &entry))
    }

    #[test]
    fn a_domains_naming_context_gives_its_dns_name() {
        assert_eq!(
            dns_name("DC=contoso,DC=com").as_deref(),
            Some("contoso.com")
        );
        assert_eq!(
            dns_name("dc=Child, DC=Contoso,DC=com").as_deref(),
            Some("child.contoso.com")
        );
        assert_eq!(dns_name("CN=Configuration,DC=contoso,DC=com"), None);
        assert_eq!(dns_name("DC=,DC=com"), None);
        assert_eq!(dns_name(""), None);
    }

    #[test]
    fn the_rootdse_is_read_for_the_forests_root() {
        let request = root_dse_request(7);
        let (content, rest) = ber::element(&request, 0x63).unwrap();
        assert!(rest.is_empty());
        let (base, rest) = ber::element(content, 0x04).unwrap();
        assert_eq!(base, b"");
        assert_eq!(ber::tagged_integer(rest, 0x0A), Some(0), "baseObject");
        assert_eq!(
            ber::field(content, 0x87),
            Some(&b"objectClass"[..]),
            "present"
        );
        let (attributes, _) = ber::element(ber::field(content, 0x30).unwrap(), 0x04).unwrap();
        assert_eq!(attributes, ROOT_DOMAIN_NAMING_CONTEXT.as_bytes());
    }

    /// The answer a RootDSE read gets: the root domain's naming context.
    fn rootdse_answer(root: &str) -> Vec<u8> {
        let mut attribute = ber::tlv(0x04, ROOT_DOMAIN_NAMING_CONTEXT.as_bytes());
        attribute.extend(ber::tlv(0x31, &ber::tlv(0x04, root.as_bytes())));
        let mut entry = ber::tlv(0x04, b"");
        entry.extend(ber::tlv(0x30, &ber::tlv(0x30, &attribute)));
        let mut answer = message(1, &ber::tlv(0x64, &entry));
        answer.extend(message(1, &result(0x65, 0, "", &[])));
        answer
    }

    /// A child domain has no global catalog records of its own: a domain
    /// controller of it names its forest's root, whose global catalogs are
    /// the ones to search. A forest's root domain, or a global catalog,
    /// needs none.
    #[test]
    fn a_child_domains_controller_names_the_forests_global_catalogs() {
        fn resolve(name: &str, _: Instant) -> Vec<Srv> {
            match name {
                "_gc._tcp.contoso.com" => vec![Srv {
                    priority: 0,
                    weight: 100,
                    port: 3268,
                    target: "gc1.contoso.com".to_string(),
                }],
                "_ldap._tcp.dc._msdcs.child.contoso.com" => vec![Srv {
                    priority: 0,
                    weight: 100,
                    port: 389,
                    target: "dc1.child.contoso.com".to_string(),
                }],
                _ => Vec::new(),
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(global_catalogs("child.contoso.com", resolve, deadline).is_empty());
        let servers = domain_controllers("child.contoso.com", resolve, deadline);
        assert_eq!(
            servers,
            [Server {
                host: "dc1.child.contoso.com".to_string(),
                port: 389,
                scope: Scope::Domain,
                base: "DC=child,DC=contoso,DC=com".to_string(),
            }]
        );
        let catalogs = |root: &str, server: &Server| {
            let answering = answering_server(rootdse_answer(root));
            let mut connection = Connection::open(&answering, deadline, deadline).unwrap();
            connection.forest_catalogs(server, resolve, deadline)
        };
        assert_eq!(
            catalogs("DC=contoso,DC=com", &servers[0]),
            Some(vec![Server {
                host: "gc1.contoso.com".to_string(),
                port: 3268,
                scope: Scope::Forest,
                base: String::new(),
            }])
        );
        let root = Server {
            base: "DC=contoso,DC=com".to_string(),
            ..servers[0].clone()
        };
        assert_eq!(catalogs("DC=contoso,DC=com", &root), None);
        let catalog = Server {
            scope: Scope::Forest,
            base: String::new(),
            ..servers[0].clone()
        };
        assert_eq!(catalogs("DC=contoso,DC=com", &catalog), None);
    }

    /// A domain controller of a child domain hands the search to its
    /// forest's global catalog, whose answer covers the forest. When no
    /// global catalog completes the search, refusing it or not reached, the
    /// domain controller searches its own domain, on the same connection.
    #[test]
    fn a_child_domains_search_goes_to_its_forests_global_catalog() {
        // Read by the resolver, on a thread of its own.
        static CATALOG_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        fn resolve(name: &str, _: Instant) -> Vec<Srv> {
            match name {
                "_gc._tcp.contoso.com" => vec![Srv {
                    priority: 0,
                    weight: 100,
                    port: CATALOG_PORT.load(std::sync::atomic::Ordering::SeqCst),
                    target: "127.0.0.1".to_string(),
                }],
                _ => Vec::new(),
            }
        }
        // The servers here take messages without a security layer.
        fn bound(_: &mut Connection, _: &str) -> Result<(), Lookup> {
            Ok(())
        }
        let directory = Directory {
            resolve,
            bind: bound,
            ..DIRECTORY
        };
        let look_up = |catalog_port: u16| {
            CATALOG_PORT.store(catalog_port, std::sync::atomic::Ordering::SeqCst);
            // The RootDSE names the forest's root, then the domain's search.
            let dc = Server {
                base: "DC=child,DC=contoso,DC=com".to_string(),
                ..conversing_server(vec![
                    rootdse_answer("DC=contoso,DC=com"),
                    account_answer(2, "DOMAIN$"),
                ])
            };
            let query = Query {
                spn: "MSSQLSvc/sql.child.contoso.com:1433".to_string(),
                realm: Some("CHILD.CONTOSO.COM".to_string()),
                credentials_unread: false,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            let mut connection = Connection::open(&dc, query.deadline, query.deadline).unwrap();
            match connection.lookup(&dc, &query, directory) {
                Lookup::Searched { scope, accounts } => {
                    let names: Vec<String> = accounts.into_iter().map(|a| a.name).collect();
                    (scope, names)
                }
                other => panic!("{other:?}"),
            }
        };

        let catalog = conversing_server(vec![account_answer(1, "FOREST$")]);
        assert_eq!(
            look_up(catalog.port),
            (Scope::Forest, vec!["FOREST$".to_string()])
        );

        let refusing = conversing_server(vec![message(1, &result(0x65, 50, "", &[]))]);
        assert_eq!(
            look_up(refusing.port),
            (Scope::Domain, vec!["DOMAIN$".to_string()])
        );

        let unreached = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert_eq!(
            look_up(unreached),
            (Scope::Domain, vec!["DOMAIN$".to_string()])
        );
    }

    /// A connection has an equal share of the time left among the servers
    /// still to try, a second at least and never more than is left.
    #[test]
    fn each_connection_has_its_share_of_the_time_left() {
        let seconds = Duration::from_secs;
        assert_eq!(connect_share(seconds(9), 3), seconds(3));
        assert_eq!(connect_share(seconds(9), 1), seconds(9));
        assert_eq!(connect_share(seconds(4), 6), MIN_CONNECT);
        assert_eq!(
            connect_share(Duration::from_millis(500), 6),
            Duration::from_millis(500)
        );
        assert_eq!(connect_share(seconds(9), 0), seconds(9));
    }

    /// A server on this computer whose port takes no more connections:
    /// its queue is full, so that, as at a filtered port, a connection is
    /// never completed. The connection that fills the queue is kept with it.
    #[cfg(target_os = "linux")]
    fn unconnectable_server() -> (Server, std::net::TcpListener, TcpStream) {
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // SAFETY: a listening socket: with no backlog, one connection fills
        // its queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let address = listener.local_addr().unwrap();
        let queued = TcpStream::connect(address).unwrap();
        let server = Server {
            host: address.ip().to_string(),
            port: address.port(),
            scope: Scope::Forest,
            base: String::new(),
        };
        (server, listener, queued)
    }

    /// A server whose port never completes the connection does not take all
    /// the time left: the next is connected to within it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_that_never_connects_leaves_time_for_the_next() {
        let (unconnectable, _listener, _queued) = unconnectable_server();
        let next = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = next.local_addr().unwrap();
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reached_by = reached.clone();
        std::thread::spawn(move || {
            if next.accept().is_ok() {
                reached_by.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let next = Server {
            host: address.ip().to_string(),
            port: address.port(),
            scope: Scope::Forest,
            base: String::new(),
        };
        let started = Instant::now();
        let query = Query {
            spn: "MSSQLSvc/sql.example.local:1433".to_string(),
            realm: Some("EXAMPLE.LOCAL".to_string()),
            credentials_unread: false,
            deadline: started + Duration::from_secs(6),
        };
        let looked_up = lookup_on(
            &[unconnectable, next],
            0,
            &query,
            Directory {
                resolve: |_, _| Vec::new(),
                ..DIRECTORY
            },
        );
        assert!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            "{looked_up:?}"
        );
        assert!(
            !matches!(looked_up, Lookup::NoDirectory(_)),
            "{looked_up:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    /// A server whose name the resolver does not find in time does not take
    /// all the time left, as one whose port is filtered does not: the next
    /// is connected to within it.
    #[test]
    fn a_server_whose_name_does_not_resolve_in_time_leaves_time_for_the_next() {
        fn addresses(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
            if host == "stalled.invalid" {
                std::thread::sleep(Duration::from_secs(10));
            }
            system_addresses(host, port)
        }
        fn bound(_: &mut Connection, _: &str) -> Result<(), Lookup> {
            Ok(())
        }
        let next = Server {
            scope: Scope::Forest,
            ..answering_server(account_answer(1, "FOREST$"))
        };
        let stalled = Server {
            host: "stalled.invalid".to_string(),
            ..next.clone()
        };
        let started = Instant::now();
        let query = Query {
            spn: "MSSQLSvc/sql.example.local:1433".to_string(),
            realm: Some("EXAMPLE.LOCAL".to_string()),
            credentials_unread: false,
            deadline: started + Duration::from_secs(4),
        };
        let directory = Directory {
            addresses,
            bind: bound,
            ..DIRECTORY
        };
        match lookup_on(&[stalled, next], 0, &query, directory) {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Forest);
                let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["FOREST$"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    /// A child domain's forest catalog whose port never completes the
    /// connection does not take all the time left: the domain controller's
    /// own search, on its connection already bound, keeps a share of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_forest_catalog_that_never_connects_leaves_the_domain_its_time() {
        // Read by the resolver, on a thread of its own.
        static CATALOG_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        fn resolve(name: &str, _: Instant) -> Vec<Srv> {
            match name {
                "_gc._tcp.contoso.com" => vec![Srv {
                    priority: 0,
                    weight: 100,
                    port: CATALOG_PORT.load(std::sync::atomic::Ordering::SeqCst),
                    target: "127.0.0.1".to_string(),
                }],
                _ => Vec::new(),
            }
        }
        fn bound(_: &mut Connection, _: &str) -> Result<(), Lookup> {
            Ok(())
        }
        let (unconnectable, _listener, _queued) = unconnectable_server();
        CATALOG_PORT.store(unconnectable.port, std::sync::atomic::Ordering::SeqCst);
        let dc = Server {
            base: "DC=child,DC=contoso,DC=com".to_string(),
            ..conversing_server(vec![
                rootdse_answer("DC=contoso,DC=com"),
                account_answer(2, "DOMAIN$"),
            ])
        };
        let started = Instant::now();
        let query = Query {
            spn: "MSSQLSvc/sql.child.contoso.com:1433".to_string(),
            realm: Some("CHILD.CONTOSO.COM".to_string()),
            credentials_unread: false,
            deadline: started + Duration::from_secs(4),
        };
        let mut connection = Connection::open(&dc, query.deadline, query.deadline).unwrap();
        let looked_up = connection.lookup(
            &dc,
            &query,
            Directory {
                resolve,
                bind: bound,
                ..DIRECTORY
            },
        );
        match looked_up {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Domain);
                let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["DOMAIN$"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    /// A child domain whose forest's catalogs DNS does not name in time, or
    /// whose domain controller does not answer for the forest's root, keeps
    /// its domain's search: the detour to the forest has half the time left
    /// when it starts, and the domain controller's own search, on its
    /// connection already bound, the rest.
    #[test]
    fn a_forest_detour_that_stalls_leaves_the_domain_its_time() {
        fn stalled(name: &str, _: Instant) -> Vec<Srv> {
            if name == "_gc._tcp.contoso.com" {
                std::thread::sleep(Duration::from_secs(10));
            }
            Vec::new()
        }
        fn bound(_: &mut Connection, _: &str) -> Result<(), Lookup> {
            Ok(())
        }
        // The RootDSE answered, then not answered at all.
        for rootdse in [rootdse_answer("DC=contoso,DC=com"), Vec::new()] {
            let dc = Server {
                base: "DC=child,DC=contoso,DC=com".to_string(),
                ..conversing_server(vec![rootdse, account_answer(2, "DOMAIN$")])
            };
            let started = Instant::now();
            let query = Query {
                spn: "MSSQLSvc/sql.child.contoso.com:1433".to_string(),
                realm: Some("CHILD.CONTOSO.COM".to_string()),
                credentials_unread: false,
                deadline: started + Duration::from_secs(4),
            };
            let mut connection = Connection::open(&dc, query.deadline, query.deadline).unwrap();
            let directory = Directory {
                resolve: stalled,
                bind: bound,
                ..DIRECTORY
            };
            match connection.lookup(&dc, &query, directory) {
                Lookup::Searched { scope, accounts } => {
                    assert_eq!(scope, Scope::Domain);
                    let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                    assert_eq!(names, ["DOMAIN$"]);
                }
                other => panic!("{other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(4));
        }
    }

    /// A child domain's forest catalog that takes the connection, then
    /// stalls, as a bind does on a KDC that does not answer, does not take
    /// the domain's time: the catalogs are searched on a thread of their
    /// own, waited for only until the detour's end.
    #[test]
    fn a_forest_catalog_that_stalls_once_reached_leaves_the_domain_its_time() {
        use std::sync::atomic::{AtomicU16, Ordering::SeqCst};
        // Read by the resolver and the bind, on threads of their own.
        static CATALOG_PORT: AtomicU16 = AtomicU16::new(0);
        fn resolve(name: &str, _: Instant) -> Vec<Srv> {
            match name {
                "_gc._tcp.contoso.com" => vec![Srv {
                    priority: 0,
                    weight: 100,
                    port: CATALOG_PORT.load(SeqCst),
                    target: "127.0.0.1".to_string(),
                }],
                _ => Vec::new(),
            }
        }
        fn bound(connection: &mut Connection, _: &str) -> Result<(), Lookup> {
            let catalog = CATALOG_PORT.load(SeqCst);
            if connection
                .stream
                .peer_addr()
                .is_ok_and(|peer| peer.port() == catalog)
            {
                std::thread::sleep(Duration::from_secs(10));
            }
            Ok(())
        }
        CATALOG_PORT.store(answering_server(account_answer(1, "FOREST$")).port, SeqCst);
        let dc = Server {
            base: "DC=child,DC=contoso,DC=com".to_string(),
            ..conversing_server(vec![
                rootdse_answer("DC=contoso,DC=com"),
                account_answer(2, "DOMAIN$"),
            ])
        };
        let started = Instant::now();
        let query = Query {
            spn: "MSSQLSvc/sql.child.contoso.com:1433".to_string(),
            realm: Some("CHILD.CONTOSO.COM".to_string()),
            credentials_unread: false,
            deadline: started + Duration::from_secs(4),
        };
        let mut connection = Connection::open(&dc, query.deadline, query.deadline).unwrap();
        let directory = Directory {
            resolve,
            bind: bound,
            ..DIRECTORY
        };
        match connection.lookup(&dc, &query, directory) {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Domain);
                let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["DOMAIN$"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    /// The realm's global catalogs are searched without waiting for its
    /// domain controllers' records, which are asked for only when no
    /// catalog takes the connection: DNS that does not answer for them
    /// keeps no catalog from being searched. A catalog not reached leaves
    /// the domain controllers searched, with their share of the time.
    #[test]
    fn a_realms_domain_controllers_are_asked_for_only_when_no_catalog_is_reached() {
        use std::sync::atomic::{AtomicU16, Ordering::SeqCst};
        // Read by the resolver, on threads of their own.
        static CATALOG_PORT: AtomicU16 = AtomicU16::new(0);
        static CONTROLLER_PORT: AtomicU16 = AtomicU16::new(0);
        fn resolve(name: &str, _: Instant) -> Vec<Srv> {
            let port = match name {
                "_gc._tcp.contoso.com" | "_gc._tcp.fabrikam.com" => &CATALOG_PORT,
                "_ldap._tcp.dc._msdcs.contoso.com" => {
                    std::thread::sleep(Duration::from_secs(10));
                    &CONTROLLER_PORT
                }
                "_ldap._tcp.dc._msdcs.fabrikam.com" => &CONTROLLER_PORT,
                _ => return Vec::new(),
            };
            vec![Srv {
                priority: 0,
                weight: 100,
                port: port.load(SeqCst),
                target: "127.0.0.1".to_string(),
            }]
        }
        fn bound(_: &mut Connection, _: &str) -> Result<(), Lookup> {
            Ok(())
        }
        let directory = Directory {
            resolve,
            bind: bound,
            ..DIRECTORY
        };
        let look_up = |domain: &str, scope: Scope, name: &str| {
            let started = Instant::now();
            let query = Query {
                spn: format!("MSSQLSvc/sql.{domain}:1433"),
                realm: Some(domain.to_ascii_uppercase()),
                credentials_unread: false,
                deadline: started + Duration::from_secs(4),
            };
            match look_up_in(domain, &query, directory) {
                Lookup::Searched {
                    scope: searched,
                    accounts,
                } => {
                    assert_eq!(searched, scope, "{domain}");
                    let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                    assert_eq!(names, [name], "{domain}");
                }
                other => panic!("{domain}: {other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(4), "{domain}");
        };
        // A forest's root domain's controller, which names itself.
        let controller = || {
            conversing_server(vec![
                rootdse_answer("DC=fabrikam,DC=com"),
                account_answer(2, "DOMAIN$"),
            ])
            .port
        };

        // The catalog answers while DNS stalls for the domain controllers.
        CATALOG_PORT.store(answering_server(account_answer(1, "FOREST$")).port, SeqCst);
        look_up("contoso.com", Scope::Forest, "FOREST$");

        // The catalog refuses the connection.
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        CATALOG_PORT.store(refused.local_addr().unwrap().port(), SeqCst);
        drop(refused);
        CONTROLLER_PORT.store(controller(), SeqCst);
        look_up("fabrikam.com", Scope::Domain, "DOMAIN$");

        // The catalog's port never completes the connection.
        #[cfg(target_os = "linux")]
        {
            let (unconnectable, _listener, _queued) = unconnectable_server();
            CATALOG_PORT.store(unconnectable.port, SeqCst);
            CONTROLLER_PORT.store(controller(), SeqCst);
            look_up("fabrikam.com", Scope::Domain, "DOMAIN$");
        }
    }

    /// More than one account is all a search needs: a server that sends
    /// more, ignoring the size limit, is not read any further.
    #[test]
    fn a_search_reads_two_accounts_at_most() {
        let mut answer: Vec<u8> = ["a", "b", "c"]
            .into_iter()
            .flat_map(|name| account_entry(1, name))
            .collect();
        answer.extend(message(1, &result(0x65, 0, "", &[])));
        let server = answering_server(answer);
        let mut connection = {
            let deadline = Instant::now() + Duration::from_secs(10);
            Connection::open(&server, deadline, deadline).unwrap()
        };
        match connection.search(&server, "servicePrincipalName", "MSSQLSvc/sql:1433") {
            Ok(Lookup::Searched { scope, accounts }) => {
                assert_eq!(scope, Scope::Domain);
                let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["a", "b"]);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A server that ends the bind with success before it proved itself and
    /// agreed a signed or sealed layer is not trusted: its answer could be
    /// anyone's. Live, for the ticket the bind presents to the test
    /// environment's domain controller, which another server answers.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn kerberos_spn_lookup_trusts_no_bind_the_server_did_not_complete() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let server = answering_server(message(1, &result(0x61, 0, "", &[])));
        let mut connection = {
            let deadline = Instant::now() + Duration::from_secs(10);
            Connection::open(&server, deadline, deadline).unwrap()
        };
        match connection.bind("dc.example.local") {
            Err(Lookup::Failed(Failure::Ldap { code: 2, .. })) => {}
            other => panic!("{other:?}"),
        }
        assert!(connection.layer.is_none());
    }

    /// The SPN looked up live in the Kerberos test environment's directory:
    /// its global catalog has it on SQL Server's computer account, and has
    /// no account with an SPN no one registered.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn kerberos_spn_lookup_searches_the_realms_global_catalog() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let query = |spn: &str| Query {
            spn: spn.to_string(),
            realm: Some("EXAMPLE.LOCAL".to_string()),
            credentials_unread: false,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        match lookup(query("MSSQLSvc/sql.example.local:1433")) {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Forest);
                assert_eq!(accounts.len(), 1, "{accounts:?}");
                assert_eq!(accounts[0].name, "SQL$");
                assert_eq!(accounts[0].kind, AccountKind::Computer);
            }
            other => panic!("{other:?}"),
        }
        match lookup(query("MSSQLSvc/nobody.example.local:1433")) {
            Lookup::Searched { accounts, .. } => assert!(accounts.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    /// A domain controller of the realm searched live: its search covers its
    /// domain and returns an account's supported encryption types when they
    /// are set (`KERBEROS_TEST_SQL_ETYPES`, SQL Server's account's, unset
    /// for none); and more than one account ends the search at its size
    /// limit with the two read.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn kerberos_spn_lookup_searches_a_domain_controller() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let deadline = || Instant::now() + Duration::from_secs(10);
        let dc = Server {
            host: "dc.example.local".to_string(),
            port: 389,
            scope: Scope::Domain,
            base: "DC=example,DC=local".to_string(),
        };
        assert_eq!(
            global_catalogs("example.local", srv, deadline()),
            [Server {
                port: 3268,
                scope: Scope::Forest,
                base: String::new(),
                ..dc.clone()
            }]
        );
        assert_eq!(
            domain_controllers("example.local", srv, deadline()),
            std::slice::from_ref(&dc)
        );
        // A query waits its turn at the resolver while another holds it, as
        // one left to finish alone does, but not past its own deadline: one
        // whose time runs out first is never asked.
        let (holding, held) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _turn = resolver_turn(Instant::now() + Duration::from_secs(10));
            let _ = holding.send(());
            std::thread::sleep(Duration::from_millis(500));
        });
        held.recv().unwrap();
        let asked = Instant::now();
        let by = asked + Duration::from_millis(200);
        assert!(domain_controllers("example.local", srv, by).is_empty());
        assert_eq!(
            domain_controllers("example.local", srv, deadline()),
            std::slice::from_ref(&dc)
        );
        assert!(
            asked.elapsed() >= Duration::from_millis(400),
            "{:?}",
            asked.elapsed()
        );
        holder.join().unwrap();
        let expected = std::env::var("KERBEROS_TEST_SQL_ETYPES")
            .ok()
            .map(|types| types.parse::<u32>().unwrap());
        let mut connection = {
            let deadline = deadline();
            Connection::open(&dc, deadline, deadline).unwrap()
        };
        let query = Query {
            spn: "MSSQLSvc/sql.example.local:1433".to_string(),
            realm: Some("EXAMPLE.LOCAL".to_string()),
            credentials_unread: false,
            deadline: deadline(),
        };
        match connection.lookup(&dc, &query, DIRECTORY) {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Domain);
                assert_eq!(accounts.len(), 1, "{accounts:?}");
                assert_eq!(accounts[0].name, "SQL$");
                assert_eq!(accounts[0].encryption_types, expected);
            }
            other => panic!("{other:?}"),
        }
        let mut connection = {
            let deadline = deadline();
            Connection::open(&dc, deadline, deadline).unwrap()
        };
        connection.bind(&dc.host).unwrap();
        // The library fits each buffer's share of a message to the
        // server's buffers, with room for the token's own bytes.
        let layer = connection.layer.as_ref().unwrap();
        assert!(
            layer.per_buffer > 0 && layer.per_buffer < layer.largest_buffer,
            "{} of {}",
            layer.per_buffer,
            layer.largest_buffer
        );
        // A forest's root domain: its domain controller names itself.
        assert!(
            connection
                .root_domain_naming_context()
                .is_some_and(|root| root.eq_ignore_ascii_case(&dc.base))
        );
        // A search in many buffers, as a server that takes small ones gets
        // it: the server reads it whole.
        connection.layer.as_mut().unwrap().per_buffer = 16;
        match connection.search(&dc, "objectClass", "computer") {
            Ok(Lookup::Searched { accounts, .. }) => {
                assert_eq!(accounts.len(), 2, "{accounts:?}");
                assert!(
                    accounts.iter().all(|a| a.kind == AccountKind::Computer),
                    "{accounts:?}"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}
