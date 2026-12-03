// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SQL Server Resolution Protocol (SSRP) implementation.
//!
//! Queries the SQL Server Browser service (UDP port 1434) to resolve
//! named instances to their actual connection endpoints (TCP port,
//! Named Pipe path, etc.), and a named instance's dedicated administrator
//! connection (DAC) to its TCP port.
//!
//! ## Protocol
//! - Send [`CLNT_UCAST_INST`] (0x04) + null-terminated instance name
//! - Receive [`SVR_RESP`] (0x05) + 2-byte LE payload size + semicolon-delimited metadata/protocols
//!
//! For the DAC port:
//! - Send [`CLNT_UCAST_DAC`] (0x0F) + version (0x01) + null-terminated instance name
//! - Receive exactly 6 bytes: [`SVR_RESP`] + 2-byte LE size (6) + version
//!   (0x01) + 2-byte LE TCP port
//!
//! A request carries the instance name in the system code page, at most
//! [`MAX_INSTANCE_NAME_BYTES`] of it (MC-SQLR); see [`encode_instance_name`].
//!
//! Reference: `SSRP::SsrpGetInfo()` and `SSRP::GetAdminPort()` in msodbcsql
//! `/Sql/Common/DK/sni/src/ssrp.cpp`

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use futures::stream::{self, StreamExt};
use tokio::net::UdpSocket;
use tracing::{debug, trace};

use crate::connection::client_context::TransportContext;
use crate::core::TdsResult;
use crate::datatypes::sql_string::{ResolvedEncoding, encode_narrow_with};
use crate::error::Error;

// ---------------------------------------------------------------------------
// Protocol constants (from msodbcsql ssrp.cpp)
// ---------------------------------------------------------------------------

/// SQL Server Browser listens on UDP port 1434.
pub(crate) const SSRP_PORT: u16 = 1434;

/// Request type: unicast query for a specific named instance.
const CLNT_UCAST_INST: u8 = 0x04;

/// Request type: unicast query for a named instance's dedicated
/// administrator connection (DAC) port.
const CLNT_UCAST_DAC: u8 = 0x0F;

/// The DAC request's protocol version, which its answer repeats.
const DAC_PROTOCOL_VERSION: u8 = 0x01;

/// The longest instance name a request carries, in bytes of the system code
/// page, its null terminator aside (MC-SQLR `CLNT_UCAST_INST`,
/// `CLNT_UCAST_DAC`): SQL Server's 16-character limit in a double-byte code
/// page.
const MAX_INSTANCE_NAME_BYTES: usize = 32;

/// The DAC answer's whole size: [`SVR_RESP`], the size itself (2 bytes), the
/// version and the port (2 bytes).
const DAC_RESPONSE_SIZE: usize = 6;

/// Response marker byte from SQL Browser.
const SVR_RESP: u8 = 0x05;

/// Default timeout for SSRP queries (matches msodbcsql DEFAULT_SSRPGETINFO_TIMEOUT).
pub(crate) const DEFAULT_SSRP_TIMEOUT_MS: u64 = 1000;

/// Maximum number of resolved IP addresses to query (matches msodbcsql MAX_SOCKET_NUM).
const MAX_SSRP_ADDRESSES: usize = 64;

/// Minimum valid SSRP response size (matches msodbcsql SPT:351275 check).
const MIN_RESPONSE_SIZE: usize = 15;

/// Maximum UDP receive buffer.
const RECV_BUF_SIZE: usize = 1024;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// SSRP query response containing instance information.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SsrpInstanceInfo {
    /// Instance name.
    pub instance_name: String,
    /// Protocol identifier (`"tcp"`, `"np"`, etc.).
    pub protocol: String,
    /// TCP port (if protocol is `"tcp"`).
    pub tcp_port: Option<u16>,
    /// Named pipe path (if protocol is `"np"`).
    pub pipe_path: Option<String>,
}

/// Full parsed response from SQL Server Browser.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct SsrpResponse {
    pub server_name: String,
    pub instance_name: String,
    pub is_clustered: bool,
    pub version: String,
    pub protocols: Vec<SsrpInstanceInfo>,
}

/// Query SQL Server Browser with explicit port and timeout.
///
/// Tests point it at a mock browser on a non-standard port.
#[cfg(test)]
pub(crate) async fn get_instance_info_ext(
    server: &str,
    instance: &str,
    ssrp_port: u16,
    timeout_ms: u64,
) -> TdsResult<Vec<SsrpInstanceInfo>> {
    query_instance(
        server,
        instance,
        ssrp_port,
        timeout_ms,
        false,
        |_| {},
        |_| Ok(()),
    )
    .await
    .map_err(Error::from)
}

/// Asks SQL Server Browser on `server` (at `ssrp_port`) for the endpoints of
/// the named `instance`, waiting `timeout_ms` for the answer once `server`
/// is resolved. With `bound_resolution`, `timeout_ms` instead bounds the whole
/// lookup, resolving `server` included, and a resolver that runs out of time is
/// [`SsrpLookupError::TimedOut`]. `on_resolved` is given the addresses asked,
/// once resolved. `accept` judges each answer that parses: one it refuses
/// counts as an answer that does not parse, so another address's may still be
/// taken.
pub(crate) async fn query_instance(
    server: &str,
    instance: &str,
    ssrp_port: u16,
    timeout_ms: u64,
    bound_resolution: bool,
    on_resolved: impl FnOnce(&[SocketAddr]),
    accept: impl Fn(&[SsrpInstanceInfo]) -> TdsResult<()>,
) -> Result<Vec<SsrpInstanceInfo>, SsrpLookupError> {
    let resolve = tokio::net::lookup_host((server, ssrp_port));
    let deadline =
        bound_resolution.then(|| tokio::time::Instant::now() + Duration::from_millis(timeout_ms));
    query_browser(
        server,
        instance,
        resolve,
        timeout_ms,
        deadline,
        on_resolved,
        accept,
    )
    .await
    .map(|response| response.protocols)
}

/// Asks SQL Server Browser on `server` (at `ssrp_port`) for the TCP port of
/// the named `instance`'s dedicated administrator connection, as
/// [`query_instance`] asks for its endpoints: within the same time limit,
/// with the same failures, `on_resolved` given the addresses asked.
pub(crate) async fn query_dac_port(
    server: &str,
    instance: &str,
    ssrp_port: u16,
    timeout_ms: u64,
    bound_resolution: bool,
    on_resolved: impl FnOnce(&[SocketAddr]),
) -> Result<u16, SsrpLookupError> {
    let resolve = tokio::net::lookup_host((server, ssrp_port));
    let deadline =
        bound_resolution.then(|| tokio::time::Instant::now() + Duration::from_millis(timeout_ms));
    query_browser_dac(server, instance, resolve, timeout_ms, deadline, on_resolved).await
}

