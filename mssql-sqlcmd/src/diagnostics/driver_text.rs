// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The error text a normal sqlcmd run shows for the same event, so the errors
//! of a diagnosis read like the ones a query prints.
//!
//! sqlcmd's queries connect through the ODBC driver, which words a failure as
//! its network layer (SNI) does: a provider prefix (`TCP Provider: `, ...) and
//! the operating system's message on Windows, or `Error code 0x...` with the
//! Windows code elsewhere. After a failed connection it adds summaries
//! (`Login timeout expired`, `A network-related or instance-specific error
//! ...`). Each record keeps the event diagnose observed: where the driver
//! reports another one after its own retries and fallbacks (a timeout for a
//! refused port, a named-pipe error for a name that does not resolve), the
//! record says what happened, in the driver's wording for it.
//!
//! That wording is the driver's own, from its resources, not sqlcmd's: these
//! lines are the en-US driver's, verbatim, in every locale (literals, not
//! catalog messages), so they read exactly as the en-US driver prints them.
//! Matching a localized driver's resources is out of scope. Only sqlcmd's
//! own prefix around them (`Sqlcmd: Error: ...`) follows the report's locale.

use super::target::Protocol;
use super::{BROWSER_REQUEST, Check, CheckId, DAC_PORT, Encrypt, ErrorRecord, LocalizedText, Skip};

/// What sqlcmd's error lines name as the source of an error that comes from
/// diagnose's own checks.
pub const CLIENT: &str = "sqlcmd diagnose";

/// SNI error 26, with the fixed status SNI shows when its SQL Server Browser
/// lookup fails: no answer, an answer it cannot parse, or a host name that
/// does not resolve (the resolver's own code is not shown; checked live with
/// ODBC Drivers 17 and 18).
const ERROR_LOCATING_SERVER: &str =
    "SQL Server Network Interfaces: Error Locating Server/Instance Specified [xFFFFFFFF]. ";
/// SNI error 28, when SQL Server Browser answered but listed none of the
/// protocols the client may use: no TCP port for `tcp:`, or no usable
/// endpoint at all (checked live with ODBC Driver 18).
const PROTOCOL_NOT_SUPPORTED: &str =
    "SQL Server Network Interfaces: Server doesn't support requested protocol [xFFFFFFFF]. ";
/// SNI error 43, for a dedicated administrator connection whose SQL Server
/// Browser DAC lookup fails: no answer, an answer that is not a DAC port, or
/// a host name that does not resolve (checked live with ODBC Driver 18).
const DAC_PORT_NOT_OBTAINED: &str = "SQL Server Network Interfaces: An error occurred while \
     obtaining the dedicated administrator connection (DAC) port. Make sure that SQL Browser is \
     running, or check the error log for the port number [xFFFFFFFF]. ";

/// SNI error 42, for a default instance's dedicated administrator connection
/// when port 1434 did not connect and SQL Server Browser gave 1434 again:
/// with the Windows code of how port 1434 failed (checked live with ODBC
/// Driver 18).
fn dac_default_port_failed(code: i32) -> LocalizedText {
    driver(format!(
        "SQL Server Network Interfaces: Could not establish dedicated administrator connection \
         (DAC) on default port. Make sure that DAC is enabled [{code}]. "
    ))
}
/// The driver's HYT00 and 08001 summaries.
const LOGIN_TIMEOUT_EXPIRED: &str = "Login timeout expired";
const CLIENT_UNABLE: &str = "Client unable to establish connection";
const ENCRYPTION_ERRORS_LINK: &str = "https://go.microsoft.com/fwlink/?linkid=2226722";
/// The driver's 08001 summary when reading the server's pre-login response
/// fails (`IDS_08_001_02`, `TdsSend.cpp`).
const PRELOGIN_FAILURE: &str = "Client unable to establish connection due to prelogin failure";
/// The driver's 08S01 summary when a read fails during login
/// (`IDS_08_S01`, `Parse.cpp`).
const COMMUNICATION_LINK_FAILURE: &str = "Communication link failure";

/// Windows error codes, which the driver reports on every platform.
const WAIT_TIMEOUT: i32 = 258;
/// What SNI reports for a pipe that did not open in time: `WaitNamedPipe`'s
/// error when its time-out elapses.
const ERROR_SEM_TIMEOUT: i32 = 121;
const WSAENETUNREACH: i32 = 10051;
const WSAECONNRESET: i32 = 10054;
const WSAETIMEDOUT: i32 = 10060;
const WSAECONNREFUSED: i32 = 10061;
const WSAEHOSTUNREACH: i32 = 10065;
const WSAHOST_NOT_FOUND: i32 = 11001;
const WSATRY_AGAIN: i32 = 11002;
const WSANO_DATA: i32 = 11004;

/// The driver's text, the same in every locale.
fn driver(text: impl Into<String>) -> LocalizedText {
    LocalizedText::literal(text)
}

fn network_related(server: &str) -> LocalizedText {
    driver(format!(
        "A network-related or instance-specific error has occurred while establishing a \
         connection to {server}. Server is not found or not accessible. Check if instance \
         name is correct and if SQL Server is configured to allow remote connections. For \
         more information see SQL Server Books Online."
    ))
}

fn client_unable_encryption() -> LocalizedText {
    driver(format!(
        "Client unable to establish connection. For solutions related to encryption errors, \
         see {ENCRYPTION_ERRORS_LINK}"
    ))
}

/// The connection's encryption settings (`-N`, `-C`), which decide the
/// summary the driver adds after a failed TLS handshake.
#[derive(Clone, Copy, Debug)]
pub(super) struct Encryption {
    pub encrypt: Encrypt,
    pub trust_server_certificate: bool,
}

impl Encryption {
    /// sqlcmd's default: `-N` mandatory, without `-C`.
    #[cfg(test)]
    const DEFAULT: Encryption = Encryption {
        encrypt: Encrypt::Mandatory,
        trust_server_certificate: false,
    };

    /// Whether the driver's summary links the encryption guide: as
    /// msodbcsql's `CTdsParser::SetUpConnection` (`netconn.cpp`) posts it when
    /// the TLS handshake fails other than by timing out, only for
    /// `Encrypt=Mandatory` (`fEncrypt == ENCRYPT_ON`) without
    /// `TrustServerCertificate`; optional and strict encryption, and `-C`,
    /// get the plain summary, whatever the TLS error was.
    fn links_the_encryption_guide(self) -> bool {
        self.encrypt == Encrypt::Mandatory && !self.trust_server_certificate
    }
}

/// Gives each record the driver's text for its event, orders SQL Server's
/// errors as the driver lists them, and adds the summaries the driver gives
/// after the connection fails. `server` is the server as the user gave it.
pub(super) fn apply(
    errors: &mut Vec<ErrorRecord>,
    checks: &[Check],
    protocol: Option<Protocol>,
    server: &str,
    encryption: Encryption,
) {
    apply_with(errors, checks, protocol, server, encryption, cfg!(windows));
}

/// [`apply_with`] for sqlcmd's default encryption.
#[cfg(test)]
fn apply_for(
    errors: &mut Vec<ErrorRecord>,
    checks: &[Check],
    protocol: Option<Protocol>,
    server: &str,
    windows: bool,
) {
    apply_with(
        errors,
        checks,
        protocol,
        server,
        Encryption::DEFAULT,
        windows,
    );
}