/// [`query_dac_port`] against a Browser on `ssrp_port`, for tests.
#[cfg(test)]
pub(crate) async fn get_dac_port_ext(
    server: &str,
    instance: &str,
    ssrp_port: u16,
    timeout_ms: u64,
) -> Result<u16, SsrpLookupError> {
    query_dac_port(server, instance, ssrp_port, timeout_ms, false, |_| {}).await
}

/// SQL Server Browser's answer to a DAC request, giving `port`, for tests.
#[cfg(test)]
pub(crate) fn dac_answer(port: u16) -> Vec<u8> {
    let mut answer = vec![SVR_RESP, 6, 0, DAC_PROTOCOL_VERSION];
    answer.extend_from_slice(&port.to_le_bytes());
    answer
}

/// SQL Server Browser's answer to an instance request, describing the
/// instance with `payload` (`ServerName;...;;`), for tests.
#[cfg(test)]
pub(crate) fn instance_answer(payload: &str) -> Vec<u8> {
    let payload_bytes = payload.as_bytes();
    let size = payload_bytes.len() as u16;
    let mut buf = Vec::with_capacity(3 + payload_bytes.len());
    buf.push(SVR_RESP);
    buf.extend_from_slice(&size.to_le_bytes());
    buf.extend_from_slice(payload_bytes);
    buf
}

/// Why a SQL Server Browser lookup failed, with the operating system's error
/// where there is one. The client's instance lookup records its
/// [`code`](Self::code) on its connect stage
/// ([`INSTANCE_LOOKUP`](crate::connection::connect_stage::INSTANCE_LOOKUP)).
#[derive(Debug)]
pub enum SsrpLookupError {
    /// The server name did not resolve.
    Resolve {
        /// The server looked up.
        server: String,
        /// The resolver's error.
        error: std::io::Error,
    },
    /// The server name resolved to no address.
    NoAddresses {
        /// The server looked up.
        server: String,
    },
    /// No UDP socket could be opened; the last bind error.
    Socket(Option<std::io::Error>),
    /// Every UDP send failed; the last send error.
    Send(Option<std::io::Error>),
    /// Receiving the answer failed.
    Receive(std::io::Error),
    /// SQL Server Browser did not answer in time.
    NoAnswer {
        /// How long it was given.
        timeout_ms: u64,
        /// The first address asked.
        address: String,
    },
    /// Resolving the server used up the whole time limit, so SQL Server
    /// Browser was never asked.
    TimedOut {
        /// The server looked up.
        server: String,
        /// How long it was given.
        timeout_ms: u64,
    },
    /// The answer could not be parsed.
    InvalidResponse(Error),
    /// The instance name is longer than a request carries
    /// ([`MAX_INSTANCE_NAME_BYTES`] in the system code page), so SQL Server
    /// Browser was not asked.
    InstanceNameTooLong {
        /// The instance asked for.
        instance: String,
        /// Its length in the system code page.
        bytes: usize,
    },
}

impl SsrpLookupError {
    /// A stable identifier for the failure.
    pub fn code(&self) -> &'static str {
        match self {
            SsrpLookupError::Resolve { .. } => "nameResolutionFailed",
            SsrpLookupError::NoAddresses { .. } => "noAddresses",
            SsrpLookupError::Socket(_) => "socketFailed",
            SsrpLookupError::Send(_) => "sendFailed",
            SsrpLookupError::Receive(_) => "receiveFailed",
            SsrpLookupError::NoAnswer { .. } => "noAnswer",
            SsrpLookupError::TimedOut { .. } => "timedOut",
            SsrpLookupError::InvalidResponse(_) => "invalidResponse",
            SsrpLookupError::InstanceNameTooLong { .. } => "instanceNameTooLong",
        }
    }

    /// The operating system's error code, when the failure has one.
    pub fn os_error(&self) -> Option<i32> {
        match self {
            SsrpLookupError::Resolve { error, .. } | SsrpLookupError::Receive(error) => {
                error.raw_os_error()
            }
            SsrpLookupError::Socket(error) | SsrpLookupError::Send(error) => {
                error.as_ref().and_then(std::io::Error::raw_os_error)
            }
            _ => None,
        }
    }

    /// The text of the underlying error, without the server's name or
    /// advice, when there is one.
    pub(crate) fn detail(&self) -> Option<String> {
        match self {
            SsrpLookupError::Resolve { error, .. } | SsrpLookupError::Receive(error) => {
                Some(error.to_string())
            }
            SsrpLookupError::Socket(error) | SsrpLookupError::Send(error) => {
                error.as_ref().map(ToString::to_string)
            }
            SsrpLookupError::InvalidResponse(error) => Some(error.to_string()),
            SsrpLookupError::InstanceNameTooLong { bytes, .. } => Some(format!(
                "the instance name is {bytes} bytes in the system code page, more than \
                 the {MAX_INSTANCE_NAME_BYTES} a request carries"
            )),
            _ => None,
        }
    }
}

impl std::fmt::Display for SsrpLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SsrpLookupError::Resolve { server, error } => write!(
                f,
                "Failed to resolve server '{server}' for SQL Browser query: {error}"
            ),
            SsrpLookupError::NoAddresses { server } => {
                write!(f, "No addresses resolved for server '{server}'")
            }
            SsrpLookupError::Socket(_) => {
                write!(f, "Failed to create any UDP sockets for SQL Browser query")
            }
            SsrpLookupError::Send(_) => write!(
                f,
                "All UDP sends to SQL Server Browser failed. \
                 Verify network connectivity to the server."
            ),
            SsrpLookupError::Receive(error) => {
                write!(f, "UDP receive error from SQL Server Browser: {error}")
            }
            SsrpLookupError::NoAnswer {
                timeout_ms,
                address,
            } => write!(
                f,
                "SQL Server Browser did not respond within {timeout_ms}ms. \
                 Verify that the SQL Server Browser service is running on '{address}'."
            ),
            SsrpLookupError::TimedOut { server, timeout_ms } => write!(
                f,
                "Resolving '{server}' for the SQL Server Browser lookup did not complete within {timeout_ms}ms."
            ),
            SsrpLookupError::InvalidResponse(error) => write!(f, "{error}"),
            SsrpLookupError::InstanceNameTooLong { instance, bytes } => write!(
                f,
                "The instance name '{instance}' is {bytes} bytes in the system code page; \
                 a SQL Server Browser request carries at most {MAX_INSTANCE_NAME_BYTES}."
            ),
        }
    }
}

impl std::error::Error for SsrpLookupError {}

impl From<SsrpLookupError> for Error {
    fn from(error: SsrpLookupError) -> Self {
        match error {
            SsrpLookupError::InvalidResponse(error) => error,
            other => Error::ConnectionError(other.to_string()),
        }
    }
}

/// Asks SQL Server Browser on `server` (resolved by `resolve`) for the
/// endpoints of the named `instance`, with `timeout_ms` bounding the whole
/// lookup, resolving `server` included: resolving that runs out of time is
/// [`SsrpLookupError::TimedOut`], and a Browser that does not answer in the
/// time left is [`SsrpLookupError::NoAnswer`]. `accept` judges each answer
/// that parses, as for [`query_instance`].
#[cfg(test)]
async fn lookup_instance_with<A>(
    server: &str,
    instance: &str,
    resolve: impl std::future::Future<Output = std::io::Result<A>>,
    timeout_ms: u64,
    accept: impl Fn(&[SsrpInstanceInfo]) -> TdsResult<()>,
) -> Result<Vec<SsrpInstanceInfo>, SsrpLookupError>
where
    A: Iterator<Item = SocketAddr>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    query_browser(
        server,
        instance,
        resolve,
        timeout_ms,
        Some(deadline),
        |_| {},
        accept,
    )
    .await
    .map(|response| response.protocols)
}

/// [`lookup_instance_with`] for the instance's dedicated administrator
/// connection port.
#[cfg(test)]
async fn lookup_dac_port_with<A>(
    server: &str,
    instance: &str,
    resolve: impl std::future::Future<Output = std::io::Result<A>>,
    timeout_ms: u64,
) -> Result<u16, SsrpLookupError>
where
    A: Iterator<Item = SocketAddr>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    query_browser_dac(
        server,
        instance,
        resolve,
        timeout_ms,
        Some(deadline),
        |_| {},
    )
    .await
}

/// Convert SSRP instance info into an ordered list of [`TransportContext`] variants.
pub(crate) fn build_transport_list(
    instance_info: Vec<SsrpInstanceInfo>,
    server: &str,
    _instance: &str,
) -> Vec<TransportContext> {
    let mut transports = Vec::new();
    for info in instance_info {
        match info.protocol.as_str() {
            "tcp" => {
                if let Some(port) = info.tcp_port {
                    transports.push(TransportContext::Tcp {
                        host: server.to_string(),
                        port,
                        instance_name: None,
                    });
                }
            }
            "np" => {
                if let Some(pipe) = info.pipe_path {
                    transports.push(TransportContext::NamedPipe { pipe_name: pipe });
                }
            }
            _ => {} // Unknown protocol — skip
        }
    }
    transports
}

/// `instance` as a request carries it: in the system code page (MC-SQLR), as
/// SNI converts it (`WideCharToMultiByte(CP_ACP, ...)`), at most
/// [`MAX_INSTANCE_NAME_BYTES`] of it.
fn encode_instance_name(instance: &str) -> Result<Vec<u8>, SsrpLookupError> {
    encode_instance_name_with(instance, system_code_page())
}

/// [`encode_instance_name`] in `encoding`. A character the code page lacks
/// becomes `?`, as with `WideCharToMultiByte`.
fn encode_instance_name_with(
    instance: &str,
    encoding: ResolvedEncoding,
) -> Result<Vec<u8>, SsrpLookupError> {
    let bytes = encode_narrow_with(instance, encoding).bytes;
    if bytes.len() > MAX_INSTANCE_NAME_BYTES {
        return Err(SsrpLookupError::InstanceNameTooLong {
            instance: instance.to_string(),
            bytes: bytes.len(),
        });
    }
    Ok(bytes)
}

/// The system code page SNI's `CP_ACP` names: on Windows the ANSI code page.
#[cfg(windows)]
fn system_code_page() -> ResolvedEncoding {
    // SAFETY: GetACP takes no arguments and only reads the system setting.
    let code_page = unsafe { windows_sys::Win32::Globalization::GetACP() };
    // Every Windows ANSI code page is mapped; UTF-8 keeps any other's name
    // as given.
    u16::try_from(code_page)
        .ok()
        .and_then(crate::datatypes::sql_string::encoding_for_code_page)
        .unwrap_or_else(|| encoding_rs::UTF_8.into())
}

/// The system code page SNI's `CP_ACP` names: elsewhere the locale's, UTF-8
/// for the UTF-8 locales this conversion assumes.
#[cfg(not(windows))]
fn system_code_page() -> ResolvedEncoding {
    encoding_rs::UTF_8.into()
}

/// Build a CLNT_UCAST_INST request packet.
///
/// Format: `[0x04][instance name][0x00]`, the name as
/// [`encode_instance_name`] encodes it.
pub(crate) fn build_instance_request(instance: &str) -> Result<Vec<u8>, SsrpLookupError> {
    let name = encode_instance_name(instance)?;
    let mut buf = Vec::with_capacity(name.len() + 2);
    buf.push(CLNT_UCAST_INST);
    buf.extend_from_slice(&name);
    buf.push(0x00); // null terminator
    Ok(buf)
}

/// Build a CLNT_UCAST_DAC request packet.
///
/// Format: `[0x0F][0x01][instance name][0x00]`, the name as
/// [`encode_instance_name`] encodes it.
pub(crate) fn build_dac_request(instance: &str) -> Result<Vec<u8>, SsrpLookupError> {
    let name = encode_instance_name(instance)?;
    let mut buf = Vec::with_capacity(name.len() + 3);
    buf.push(CLNT_UCAST_DAC);
    buf.push(DAC_PROTOCOL_VERSION);
    buf.extend_from_slice(&name);
    buf.push(0x00); // null terminator
    Ok(buf)
}