fn apply_with(
    errors: &mut Vec<ErrorRecord>,
    checks: &[Check],
    protocol: Option<Protocol>,
    server: &str,
    encryption: Encryption,
    windows: bool,
) {
    order_server_errors(errors);
    // A name that did not resolve inside the SQL Server Browser lookup (a
    // named instance): SNI resolves it there itself and reports the lookup's
    // error 26, never reaching the TCP provider.
    let name_in_lookup = checks.iter().any(|c| {
        c.id == CheckId::InstanceResolution
            && c.skip == Some(Skip::BlockedBy(CheckId::NameResolution))
    });
    // A connection attempt that failed in pre-login, TLS or login had opened
    // its transport: its errors are not a failed open.
    let attempt_opened = checks
        .iter()
        .any(|c| c.id == CheckId::ConnectionAttempt && c.field("failedPhase").is_some());
    // A default instance's dedicated administrator connection: port 1434 did
    // not connect (its connects failed, or its name did not resolve) and SQL
    // Server Browser gave 1434 again, so SNI reports port 1434's failure, with
    // its code, as its error 42.
    let dac_port_unchanged = protocol == Some(Protocol::Admin)
        && checks.iter().any(|c| {
            c.id == CheckId::InstanceResolution
                && c.field(BROWSER_REQUEST).is_some()
                && c.field("instance").is_none()
                && c.field("port").and_then(|p| p.parse::<u16>().ok()) == Some(DAC_PORT)
        });
    for record in errors.iter_mut() {
        // sqlcmd's own driver records are already its words.
        if record.source == "driver" {
            continue;
        }
        // A transport the client moved past is not in a normal run's errors.
        record.text = if record.superseded {
            None
        } else if dac_port_unchanged && record.check == CheckId::TcpConnect {
            tcp_code(record, windows).map(dac_default_port_failed)
        } else if dac_port_unchanged && record.check == CheckId::NameResolution {
            dns_code(record, windows).map(dac_default_port_failed)
        } else {
            let opening = match record.check {
                CheckId::TcpConnect => true,
                CheckId::ConnectionAttempt => !attempt_opened,
                _ => false,
            };
            text(record, protocol, name_in_lookup, opening, windows)
        };
    }
    add_summaries(errors, checks, protocol, server, encryption, windows);
}

/// SQL Server error numbers the driver maps to a SQLSTATE of their own
/// (msodbcsql's `g_rgSqlStateMap`, `sqlcstr.cpp`), such as 18456 to 28000.
const MAPPED_SERVER_ERRORS: [u32; 118] = [
    109, 110, 120, 121, 168, 206, 207, 208, 210, 211, 213, 220, 229, 230, 232, 233, 234, 235, 236,
    237, 238, 241, 242, 244, 245, 246, 248, 256, 266, 267, 272, 273, 295, 296, 305, 310, 409, 512,
    515, 517, 518, 529, 535, 544, 547, 550, 628, 911, 916, 919, 1007, 1010, 1205, 1211, 1505, 1508,
    1906, 1911, 1913, 2501, 2601, 2615, 2627, 2705, 2706, 2714, 2727, 2740, 3605, 3606, 3607, 3622,
    3701, 3718, 3902, 3903, 3906, 3908, 4002, 4017, 4019, 4401, 4409, 4501, 4502, 4506, 4701, 4902,
    4924, 5701, 5703, 6401, 7112, 8101, 8115, 8134, 8152, 8153, 16902, 16916, 16930, 16931, 16934,
    16947, 17809, 18450, 18452, 18456, 18458, 18459, 18463, 18464, 18465, 18466, 18467, 18468,
    18487, 18488,
];

/// The resource ids of the SQLSTATEs the driver gives a SQL Server error with
/// no mapping of its own, by class (`sqlcerr.cpp`): 42000 above class 10,
/// HY000 above class 18, 01000 (a warning) up to class 10.
const IDS_37_000: u32 = 40136;
const IDS_S1_000_01: u32 = 40146;
const IDS_01_000_00: u32 = 40401;

/// The driver's precedence for a SQL Server error, its `std_error`: 0 for a
/// number mapped to its own SQLSTATE, else the resource id of its class's
/// default SQLSTATE. Lower comes first.
fn native_precedence(record: &ErrorRecord) -> u32 {
    if record
        .number
        .is_some_and(|n| n != 0 && MAPPED_SERVER_ERRORS.binary_search(&n).is_ok())
    {
        return 0;
    }
    match record.class.unwrap_or(0) {
        class if class > 18 => IDS_S1_000_01,
        class if class > 10 => IDS_37_000,
        _ => IDS_01_000_00,
    }
}

/// The driver lists a login's errors as ODBC 3 sorts them (`SortErrors`,
/// `sqlcerr.cpp`): by row, then by precedence, `std_error`, then in the
/// order received; not by class. An error with its own SQLSTATE (18456 is
/// 28000) comes before one given its class's (50000, class 16, is 42000,
/// as 4060 is), whatever the classes. A login's errors share a row.
fn order_server_errors(errors: &mut [ErrorRecord]) {
    let at: Vec<usize> = (0..errors.len())
        .filter(|&i| errors[i].source == "sqlServer")
        .collect();
    let mut server: Vec<ErrorRecord> = at.iter().map(|&i| errors[i].clone()).collect();
    // Stable: the order received within a precedence.
    server.sort_by_key(native_precedence);
    for (i, record) in at.into_iter().zip(server) {
        errors[i] = record;
    }
}

/// The driver's text for one record, when the driver has an equivalent.
/// `opening`: the record is from opening the transport, not from an I/O
/// failure on one that opened.
fn text(
    record: &ErrorRecord,
    protocol: Option<Protocol>,
    name_in_lookup: bool,
    opening: bool,
    windows: bool,
) -> Option<LocalizedText> {
    let tcp = |code: i32| driver(format!("TCP Provider: {}", system_text(code, windows)));
    let admin = protocol == Some(Protocol::Admin);
    match (record.source, record.check) {
        ("sqlServer", _) => Some(record.message.clone()),
        ("sqlBrowser", _) if admin => Some(driver(DAC_PORT_NOT_OBTAINED)),
        ("sqlBrowser", _) if record.code.as_deref() == Some("noTcpPort") => {
            Some(driver(PROTOCOL_NOT_SUPPORTED))
        }
        ("sqlBrowser", _) => Some(driver(ERROR_LOCATING_SERVER)),
        ("os", CheckId::NameResolution) if name_in_lookup && admin => {
            Some(driver(DAC_PORT_NOT_OBTAINED))
        }
        ("os", CheckId::NameResolution) if name_in_lookup => Some(driver(ERROR_LOCATING_SERVER)),
        ("os", CheckId::NameResolution) => dns_code(record, windows).map(tcp),
        ("os", CheckId::TcpConnect) if protocol.is_none_or(Protocol::uses_tcp) => {
            tcp_code(record, windows).map(tcp)
        }
        // SNI opens a LocalDB instance as a plain named pipe, reported as
        // the named-pipe provider's. Error 40 is only for a pipe that did not
        // open; a failure on an open pipe has no wording here.
        ("os", _)
            if opening && matches!(protocol, Some(Protocol::NamedPipe | Protocol::LocalDb)) =>
        {
            pipe_text("Named Pipes Provider: ", record)
        }
        ("os", _) if opening && protocol == Some(Protocol::SharedMemory) => {
            pipe_text("Shared Memory Provider: ", record)
        }
        ("os", _) if protocol.is_none_or(Protocol::uses_tcp) => tcp_code(record, windows).map(tcp),
        ("tls", _) => tls_text(record.library_text.as_deref()?, windows)
            .map(|t| driver(format!("SSL Provider: {t}"))),
        _ => None,
    }
}

/// SNI's text for a pipe that did not open (error 40), named pipes' or shared
/// memory's (`prefix`): the operating system's code, or for one the time
/// limit abandoned the code `WaitNamedPipe` gives when its time-out elapses.
fn pipe_text(prefix: &str, record: &ErrorRecord) -> Option<LocalizedText> {
    let code = record
        .os_error
        .or_else(|| (record.code.as_deref() == Some("timedOut")).then_some(ERROR_SEM_TIMEOUT))?;
    Some(driver(format!(
        "{prefix}Could not open a connection to SQL Server [{code}]. "
    )))
}

/// The Windows code for a failed name lookup.
fn dns_code(record: &ErrorRecord, windows: bool) -> Option<i32> {
    if windows && record.os_error.is_some() {
        return record.os_error;
    }
    match record.code.as_deref()? {
        "notFound" => Some(WSAHOST_NOT_FOUND),
        "temporaryFailure" => Some(WSATRY_AGAIN),
        "noAddresses" => Some(WSANO_DATA),
        "timedOut" => Some(WSAETIMEDOUT),
        _ => None,
    }
}