/// The port in SQL Server Browser's answer to a CLNT_UCAST_DAC request,
/// which is exactly `[0x05][0x06 0x00][0x01][port, 2 bytes LE]` with a port
/// other than 0, as SNI accepts it (`SSRP::GetAdminPort`).
pub(crate) fn parse_dac_response(buf: &[u8]) -> TdsResult<u16> {
    let invalid = |what: String| {
        Err(Error::ProtocolError(format!(
            "SQL Server Browser's DAC answer {what}"
        )))
    };
    if buf.len() != DAC_RESPONSE_SIZE {
        return invalid(format!(
            "is {} bytes (expected {DAC_RESPONSE_SIZE})",
            buf.len()
        ));
    }
    if buf[0] != SVR_RESP {
        return invalid(format!(
            "starts with 0x{:02X} (expected 0x{SVR_RESP:02X})",
            buf[0]
        ));
    }
    let size = u16::from_le_bytes([buf[1], buf[2]]);
    if usize::from(size) != DAC_RESPONSE_SIZE {
        return invalid(format!(
            "gives its size as {size} (expected {DAC_RESPONSE_SIZE})"
        ));
    }
    if buf[3] != DAC_PROTOCOL_VERSION {
        return invalid(format!(
            "has version {} (expected {DAC_PROTOCOL_VERSION})",
            buf[3]
        ));
    }
    match u16::from_le_bytes([buf[4], buf[5]]) {
        0 => invalid("gives port 0".to_string()),
        port => Ok(port),
    }
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

/// Parse a raw SVR_RESP datagram into an [`SsrpResponse`].
///
/// Validates the 3-byte header (marker + LE u16 payload size) then parses
/// the semicolon-delimited key-value payload, text in the system code page as
/// a request's instance name is (MC-SQLR).
pub(crate) fn parse_ssrp_response(buf: &[u8]) -> TdsResult<SsrpResponse> {
    parse_ssrp_response_in(buf, system_code_page())
}

/// [`parse_ssrp_response`], its text in `encoding`.
fn parse_ssrp_response_in(buf: &[u8], encoding: ResolvedEncoding) -> TdsResult<SsrpResponse> {
    if buf.len() < MIN_RESPONSE_SIZE {
        return Err(Error::ProtocolError(format!(
            "SSRP response too short: {} bytes (minimum {})",
            buf.len(),
            MIN_RESPONSE_SIZE
        )));
    }

    if buf[0] != SVR_RESP {
        return Err(Error::ProtocolError(format!(
            "Invalid SSRP response marker: 0x{:02X} (expected 0x{:02X})",
            buf[0], SVR_RESP
        )));
    }

    let size = u16::from_le_bytes([buf[1], buf[2]]) as usize;
    if size != buf.len() - 3 {
        return Err(Error::ProtocolError(format!(
            "SSRP response size mismatch: header says {} but payload is {} bytes",
            size,
            buf.len() - 3
        )));
    }

    let payload = &buf[3..];
    // Strict: bytes the code page does not define make the answer malformed.
    let payload_str = match encoding.as_encoding_rs() {
        Some(encoding) => encoding.decode_without_bom_handling_and_without_replacement(payload),
        None => std::str::from_utf8(payload)
            .ok()
            .map(std::borrow::Cow::Borrowed),
    }
    .ok_or_else(|| {
        Error::ProtocolError(format!(
            "SSRP response is not valid {} text",
            encoding.name()
        ))
    })?;
    let payload_str = payload_str.trim_end_matches('\0');

    parse_ssrp_payload(payload_str)
}

/// Parse the semicolon-delimited payload string.
///
/// Expected format (keys are case-sensitive per SQL Browser):
/// ```text
/// ServerName;VALUE;InstanceName;VALUE;IsClustered;VALUE;Version;VALUE;tcp;PORT;np;PIPE;;
/// ```
fn parse_ssrp_payload(payload: &str) -> TdsResult<SsrpResponse> {
    let tokens: Vec<&str> = payload.split(';').collect();

    let mut server_name = String::new();
    let mut instance_name = String::new();
    let mut is_clustered = false;
    let mut version = String::new();
    let mut protocols = Vec::new();
    let mut past_version = false;

    let mut i = 0;
    while i + 1 < tokens.len() {
        let key = tokens[i];
        let value = tokens[i + 1];
        i += 2;

        if key.is_empty() {
            break; // ;; terminator
        }

        if !past_version {
            match key {
                "ServerName" => server_name = value.to_string(),
                "InstanceName" => instance_name = value.to_string(),
                "IsClustered" => is_clustered = value.eq_ignore_ascii_case("Yes"),
                "Version" => {
                    version = value.to_string();
                    past_version = true;
                }
                _ => {
                    // Unexpected key before Version — treat as protocol start
                    past_version = true;
                    push_protocol(key, value, &instance_name, &mut protocols);
                }
            }
        } else {
            push_protocol(key, value, &instance_name, &mut protocols);
        }
    }

    if instance_name.is_empty() && server_name.is_empty() {
        return Err(Error::ProtocolError(
            "SSRP response payload did not contain expected metadata fields".to_string(),
        ));
    }

    Ok(SsrpResponse {
        server_name,
        instance_name,
        is_clustered,
        version,
        protocols,
    })
}

/// Push a protocol entry if it's a recognised type with a valid parameter.
fn push_protocol(
    key: &str,
    value: &str,
    instance_name: &str,
    protocols: &mut Vec<SsrpInstanceInfo>,
) {
    match key {
        "tcp" => {
            if let Ok(port) = value.parse::<u16>()
                && port > 0
            {
                protocols.push(SsrpInstanceInfo {
                    instance_name: instance_name.to_string(),
                    protocol: "tcp".to_string(),
                    tcp_port: Some(port),
                    pipe_path: None,
                });
            }
        }
        "np" if !value.is_empty() => {
            protocols.push(SsrpInstanceInfo {
                instance_name: instance_name.to_string(),
                protocol: "np".to_string(),
                tcp_port: None,
                pipe_path: Some(value.to_string()),
            });
        }
        _ => {} // via, rpc, spx, adsp, sm — skip
    }
}

/// Full SSRP query: resolve hostname (`resolve`, the Browser port included),
/// send CLNT_UCAST_INST to all addresses, return the first valid SVR_RESP
/// that `accept` takes. Without a `deadline`, resolving is not bounded and the
/// answer is waited for `timeout_ms` after it; with one, both share it.
/// `on_resolved` is given the addresses asked, once resolved.
async fn query_browser<A>(
    server: &str,
    instance: &str,
    resolve: impl std::future::Future<Output = std::io::Result<A>>,
    timeout_ms: u64,
    deadline: Option<tokio::time::Instant>,
    on_resolved: impl FnOnce(&[SocketAddr]),
    accept: impl Fn(&[SsrpInstanceInfo]) -> TdsResult<()>,
) -> Result<SsrpResponse, SsrpLookupError>
where
    A: Iterator<Item = SocketAddr>,
{
    debug!(server, instance, timeout_ms, "Querying SQL Server Browser");

    ask_browser(
        server,
        &build_instance_request(instance)?,
        resolve,
        timeout_ms,
        deadline,
        on_resolved,
        |buf| {
            let response = parse_ssrp_response(buf)?;
            accept(&response.protocols)?;
            Ok(response)
        },
    )
    .await
}

/// [`query_browser`] for the TCP port of the named `instance`'s dedicated
/// administrator connection: CLNT_UCAST_DAC, and the first answer that is a
/// DAC port.
async fn query_browser_dac<A>(
    server: &str,
    instance: &str,
    resolve: impl std::future::Future<Output = std::io::Result<A>>,
    timeout_ms: u64,
    deadline: Option<tokio::time::Instant>,
    on_resolved: impl FnOnce(&[SocketAddr]),
) -> Result<u16, SsrpLookupError>
where
    A: Iterator<Item = SocketAddr>,
{
    debug!(
        server,
        instance, timeout_ms, "Asking SQL Server Browser for the DAC port"
    );
    ask_browser(
        server,
        &build_dac_request(instance)?,
        resolve,
        timeout_ms,
        deadline,
        on_resolved,
        parse_dac_response,
    )
    .await
}

/// Sends `request` to SQL Server Browser on `server` (resolved by `resolve`,
/// the Browser port included) at all its addresses, and gives the first
/// answer from one of them that `parse` takes. Without a `deadline`,
/// resolving is not bounded and the answer is waited for `timeout_ms` after
/// it; with one, both share it. `on_resolved` is given the addresses asked,
/// once resolved.
async fn ask_browser<A, T>(
    server: &str,
    request: &[u8],
    resolve: impl std::future::Future<Output = std::io::Result<A>>,
    timeout_ms: u64,
    deadline: Option<tokio::time::Instant>,
    on_resolved: impl FnOnce(&[SocketAddr]),
    parse: impl Fn(&[u8]) -> TdsResult<T>,
) -> Result<T, SsrpLookupError>
where
    A: Iterator<Item = SocketAddr>,
{
    // Resolve server to all IP addresses
    let resolved = match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, resolve)
            .await
            .map_err(|_| SsrpLookupError::TimedOut {
                server: server.to_string(),
                timeout_ms,
            })?,
        None => resolve.await,
    };
    let addrs: Vec<SocketAddr> = resolved
        .map_err(|error| SsrpLookupError::Resolve {
            server: server.to_string(),
            error,
        })?
        .take(MAX_SSRP_ADDRESSES)
        .collect();

    if addrs.is_empty() {
        return Err(SsrpLookupError::NoAddresses {
            server: server.to_string(),
        });
    }

    debug!(address_count = addrs.len(), "Resolved server addresses");
    on_resolved(&addrs);

    let deadline =
        deadline.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_millis(timeout_ms));
    send_and_receive_first(request, &addrs, deadline, parse).await
}

/// SQL Server Browser at `addrs` gave no answer in the `waited` it had.
fn no_answer(addrs: &[SocketAddr], waited: Duration) -> SsrpLookupError {
    SsrpLookupError::NoAnswer {
        timeout_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
        address: addrs
            .first()
            .map(|a| a.ip().to_string())
            .unwrap_or_default(),
    }
}

/// Send `request` to every address in `addrs` (one UDP socket per address family)
/// and return the first answer `parse` takes by `deadline`.
///
/// Uses `recv_from` and accepts a datagram only from one of `addrs`, its IP
/// address and port both (the Browser answers from the port it was asked
/// on), to keep spoofed UDP packets from redirecting instance resolution.
async fn send_and_receive_first<T>(
    request: &[u8],
    addrs: &[SocketAddr],
    deadline: tokio::time::Instant,
    parse: impl Fn(&[u8]) -> TdsResult<T>,
) -> Result<T, SsrpLookupError> {
    // The deadline covers opening the sockets and sending too, not only
    // waiting for the answer: a send that stalls is no answer in time. It
    // bounds only that here; the receive loop owns the rest, so the deadline
    // cannot turn a malformed answer that came in time into no answer.
    let started = tokio::time::Instant::now();
    let (sockets, asked) =
        match tokio::time::timeout_at(deadline, send_request(request, addrs)).await {
            Ok(sent) => sent?,
            Err(_) => {
                return Err(no_answer(
                    addrs,
                    deadline.saturating_duration_since(started),
                ));
            }
        };

    // IP and port only: an IPv6 reply may carry a scope or flow label the
    // address asked did not.
    let expected: HashSet<(IpAddr, u16)> = addrs.iter().map(|a| (a.ip(), a.port())).collect();
    // Every socket's datagrams, as they come.
    let mut datagrams = stream::select_all(sockets.iter().map(|socket| {
        Box::pin(stream::unfold(socket, |socket| async move {
            let mut buf = vec![0u8; RECV_BUF_SIZE];
            let received = socket.recv_from(&mut buf).await.map(|(n, sender)| {
                buf.truncate(n);
                (buf, sender)
            });
            Some((received, socket))
        }))
    }));

    // SNI takes the first datagram that comes back (`SsrpSocket::ReadEx`),
    // and `SsrpGetInfo` or `GetAdminPort` fails when it does not parse. This
    // is deliberately more robust: of a server's several addresses, one may
    // answer with something malformed and another, a moment later, with a
    // usable answer. A malformed answer is kept, its error the first's, and
    // the lookup goes on until an answer parses, every address asked has
    // answered with something malformed, or the deadline passes.
    let waited = deadline.saturating_duration_since(tokio::time::Instant::now());
    let mut malformed = None;
    let mut answered = HashSet::new();
    loop {
        // The sockets' datagrams never end: only the deadline does.
        let Ok(Some(received)) = tokio::time::timeout_at(deadline, datagrams.next()).await else {
            return Err(match malformed {
                Some(error) => SsrpLookupError::InvalidResponse(error),
                None => no_answer(addrs, waited),
            });
        };
        let (buf, sender) = received.map_err(SsrpLookupError::Receive)?;
        let from = (sender.ip(), sender.port());
        if !expected.contains(&from) {
            // Discard datagram from unexpected sender and keep waiting
            continue;
        }
        trace!(len = buf.len(), %sender, "Received SQL Server Browser answer");
        match parse(&buf) {
            Ok(answer) => return Ok(answer),
            Err(error) => {
                debug!(%sender, %error, "SQL Server Browser's answer did not parse");
                let first = malformed.take().unwrap_or(error);
                answered.insert(from);
                if asked.is_subset(&answered) {
                    return Err(SsrpLookupError::InvalidResponse(first));
                }
                malformed = Some(first);
            }
        }
    }
}