/// The Windows code for a failed TCP connect. The driver reports a connect
/// that ran out of time as a wait that timed out.
fn tcp_code(record: &ErrorRecord, windows: bool) -> Option<i32> {
    match record.code.as_deref() {
        Some("refused") => Some(WSAECONNREFUSED),
        Some("timedOut") => Some(WAIT_TIMEOUT),
        Some("hostUnreachable") => Some(WSAEHOSTUNREACH),
        Some("networkUnreachable") => Some(WSAENETUNREACH),
        Some("reset") => Some(WSAECONNRESET),
        // Elsewhere the number is the platform's own, not a Windows code.
        _ if windows => record.os_error,
        _ => None,
    }
}

/// The text the driver shows for a Windows error code after a provider's
/// prefix: the operating system's message (in the system's language) on
/// Windows, `Error code 0x...` elsewhere.
fn system_text(code: i32, windows: bool) -> String {
    if windows {
        os_message(code)
    } else {
        // The driver writes the code's bits in hex, as Windows does.
        format!("Error code 0x{:X}", code.cast_unsigned())
    }
}

/// The operating system's message for an error code, without Rust's
/// ` (os error N)`. The message ends its line in the driver's output, so
/// sqlcmd's closing period follows it there; without its own period it
/// reads the same on one line.
fn os_message(code: i32) -> String {
    let text = std::io::Error::from_raw_os_error(code).to_string();
    let suffix = format!(" (os error {code})");
    let text = text.strip_suffix(&suffix).unwrap_or(&text).trim();
    text.strip_suffix('.').unwrap_or(text).to_string()
}

/// The driver's text for a failed TLS handshake. On Windows: the system's
/// message for the Schannel status (or, when the server closed the connection
/// during the handshake, for a reset). Elsewhere: the OpenSSL error, as
/// `[error:<code>:<library>::<reason>:<verify result>]`.
fn tls_text(message: &str, windows: bool) -> Option<String> {
    if windows {
        if let Some(at) = message.find("status=0x") {
            let hex = message.get(at + 9..at + 17)?;
            let status = u32::from_str_radix(hex, 16).ok()?;
            return Some(os_message(status.cast_signed()));
        }
        return message
            .contains("peer closed connection during TLS handshake")
            .then(|| os_message(WSAECONNRESET));
    }
    let rest = &message[message.find("error:")? + "error:".len()..];
    let mut parts = rest.splitn(5, ':');
    let code = parts.next()?;
    if code.len() != 8 || !code.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let library = parts.next()?;
    let _function = parts.next()?;
    let reason = parts.next()?;
    let verify = parts
        .next()
        .and_then(|tail| tail.split_once(" (")?.1.split_once(')'))
        .map(|(verify, _)| verify);
    Some(match verify {
        Some(verify) => format!("[error:{code}:{library}::{reason}:{verify}]"),
        None => format!("[error:{code}:{library}::{reason}]"),
    })
}