/// Sends `request` to each of `addrs` from one UDP socket per address
/// family: the sockets, and the addresses it went to, IP and port.
async fn send_request(
    request: &[u8],
    addrs: &[SocketAddr],
) -> Result<(Vec<UdpSocket>, HashSet<(IpAddr, u16)>), SsrpLookupError> {
    let has_v4 = addrs.iter().any(|a| a.is_ipv4());
    let has_v6 = addrs.iter().any(|a| a.is_ipv6());

    let mut sockets = Vec::new();
    let mut asked = HashSet::new();

    // IPv4
    let mut bind_error = None;
    let mut send_error = None;
    if has_v4 {
        match UdpSocket::bind("0.0.0.0:0").await {
            Ok(sock) => {
                for addr in addrs.iter().filter(|a| a.is_ipv4()) {
                    match sock.send_to(request, addr).await {
                        Ok(_) => {
                            asked.insert((addr.ip(), addr.port()));
                        }
                        Err(e) => send_error = Some(e),
                    }
                }
                sockets.push(sock);
            }
            Err(e) => {
                debug!("Failed to bind IPv4 UDP socket: {}", e);
                bind_error = Some(e);
            }
        }
    }

    // IPv6
    if has_v6 {
        match UdpSocket::bind("[::]:0").await {
            Ok(sock) => {
                for addr in addrs.iter().filter(|a| a.is_ipv6()) {
                    match sock.send_to(request, addr).await {
                        Ok(_) => {
                            asked.insert((addr.ip(), addr.port()));
                        }
                        Err(e) => send_error = Some(e),
                    }
                }
                sockets.push(sock);
            }
            Err(e) => {
                debug!("Failed to bind IPv6 UDP socket: {}", e);
                bind_error = Some(e);
            }
        }
    }

    if sockets.is_empty() {
        return Err(SsrpLookupError::Socket(bind_error));
    }

    if asked.is_empty() {
        return Err(SsrpLookupError::Send(send_error));
    }

    Ok((sockets, asked))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Packet encoding ---------------------------------------------------

    #[test]
    fn test_build_instance_request() {
        let pkt = build_instance_request("SQLEXPRESS").unwrap();
        assert_eq!(pkt[0], CLNT_UCAST_INST);
        assert_eq!(&pkt[1..pkt.len() - 1], b"SQLEXPRESS");
        assert_eq!(*pkt.last().unwrap(), 0x00);
    }

    #[test]
    fn a_dac_request_carries_its_version_and_the_instance() {
        assert_eq!(
            build_dac_request("SQLEXPRESS").unwrap(),
            b"\x0F\x01SQLEXPRESS\x00"
        );
        assert_eq!(
            build_dac_request("MSSQLServer").unwrap(),
            b"\x0F\x01MSSQLServer\x00"
        );
    }

    /// A request carries the instance name in the system code page, as SNI
    /// converts it, and at most 32 bytes of it: SQL Server's longest
    /// instance name, 16 characters, fits in a double-byte code page, and the
    /// same name in UTF-8 does not.
    #[test]
    fn a_request_carries_the_instance_name_in_the_system_code_page() {
        let shift_jis = ResolvedEncoding::from(encoding_rs::SHIFT_JIS);
        let windows_1252 = ResolvedEncoding::from(encoding_rs::WINDOWS_1252);
        let utf8 = ResolvedEncoding::from(encoding_rs::UTF_8);
        assert_eq!(
            encode_instance_name_with("\u{30A4}", shift_jis).unwrap(),
            [0x83, 0x43]
        );
        assert_eq!(
            encode_instance_name_with("CAF\u{C9}", windows_1252).unwrap(),
            b"CAF\xC9"
        );
        // A character the code page lacks is sent as `?`.
        assert_eq!(
            encode_instance_name_with("\u{30A4}", windows_1252).unwrap(),
            b"?"
        );
        let sixteen = "\u{30A4}".repeat(16);
        assert_eq!(
            encode_instance_name_with(&sixteen, shift_jis)
                .unwrap()
                .len(),
            32
        );
        assert_eq!(
            encode_instance_name_with(&"A".repeat(32), utf8)
                .unwrap()
                .len(),
            32
        );
        for (name, encoding, length) in [
            ("\u{30A4}".repeat(17), shift_jis, 34),
            (sixteen, utf8, 48),
            ("A".repeat(33), utf8, 33),
        ] {
            match encode_instance_name_with(&name, encoding) {
                Err(SsrpLookupError::InstanceNameTooLong { bytes, .. }) => {
                    assert_eq!(bytes, length, "{name}")
                }
                other => panic!("{name}: {other:?}"),
            }
        }
    }

    /// A name longer than a request carries is not sent: the lookup fails
    /// before it asks SQL Server Browser.
    #[tokio::test]
    async fn an_instance_name_too_long_for_a_request_is_not_sent() {
        let browser = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = browser.local_addr().unwrap().port();
        let long = "A".repeat(33);
        let error = query_dac_port("127.0.0.1", &long, port, 500, false, |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.code(), "instanceNameTooLong");
        let error = query_instance("127.0.0.1", &long, port, 500, false, |_| {}, |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "instanceNameTooLong");
        let mut buf = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(200), browser.recv_from(&mut buf))
                .await
                .is_err(),
            "nothing should have been sent"
        );
    }

    /// A DAC answer is taken only as SNI takes it: exactly six bytes, its
    /// marker, size and version right, and a port.
    #[test]
    fn only_a_well_formed_dac_answer_gives_a_port() {
        assert_eq!(parse_dac_response(&dac_answer(53110)).unwrap(), 53110);
        let mut longer = dac_answer(53110);
        longer.push(0);
        let mut marker = dac_answer(53110);
        marker[0] = CLNT_UCAST_INST;
        let mut size = dac_answer(53110);
        size[1] = 7;
        let mut version = dac_answer(53110);
        version[3] = 2;
        for (answer, says) in [
            (Vec::new(), "is 0 bytes"),
            (dac_answer(53110)[..5].to_vec(), "is 5 bytes"),
            (longer, "is 7 bytes"),
            (marker, "starts with 0x04"),
            (size, "gives its size as 7"),
            (version, "has version 2"),
            (dac_answer(0), "gives port 0"),
        ] {
            let error = parse_dac_response(&answer).unwrap_err().to_string();
            assert!(error.contains(says), "{answer:?}: {error}");
        }
    }

    /// A mock SQL Server Browser on this computer that answers the first
    /// request it gets with `answer`; its port, and the request it got.
    async fn answering_browser(answer: Vec<u8>) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let asked = tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            let (n, addr) = socket.recv_from(&mut buf).await.unwrap();
            socket.send_to(&answer, addr).await.unwrap();
            buf.truncate(n);
            buf
        });
        (port, asked)
    }

    #[tokio::test]
    async fn the_dac_port_is_asked_for_with_the_dac_request() {
        let (port, asked) = answering_browser(dac_answer(53110)).await;
        let dac = get_dac_port_ext("127.0.0.1", "INST", port, 2000)
            .await
            .unwrap();
        assert_eq!(dac, 53110);
        assert_eq!(asked.await.unwrap(), build_dac_request("INST").unwrap());

        // An answer with the instance's endpoints is not a DAC answer.
        let endpoints = instance_answer(
            "ServerName;MOCK;InstanceName;INST;IsClustered;No;Version;16.0.1000.6;tcp;55555;;",
        );
        let (port, _) = answering_browser(endpoints).await;
        let error = get_dac_port_ext("127.0.0.1", "INST", port, 2000)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalidResponse", "{error}");
    }

    #[tokio::test]
    async fn a_dac_port_lookup_without_an_answer_is_no_answer() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let error = get_dac_port_ext("127.0.0.1", "INST", port, 200)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "noAnswer", "{error}");
        drop(socket);
    }

    // -- Response parsing --------------------------------------------------

    #[test]
    fn test_parse_valid_response() {
        let payload = "ServerName;MYSERVER;InstanceName;SQLEXPRESS;IsClustered;No;Version;16.0.1000.6;tcp;54321;np;\\\\MYSERVER\\pipe\\MSSQL$SQLEXPRESS\\sql\\query;;";
        let buf = instance_answer(payload);

        let resp = parse_ssrp_response(&buf).unwrap();
        assert_eq!(resp.server_name, "MYSERVER");
        assert_eq!(resp.instance_name, "SQLEXPRESS");
        assert!(!resp.is_clustered);
        assert_eq!(resp.version, "16.0.1000.6");
        assert_eq!(resp.protocols.len(), 2);
        assert_eq!(resp.protocols[0].protocol, "tcp");
        assert_eq!(resp.protocols[0].tcp_port, Some(54321));
        assert_eq!(resp.protocols[1].protocol, "np");
        assert!(resp.protocols[1].pipe_path.is_some());
    }

    #[test]
    fn test_parse_tcp_only_response() {
        let payload =
            "ServerName;SRV;InstanceName;INST;IsClustered;Yes;Version;15.0.2000.5;tcp;1433;;";
        let buf = instance_answer(payload);

        let resp = parse_ssrp_response(&buf).unwrap();
        assert_eq!(resp.protocols.len(), 1);
        assert_eq!(resp.protocols[0].tcp_port, Some(1433));
        assert!(resp.is_clustered);
    }

    #[test]
    fn test_parse_response_too_short() {
        let buf = vec![SVR_RESP, 0x01, 0x00, b'x'];
        assert!(parse_ssrp_response(&buf).is_err());
    }

    #[test]
    fn test_parse_response_bad_marker() {
        let mut buf =
            instance_answer("ServerName;S;InstanceName;I;IsClustered;No;Version;1;tcp;99;;");
        buf[0] = 0xFF;
        assert!(parse_ssrp_response(&buf).is_err());
    }

    #[test]
    fn test_parse_response_size_mismatch() {
        let mut buf =
            instance_answer("ServerName;S;InstanceName;I;IsClustered;No;Version;1;tcp;99;;");
        buf[1] = 0xFF; // corrupt size field
        assert!(parse_ssrp_response(&buf).is_err());
    }

    // -- build_transport_list ----------------------------------------------

    #[test]
    fn test_build_transport_list() {
        let info = vec![
            SsrpInstanceInfo {
                instance_name: "INST1".to_string(),
                protocol: "tcp".to_string(),
                tcp_port: Some(1433),
                pipe_path: None,
            },
            SsrpInstanceInfo {
                instance_name: "INST1".to_string(),
                protocol: "np".to_string(),
                tcp_port: None,
                pipe_path: Some(r"\\.\pipe\MSSQL$INST1\sql\query".to_string()),
            },
        ];

        let transports = build_transport_list(info, "localhost", "INST1");
        assert_eq!(transports.len(), 2);
    }

    // -- Live UDP round-trip against a localhost mock -----------------------

    #[tokio::test]
    async fn test_query_browser_localhost() {
        // Start a tiny mock SQL Browser on a random port
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();

        let payload =
            "ServerName;MOCK;InstanceName;TESTINST;IsClustered;No;Version;16.0.1000.6;tcp;55555;;";
        let payload_bytes = payload.as_bytes();
        let size = payload_bytes.len() as u16;

        // Respond to the first datagram we receive
        tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            let (n, addr) = socket.recv_from(&mut buf).await.unwrap();
            assert!(n > 1);
            assert_eq!(buf[0], CLNT_UCAST_INST);

            let mut resp = Vec::with_capacity(3 + payload_bytes.len());
            resp.push(SVR_RESP);
            resp.extend_from_slice(&size.to_le_bytes());
            resp.extend_from_slice(payload_bytes);
            socket.send_to(&resp, addr).await.unwrap();
        });

        let info = get_instance_info_ext("127.0.0.1", "TESTINST", port, 2000)
            .await
            .unwrap();

        assert_eq!(info.len(), 1);
        assert_eq!(info[0].protocol, "tcp");
        assert_eq!(info[0].tcp_port, Some(55555));
    }

    #[tokio::test]
    async fn test_query_browser_timeout() {
        // Bind a socket but never respond — tests the timeout path.
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();

        // Keep socket alive but never send a response
        let _hold = socket;

        let result = get_instance_info_ext("127.0.0.1", "NOPE", port, 200).await;
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string().to_lowercase();
        assert!(
            msg.contains("did not respond") || msg.contains("timeout"),
            "unexpected error: {}",
            msg
        );
    }

    /// With `bound_resolution` the production lookup shares one limit between
    /// resolving and the Browser, and a silent Browser is still no answer.
    #[tokio::test]
    async fn a_bounded_lookup_still_reaches_the_browser() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            let (_, addr) = socket.recv_from(&mut buf).await.unwrap();
            let payload = "ServerName;MOCK;InstanceName;I;IsClustered;No;Version;16.0;tcp;4242;;";
            let mut resp = vec![SVR_RESP];
            resp.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            resp.extend_from_slice(payload.as_bytes());
            socket.send_to(&resp, addr).await.unwrap();
        });

        let info = query_instance("127.0.0.1", "I", port, 2000, true, |_| {}, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(info[0].tcp_port, Some(4242));

        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        let error = query_instance("127.0.0.1", "I", silent_port, 200, true, |_| {}, |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "noAnswer", "{error}");
    }

    /// Resolves to `address` after `delay`, as a slow DNS server would.
    async fn resolve_after(
        delay: u64,
        address: SocketAddr,
    ) -> std::io::Result<std::vec::IntoIter<SocketAddr>> {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        Ok(vec![address].into_iter())
    }

    /// Resolving takes part of the time limit; a Browser that stays silent
    /// for the rest is no answer, not a lookup that ran out of time.
    #[tokio::test]
    async fn a_silent_browser_after_slow_resolving_is_no_answer() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let _hold = socket;

        let started = std::time::Instant::now();
        let error =
            lookup_instance_with("db01", "NOPE", resolve_after(150, address), 400, |_| Ok(()))
                .await
                .unwrap_err();
        assert_eq!(error.code(), "noAnswer", "{error}");
        let waited = match error {
            SsrpLookupError::NoAnswer { timeout_ms, .. } => timeout_ms,
            _ => unreachable!(),
        };
        assert!(waited < 400, "the Browser had only the time left: {waited}");
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    /// Resolving that uses up the whole time limit never asks the Browser.
    #[tokio::test]
    async fn resolving_that_uses_up_the_time_limit_is_timed_out() {
        let address = SocketAddr::from(([127, 0, 0, 1], 9));
        let started = std::time::Instant::now();
        let error =
            lookup_instance_with(
                "db01",
                "NOPE",
                resolve_after(5000, address),
                200,
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "timedOut", "{error}");
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    fn browser_answer(port: u16) -> Vec<u8> {
        instance_answer(&format!(
            "ServerName;MOCK;InstanceName;I;IsClustered;No;Version;16.0;tcp;{port};;"
        ))
    }

    /// A Browser asked on 127.0.0.1: an answer from that IP address but
    /// another port comes first (`impostor`), then, when `answer` is set,
    /// the Browser's own.
    async fn browser_with_impostor(answer: bool) -> u16 {
        let browser = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let impostor = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = browser.local_addr().unwrap().port();
        assert_ne!(impostor.local_addr().unwrap().port(), port);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            let (_, client) = browser.recv_from(&mut buf).await.unwrap();
            impostor
                .send_to(&browser_answer(1111), client)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            if answer {
                browser
                    .send_to(&browser_answer(2222), client)
                    .await
                    .unwrap();
            }
            // Keep both sockets until the lookup has ended.
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        port
    }

    /// Only the address asked, IP address and port, is taken for the
    /// Browser: an answer from the same IP address on another port is
    /// ignored and the lookup keeps waiting for the Browser.
    #[tokio::test]
    async fn an_answer_from_another_port_is_ignored() {
        let port = browser_with_impostor(true).await;
        let info = get_instance_info_ext("127.0.0.1", "I", port, 2000)
            .await
            .unwrap();
        assert_eq!(info[0].tcp_port, Some(2222));

        let port = browser_with_impostor(false).await;
        let error = query_instance("127.0.0.1", "I", port, 300, false, |_| {}, |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "noAnswer", "{error}");
    }

    /// Three bytes, which neither answer is.
    const MALFORMED: [u8; 3] = [SVR_RESP, 3, 0];

    /// The answer's text is in the system code page, as the request's
    /// instance name is: a Windows-1252 answer naming `CAFÉ` carries `E9`,
    /// which is not UTF-8.
    #[test]
    fn an_answer_is_read_in_the_system_code_page() {
        let mut payload = b"ServerName;DB01;InstanceName;CAF\xC9;IsClustered;No;".to_vec();
        payload.extend_from_slice(b"Version;16.0.1000.6;tcp;1433;;");
        let mut answer = vec![SVR_RESP];
        answer.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_le_bytes());
        answer.extend_from_slice(&payload);
        let windows_1252 = ResolvedEncoding::from(encoding_rs::WINDOWS_1252);
        let response = parse_ssrp_response_in(&answer, windows_1252).unwrap();
        assert_eq!(response.instance_name, "CAF\u{C9}");
        assert_eq!(response.protocols[0].tcp_port, Some(1433));
        let error = parse_ssrp_response_in(&answer, ResolvedEncoding::from(encoding_rs::UTF_8))
            .unwrap_err();
        assert!(
            error.to_string().contains("not valid UTF-8 text"),
            "{error}"
        );
    }

    /// Mock SQL Server Browsers on this computer, one per entry: each answers
    /// the first request it gets with its answer after its delay (ms), or
    /// stays silent without one. Resolving the server gives their addresses.
    async fn browsers(
        answers: Vec<(Option<Vec<u8>>, u64)>,
    ) -> std::future::Ready<std::io::Result<std::vec::IntoIter<SocketAddr>>> {
        let mut addresses = Vec::new();
        for (answer, delay) in answers {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            addresses.push(socket.local_addr().unwrap());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 512];
                let (_, client) = socket.recv_from(&mut buf).await.unwrap();
                tokio::time::sleep(Duration::from_millis(delay)).await;
                match answer {
                    Some(answer) => {
                        socket.send_to(&answer, client).await.unwrap();
                    }
                    // Keep the socket until the lookup has ended.
                    None => tokio::time::sleep(Duration::from_secs(5)).await,
                }
            });
        }
        std::future::ready(Ok(addresses.into_iter()))
    }

    /// Of a server's two addresses, one answers at once with something
    /// malformed and the other, a moment later, with the answer: both
    /// lookups take the answer, where SNI fails on the first datagram.
    #[tokio::test]
    async fn a_malformed_answer_from_one_address_does_not_hide_another_s() {
        let resolve = browsers(vec![
            (Some(MALFORMED.to_vec()), 0),
            (Some(dac_answer(53110)), 100),
        ])
        .await;
        let port = lookup_dac_port_with("db01", "INST", resolve, 2000)
            .await
            .unwrap();
        assert_eq!(port, 53110);

        let resolve = browsers(vec![
            (Some(MALFORMED.to_vec()), 0),
            (Some(browser_answer(4242)), 100),
        ])
        .await;
        let info = lookup_instance_with("db01", "I", resolve, 2000, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(info[0].tcp_port, Some(4242));
    }

    /// An answer the caller's `accept` refuses is one that does not parse:
    /// of a server's two addresses, one answering at once with what `accept`
    /// refuses does not hide the other's answer, a moment later; when every
    /// address's answer is refused, the lookup fails with `accept`'s error.
    #[tokio::test]
    async fn an_answer_the_caller_refuses_does_not_hide_another_s() {
        const OTHER: &str = "//OTHER/pipe/sql/query";
        let refused = instance_answer(&format!(
            "ServerName;MOCK;InstanceName;I;IsClustered;No;Version;16.0;np;{OTHER};;"
        ));
        let accept = |protocols: &[SsrpInstanceInfo]| {
            if protocols
                .iter()
                .any(|p| p.pipe_path.as_deref() == Some(OTHER))
            {
                Err(Error::ProtocolError(
                    "a pipe on another machine".to_string(),
                ))
            } else {
                Ok(())
            }
        };

        let resolve = browsers(vec![
            (Some(refused.clone()), 0),
            (Some(browser_answer(4242)), 100),
        ])
        .await;
        let info = lookup_instance_with("db01", "I", resolve, 2000, accept)
            .await
            .unwrap();
        assert_eq!(info[0].tcp_port, Some(4242));

        let resolve = browsers(vec![(Some(refused), 0)]).await;
        let error = lookup_instance_with("db01", "I", resolve, 2000, accept)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalidResponse", "{error}");
        assert!(
            error.to_string().contains("a pipe on another machine"),
            "{error}"
        );
    }

    /// Once every address asked has answered with something malformed, the
    /// lookup fails at once with the first answer's error, as with a single
    /// address, without waiting out its time limit.
    #[tokio::test]
    async fn malformed_answers_from_every_address_fail_at_once() {
        for answers in [
            vec![(Some(MALFORMED.to_vec()), 0), (Some(vec![SVR_RESP]), 50)],
            vec![(Some(MALFORMED.to_vec()), 0)],
        ] {
            let started = std::time::Instant::now();
            let error = lookup_dac_port_with("db01", "INST", browsers(answers).await, 5000)
                .await
                .unwrap_err();
            assert_eq!(error.code(), "invalidResponse", "{error}");
            assert!(error.to_string().contains("is 3 bytes"), "{error}");
            assert!(
                started.elapsed() < Duration::from_millis(2000),
                "{:?}",
                started.elapsed()
            );
        }
    }

    /// A malformed answer is still the failure when another address stays
    /// silent until the time limit: it is not no answer.
    #[tokio::test]
    async fn a_malformed_answer_outlasts_a_silent_address() {
        let resolve = browsers(vec![(Some(MALFORMED.to_vec()), 0), (None, 0)]).await;
        let error = lookup_instance_with("db01", "I", resolve, 300, |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalidResponse", "{error}");
    }
}