/// The summaries the driver adds after a failed connection. `Login timeout
/// expired` (added only when a time limit ran out) follows the provider's
/// error on Windows and precedes it on Linux and macOS; the network-related
/// or TLS summary comes last on every platform.
fn add_summaries(
    errors: &mut Vec<ErrorRecord>,
    checks: &[Check],
    protocol: Option<Protocol>,
    server: &str,
    encryption: Encryption,
    windows: bool,
) {
    // sqlcmd's own driver gave its records, summaries included.
    if errors.iter().any(|e| e.source == "driver" && !e.superseded) {
        return;
    }
    // The failure a normal run reports: the first failed check with errors
    // still current (after the protocol order moved past TCP, the pipe's).
    // A resolver failure the client's DNS cache covered did not stop the
    // connection: its evidence stays, but it is not the failure.
    let failed_checks = || {
        checks.iter().filter(|c| {
            c.coverage.failed()
                && !(c.id == CheckId::NameResolution && c.field("source") == Some("fallbackCache"))
        })
    };
    let Some(failed) = failed_checks()
        .find(|c| errors.iter().any(|e| e.check == c.id && !e.superseded))
        .or_else(|| failed_checks().next())
    else {
        return;
    };
    let check = failed.id;
    let worded = |source: &str| {
        errors
            .iter()
            .any(|e| e.check == check && e.source == source && e.text.is_some())
    };
    let summary = |code: &str, text: LocalizedText| {
        let mut record = ErrorRecord::new("client", check, String::new());
        record.code = Some(code.to_string());
        record.message = text.clone();
        record.text = Some(text);
        record
    };
    // The connection attempt's phase that failed: none when the transport
    // did not open.
    let phase = (check == CheckId::ConnectionAttempt)
        .then(|| failed.field("failedPhase"))
        .flatten();
    // A LocalDB instance that did not start (or no LocalDB at all) never
    // reached its pipe. The driver's line for it is SNI's LocalDB error,
    // whose text comes from LocalDB itself (and is empty in the driver's
    // output for an instance that does not exist), so the record keeps the
    // client's message; the summary is the driver's all the same.
    let localdb_not_started = protocol == Some(Protocol::LocalDb)
        && errors
            .iter()
            .any(|e| e.check == check && e.source == "os" && !e.superseded);
    let network = match check {
        CheckId::NameResolution => worded("os"),
        // Below the connection attempt, a LocalDB instance that did not start
        // is the reachability check's failure: the same summary. A combined
        // TCP and TLS attempt that timed out (macOS, strict encryption) may
        // have had TCP accepted: no failed-open summary.
        CheckId::TcpConnect => {
            (worded("os") || localdb_not_started)
                && failed.field("tcpAcceptance") != Some("unknown")
        }
        CheckId::InstanceResolution => worded("sqlBrowser"),
        // The driver's network summary is for a transport that did not open.
        CheckId::ConnectionAttempt => phase.is_none() && (worded("os") || localdb_not_started),
        _ => false,
    };
    // An I/O failure on a connection attempt's open transport, whether or not
    // its provider line could be worded (on a pipe that opened it is not), or
    // the server closing it: the summary is the TDS layer's, for the read.
    let failed_after_open = phase.is_some()
        && errors.iter().any(|e| {
            e.check == check
                && !e.superseded
                && (e.source == "os" || e.code.as_deref() == Some("connectionClosed"))
        });
    // A failed handshake, whether or not its error could be worded as the
    // driver words it.
    let tls = check == CheckId::ConnectionAttempt
        && (phase == Some("tls")
            || errors
                .iter()
                .any(|e| e.check == check && e.source == "tls" && !e.superseded));
    // Only when a time limit ran out: the driver prints it after its own
    // retries do, but diagnose reports the event it observed, and a refused
    // port or an unknown name is not a timeout. Nor is an address left
    // untried (`notAttempted`): a local failure can end the attempt first,
    // and when a limit did run out, a `timedOut` record says so.
    let timed_out = errors.iter().any(|e| {
        e.check == check
            && !e.superseded
            && matches!(e.code.as_deref(), Some("timedOut" | "noAnswer"))
    });
    // A connection attempt the time limit ended before the driver had an
    // operating-system or provider message to word still gets the line, as
    // the driver prints it for any login that runs out of time; so does one
    // it ended after SQL Server Browser answered, before the transport the
    // answer pointed to (the time-limit error is then the TCP connect's).
    if timed_out && (network || matches!(check, CheckId::ConnectionAttempt | CheckId::TcpConnect)) {
        let expired = summary("loginTimeoutExpired", driver(LOGIN_TIMEOUT_EXPIRED));
        if windows {
            errors.push(expired);
        } else {
            let first = errors
                .iter()
                .position(|e| e.check == check && e.text.is_some())
                .unwrap_or(errors.len());
            errors.insert(first, expired);
        }
    }
    if network {
        errors.push(summary("networkRelatedError", network_related(server)));
    } else if tls && !timed_out {
        // As the driver: after a handshake that failed (one that timed out
        // gets the timeout instead), the summary follows the connection's
        // settings, not which TLS error it was.
        let text = if encryption.links_the_encryption_guide() {
            client_unable_encryption()
        } else {
            driver(CLIENT_UNABLE)
        };
        errors.push(summary("clientUnableToEstablishConnection", text));
    } else if !timed_out && failed_after_open {
        // An I/O failure on a transport that opened: the driver's summary
        // for the read that failed. A failed pre-login send, rarer, would
        // get the network summary instead; the record does not say which.
        match phase {
            Some("prelogin") => errors.push(summary("preloginFailure", driver(PRELOGIN_FAILURE))),
            Some("login") => errors.push(summary(
                "communicationLinkFailure",
                driver(COMMUNICATION_LINK_FAILURE),
            )),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Coverage, Field};
    use super::*;

    fn record(source: &'static str, check: CheckId, message: &str) -> ErrorRecord {
        let mut record = ErrorRecord::new(source, check, message);
        // A TLS record's driver wording is read from the library's text.
        record.library_text = (source == "tls").then(|| message.to_string());
        record
    }

    fn os(check: CheckId, code: &str, os_error: Option<i32>, message: &str) -> ErrorRecord {
        let mut r = record("os", check, message);
        r.code = Some(code.to_string());
        r.os_error = os_error;
        r
    }

    fn server(number: u32, class: i32, message: &str) -> ErrorRecord {
        let mut r = record("sqlServer", CheckId::ConnectionAttempt, message);
        r.number = Some(number);
        r.class = Some(class);
        r
    }

    fn failed(id: CheckId) -> Check {
        Check::new(id, Coverage::Diagnosed)
    }

    fn texts(errors: &[ErrorRecord]) -> Vec<String> {
        errors
            .iter()
            .map(|e| {
                e.text
                    .as_ref()
                    .map_or_else(|| format!("<{}>", e.message), |t| t.render("en-US"))
            })
            .collect()
    }

    const NETWORK: &str = "A network-related or instance-specific error has occurred while \
         establishing a connection to tcp:db01,1. Server is not found or not accessible. Check if \
         instance name is correct and if SQL Server is configured to allow remote connections. \
         For more information see SQL Server Books Online.";

    #[test]
    fn a_server_error_keeps_its_text_and_needs_no_summary() {
        let mut errors = vec![server(18456, 14, "Login failed for user 'sa'.")];
        let checks = [failed(CheckId::ConnectionAttempt)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Tcp),
            "tcp:db01,1",
            true,
        );
        assert_eq!(texts(&errors), ["Login failed for user 'sa'."]);
    }

    /// The order the driver lists SQL Server's errors in after `SortErrors`.
    fn ordered(chain: &[(u32, i32)]) -> Vec<u32> {
        let mut errors: Vec<ErrorRecord> = chain
            .iter()
            .map(|&(number, class)| server(number, class, "x"))
            .collect();
        let checks = [failed(CheckId::ConnectionAttempt)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        errors.iter().filter_map(|e| e.number).collect()
    }

    /// A failed login (18456, its own SQLSTATE 28000) comes before the
    /// database it could not open (4060, class 11, 42000), as the driver
    /// sorts them, whichever the server sent first.
    #[test]
    fn a_failed_login_comes_before_the_database_it_could_not_open() {
        assert_eq!(ordered(&[(4060, 11), (18456, 14)]), [18456, 4060]);
        assert_eq!(ordered(&[(18456, 14), (4060, 11)]), [18456, 4060]);
    }

    /// Measured with ODBC Driver 18: 18456 (class 14, 28000) then 50000
    /// (class 16, 42000) stays in that order; the driver sorts by SQLSTATE
    /// precedence, not by class.
    #[test]
    fn server_errors_are_ordered_by_sqlstate_precedence_not_by_class() {
        assert_eq!(ordered(&[(18456, 14), (50000, 16)]), [18456, 50000]);
        assert_eq!(ordered(&[(50000, 16), (18456, 14)]), [18456, 50000]);
        // Errors with their own SQLSTATE, in the order received; then 42000
        // (classes 11 to 18), HY000 (above 18) and 01000 (10 or less), each
        // in the order received whatever its class.
        assert_eq!(
            ordered(&[
                (50001, 10),
                (50002, 20),
                (50003, 16),
                (4060, 11),
                (18456, 14),
                (4002, 14),
                (50004, 18),
                (50005, 19),
                (50006, 0),
            ]),
            [18456, 4002, 50003, 4060, 50004, 50002, 50005, 50001, 50006]
        );
        // Records that are not SQL Server's keep their places.
        let mut errors = vec![
            server(50000, 16, "x"),
            os(CheckId::ConnectionAttempt, "failed", Some(10054), "reset"),
            server(18456, 14, "y"),
        ];
        apply_for(
            &mut errors,
            &[failed(CheckId::ConnectionAttempt)],
            Some(Protocol::Tcp),
            "db01",
            true,
        );
        assert_eq!(errors[0].number, Some(18456));
        assert_eq!(errors[1].source, "os");
        assert_eq!(errors[2].number, Some(50000));
    }

    /// The driver's table, as `GetSQLState` searches it: in order, so a
    /// binary search finds every number in it.
    #[test]
    fn the_mapped_server_errors_are_sorted() {
        assert!(MAPPED_SERVER_ERRORS.windows(2).all(|w| w[0] < w[1]));
        for n in [18456, 18452, 4002, 911, 1205] {
            assert!(MAPPED_SERVER_ERRORS.binary_search(&n).is_ok(), "{n}");
        }
        for n in [4060, 4064, 50000, 0] {
            assert!(MAPPED_SERVER_ERRORS.binary_search(&n).is_err(), "{n}");
        }
    }

    #[test]
    fn a_refused_port_on_windows_is_worded_then_summarized() {
        let mut errors = vec![os(
            CheckId::TcpConnect,
            "refused",
            Some(10061),
            "10.0.0.1:1: refused",
        )];
        let checks = [failed(CheckId::TcpConnect)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Tcp),
            "tcp:db01,1",
            true,
        );
        let expected_first = if cfg!(windows) {
            "TCP Provider: No connection could be made because the target machine actively \
             refused it"
                .to_string()
        } else {
            texts(&errors)[0].clone()
        };
        // Refused at once: no time limit ran out, so no timeout line.
        assert_eq!(texts(&errors), [expected_first.as_str(), NETWORK]);
        assert_eq!(errors[1].source, "client");
        assert_eq!(errors[1].code.as_deref(), Some("networkRelatedError"));
    }

    #[test]
    fn elsewhere_the_code_is_in_hex_and_the_timeout_comes_first() {
        let mut errors = vec![
            os(CheckId::TcpConnect, "refused", Some(111), "a: refused"),
            os(CheckId::TcpConnect, "timedOut", None, "b: no answer"),
        ];
        let checks = [failed(CheckId::TcpConnect)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Tcp),
            "tcp:db01,1",
            false,
        );
        assert_eq!(
            texts(&errors),
            [
                "Login timeout expired",
                "TCP Provider: Error code 0x274D",
                "TCP Provider: Error code 0x102",
                NETWORK,
            ]
        );
    }

    /// An address left untried is no timeout: a local failure (here, no
    /// socket) can end the attempt before the rest are tried.
    #[test]
    fn an_address_left_untried_after_a_local_failure_is_no_timeout() {
        for windows in [true, false] {
            let mut errors = vec![
                os(
                    CheckId::TcpConnect,
                    "failed",
                    Some(if windows { 10024 } else { 24 }),
                    "10.0.0.1:1433: too many open sockets",
                ),
                os(
                    CheckId::TcpConnect,
                    "notAttempted",
                    None,
                    "10.0.0.2:1433: not tried: the connection attempt ended before it",
                ),
            ];
            let checks = [failed(CheckId::TcpConnect)];
            apply_for(
                &mut errors,
                &checks,
                Some(Protocol::Tcp),
                "tcp:db01,1",
                windows,
            );
            let texts = texts(&errors);
            assert!(
                !texts.iter().any(|t| t == "Login timeout expired"),
                "windows {windows}: {texts:?}"
            );
            assert!(
                errors
                    .iter()
                    .all(|e| e.code.as_deref() != Some("loginTimeoutExpired")),
                "windows {windows}: {texts:?}"
            );
        }
    }

    #[test]
    fn a_name_not_found_uses_the_windows_code_on_every_platform() {
        let mut errors = vec![os(CheckId::NameResolution, "notFound", None, "not known")];
        let checks = [failed(CheckId::NameResolution)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", false);
        assert_eq!(texts(&errors)[0], "TCP Provider: Error code 0x2AF9");
        // An unknown name is not a timeout: only the network summary.
        assert_eq!(errors.len(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_system_message_is_used() {
        assert_eq!(os_message(WAIT_TIMEOUT), "The wait operation timed out");
        assert_eq!(os_message(WSAHOST_NOT_FOUND), "No such host is known");
        assert_eq!(
            tls_text(
                "Schannel TLS handshake failed: InitializeSecurityContextW failed: \
                 SEC_E_UNTRUSTED_ROOT (status=0x80090325)",
                true
            )
            .as_deref(),
            Some("The certificate chain was issued by an authority that is not trusted")
        );
        assert_eq!(
            tls_text(
                "Schannel TLS handshake failed: peer closed connection during TLS handshake",
                true
            )
            .as_deref(),
            Some("An existing connection was forcibly closed by the remote host")
        );
    }

    #[test]
    fn an_openssl_error_is_written_as_the_driver_writes_it() {
        let message = "TLS handshake failed while connecting to 'db01': error:0A000086:SSL \
             routines:tls_post_process_server_certificate:certificate verify failed:\
             ../ssl/statem/statem_clnt.c:1883: (self-signed certificate). Certificate SANs: x";
        assert_eq!(
            tls_text(message, false).as_deref(),
            Some(
                "[error:0A000086:SSL routines::certificate verify failed:self-signed certificate]"
            )
        );
        assert_eq!(tls_text("no OpenSSL code here", false), None);
        assert_eq!(tls_text("error:short:x:y:z", false), None);
    }

    /// With sqlcmd's defaults (`-N` mandatory, no `-C`) a failed handshake
    /// gets the summary that links the encryption guide.
    #[test]
    fn a_certificate_failure_gets_the_encryption_summary() {
        let mut errors = vec![record(
            "tls",
            CheckId::ConnectionAttempt,
            "TLS handshake failed: error:0A000086:SSL routines:f:certificate verify failed:x:1: \
             (self-signed certificate).",
        )];
        let mut check = failed(CheckId::ConnectionAttempt);
        check.fields.push(Field::plain("tlsFailure", "trustChain"));
        apply_for(&mut errors, &[check], Some(Protocol::Tcp), "db01", false);
        assert_eq!(
            texts(&errors),
            [
                "SSL Provider: [error:0A000086:SSL routines::certificate verify failed:self-signed \
                 certificate]",
                client_unable_encryption().render("en-US").as_str(),
            ]
        );
    }

    /// As the driver (`CTdsParser::SetUpConnection`, `netconn.cpp`): after a
    /// failed TLS handshake the summary links the encryption guide only for
    /// `-N` mandatory without `-C`, whichever TLS error it was; optional and
    /// strict encryption, or `-C`, get the plain one. A handshake that timed
    /// out gets the timeout line instead.
    #[test]
    fn the_encryption_summary_follows_the_connection_settings() {
        let trust_chain = || {
            let mut check = failed(CheckId::ConnectionAttempt);
            check.fields.push(Field::plain("tlsFailure", "trustChain"));
            (
                record(
                    "tls",
                    CheckId::ConnectionAttempt,
                    "TLS handshake failed: error:0A000086:SSL routines:f:certificate verify \
                     failed:x:1: (self-signed certificate).",
                ),
                check,
            )
        };
        let reset = || {
            let mut check = failed(CheckId::ConnectionAttempt);
            check.fields.push(Field::plain("tlsFailure", "reset"));
            (
                record(
                    "tls",
                    CheckId::ConnectionAttempt,
                    "Schannel TLS handshake failed: peer closed connection during TLS handshake",
                ),
                check,
            )
        };
        for (encrypt, trust, linked) in [
            (Encrypt::Mandatory, false, true),
            (Encrypt::Mandatory, true, false),
            (Encrypt::Optional, false, false),
            (Encrypt::Optional, true, false),
            (Encrypt::Strict, false, false),
            (Encrypt::Strict, true, false),
        ] {
            let encryption = Encryption {
                encrypt,
                trust_server_certificate: trust,
            };
            // OpenSSL's trust-chain failure (as off Windows) and Schannel's
            // reset (as on Windows), each worded as the driver words it.
            for (failure, windows) in [(trust_chain(), false), (reset(), true)] {
                let (tls, check) = failure;
                let mut errors = vec![tls];
                apply_with(
                    &mut errors,
                    &[check],
                    Some(Protocol::Tcp),
                    "db01",
                    encryption,
                    windows,
                );
                let expected = if linked {
                    client_unable_encryption().render("en-US")
                } else {
                    CLIENT_UNABLE.to_string()
                };
                assert_eq!(texts(&errors).last(), Some(&expected), "{encryption:?}");
                assert_eq!(errors.len(), 2, "{encryption:?}");
            }
        }

        // A handshake that timed out: the timeout line, no 08001 summary.
        let (tls, check) = reset();
        let mut timeout = record("client", CheckId::ConnectionAttempt, "timed out");
        timeout.code = Some("timedOut".to_string());
        let mut errors = vec![tls, timeout];
        apply_with(
            &mut errors,
            &[check],
            Some(Protocol::Tcp),
            "db01",
            Encryption::DEFAULT,
            true,
        );
        let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
        assert!(codes.contains(&Some("loginTimeoutExpired")), "{codes:?}");
        assert!(
            !codes.contains(&Some("clientUnableToEstablishConnection")),
            "{codes:?}"
        );
    }

    /// A reset handshake with `-C`: the plain summary (with sqlcmd's
    /// defaults it links the encryption guide, as any failed handshake does).
    #[test]
    fn a_reset_handshake_gets_the_plain_summary() {
        let mut errors = vec![record(
            "tls",
            CheckId::ConnectionAttempt,
            "Schannel TLS handshake failed: peer closed connection during TLS handshake",
        )];
        let mut check = failed(CheckId::ConnectionAttempt);
        check.fields.push(Field::plain("tlsFailure", "reset"));
        let trusted = Encryption {
            encrypt: Encrypt::Mandatory,
            trust_server_certificate: true,
        };
        apply_with(
            &mut errors,
            &[check],
            Some(Protocol::Tcp),
            "db01",
            trusted,
            true,
        );
        assert_eq!(
            texts(&errors).last().map(String::as_str),
            Some(CLIENT_UNABLE)
        );
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn sql_server_browser_and_named_pipes_use_the_sni_messages() {
        let mut no_answer = record("sqlBrowser", CheckId::InstanceResolution, "no answer");
        no_answer.code = Some("noAnswer".to_string());
        let mut errors = vec![no_answer];
        let checks = [failed(CheckId::InstanceResolution)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Tcp),
            r"db01\SQL1",
            true,
        );
        assert_eq!(
            texts(&errors)[0],
            "SQL Server Network Interfaces: Error Locating Server/Instance Specified [xFFFFFFFF]. "
        );
        // The Browser did not answer in time: the timeout line, then the
        // network summary.
        assert_eq!(errors.len(), 3);
        assert_eq!(errors[1].code.as_deref(), Some("loginTimeoutExpired"));

        let mut pipe = vec![os(
            CheckId::ConnectionAttempt,
            "failed",
            Some(2),
            "not found",
        )];
        let checks = [failed(CheckId::ConnectionAttempt)];
        apply_for(
            &mut pipe,
            &checks,
            Some(Protocol::NamedPipe),
            "np:db01",
            true,
        );
        assert_eq!(
            texts(&pipe)[0],
            "Named Pipes Provider: Could not open a connection to SQL Server [2]. "
        );
        assert_eq!(pipe.len(), 2);
    }

    /// SQL Server Browser answered without the protocol the client may use
    /// (`tcp:` to an instance whose TCP is disabled, say): SNI's error 28,
    /// not the error 26 of a lookup that failed.
    #[test]
    fn a_browser_answer_without_the_protocol_is_sni_error_28() {
        let mut no_port = record("sqlBrowser", CheckId::InstanceResolution, "no endpoint");
        no_port.code = Some("noTcpPort".to_string());
        let mut errors = vec![no_port];
        let checks = [failed(CheckId::InstanceResolution)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Tcp),
            r"tcp:db01\SQLEXPRESS",
            true,
        );
        assert_eq!(
            texts(&errors)[0],
            "SQL Server Network Interfaces: Server doesn't support requested protocol \
             [xFFFFFFFF]. "
        );
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[1].code.as_deref(), Some("networkRelatedError"));
    }

    /// A dedicated administrator connection's SQL Server Browser failures are
    /// SNI's error 43, whether the Browser did not answer or the name did not
    /// resolve inside the lookup.
    #[test]
    fn a_dac_lookup_that_fails_is_sni_error_43() {
        const NOT_OBTAINED: &str = "SQL Server Network Interfaces: An error occurred while \
             obtaining the dedicated administrator connection (DAC) port. Make sure that SQL \
             Browser is running, or check the error log for the port number [xFFFFFFFF]. ";
        let mut no_answer = record("sqlBrowser", CheckId::InstanceResolution, "no answer");
        no_answer.code = Some("noAnswer".to_string());
        let mut errors = vec![no_answer];
        let checks = [failed(CheckId::InstanceResolution)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Admin),
            r"admin:db01\SQL1",
            true,
        );
        assert_eq!(texts(&errors)[0], NOT_OBTAINED);
        assert_eq!(errors[1].code.as_deref(), Some("loginTimeoutExpired"));
        assert_eq!(errors[2].code.as_deref(), Some("networkRelatedError"));

        let mut errors = vec![os(
            CheckId::NameResolution,
            "notFound",
            Some(11001),
            "No such host is known.",
        )];
        let checks = [
            failed(CheckId::NameResolution),
            Check::skipped(
                CheckId::InstanceResolution,
                Skip::BlockedBy(CheckId::NameResolution),
            ),
        ];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Admin),
            r"admin:db01\SQL1",
            false,
        );
        assert_eq!(texts(&errors)[0], NOT_OBTAINED);
    }

    /// A default instance's dedicated administrator connection whose port
    /// 1434 did not connect, and for which SQL Server Browser gave 1434
    /// again: SNI's error 42, with how port 1434 failed, on every platform.
    /// A named instance's DAC port is a TCP connect like any other.
    #[test]
    fn a_default_dac_port_given_again_is_sni_error_42() {
        let lookup = |instance: Option<&str>| {
            let mut check = Check::new(CheckId::InstanceResolution, Coverage::Passed);
            check.fields.push(Field::plain("host", "db01"));
            if let Some(instance) = instance {
                check.fields.push(Field::plain("instance", instance));
            }
            check.fields.push(Field::plain(BROWSER_REQUEST, "dac"));
            check.fields.push(Field::plain("port", "1434"));
            check
        };
        for (code, os_error, expected, windows) in [
            ("refused", 10061, "10061", true),
            ("refused", 111, "10061", false),
            ("timedOut", 10060, "258", true),
        ] {
            let mut errors = vec![os(CheckId::TcpConnect, code, Some(os_error), "failed")];
            let checks = [lookup(None), failed(CheckId::TcpConnect)];
            apply_for(
                &mut errors,
                &checks,
                Some(Protocol::Admin),
                "admin:db01",
                windows,
            );
            assert_eq!(
                texts(&errors)[0],
                format!(
                    "SQL Server Network Interfaces: Could not establish dedicated administrator \
                     connection (DAC) on default port. Make sure that DAC is enabled \
                     [{expected}]. "
                ),
                "{code} {windows}"
            );
            assert_eq!(
                errors.last().and_then(|e| e.code.as_deref()),
                Some("networkRelatedError")
            );
            assert_eq!(
                errors
                    .iter()
                    .any(|e| e.code.as_deref() == Some("loginTimeoutExpired")),
                code == "timedOut"
            );
        }

        // Port 1434's name did not resolve: error 42 gives the resolver's
        // code, on every platform.
        for (os_error, windows) in [(11001, true), (-2, false)] {
            let mut errors = vec![os(
                CheckId::NameResolution,
                "notFound",
                Some(os_error),
                "not known",
            )];
            let checks = [lookup(None), failed(CheckId::NameResolution)];
            apply_for(
                &mut errors,
                &checks,
                Some(Protocol::Admin),
                "admin:db01",
                windows,
            );
            assert_eq!(
                texts(&errors)[0],
                "SQL Server Network Interfaces: Could not establish dedicated administrator \
                 connection (DAC) on default port. Make sure that DAC is enabled [11001]. ",
                "{windows}"
            );
            assert_eq!(
                errors.last().and_then(|e| e.code.as_deref()),
                Some("networkRelatedError")
            );
        }

        let mut errors = vec![os(CheckId::TcpConnect, "refused", Some(10061), "refused")];
        let checks = [lookup(Some("SQL1")), failed(CheckId::TcpConnect)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::Admin),
            r"admin:db01\SQL1",
            false,
        );
        assert_eq!(texts(&errors)[0], "TCP Provider: Error code 0x274D");
    }

    /// Shared memory opens a pipe, and SNI words its failure as the shared
    /// memory provider's, then gives the network summary, as for TCP.
    #[test]
    fn a_failed_shared_memory_open_uses_the_shared_memory_provider() {
        let mut errors = vec![os(CheckId::TcpConnect, "failed", Some(2), "not found")];
        let checks = [failed(CheckId::TcpConnect)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::SharedMemory),
            "lpc:localhost",
            true,
        );
        assert_eq!(
            texts(&errors),
            [
                "Shared Memory Provider: Could not open a connection to SQL Server [2]. ",
                "A network-related or instance-specific error has occurred while establishing a \
                 connection to lpc:localhost. Server is not found or not accessible. Check if instance \
                 name is correct and if SQL Server is configured to allow remote connections. \
                 For more information see SQL Server Books Online."
            ]
        );
    }

    /// SNI opens a LocalDB instance as a plain named pipe: a pipe that does
    /// not open is worded as the named-pipe provider's, then summarized.
    #[test]
    fn a_failed_localdb_pipe_uses_the_named_pipes_provider() {
        let mut errors = vec![os(CheckId::TcpConnect, "failed", Some(2), "not found")];
        let checks = [failed(CheckId::TcpConnect)];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::LocalDb),
            "(localdb)\\MSSQLLocalDB",
            true,
        );
        assert_eq!(
            texts(&errors),
            [
                "Named Pipes Provider: Could not open a connection to SQL Server [2]. ",
                "A network-related or instance-specific error has occurred while establishing a \
                 connection to (localdb)\\MSSQLLocalDB. Server is not found or not accessible. \
                 Check if instance name is correct and if SQL Server is configured to allow \
                 remote connections. For more information see SQL Server Books Online."
            ]
        );
    }

    /// A LocalDB instance that did not start never reached its pipe: the
    /// record keeps the client's message (the driver's LocalDB line takes its
    /// text from LocalDB, empty for an instance that does not exist), and the
    /// driver's network summary follows, as for any transport that did not
    /// open. Checked live against ODBC Driver 18's sqlcmd.
    #[test]
    fn a_localdb_instance_that_did_not_start_gets_the_network_summary() {
        let message = "IO error: LocalDBStartInstance failed for instance 'NoSuchInstance' \
             with error code: 0x89C50107";
        // At the connection attempt, or below it (`networkReachability`),
        // where the failure is the reachability check's.
        for (id, windows) in [
            (CheckId::ConnectionAttempt, true),
            (CheckId::ConnectionAttempt, false),
            (CheckId::TcpConnect, true),
            (CheckId::TcpConnect, false),
        ] {
            let mut errors = vec![os(id, "failed", None, message)];
            let checks = [Check::new(id, Coverage::Inconclusive)];
            apply_for(
                &mut errors,
                &checks,
                Some(Protocol::LocalDb),
                "(localdb)\\NoSuchInstance",
                windows,
            );
            assert_eq!(
                texts(&errors),
                [
                    format!("<{message}>"),
                    "A network-related or instance-specific error has occurred while \
                     establishing a connection to (localdb)\\NoSuchInstance. Server is not \
                     found or not accessible. Check if instance name is correct and if SQL \
                     Server is configured to allow remote connections. For more information \
                     see SQL Server Books Online."
                        .to_string(),
                ]
            );
        }

        // The same unworded failure on another transport adds no summary.
        let mut errors = vec![os(CheckId::ConnectionAttempt, "failed", None, message)];
        let checks = [Check::new(
            CheckId::ConnectionAttempt,
            Coverage::Inconclusive,
        )];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::NamedPipe),
            "np:db01",
            true,
        );
        assert_eq!(texts(&errors), [format!("<{message}>")]);
    }

    /// A pipe open the time limit abandoned (no operating-system error) gets
    /// the lines a TCP timeout gets: SNI's error for a pipe that did not open
    /// in time (`WaitNamedPipe`'s ERROR_SEM_TIMEOUT, 121), `Login timeout
    /// expired` and the network summary; for named pipes, LocalDB's pipe and
    /// shared memory.
    #[test]
    fn an_abandoned_pipe_gets_the_timeout_lines() {
        for (protocol, provider, server) in [
            (Protocol::NamedPipe, "Named Pipes Provider: ", "np:db01"),
            (
                Protocol::LocalDb,
                "Named Pipes Provider: ",
                "(localdb)\\MSSQLLocalDB",
            ),
            (
                Protocol::SharedMemory,
                "Shared Memory Provider: ",
                "lpc:localhost",
            ),
        ] {
            let mut errors = vec![os(
                CheckId::TcpConnect,
                "timedOut",
                None,
                "no answer within the 8 s time limit",
            )];
            let checks = [Check::new(CheckId::TcpConnect, Coverage::Inconclusive)];
            apply_for(&mut errors, &checks, Some(protocol), server, true);
            let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
            assert_eq!(
                codes,
                [
                    Some("timedOut"),
                    Some("loginTimeoutExpired"),
                    Some("networkRelatedError")
                ],
                "{protocol:?}"
            );
            assert_eq!(
                texts(&errors)[0],
                format!("{provider}Could not open a connection to SQL Server [121]. ")
            );
        }
    }

    /// A pipe open that ended on the pipe's own time limit (all instances
    /// busy, the client's `TimedOut`, with or without Windows' semaphore
    /// time-out 121) gets the same lines as one the time limit abandoned.
    #[test]
    fn a_pipe_that_timed_out_on_its_own_gets_the_timeout_lines() {
        for (protocol, provider, server) in [
            (Protocol::NamedPipe, "Named Pipes Provider: ", "np:db01"),
            (
                Protocol::LocalDb,
                "Named Pipes Provider: ",
                "(localdb)\\MSSQLLocalDB",
            ),
            (
                Protocol::SharedMemory,
                "Shared Memory Provider: ",
                "lpc:localhost",
            ),
        ] {
            for os_error in [Some(121), None] {
                let mut errors = vec![os(
                    CheckId::TcpConnect,
                    "timedOut",
                    os_error,
                    "Named pipe wait failed after 5001ms: The semaphore timeout period has \
                     expired. (os error 121)",
                )];
                let checks = [Check::new(CheckId::TcpConnect, Coverage::Inconclusive)];
                apply_for(&mut errors, &checks, Some(protocol), server, true);
                let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
                assert_eq!(
                    codes,
                    [
                        Some("timedOut"),
                        Some("loginTimeoutExpired"),
                        Some("networkRelatedError")
                    ],
                    "{protocol:?} {os_error:?}"
                );
                assert_eq!(
                    texts(&errors)[0],
                    format!("{provider}Could not open a connection to SQL Server [121]. "),
                    "{protocol:?} {os_error:?}"
                );
            }
        }
    }

    /// A connection attempt the time limit ended before the driver had an
    /// operating-system or provider message still reads as a login timeout,
    /// on every platform; a failure that is not a timeout does not.
    #[test]
    fn a_timeout_without_an_os_message_still_gets_the_timeout_line() {
        for windows in [true, false] {
            let mut timeout = record(
                "client",
                CheckId::ConnectionAttempt,
                "Timeout while connecting",
            );
            timeout.code = Some("timedOut".to_string());
            let mut errors = vec![timeout];
            let checks = [failed(CheckId::ConnectionAttempt)];
            apply_for(
                &mut errors,
                &checks,
                Some(Protocol::Tcp),
                "tcp:db01,1433",
                windows,
            );
            let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
            assert_eq!(
                codes,
                [Some("timedOut"), Some("loginTimeoutExpired")],
                "windows: {windows}"
            );
            assert_eq!(texts(&errors)[1], LOGIN_TIMEOUT_EXPIRED);
        }

        let mut errors = vec![record(
            "client",
            CheckId::ConnectionAttempt,
            "unexpected token",
        )];
        let checks = [failed(CheckId::ConnectionAttempt)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        assert_eq!(errors.len(), 1);

        // The time limit spent on SQL Server Browser, before the TCP port or
        // pipe its answer pointed to: the time-limit error is the TCP
        // connect's, and it reads as a login timeout too, with no provider
        // message and so no network-related summary.
        let checks = [Check::new(CheckId::TcpConnect, Coverage::Inconclusive)];
        for windows in [true, false] {
            for protocol in [Protocol::Tcp, Protocol::NamedPipe] {
                let mut timeout = record("client", CheckId::TcpConnect, "Timeout while connecting");
                timeout.code = Some("timedOut".to_string());
                let mut errors = vec![timeout];
                apply_for(
                    &mut errors,
                    &checks,
                    Some(protocol),
                    r"db01\SQL2022",
                    windows,
                );
                let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
                assert_eq!(
                    codes,
                    [Some("timedOut"), Some("loginTimeoutExpired")],
                    "windows: {windows}, {protocol:?}"
                );
            }
        }

        // A query that ran out of time after the login is not a login timeout.
        let mut query = record("client", CheckId::SessionValidation, "no answer");
        query.code = Some("timedOut".to_string());
        let mut errors = vec![query];
        let checks = [failed(CheckId::SessionValidation)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn a_failure_the_connection_got_past_adds_no_summary() {
        // One address refused, another connected: the connection went on.
        let mut errors = vec![os(
            CheckId::TcpConnect,
            "refused",
            Some(10061),
            "a: refused",
        )];
        let checks = [Check::new(CheckId::TcpConnect, Coverage::Passed)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].text.is_some());
    }

    #[test]
    fn a_superseded_record_gets_no_text_and_the_summaries_follow_the_last_transport() {
        let mut dns = os(
            CheckId::NameResolution,
            "notFound",
            Some(11001),
            "not known",
        );
        dns.superseded = true;
        let pipe = os(CheckId::ConnectionAttempt, "failed", Some(53), "not found");
        let mut errors = vec![dns, pipe];
        let checks = [
            failed(CheckId::NameResolution),
            failed(CheckId::ConnectionAttempt),
        ];
        apply_for(
            &mut errors,
            &checks,
            Some(Protocol::NamedPipe),
            "db01",
            true,
        );
        assert!(errors[0].text.is_none());
        assert_eq!(
            texts(&errors)[1..],
            [
                "Named Pipes Provider: Could not open a connection to SQL Server [53]. ",
                "A network-related or instance-specific error has occurred while establishing a \
                 connection to db01. Server is not found or not accessible. Check if instance \
                 name is correct and if SQL Server is configured to allow remote connections. \
                 For more information see SQL Server Books Online."
            ]
        );
        assert!(
            errors
                .iter()
                .skip(2)
                .all(|e| e.check == CheckId::ConnectionAttempt)
        );
    }

    fn attempt_failed_in(phase: &str) -> Check {
        let mut check = failed(CheckId::ConnectionAttempt);
        check.fields.push(Field::plain("failedPhase", phase));
        check
    }

    /// An I/O failure after TCP connected is not a failed open: no network
    /// summary, but the driver's summary for the read that failed.
    #[test]
    fn a_failure_after_the_transport_opened_gets_the_drivers_read_summary() {
        for (phase, expected) in [
            ("prelogin", PRELOGIN_FAILURE),
            ("login", COMMUNICATION_LINK_FAILURE),
        ] {
            for windows in [true, false] {
                let mut errors = vec![os(
                    CheckId::ConnectionAttempt,
                    "reset",
                    Some(10054),
                    "reset",
                )];
                apply_for(
                    &mut errors,
                    &[attempt_failed_in(phase)],
                    Some(Protocol::Tcp),
                    "tcp:db01,1433",
                    windows,
                );
                let texts = texts(&errors);
                assert_eq!(texts.len(), 2, "{phase}, windows: {windows}: {texts:?}");
                assert!(texts[0].starts_with("TCP Provider: "), "{phase}: {texts:?}");
                assert_eq!(texts[1], expected, "{phase}, windows: {windows}");
            }
        }
    }

    /// The server closing the connection during pre-login or login is a read
    /// that failed, as for an I/O error: the driver's summary for that read.
    /// Another client error there is not.
    #[test]
    fn a_connection_the_server_closed_gets_the_drivers_read_summary() {
        for (phase, expected) in [
            ("prelogin", "preloginFailure"),
            ("login", "communicationLinkFailure"),
        ] {
            let mut closed = record("client", CheckId::ConnectionAttempt, "closed");
            closed.code = Some("connectionClosed".to_string());
            let mut errors = vec![closed];
            apply_for(
                &mut errors,
                &[attempt_failed_in(phase)],
                Some(Protocol::Tcp),
                "tcp:db01,1433",
                true,
            );
            let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
            assert_eq!(codes, [Some("connectionClosed"), Some(expected)], "{phase}");

            let mut errors = vec![record("client", CheckId::ConnectionAttempt, "bad token")];
            apply_for(
                &mut errors,
                &[attempt_failed_in(phase)],
                Some(Protocol::Tcp),
                "tcp:db01,1433",
                true,
            );
            assert_eq!(errors.len(), 1, "{phase}: {errors:#?}");
        }
    }

    /// Error 40 is for a pipe that did not open: an I/O failure on an open
    /// pipe, in the connection attempt or the session, has no provider line
    /// here; in the connection attempt it still gets the TDS layer's summary
    /// for the read that failed.
    #[test]
    fn a_failure_on_an_open_pipe_is_not_worded_as_a_failed_open() {
        for protocol in [
            Protocol::NamedPipe,
            Protocol::LocalDb,
            Protocol::SharedMemory,
        ] {
            let mut errors = vec![os(
                CheckId::ConnectionAttempt,
                "failed",
                Some(233),
                "no process",
            )];
            apply_for(
                &mut errors,
                &[attempt_failed_in("prelogin")],
                Some(protocol),
                "np:db01",
                true,
            );
            // No provider line, but the TDS layer's summary for the read.
            assert!(errors[0].text.is_none(), "{protocol:?}");
            let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
            assert_eq!(
                codes,
                [Some("failed"), Some("preloginFailure")],
                "{protocol:?}"
            );

            let mut errors = vec![os(
                CheckId::SessionValidation,
                "failed",
                Some(109),
                "broken pipe",
            )];
            apply_for(
                &mut errors,
                &[failed(CheckId::SessionValidation)],
                Some(protocol),
                "np:db01",
                true,
            );
            assert!(errors[0].text.is_none(), "{protocol:?}");
        }
    }

    /// A resolver failure the client's DNS cache covered keeps its worded
    /// evidence but is not the failure: no summary when the connection then
    /// succeeds, and a later failure keeps its own summary.
    #[test]
    fn a_resolver_failure_the_cache_covered_is_not_the_failure() {
        let dns = os(
            CheckId::NameResolution,
            "temporaryFailure",
            Some(11002),
            "try again",
        );
        let mut cached = failed(CheckId::NameResolution);
        cached.fields.push(Field::plain("source", "fallbackCache"));

        let mut errors = vec![dns.clone()];
        let checks = [
            cached.clone(),
            Check::new(CheckId::ConnectionAttempt, Coverage::Passed),
        ];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].text.is_some());

        let tls = record("tls", CheckId::ConnectionAttempt, "handshake failed");
        let mut errors = vec![dns, tls];
        let checks = [cached, attempt_failed_in("tls")];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", false);
        let codes: Vec<Option<&str>> = errors.iter().map(|e| e.code.as_deref()).collect();
        assert_eq!(
            codes,
            [
                Some("temporaryFailure"),
                None,
                Some("clientUnableToEstablishConnection")
            ]
        );
    }

    /// A failed handshake keeps its summary when its error cannot be worded
    /// as the driver's (Network.framework's errors on macOS, say).
    #[test]
    fn an_unworded_tls_failure_still_gets_its_summary() {
        for windows in [true, false] {
            let mut errors = vec![record(
                "tls",
                CheckId::ConnectionAttempt,
                "certificate trust evaluation failed: -9807",
            )];
            apply_for(
                &mut errors,
                &[attempt_failed_in("tls")],
                Some(Protocol::Tcp),
                "db01",
                windows,
            );
            assert!(errors[0].text.is_none(), "windows: {windows}");
            assert_eq!(
                texts(&errors).last(),
                Some(&client_unable_encryption().render("en-US")),
                "windows: {windows}"
            );
        }
    }

    /// The driver's lines are the en-US driver's in every locale: a
    /// translated report does not paraphrase them, and SQL Server's own text
    /// is passed through as it is.
    #[test]
    fn the_driver_wording_stays_the_en_us_drivers_in_every_locale() {
        let mut errors = vec![
            os(CheckId::TcpConnect, "timedOut", None, "a: no answer"),
            record(
                "tls",
                CheckId::TcpConnect,
                "error:0A000086:SSL routines:x:certificate verify failed",
            ),
        ];
        let checks = [failed(CheckId::TcpConnect)];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", false);
        let mut pipe = vec![os(CheckId::TcpConnect, "failed", Some(2), "not found")];
        apply_for(
            &mut pipe,
            &checks,
            Some(Protocol::SharedMemory),
            "lpc:localhost",
            true,
        );
        let mut browser = vec![record("sqlBrowser", CheckId::InstanceResolution, "x")];
        browser[0].code = Some("noAnswer".to_string());
        apply_for(
            &mut browser,
            &[failed(CheckId::InstanceResolution)],
            Some(Protocol::Tcp),
            "db01\\i",
            true,
        );
        let mut read = Vec::new();
        for phase in ["prelogin", "login"] {
            let mut errors = vec![os(CheckId::ConnectionAttempt, "reset", None, "reset")];
            apply_for(
                &mut errors,
                &[attempt_failed_in(phase)],
                Some(Protocol::Tcp),
                "db01",
                true,
            );
            read.extend(errors);
        }
        let all: Vec<&ErrorRecord> = errors
            .iter()
            .chain(&pipe)
            .chain(&browser)
            .chain(&read)
            .collect();
        assert!(
            all.iter().filter(|e| e.text.is_some()).count() >= 10,
            "{all:#?}"
        );
        for error in all {
            let Some(text) = &error.text else { continue };
            let english = text.render("en-US");
            for locale in ["qps-ploc", "de-DE", "ja-JP"] {
                assert_eq!(text.render(locale), english, "{locale}");
            }
            assert!(!english.contains("[!!!"), "{english}");
        }

        let login = server(18456, 14, "Login failed for user 'sa'.");
        let login = text(&login, Some(Protocol::Tcp), false, true, true).unwrap();
        assert_eq!(login.render("qps-ploc"), "Login failed for user 'sa'.");
    }

    #[test]
    fn sqlcmds_own_driver_records_are_left_as_they_are() {
        let mut driver = record(
            "driver",
            CheckId::ConnectionAttempt,
            "Login timeout expired",
        );
        driver.text = Some(LocalizedText::literal("Login timeout expired"));
        driver.printed = Some(
            "Sqlcmd: Error: Microsoft ODBC Driver 18 for SQL Server : Login timeout expired."
                .to_string(),
        );
        let mut errors = vec![
            os(CheckId::TcpConnect, "refused", Some(10061), "refused"),
            driver,
        ];
        // TCP failed and stays current (the driver then tried other transports):
        // without the driver's records it would get the summaries.
        let checks = [
            failed(CheckId::TcpConnect),
            failed(CheckId::ConnectionAttempt),
        ];
        apply_for(&mut errors, &checks, Some(Protocol::Tcp), "db01", true);
        assert_eq!(errors.len(), 2, "no summaries: the driver gave its own");
        assert_eq!(
            errors[1].text,
            Some(LocalizedText::literal("Login timeout expired"))
        );
    }

    #[test]
    fn errors_with_no_driver_equivalent_keep_no_text() {
        let mut errors = vec![
            record("sqlcmd", CheckId::ConnectionInput, "-Q cannot be used"),
            record("client", CheckId::ConnectionAttempt, "something else"),
        ];
        apply_for(&mut errors, &[], Some(Protocol::Tcp), "db01", true);
        assert!(errors.iter().all(|e| e.text.is_none()));
    }
}
