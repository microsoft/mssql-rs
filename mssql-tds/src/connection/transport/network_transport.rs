// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::bulk_copy_state::ATTENTION_TIMEOUT_SECONDS;
use crate::connection::client_context::{IPAddressPreference, TransportContext};
use crate::connection::connect_stage;
use crate::connection::dns_cache::{self, Resolution};
use crate::connection::transport::buffers::TdsReadBuffer;
use crate::connection::transport::extractable_stream;
use crate::connection::transport::parallel_connect::{
    AttemptError, MAX_PARALLEL_IPS, ParallelConnectResult, connect_with_keepalive,
    parallel_connect_resolving_with,
};
use crate::connection::transport::smp::driver::MAX_INLINE_FRAMES;
use crate::connection::transport::smp::{SmpSession, SmpSessionState};
use crate::connection::transport::ssl_handler::SslHandler;
use crate::connection_provider::tds_connection_provider::{
    Diagnosis, DiagnosticStop, PARSER_REGISTRY,
};
use crate::core::{
    CancelHandle, EncryptionOptions, EncryptionSetting, NegotiatedEncryptionSetting, TdsResult,
};
use crate::datatypes::column_values::ColumnValues;
use crate::datatypes::decoder::{GenericDecoder, PlpColumnStream};
use crate::datatypes::row_writer::RowWriter;
use crate::error::Error::{OperationCancelledError, TimeoutError};
use crate::error::TimeoutErrorType;
use crate::handler::handler_factory::SessionSettings;
use crate::io::packet_reader::{LENGTH_NULL, TdsPacketReader};
use crate::io::packet_writer::PacketWriter;
use crate::io::reader_writer::{NetworkReader, NetworkReaderWriter, NetworkWriter};
use crate::io::token_stream::{
    BufferedToken, ColumnPolicy, ParserContext, PlpPauseState, RowHeader, RowPauseState,
    RowReadResult, TdsTokenStreamReader, log_received_token, measure_buffered_token,
    read_active_plp_bytes_internal, receive_row_header_internal, receive_row_into_internal,
    receive_token_internal, resume_row_into_internal,
};
use crate::message::attention::AttentionRequest;
use crate::message::login_options::TdsVersion;
use crate::message::messages::{PacketStatusFlags, PacketType, Request, ResetConnectionMode};
use crate::token::data_classification::{DataClassificationMetadata, DataClassificationVersion};
use crate::token::parsers::DataClassificationTokenParser;
use crate::token::tokens::{ColMetadataToken, DoneStatus, TokenType, Tokens};
use async_trait::async_trait;
use byteorder::{BigEndian, ByteOrder, LittleEndian};
use std::cmp::min;
use std::future::{Future, poll_fn};
use std::io::Error;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{self, TcpStream};
use tokio::time::{Instant, timeout, timeout_at};
use tracing::{debug, error, event, info, trace, warn};

/// Result of attempting to fully decode a buffered PLP column in one call.
///
/// Outer `None` means not enough bytes were buffered yet to complete the attempt (retry once
/// more data arrives). `Some(None)` means the column is SQL NULL. `Some(Some((written,
/// known_total, total_read)))` means the value was decoded: `written` is the payload bytes
/// copied into the caller's output buffer this call, `known_total` is the value's declared
/// length from the PLP header when the server sent a known length (`None` for unknown-length
/// PLP), and `total_read` is the cumulative payload bytes consumed across all chunks so far.
type CompleteBufferedPlp = Option<Option<(usize, Option<u64>, usize)>>;

const MAX_ATTENTION_SETTLEMENT_TOKENS: usize = 1024;

/// Client-visible control tokens consumed while draining to DONE_ATTN.
///
/// The transport has to consume these tokens to realign the wire, but the
/// client still needs them to update transaction, environment, and recovery
/// state before the connection can be reused.
#[derive(Debug, Default)]
pub(crate) struct AttentionSettlement {
    /// Ordered control tokens to replay through `TdsClient` state handling.
    pub(crate) tokens: Vec<Tokens>,
    /// The drain completed, but not all state could be retained safely.
    pub(crate) overflowed: bool,
}

impl AttentionSettlement {
    fn push(&mut self, token: Tokens) {
        if self.tokens.len() < MAX_ATTENTION_SETTLEMENT_TOKENS {
            self.tokens.push(token);
        } else {
            self.overflowed = true;
        }
    }

    pub(crate) fn retained_token_count(&self) -> usize {
        self.tokens.len()
    }
}

/// Records why a pending parser read stopped before producing its result.
///
/// Keeping this separate from the parser future lets cleanup finish first while
/// still returning the original cancellation or timeout to the caller.
enum ReadInterruption {
    /// The operation's cancellation token fired.
    Cancelled,
    /// The remaining request-timeout budget elapsed.
    TimedOut(tokio::time::error::Elapsed),
}

/// Separates an ordinary read result from an interrupted read's settlement state.
///
/// On interruption the original parser is driven to a typed boundary rather
/// than dropped mid-token, which preserves enough state to drain to DONE_ATTN.
enum InterruptibleRead<T> {
    /// The parser completed before cancellation or timeout won.
    Completed(TdsResult<T>),
    /// The caller-visible error plus any result reached while settling the parser.
    Interrupted {
        error: Box<crate::error::Error>,
        boundary: Option<(Instant, TdsResult<T>)>,
    },
}

impl ReadInterruption {
    /// Converts the internal arbitration result into the error returned after cleanup.
    fn into_error(self) -> crate::error::Error {
        match self {
            Self::Cancelled => OperationCancelledError("Request was cancelled".to_string()),
            Self::TimedOut(elapsed) => TimeoutError(TimeoutErrorType::Elapsed(elapsed)),
        }
    }
}

/// Waits for a pinned parser while preserving it when cancellation or timeout wins.
///
/// Returning the interruption separately is necessary because callers must keep
/// polling this same future to a safe boundary before they can drain ATTENTION.
/// A non-cancelled read is polled once before constructing its timeout so
/// buffered rows avoid both the timer setup and moving a large parser future
/// into `Timeout`. This retains Tokio's zero-budget behavior: a ready read wins
/// immediately, while a read that suspends observes the elapsed timer.
async fn await_read_or_interrupt<F, T>(
    mut read: Pin<&mut F>,
    remaining_request_timeout: Option<Duration>,
    cancel_handle: Option<&CancelHandle>,
) -> Result<TdsResult<T>, ReadInterruption>
where
    F: Future<Output = TdsResult<T>>,
{
    if cancel_handle.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
        return Err(ReadInterruption::Cancelled);
    }

    let first = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
    if let Poll::Ready(result) = first {
        return Ok(result);
    }

    let timed_read = async {
        match remaining_request_timeout {
            Some(remaining) => match timeout(remaining, read.as_mut()).await {
                Ok(result) => Ok(result),
                Err(elapsed) => Err(ReadInterruption::TimedOut(elapsed)),
            },
            None => Ok(read.await),
        }
    };

    match cancel_handle {
        Some(handle) => {
            tokio::select! {
                biased;
                _ = handle.cancel_token.cancelled() => Err(ReadInterruption::Cancelled),
                result = timed_read => result,
            }
        }
        None => timed_read.await,
    }
}

#[cfg(windows)]
use crate::connection::transport::localdb::resolve_localdb_instance;
#[cfg(windows)]
use crate::connection::transport::named_pipes::open_named_pipe_with_retry;

pub(crate) const PRE_NEGOTIATED_PACKET_SIZE: u32 = 4096;

/// Creates a base stream for the specified transport context.
/// This function handles the transport-specific connection logic (TCP, Named Pipe, Shared Memory)
/// and returns a boxed Stream that can be used with any TDS version, along with
/// what a TCP host resolved to for the login's DNS caching verdict.
///
/// # Arguments
///
/// * `ipaddress_preference` - Preference for IPv4 or IPv6 addresses (used only for sequential mode)
/// * `transport_context` - The transport context specifying the connection type and parameters
/// * `keep_alive_in_ms` - TCP keep-alive idle time in milliseconds
/// * `keep_alive_interval_in_ms` - TCP keep-alive interval in milliseconds
/// * `multi_subnet_failover` - If true, enables parallel connection mode for TCP
/// * `connect_timeout_ms` - Connection timeout in milliseconds
/// * `diagnosis` - What a diagnostic connection does besides (`None` for a normal one)
async fn create_base_stream(
    ipaddress_preference: IPAddressPreference,
    transport_context: &TransportContext,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    multi_subnet_failover: bool,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<(Box<dyn Stream>, Option<Resolution>)> {
    match transport_context {
        TransportContext::Tcp { host, port, .. } => {
            let (stream, resolution) = if multi_subnet_failover {
                // Resolving is part of the parallel connect; a diagnostic
                // attempt cannot stop between the two, which
                // `diagnose_client` refuses up front.
                create_base_stream_parallel(
                    host,
                    *port,
                    keep_alive_in_ms,
                    keep_alive_interval_in_ms,
                    connect_timeout_ms,
                )
                .await?
            } else {
                // Use sequential connection mode (original behavior)
                create_base_stream_sequential(
                    ipaddress_preference,
                    host,
                    *port,
                    keep_alive_in_ms,
                    keep_alive_interval_in_ms,
                    connect_timeout_ms,
                    diagnosis,
                )
                .await?
            };
            Ok((stream, Some(resolution)))
        }
        #[cfg(windows)]
        TransportContext::NamedPipe { pipe_name } => {
            if multi_subnet_failover {
                return Err(crate::error::Error::UsageError(
                    "MultiSubnetFailover is only supported with TCP connections. \
                     Named Pipes do not support MultiSubnetFailover."
                        .to_string(),
                ));
            }
            info!("Connecting to Named Pipe: {}", pipe_name);
            if let Some(diagnosis) = diagnosis {
                diagnosis.check_stop(DiagnosticStop::Resolution)?;
            }

            // A LocalDB instance's pipe, once resolved, is connected to as a
            // named pipe.
            let kind = if pipe_name
                .as_bytes()
                .windows(LOCALDB_PIPE.len())
                .any(|part| part.eq_ignore_ascii_case(LOCALDB_PIPE))
            {
                connect_stage::KIND_LOCALDB
            } else {
                connect_stage::KIND_NAMED_PIPE
            };
            // Open Named Pipe with retry logic for ERROR_PIPE_BUSY
            let pipe_client = open_pipe_stage(kind, pipe_name).await?;

            info!("Connected to Named Pipe: {}", pipe_name);
            Ok((Box::new(pipe_client), None))
        }
        #[cfg(not(windows))]
        TransportContext::NamedPipe { .. } => Err(crate::error::Error::from(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Named Pipes are only supported on Windows",
        ))),
        #[cfg(windows)]
        TransportContext::SharedMemory { instance_name } => {
            if multi_subnet_failover {
                return Err(crate::error::Error::UsageError(
                    "MultiSubnetFailover is only supported with TCP connections. \
                     Shared Memory does not support MultiSubnetFailover."
                        .to_string(),
                ));
            }
            // Shared Memory protocol is implemented as Named Pipes with a special path format.
            // For SQL Server 2005+, SharedMemory is actually LPC-over-Named-Pipes using the path:
            // \\.\pipe\SQLLocal\<INSTANCE_NAME>
            //
            // This only works for localhost connections and does not support clustered instances.

            // Default to MSSQLSERVER for empty instance name (matching SQL Server behavior)
            let actual_instance = if instance_name.is_empty() {
                "MSSQLSERVER"
            } else {
                instance_name.as_str()
            };

            info!(
                "Connecting via Shared Memory (LPC-over-Named-Pipes) to instance: {}",
                actual_instance
            );

            // Construct the pipe path: \\.\pipe\SQLLocal\<instance>
            let pipe_name = format!(r"\\.\pipe\SQLLocal\{actual_instance}");

            info!("Connecting to Shared Memory pipe: {}", pipe_name);
            if let Some(diagnosis) = diagnosis {
                diagnosis.check_stop(DiagnosticStop::Resolution)?;
            }

            // Open Named Pipe with retry logic for ERROR_PIPE_BUSY
            let pipe_client =
                open_pipe_stage(connect_stage::KIND_SHARED_MEMORY, &pipe_name).await?;

            info!("Connected to Shared Memory (LPC-over-NP): {}", pipe_name);
            Ok((Box::new(pipe_client), None))
        }
        #[cfg(not(windows))]
        TransportContext::SharedMemory { .. } => {
            Err(crate::error::Error::from(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Shared Memory is only supported on Windows",
            )))
        }
        #[cfg(windows)]
        TransportContext::LocalDB { instance_name } => {
            if multi_subnet_failover {
                return Err(crate::error::Error::UsageError(
                    "MultiSubnetFailover is only supported with TCP connections. \
                     LocalDB does not support MultiSubnetFailover."
                        .to_string(),
                ));
            }
            info!("Connecting to LocalDB instance: {}", instance_name);

            // Resolve the LocalDB instance to a named pipe path
            // This will:
            // 1. Load the LocalDB API (sqluserinstance.dll)
            // 2. Call LocalDBStartInstance to start the instance if needed
            // 3. Get the named pipe path from the API
            let pipe_name = resolve_localdb_instance(instance_name).await?;

            info!("LocalDB instance resolved to pipe: {}", pipe_name);
            if let Some(diagnosis) = diagnosis {
                diagnosis.check_stop(DiagnosticStop::Resolution)?;
            }

            // Connect to the named pipe
            let pipe_client = open_pipe_stage(connect_stage::KIND_LOCALDB, &pipe_name).await?;

            info!("Connected to LocalDB instance: {}", instance_name);
            Ok((Box::new(pipe_client), None))
        }
    }
}

/// What the pipe of a LocalDB instance has in its path.
#[cfg(windows)]
const LOCALDB_PIPE: &[u8] = b"\\pipe\\localdb#";

/// Opens the pipe `pipe_name` (with retry logic for ERROR_PIPE_BUSY) as a
/// `pipe` connect stage of `kind`.
#[cfg(windows)]
async fn open_pipe_stage(
    kind: &'static str,
    pipe_name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let stage = tracing::info_span!(
        target: connect_stage::TARGET,
        connect_stage::PIPE,
        kind = kind,
        pipe = %pipe_name,
        os_error = tracing::field::Empty,
        io_kind = tracing::field::Empty,
        error = tracing::field::Empty,
        ok = tracing::field::Empty
    );
    let pipe_client = open_named_pipe_with_retry(pipe_name)
        .await
        .inspect_err(|e| connect_stage::record_io_error(&stage, e))?;
    stage.record(connect_stage::OK, true);
    Ok(pipe_client)
}

/// Stably sorts resolved addresses per `ipaddress_preference`, keeping the
/// resolver's original relative order within each address family.
fn sort_by_ip_preference(
    socket_addresses: &mut [SocketAddr],
    ipaddress_preference: IPAddressPreference,
) {
    match ipaddress_preference {
        IPAddressPreference::UsePlatformDefault => {
            // Do nothing. Use whatever the OS returns.
            trace!("Using platform default IP address preference");
        }
        IPAddressPreference::IPv4First => {
            // Sort IPv4 addresses first
            socket_addresses.sort_by_key(|a| a.is_ipv6());
            trace!("IPv4 addresses first");
        }
        IPAddressPreference::IPv6First => {
            // Sort IPv6 addresses first
            socket_addresses.sort_by_key(|b| std::cmp::Reverse(b.is_ipv6()));
            trace!("IPv6 addresses first");
        }
    }
}

/// The `tcp` connect stage for a connect to `address`.
fn tcp_stage(address: &SocketAddr) -> tracing::Span {
    tracing::info_span!(
        target: connect_stage::TARGET,
        connect_stage::TCP,
        address = %connect_stage::ScopedIp(address),
        port = address.port(),
        os_error = tracing::field::Empty,
        io_kind = tracing::field::Empty,
        timed_out = tracing::field::Empty,
        includes_tls = tracing::field::Empty,
        error = tracing::field::Empty,
        ok = tracing::field::Empty
    )
}

/// A TCP socket for `address`, with the client's keep-alive settings.
fn new_tcp_socket(
    address: SocketAddr,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
) -> std::io::Result<net::TcpSocket> {
    let socket = if address.is_ipv6() {
        net::TcpSocket::new_v6()?
    } else {
        net::TcpSocket::new_v4()?
    };

    // The defaults for the SQL Server clients are at
    // https://learn.microsoft.com/en-us/sql/tools/configuration-manager/client-protocols-tcp-ip-properties-protocol-tab?view=sql-server-ver16
    let keep_alive_settings = socket2::TcpKeepalive::new()
        .with_time(Duration::from_millis(keep_alive_in_ms as u64))
        .with_interval(Duration::from_millis(keep_alive_interval_in_ms as u64));

    let socket2_socket = socket2::SockRef::from(&socket);
    socket2_socket.set_tcp_keepalive(&keep_alive_settings)?;
    socket2_socket.set_nodelay(true)?;
    Ok(socket)
}

/// Connects `socket` to `address` within `connect_timeout_ms`, recording the
/// result on `stage`, as the connect to the address used does.
async fn connect_tcp_socket(
    socket: net::TcpSocket,
    address: SocketAddr,
    connect_timeout_ms: u64,
    stage: &tracing::Span,
) -> std::io::Result<TcpStream> {
    // Apply connection timeout to each connection attempt
    let connect_future = socket.connect(address);
    let result = match timeout(Duration::from_millis(connect_timeout_ms), connect_future).await {
        Ok(result) => result,
        Err(_elapsed) => {
            stage.record(connect_stage::TIMED_OUT, true);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "Connection to {} timed out after {}ms",
                    address, connect_timeout_ms
                ),
            ))
        }
    };
    match &result {
        Ok(_) => {
            stage.record(connect_stage::OK, true);
        }
        Err(e) => connect_stage::record_io_error(stage, e),
    }
    result
}

/// For a diagnostic connection: connects to the addresses after the one the
/// connection uses, each in a task of its own and within `connect_timeout_ms`,
/// as the connect to each address before it had, closing each connection at
/// once. At most [`MAX_PARALLEL_IPS`] are tried, the most a MultiSubnetFailover
/// connect tries at once, so a long resolver answer cannot exhaust sockets.
fn spawn_extra_connects(
    addresses: impl Iterator<Item = SocketAddr>,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    connect_timeout_ms: u64,
    diagnosis: &Diagnosis,
) {
    let mut addresses = addresses.peekable();
    for address in addresses.by_ref().take(MAX_PARALLEL_IPS) {
        // Opened here, so the stage is recorded by the subscriber of the
        // connection attempt, whatever thread the task runs on.
        let stage = tcp_stage(&address);
        diagnosis.spawn_extra_connect(async move {
            match new_tcp_socket(address, keep_alive_in_ms, keep_alive_interval_in_ms) {
                Ok(socket) => {
                    let _ = connect_tcp_socket(socket, address, connect_timeout_ms, &stage).await;
                }
                Err(e) => connect_stage::record_io_error(&stage, &e),
            }
        });
    }
    if addresses.peek().is_some() {
        debug!(
            "Not trying {} more addresses: at most {} are tried after the one used",
            addresses.count(),
            MAX_PARALLEL_IPS
        );
    }
}

/// Resolves `host` for a sequential connect, recording the `dns` stage, and
/// gives the addresses in the order to try them. A diagnostic connection that
/// stops after resolution stops here.
async fn resolve_sequential(
    ipaddress_preference: IPAddressPreference,
    host: &str,
    port: u16,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<(Resolution, Vec<SocketAddr>)> {
    // This will cause the DNS resolution of the addresses. `lookup_host` (unlike
    // `std::net::ToSocketAddrs::to_socket_addrs`) awaits the resolution instead of
    // blocking the calling thread, so a slow or stuck resolver stays subject to the
    // `timeout()`/deadline machinery in the retry loop above this call instead of
    // silently escaping it. A failed resolution falls back to the DNS cache, for a
    // diagnostic connection too: the cache is only read once the resolver has
    // failed, so it never hides what the resolver answered, and the stage records
    // both.
    let dns_stage = tracing::info_span!(
        target: connect_stage::TARGET,
        connect_stage::DNS,
        host = %host,
        addresses = tracing::field::Empty,
        source = tracing::field::Empty,
        os_error = tracing::field::Empty,
        io_kind = tracing::field::Empty,
        error = tracing::field::Empty,
        ok = tracing::field::Empty
    );
    let mut fell_back = false;
    let resolution = dns_cache::lookup_host(host, port, |e| {
        fell_back = true;
        connect_stage::record_dns_fallback(&dns_stage, e);
    })
    .await
    .inspect_err(|e| connect_stage::record_io_error(&dns_stage, e))?;
    if !fell_back {
        dns_stage.record(connect_stage::SOURCE, connect_stage::SOURCE_RESOLVER);
    }
    // Sorted as a copy, so the cache keeps the resolver's order.
    let mut socket_addresses = resolution.addresses().to_vec();

    sort_by_ip_preference(&mut socket_addresses, ipaddress_preference);

    info!("Socket addresses: {:?}", socket_addresses);
    if !dns_stage.is_disabled() {
        dns_stage.record(
            connect_stage::ADDRESSES,
            connect_stage::address_list(&socket_addresses),
        );
    }
    dns_stage.record(connect_stage::OK, !socket_addresses.is_empty());
    drop(dns_stage);
    if let Some(diagnosis) = diagnosis
        && !socket_addresses.is_empty()
    {
        diagnosis.check_stop(DiagnosticStop::Resolution)?;
    }
    Ok((resolution, socket_addresses))
}

/// The `tls` connect stage.
fn tls_stage() -> tracing::Span {
    tracing::info_span!(
        target: connect_stage::TARGET,
        connect_stage::TLS,
        os_error = tracing::field::Empty,
        io_kind = tracing::field::Empty,
        error = tracing::field::Empty,
        ok = tracing::field::Empty
    )
}

/// Creates a TCP stream using sequential connection mode.
/// Tries each resolved IP address one at a time until one succeeds. A
/// diagnostic connection then connects to the addresses after it too, without
/// waiting for them.
async fn create_base_stream_sequential(
    ipaddress_preference: IPAddressPreference,
    host: &str,
    port: u16,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<(Box<dyn Stream>, Resolution)> {
    info!(
        "Connecting to TCP transport (sequential): {}:{}",
        host, port
    );

    let (resolution, socket_addresses) =
        resolve_sequential(ipaddress_preference, host, port, diagnosis).await?;

    let stream = connect_in_order(
        socket_addresses,
        host,
        port,
        keep_alive_in_ms,
        keep_alive_interval_in_ms,
        connect_timeout_ms,
        diagnosis,
    )
    .await?;
    Ok((stream, resolution))
}

/// Connects a TCP socket to each of `socket_addresses` in turn, each within
/// `connect_timeout_ms`, until one accepts; for a diagnostic connection, then
/// starts the connects to the addresses after it.
async fn connect_in_order(
    socket_addresses: Vec<SocketAddr>,
    host: &str,
    port: u16,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<Box<dyn Stream>> {
    let stream = connect_in_order_with(
        socket_addresses,
        host,
        port,
        keep_alive_in_ms,
        keep_alive_interval_in_ms,
        connect_timeout_ms,
        diagnosis,
        false,
        |address| {
            let socket = new_tcp_socket(address, keep_alive_in_ms, keep_alive_interval_in_ms)?;
            Ok(async move {
                socket
                    .connect(address)
                    .await
                    .map_err(AttemptError::Unreachable)
            })
        },
    )
    .await?;
    Ok(Box::new(stream))
}

/// [`connect_in_order`] with the connect to each address supplied by the
/// caller: `connect` gives it, or the error that keeps it from starting, which
/// ends the connect. An address that rejects the connection ends it too, since
/// no other address would fare differently. That address was reached, so its
/// `tcp` stage records it as connected, and a `tls` stage records the
/// rejection: only a connect that negotiates TLS too rejects one.
#[allow(clippy::too_many_arguments)]
async fn connect_in_order_with<S, C, F>(
    socket_addresses: Vec<SocketAddr>,
    host: &str,
    port: u16,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
    includes_tls: bool,
    connect: C,
) -> TdsResult<S>
where
    C: Fn(SocketAddr) -> std::io::Result<F>,
    F: Future<Output = Result<S, AttemptError>>,
{
    let mut last_error = None;
    let mut outcome = None;

    let mut remaining = socket_addresses.into_iter();
    for socket_address in remaining.by_ref() {
        let tcp_stage = tcp_stage(&socket_address);
        tcp_stage.record(connect_stage::INCLUDES_TLS, includes_tls);
        let attempt = connect(socket_address)
            .inspect_err(|e| connect_stage::record_io_error(&tcp_stage, e))?;

        // Apply connection timeout to each connection attempt
        outcome = match timeout(Duration::from_millis(connect_timeout_ms), attempt).await {
            Ok(Ok(stream)) => {
                info!("Connected to TCP transport: {}:{}", host, port);
                tcp_stage.record(connect_stage::OK, true);
                Some(Ok(stream))
            }
            Ok(Err(AttemptError::Rejected(e))) => {
                tcp_stage.record(connect_stage::OK, true);
                drop(tcp_stage);
                connect_stage::record_error(&tls_stage(), &e);
                Some(Err(e))
            }
            Ok(Err(AttemptError::Unreachable(e))) => {
                connect_stage::record_io_error(&tcp_stage, &e);
                last_error = Some(e);
                None
            }
            Err(_elapsed) => {
                let e = std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "Connection to {} timed out after {}ms",
                        socket_address, connect_timeout_ms
                    ),
                );
                tcp_stage.record(connect_stage::TIMED_OUT, true);
                connect_stage::record_io_error(&tcp_stage, &e);
                last_error = Some(e);
                None
            }
        };
        if outcome.is_some() {
            break;
        }
    }

    // No address was reached, so we need to return the last error.
    if let Some(outcome) = outcome {
        if let Some(diagnosis) = diagnosis.filter(|d| d.tries_the_other_addresses()) {
            spawn_extra_connects(
                remaining,
                keep_alive_in_ms,
                keep_alive_interval_in_ms,
                connect_timeout_ms,
                diagnosis,
            );
        }
        outcome
    } else {
        Err(crate::error::Error::from(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                format!("Failed to connect to {host}:{port}"),
            )
        })))
    }
}

/// Creates a TCP stream using parallel connection mode (MultiSubnetFailover).
/// Attempts to connect to all resolved IP addresses simultaneously.
/// The first successful connection wins.
async fn create_base_stream_parallel(
    host: &str,
    port: u16,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    connect_timeout_ms: u64,
) -> TdsResult<(Box<dyn Stream>, Resolution)> {
    info!(
        "Connecting to TCP transport (parallel/MultiSubnetFailover): {}:{}",
        host, port
    );

    let (result, resolution) =
        race_to_connect(host, port, connect_timeout_ms, false, move |address| {
            connect_with_keepalive(address, keep_alive_in_ms, keep_alive_interval_in_ms)
        })
        .await?;

    info!(
        "Parallel connection succeeded to {} (tried {} addresses, {} failed)",
        result.connected_address, result.total_addresses, result.failed_attempts
    );

    Ok((Box::new(result.stream), resolution))
}

/// Races `connect` to every address `host` resolves to, within
/// `connect_timeout_ms` overall, recording one `tcp` stage over resolving and
/// the race. An address that rejects the connection ends the race. That
/// address was reached, so the `tcp` stage records it as the one connected
/// to, and a `tls` stage records the rejection: only a connect that
/// negotiates TLS too rejects one.
async fn race_to_connect<S, C, F, E>(
    host: &str,
    port: u16,
    connect_timeout_ms: u64,
    includes_tls: bool,
    connect: C,
) -> TdsResult<(ParallelConnectResult<S>, Resolution)>
where
    S: Send + 'static,
    C: Fn(SocketAddr) -> F,
    F: Future<Output = Result<S, E>> + Send + 'static,
    E: Into<AttemptError>,
{
    let tcp_stage = tracing::info_span!(
        target: connect_stage::TARGET,
        connect_stage::TCP,
        address = tracing::field::Empty,
        port = port,
        includes_tls = includes_tls,
        timed_out = tracing::field::Empty,
        source = tracing::field::Empty,
        os_error = tracing::field::Empty,
        io_kind = tracing::field::Empty,
        error = tracing::field::Empty,
        resolver_os_error = tracing::field::Empty,
        resolver_io_kind = tracing::field::Empty,
        resolver_error = tracing::field::Empty,
        ok = tracing::field::Empty
    );
    // Where the addresses came from is recorded once the host resolved, before
    // the race, so a race that fails keeps it.
    let fell_back = std::sync::atomic::AtomicBool::new(false);
    let mut rejected_by = None;
    let raced = parallel_connect_resolving_with(
        host,
        port,
        connect_timeout_ms,
        |e| {
            fell_back.store(true, std::sync::atomic::Ordering::Relaxed);
            connect_stage::record_resolver_fallback(&tcp_stage, e);
        },
        || {
            if !fell_back.load(std::sync::atomic::Ordering::Relaxed) {
                tcp_stage.record(connect_stage::SOURCE, connect_stage::SOURCE_RESOLVER);
            }
        },
        |address| rejected_by = Some(address),
        connect,
    )
    .await;
    let reached = match &raced {
        Ok((result, _)) => Some(result.connected_address),
        Err(_) => rejected_by,
    };
    match reached {
        Some(address) => {
            tcp_stage.record(
                connect_stage::ADDRESS,
                tracing::field::display(connect_stage::ScopedIp(&address)),
            );
            tcp_stage.record(connect_stage::OK, true);
        }
        None => {
            if let Err(e) = &raced {
                if matches!(e, crate::error::Error::TimeoutError(_)) {
                    tcp_stage.record(connect_stage::TIMED_OUT, true);
                }
                connect_stage::record_error(&tcp_stage, e);
            }
        }
    }
    drop(tcp_stage);
    if let (Err(e), Some(_)) = (&raced, rejected_by) {
        connect_stage::record_error(&tls_stage(), e);
    }
    raced
}

/// Creates a NetworkTransport configured for the specified TDS version.
/// This function applies TDS version-specific logic uniformly across all transport types.
async fn create_transport_for_version(
    stream: Box<dyn Stream>,
    tds_version: TdsVersion,
    transport_context: &TransportContext,
    encryption_options: EncryptionOptions,
    encryption_mode: EncryptionSetting,
) -> TdsResult<NetworkTransport> {
    let ssl_handler = SslHandler {
        server_host_name: transport_context.get_server_name().to_string(),
        encryption_options,
    };

    match tds_version {
        TdsVersion::V7_4 => {
            // TDS 7.4 starts with unencrypted streams that could get encrypted as part of prelogin
            // negotiation. TLS must be wrapped in TDS packets for this version.
            info!("Creating NetworkTransport for TDS 7.4 with TLS wrapping");

            Ok(NetworkTransport::new(
                stream,
                ssl_handler,
                PRE_NEGOTIATED_PACKET_SIZE,
                encryption_mode,
                true, // Use TDS 7.4 TLS wrapping
            ))
        }
        TdsVersion::V8_0 => {
            // Enable TLS immediately for TDS 8.0 (before any TDS packets are exchanged)
            info!("Creating NetworkTransport for TDS 8.0 with immediate TLS");

            let tls_stage = tls_stage();
            let encrypted_stream = ssl_handler
                .enable_ssl_async(stream, NegotiatedEncryptionSetting::Strict)
                .await
                .inspect_err(|e| connect_stage::record_error(&tls_stage, e))?;
            tls_stage.record(connect_stage::OK, true);
            drop(tls_stage);

            Ok(NetworkTransport::new(
                encrypted_stream,
                ssl_handler,
                PRE_NEGOTIATED_PACKET_SIZE,
                encryption_mode,
                false, // TDS 8.0 uses standard TLS (no TDS wrapping)
            ))
        }
        TdsVersion::Unknown(version_value) => Err(crate::error::Error::ProtocolError(format!(
            "Unsupported TDS version: 0x{version_value:08X}. Only TDS 7.4 and TDS 8.0 are supported."
        ))),
    }
}

/// Creates a network transport for the specified parameters, along with what a
/// TCP host resolved to, which the login's DNS caching verdict applies to.
///
/// # Arguments
///
/// * `ipaddress_preference` - Preference for IPv4 or IPv6 addresses
/// * `tds_version` - The TDS protocol version to use
/// * `transport_context` - The transport context specifying connection type
/// * `encryption_options` - Encryption settings for the connection
/// * `keep_alive_in_ms` - TCP keep-alive idle time in milliseconds
/// * `keep_alive_interval_in_ms` - TCP keep-alive interval in milliseconds
/// * `multi_subnet_failover` - If true, enables parallel connection mode for TCP
/// * `connect_timeout_ms` - Connection timeout in milliseconds
/// * `diagnosis` - What a diagnostic connection does besides (`None` for a normal one)
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_transport(
    ipaddress_preference: IPAddressPreference,
    tds_version: TdsVersion,
    transport_context: &TransportContext,
    encryption_options: EncryptionOptions,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    multi_subnet_failover: bool,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<(NetworkTransport, Option<Resolution>)> {
    let encryption_mode = encryption_options.mode;

    #[cfg(all(target_os = "macos", feature = "tls-network-framework"))]
    {
        if let (TdsVersion::V8_0, TransportContext::Tcp { host, port, .. }) =
            (&tds_version, transport_context)
        {
            return create_network_framework_transport(
                ipaddress_preference,
                transport_context,
                host,
                *port,
                encryption_options,
                keep_alive_in_ms,
                keep_alive_interval_in_ms,
                multi_subnet_failover,
                connect_timeout_ms,
                diagnosis,
            )
            .await;
        }
    }

    // Step 1: Create the base stream (transport-specific)
    let (stream, resolution) = create_base_stream(
        ipaddress_preference,
        transport_context,
        keep_alive_in_ms,
        keep_alive_interval_in_ms,
        multi_subnet_failover,
        connect_timeout_ms,
        diagnosis,
    )
    .await?;

    // Step 2: Apply TDS version-specific wrapping (uniform for all transports)
    let transport = create_transport_for_version(
        stream,
        tds_version,
        transport_context,
        encryption_options,
        encryption_mode,
    )
    .await?;
    Ok((transport, resolution))
}

/// Makes a Strict connection over TCP in Network.framework, which connects to
/// each address and negotiates TLS on it in one step, walking the addresses as
/// the socket transport does. See `tls::network_framework_engine` for why.
#[cfg(all(target_os = "macos", feature = "tls-network-framework"))]
#[allow(clippy::too_many_arguments)]
async fn create_network_framework_transport(
    ipaddress_preference: IPAddressPreference,
    transport_context: &TransportContext,
    host: &str,
    port: u16,
    encryption_options: EncryptionOptions,
    keep_alive_in_ms: u32,
    keep_alive_interval_in_ms: u32,
    multi_subnet_failover: bool,
    connect_timeout_ms: u64,
    diagnosis: Option<&Diagnosis>,
) -> TdsResult<(NetworkTransport, Option<Resolution>)> {
    use crate::connection::transport::tls::network_framework_engine::Connector;

    let encryption_mode = encryption_options.mode;
    let ssl_handler = SslHandler {
        server_host_name: transport_context.get_server_name().to_string(),
        encryption_options,
    };
    // The socket path checks the TLS options once connected, in its `tls` stage,
    // so a sequential diagnostic resolves, and can stop, before they are checked.
    let connector = || {
        ssl_handler
            .tls_validation(NegotiatedEncryptionSetting::Strict)
            .map(|(validation, host_name)| {
                Connector::new(
                    &ssl_handler.connect_params(&validation, host_name),
                    keep_alive_in_ms,
                    keep_alive_interval_in_ms,
                )
            })
            .inspect_err(|e| connect_stage::record_error(&tls_stage(), e))
    };

    let (stream, resolution) = if multi_subnet_failover {
        info!(
            "Connecting to TCP transport with TLS (parallel/MultiSubnetFailover): {}:{}",
            host, port
        );
        let connector = connector()?;
        let (result, resolution) =
            race_to_connect(host, port, connect_timeout_ms, true, |address| {
                connector.connect(address)
            })
            .await?;
        info!(
            "Parallel connection succeeded to {} (tried {} addresses, {} failed)",
            result.connected_address, result.total_addresses, result.failed_attempts
        );
        (result.stream, resolution)
    } else {
        info!(
            "Connecting to TCP transport with TLS (sequential): {}:{}",
            host, port
        );
        let (resolution, addresses) =
            resolve_sequential(ipaddress_preference, host, port, diagnosis).await?;
        let connector = connector()?;
        let stream = connect_in_order_with(
            addresses,
            host,
            port,
            keep_alive_in_ms,
            keep_alive_interval_in_ms,
            connect_timeout_ms,
            diagnosis,
            true,
            |address| connector.start(address),
        )
        .await?;
        (stream, resolution)
    };
    // The handshake was part of the connect, so its `tcp` stage covers it.
    tls_stage().record(connect_stage::OK, true);

    info!("Creating NetworkTransport for TDS 8.0 with immediate TLS");
    Ok((
        NetworkTransport::new(
            stream,
            ssl_handler,
            PRE_NEGOTIATED_PACKET_SIZE,
            encryption_mode,
            false,
        ),
        Some(resolution),
    ))
}

/// SSL/TLS lifecycle callbacks for a transport.
#[async_trait]
pub trait TransportSslHandler {
    /// Enables SSL on the transport.
    async fn enable_ssl(&mut self) -> TdsResult<()>;
    /// Disables SSL on the transport.
    async fn disable_ssl(&mut self) -> TdsResult<()>;
}

/// Async read/write stream with TLS handshake hooks.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Sync {
    /// Called when a TLS handshake is about to begin.
    fn tls_handshake_starting(&mut self);
    /// Called after TLS handshake completes.
    fn tls_handshake_completed(&mut self);
    /// Stops protocol work before a hard drop, without flushing or TLS shutdown.
    /// Socket-backed streams need no extra work beyond being dropped.
    fn abort(&mut self) {}
    /// Check whether the underlying connection is dead via a non-blocking socket poll.
    /// Returns `true` if the connection is known to be dead, `false` if alive or unknown.
    fn is_connection_dead(&self) -> bool {
        false
    }

    /// Returns this connection's TLS channel binding token (`tls-unique`,
    /// RFC 5929 §3) if one is available.
    ///
    /// Used by integrated authentication (SSPI/GSSAPI) to participate in SQL
    /// Server Extended Protection for Authentication. The returned bytes are
    /// the full `SEC_CHANNEL_BINDINGS` structure produced by the TLS engine,
    /// ready to be passed verbatim to the platform auth provider.
    ///
    /// Returns `None` for plaintext streams and for TLS engines that do not
    /// expose the token (today, every engine except the Windows
    /// Schannel-direct one).
    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        None
    }

    /// Whether SQL Server reads each write to this stream on its own: a TLS
    /// record, or a message on one of its named pipes, which are message-type.
    /// Each must hold whole `[MC-SMP]` frames of at most one packet plus its SMP
    /// header in total, so the SMP driver never merges frames into one write on
    /// such a stream; see `docs/protocols/spec-ambiguities.md` (MC-SMP 2.1).
    ///
    /// No default: a stream that holds another reports that stream's answer,
    /// and a default `false` let the `TlsOverTdsStream` left around a named
    /// pipe by login-only TLS pass for a byte stream.
    fn delimits_writes(&self) -> bool;
}

impl Stream for TcpStream {
    fn tls_handshake_starting(&mut self) {
        // No-op for plain TCP streams
    }

    fn tls_handshake_completed(&mut self) {
        // No-op for plain TCP streams
    }

    fn is_connection_dead(&self) -> bool {
        // Non-blocking socket poll to detect a dead connection.
        // try_read will consume a byte if data is available, but this is safe because
        // is_connection_dead() is only called on idle connections (before sending a new
        // command, when no TDS response data is expected on the socket).
        // WouldBlock means the socket is alive (no data available, connection still open).
        // Ok(0) means EOF (server closed connection). Any other error means broken.
        // Ok(n > 0) means unexpected data — treat connection as alive; the data loss is
        // not an issue because the connection state is already invalid if unsolicited data
        // arrives.
        match self.try_read(&mut [0u8; 1]) {
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => false,
            Ok(0) => true,
            Err(_) => true,
            Ok(_) => false,
        }
    }

    fn delimits_writes(&self) -> bool {
        false
    }
}

impl Stream for Box<dyn Stream> {
    fn abort(&mut self) {
        (**self).abort();
    }

    fn tls_handshake_starting(&mut self) {
        (**self).tls_handshake_starting();
    }

    fn tls_handshake_completed(&mut self) {
        (**self).tls_handshake_completed();
    }

    fn is_connection_dead(&self) -> bool {
        (**self).is_connection_dead()
    }

    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        (**self).channel_binding_token()
    }

    fn delimits_writes(&self) -> bool {
        (**self).delimits_writes()
    }
}

/// Cloneable access to one network stream with a lock held only for each poll.
///
/// A parser future mutably borrows `NetworkTransport`. The clone lets ATTENTION
/// be written while that future remains alive, without concurrently polling the
/// underlying stream or abandoning parser state.
#[derive(Clone)]
struct SharedStream {
    inner: Arc<Mutex<Box<dyn Stream>>>,
}

impl SharedStream {
    /// Wraps a transport stream so a pending parser and ATTENTION sender can share it.
    fn new(stream: Box<dyn Stream>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(stream)),
        }
    }

    /// Borrows the underlying stream for one synchronous operation or poll.
    fn lock(&self) -> MutexGuard<'_, Box<dyn Stream>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Recovers exclusive stream ownership for TLS replacement.
    ///
    /// Extraction fails while another clone exists because that means an I/O
    /// operation may still refer to the old stream.
    fn into_inner(self) -> TdsResult<Box<dyn Stream>> {
        Arc::try_unwrap(self.inner)
            .map_err(|_| {
                crate::error::Error::ImplementationError(
                    "Cannot replace a network stream while an I/O operation still holds it"
                        .to_string(),
                )
            })?
            .into_inner()
            .map_err(|error| {
                crate::error::Error::ImplementationError(format!(
                    "Cannot replace a poisoned network stream: {error}"
                ))
            })
    }
}

impl AsyncRead for SharedStream {
    /// Delegates one read poll, releasing the lock on `Pending` so ATTENTION can write.
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_read(cx, buf)
    }
}

impl AsyncWrite for SharedStream {
    /// Serializes one write poll with reads on the same physical stream.
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut **self.lock()).poll_write(cx, buf)
    }

    /// Forwards flushing so the shared wrapper remains transparent to packet writes.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_flush(cx)
    }

    /// Forwards shutdown so closing the wrapper closes the physical stream.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut **self.lock()).poll_shutdown(cx)
    }
}

impl Stream for SharedStream {
    fn abort(&mut self) {
        self.lock().abort();
    }

    /// Preserves the wrapped stream's TLS handshake transition.
    fn tls_handshake_starting(&mut self) {
        self.lock().tls_handshake_starting();
    }

    /// Preserves the wrapped stream's post-handshake transition.
    fn tls_handshake_completed(&mut self) {
        self.lock().tls_handshake_completed();
    }

    /// Delegates liveness probing to the physical stream.
    fn is_connection_dead(&self) -> bool {
        self.lock().is_connection_dead()
    }

    /// Exposes the physical stream's TLS channel binding for authentication.
    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        self.lock().channel_binding_token()
    }

    fn delimits_writes(&self) -> bool {
        self.lock().delimits_writes()
    }
}

/// Out-of-band handle for transmitting TDS `ATTENTION` while a parser future
/// holds `&mut NetworkTransport`.
#[derive(Clone)]
enum AttentionSender {
    Direct(SharedStream),
    Smp(Arc<SmpSession>),
}

/// Heap-boxed SMP per-session transport state so `TransportIo` stays the same
/// size as `SharedStream` and adds zero size overhead to non-MARS connections.
struct SmpTransportIo {
    session: Arc<SmpSession>,
    /// Unread tail of an SMP `DATA` payload that did not fit in the
    /// remaining space of `tds_read_buffer.working_buffer`.
    pending: bytes::Bytes,
    pending_offset: usize,
    /// Optional hook fired synchronously whenever a TDS packet carrying
    /// `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` is committed to `SmpDriver`,
    /// until `set_on_reset_enqueued` clears it.
    on_reset_enqueued: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Packets of the current response framed so far without `EOM`.
    unended_packets: u32,
}

/// Packets a response runs to before it counts as streamed and the connection
/// reads it on demand ([`SmpSession::set_streaming`]). A shorter one the driver
/// task reads eagerly, decrypting and dispatching it in parallel with its reader
/// at the cost of at most this many wakes; a longer one would wake the task, on
/// SQL Server's CPU over loopback, for nearly every packet.
const STREAMED_RESPONSE_PACKETS: u32 = 16;

impl SmpTransportIo {
    /// Counts the current response's packets as they are framed
    /// (`MS-TDS 2.2.3.1.2`); see [`STREAMED_RESPONSE_PACKETS`].
    fn note_packet_framed(&mut self, end_of_message: bool) {
        if end_of_message {
            self.unended_packets = 0;
            self.session.set_streaming(false);
        } else {
            self.unended_packets = self.unended_packets.saturating_add(1);
            if self.unended_packets == STREAMED_RESPONSE_PACKETS {
                self.session.set_streaming(true);
            }
        }
    }
    /// Copies received payload bytes into `dst`, which is not empty, keeping
    /// the part of a `DATA` payload that does not fit for the next read;
    /// `Ready(Ok(0))` once the peer's `FIN` ended the session. Without `wait`
    /// (a synchronous probe) nothing is registered for `Pending`. `budget` is
    /// shared across session reads within one outer poll.
    fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        dst: &mut [u8],
        wait: bool,
        budget: &mut usize,
    ) -> Poll<TdsResult<usize>> {
        if self.pending_offset == self.pending.len() {
            match self.session.poll_recv_data_with_budget(cx, wait, budget) {
                Poll::Ready(Ok(Some(payload))) => {
                    self.pending = payload;
                    self.pending_offset = 0;
                }
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(0)),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        let take = (self.pending.len() - self.pending_offset).min(dst.len());
        dst[..take].copy_from_slice(&self.pending[self.pending_offset..self.pending_offset + take]);
        self.pending_offset += take;
        if self.pending_offset == self.pending.len() {
            self.pending = bytes::Bytes::new();
            self.pending_offset = 0;
        }
        Poll::Ready(Ok(take))
    }
}

/// Ends a session reader's wait when the read that waited is dropped, so a
/// cancelled read, or a lookahead past its deadline, leaves no read demand
/// behind (see `SmpSession::poll_recv_data`). Armed by the first `Pending`.
#[derive(Default)]
struct SmpReadWait(Option<Arc<SmpSession>>);

impl SmpReadWait {
    fn arm(&mut self, session: &Arc<SmpSession>) {
        if self.0.is_none() {
            self.0 = Some(Arc::clone(session));
        }
    }
}

impl Drop for SmpReadWait {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.end_read_wait();
        }
    }
}

/// The working buffer after its first `filled` bytes. It holds two packets, so
/// a packet read after the bytes before it were consumed always finds room
/// (see `NetworkTransport::complete_tds_packet_if_available`); a read into no
/// room would otherwise look like end of stream, or spin.
fn read_room(working_buffer: &mut [u8], filled: usize) -> TdsResult<&mut [u8]> {
    match working_buffer.get_mut(filled..) {
        Some(room) if !room.is_empty() => Ok(room),
        _ => Err(crate::error::Error::ImplementationError(format!(
            "No room left in the TDS read buffer after {filled} bytes"
        ))),
    }
}

/// Backing I/O for [`NetworkTransport`]: either a direct physical stream or a
/// multiplexed `[MC-SMP]` session.
enum TransportIo {
    Direct(SharedStream),
    Smp(Box<SmpTransportIo>),
}

/// Immutable per-connection transport metadata needed to build a fresh
/// [`NetworkTransport`] around a new or cached [`SmpSession`].
#[derive(Debug, Clone)]
pub(crate) struct SmpTransportTemplate {
    pub(crate) encryption: Option<NegotiatedEncryptionSetting>,
    pub(crate) packet_size: u32,
    pub(crate) encryption_setting: EncryptionSetting,
    pub(crate) use_tds74_tls_wrapping: bool,
    pub(crate) column_encryption_supported: bool,
    pub(crate) data_classification_version: Option<DataClassificationVersion>,
}

/// Writes the header-only TDS ATTENTION message through a cloned stream or SMP session handle.
///
/// Keeping this independent of `NetworkTransport` allows it to run while the
/// interrupted parser future still borrows the transport. It deliberately
/// bypasses request reset bookkeeping: ATTENTION terminates a request already
/// on the wire and must not consume a reset intended for the next request.
async fn send_attention_packet(sender: AttentionSender, deadline: Instant) -> TdsResult<()> {
    let mut packet = Vec::with_capacity(PacketWriter::PACKET_HEADER_SIZE);
    PacketWriter::build_header(
        &mut packet,
        PacketWriter::PACKET_HEADER_SIZE,
        PacketType::Attention,
        1,
        true,
        false,
        ResetConnectionMode::None,
    )?;
    match sender {
        AttentionSender::Direct(mut stream) => {
            stream.write_all(&packet).await?;
            Ok(())
        }
        AttentionSender::Smp(session) => {
            // Defensive: the one caller, `send_attention_and_complete_read`, ends
            // this send with `timeout_at` on the same deadline, and an ATTENTION
            // that times out retires the connection, which aborts a frame wedged
            // mid-write as the stall watchdog would.
            session
                .send_data_with_hook(&packet, Some(deadline), None, true, true, || {
                    session.set_attention_outstanding(true);
                })
                .await
                .map(|_| ())
        }
    }
}

/// Sends ATTENTION and drives the same parser future to its next typed boundary.
///
/// Both steps share one deadline so neither a blocked write nor an incomplete
/// token can make cancellation hang indefinitely.
async fn send_attention_and_complete_read<F, T>(
    sender: AttentionSender,
    deadline: Instant,
    read: Pin<&mut F>,
) -> TdsResult<T>
where
    F: Future<Output = TdsResult<T>>,
{
    timeout_at(deadline, send_attention_packet(sender, deadline))
        .await
        .map_err(|_| {
            TimeoutError(TimeoutErrorType::String(
                "Timed out sending the attention packet".to_string(),
            ))
        })??;

    timeout_at(deadline, read).await.map_err(|_| {
        TimeoutError(TimeoutErrorType::String(
            "Timed out finishing the in-flight token after attention".to_string(),
        ))
    })?
}

/// Runs a parser read and, when interrupted, preserves it through resynchronization.
///
/// The normal path stays allocation-free. Cancellation and timeout use a boxed
/// cold path to send ATTENTION, finish the in-flight token, and return both the
/// original error and the boundary result needed by the drain.
async fn read_to_attention_boundary<F, T>(
    mut read: Pin<&mut F>,
    remaining_request_timeout: Option<Duration>,
    cancel_handle: Option<&CancelHandle>,
    attention_stream: Option<AttentionSender>,
    already_dead: bool,
) -> InterruptibleRead<T>
where
    F: Future<Output = TdsResult<T>>,
{
    let interruption = match await_read_or_interrupt(
        read.as_mut(),
        remaining_request_timeout,
        cancel_handle,
    )
    .await
    {
        Ok(result) => return InterruptibleRead::Completed(result),
        Err(interruption) => interruption,
    };
    let error = Box::new(interruption.into_error());
    let boundary = if already_dead {
        None
    } else {
        attention_stream.map(|stream| {
            let timeout = Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
            let deadline = cancel_handle.map_or_else(
                || Instant::now() + timeout,
                |handle| handle.settlement_deadline(timeout),
            );
            (deadline, stream)
        })
    };
    let boundary = match boundary {
        Some((deadline, stream)) => Some((
            deadline,
            // Keep cold-path settlement state out of every row-read future.
            Box::pin(send_attention_and_complete_read(stream, deadline, read)).await,
        )),
        None => None,
    };
    InterruptibleRead::Interrupted { error, boundary }
}

/// Peeks the next token type and parses it only when it is DATACLASSIFICATION.
async fn receive_data_classification_internal(
    transport: &mut NetworkTransport,
    version: DataClassificationVersion,
) -> TdsResult<Option<DataClassificationMetadata>> {
    loop {
        match transport.tds_read_buffer.get_buffered_slice().first() {
            Some(&kind) if kind == TokenType::DataClassification as u8 => break,
            Some(_) => return Ok(None),
            None => transport.refill_for(1).await?,
        }
    }
    log_received_token(
        &TokenType::DataClassification,
        TokenType::DataClassification as u8,
    );
    transport.tds_read_buffer.consume_bytes(1)?;
    DataClassificationTokenParser
        .parse_with_version(transport, version)
        .await
        .map(Some)
}

/// Mutable row-decoding state used while discarding a cancelled response.
///
/// Metadata can change between queued result sets, and row tokens are not
/// self-describing, so the drain must track the active shape until DONE_ATTN.
struct AttentionDrainContext {
    /// Metadata required to skip ROW and NBCROW payloads.
    metadata: Option<Arc<ColMetadataToken>>,
    /// Whether newly encountered metadata may contain encrypted-column fields.
    column_encryption_supported: bool,
}

/// Request facts of an `[MC-SMP]` session besides `smp_mid_message` and
/// `smp_response_owed`.
#[derive(Debug, Default, Clone, Copy)]
struct SmpRequestFacts {
    /// A DONE or DONEPROC that ends the response (`DoneToken::ends_response`) was
    /// read since the last message started: the server has finished the
    /// response, whatever packets still frame it.
    response_done: bool,
    /// The last message was withdrawn with `EOM | IGNORE` and its answer (see
    /// [`answers_withdrawal`]) has not been read.
    withdrawal_owed: bool,
    /// The next non-ignored EOM packet committed to `SmpDriver` is an
    /// `INSERT BULK` preamble, so committing it promotes `awaiting_bulk_load`
    /// atomically (before any response token is read).
    pending_bulk_load_preamble: bool,
    /// An `INSERT BULK` preamble's EOM packet committed to the wire and neither
    /// a `BulkLoad` packet nor a confirmed rejection / `ATTENTION` has ended
    /// the obligation: the server may be waiting for bulk data (MS-TDS 2.2.6.1).
    awaiting_bulk_load: bool,
    /// Packet type of the message `smp_mid_message` says is partly sent.
    partial_type: u8,
    /// PacketID for that message's next packet (MS-TDS 2.2.3.1.5).
    partial_next_id: u8,
    /// Packets of that message sent so far.
    sent_packets: u32,
    /// The message's last packet waited for the peer's send credit, so its next
    /// one is written inline too ([`SMP_INLINE_PACKETS`]).
    window_bound: bool,
}

/// The packets at the start of a message that are written on the sender's thread
/// when the multiplexer's writer is idle, as without MARS; its EOM packet is too
/// ([`SmpSession::send_data_with_hook`]). They fit the session's initial send
/// credit (`MC-SMP 3.1.3.1`), so handing them to the driver task only adds thread
/// handoffs: on Windows, a completion-port post per packet and a second wake of
/// the sender, which cost a 16 KiB statement 3.4% (lab P13). Later packets of a
/// long message go to the task, so its sender prepares the next one meanwhile:
/// all written inline, a streamed 1 MiB `nvarchar` insert lost its 4-7% gain over
/// MARS off. Even the first four cost a sender whose own thread is busy encoding
/// about 1% (P13: that insert +1.4%, a 2,000-row parameter array +0.8%). A packet
/// that suspended for the peer's credit is written inline anyway, and so is the
/// one after it: SQL Server grants credit two packets per `ACK`
/// (spec-ambiguities.md, MC-SMP 3.1.3.1), and a sender that waits for it has
/// nothing to overlap with the task's write.
const SMP_INLINE_PACKETS: u32 = crate::connection::transport::smp::INITIAL_SMP_WINDOW;

/// How an `[MC-SMP]` session that a request used is settled before it is cached
/// again, decided from transport facts alone, so it also works once the parser
/// state that read the response is gone. Closing a session with `FIN` while its
/// request may still run on the server puts the server session in the kill state
/// (spec-ambiguities.md, MC-SMP 3.1.4.4), so no kind but `Close` ends one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmpSettlement {
    /// Nothing outstanding: the session can be cached as it is.
    Clean,
    /// The response was fully received but not all of it read: discarded locally.
    Discard,
    /// Not reusable, but no request of it can still be running: closing is safe.
    Close,
    /// The server closed the session (`MC-SMP 3.1.5.1.3`) after its response
    /// was read whole: nothing is outstanding or skipped, and the session is
    /// closed rather than cached.
    Ended,
    /// The response's final DONE was read; only packets framing it remain.
    Tail,
    /// A message is partly sent, or was withdrawn and its DONE_ERROR is owed.
    Withdrawal,
    /// A request may still be running: cancelled with ATTENTION.
    Attention,
    /// A request may still be running and the session cannot be settled: an
    /// ATTENTION is already outstanding, or the transport already failed.
    Unsettleable,
}

impl SmpSettlement {
    /// Response data, which may change the environment or session state, is
    /// skipped unread.
    pub(crate) fn skips_response(self) -> bool {
        matches!(self, Self::Discard | Self::Close | Self::Attention)
    }
}

/// The message that ends an unparsed drain (see `NetworkTransport::drain_unparsed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnparsedEnd {
    /// The end of a response whose final DONE was already read.
    FramingTail,
    /// The answer to a withdrawn message (see [`answers_withdrawal`]).
    Withdrawal,
    /// The acknowledgement of an ATTENTION.
    AttentionAck,
}

/// A DONE-family token's length (MS-TDS 2.2.7.6).
const DONE_TOKEN_LEN: usize = 13;

/// Whether `message`, a whole response, answers a message withdrawn with
/// `EOM | IGNORE`: a DONE with DONE_ERROR and without MORE, ATTN or SRVERROR,
/// which shows the server discarded the message and any reset it carried
/// (MS-TDS 2.2.1.7), preceded by nothing but INFO tokens (2.2.7.13). The spec
/// promises the DONE alone; SQL Server first reports a withdrawn bulk load's
/// statement as terminated (spec-ambiguities.md, MS-TDS 2.2.1.7).
fn answers_withdrawal(message: &[u8]) -> bool {
    let mut rest = message;
    while rest.first() == Some(&(TokenType::Info as u8)) {
        let Some(&[low, high]) = rest.get(1..3) else {
            return false;
        };
        let Some(next) = rest.get(3 + usize::from(u16::from_le_bytes([low, high]))..) else {
            return false;
        };
        rest = next;
    }
    rest.len() == DONE_TOKEN_LEN && rest[0] == TokenType::Done as u8 && {
        let status = DoneStatus::from(u16::from_le_bytes([rest[1], rest[2]]));
        status.contains(DoneStatus::ERROR)
            && !status.intersects(DoneStatus::MORE | DoneStatus::ATTN | DoneStatus::SERVER_ERROR)
    }
}

pub(crate) struct NetworkTransport {
    encryption: Option<NegotiatedEncryptionSetting>,
    packet_size: u32,
    stream: Option<TransportIo>,
    ssl_handler: Option<Box<SslHandler>>,
    encryption_setting: EncryptionSetting,
    tds_read_buffer: TdsReadBuffer,
    use_tds74_tls_wrapping: bool,
    /// Handle to extract the underlying stream when disabling TLS.
    /// This is set during enable_ssl and used during disable_ssl for "Login Only" mode.
    extractable_stream_handle: Option<extractable_stream::ExtractableStreamHandle>,
    /// Pending connection-reset request to apply to the next SQL Batch, RPC, or
    /// Transaction Manager request. Consumed by the packet writer.
    pending_reset: ResetConnectionMode,
    /// Set once the packet writer has put a header carrying `pending_reset` on
    /// the wire. `TdsClient` takes it to learn that the server now owes a
    /// `ResetConnection` ENVCHANGE, which is what makes the acknowledgement
    /// verifiable.
    reset_dispatched: bool,
    /// Set when the packet of the last `[MC-SMP]` send was committed to the
    /// multiplexer, which writes it whole even if that send is then dropped.
    smp_send_committed: bool,
    /// The last committed `[MC-SMP]` packet did not end its message, so the
    /// server holds part of one (MS-TDS 2.2.1.7).
    smp_mid_message: bool,
    /// A message ended on this `[MC-SMP]` session (EOM, withdrawn with IGNORE or
    /// not) and its response's final packet has not been read: the server still
    /// owes it, whatever the client's statement state says.
    smp_response_owed: bool,
    /// The rest of what the server may still hold or owe on an `[MC-SMP]`
    /// session, which decides how the session is settled (see
    /// [`SmpSettlement`]).
    smp_request: SmpRequestFacts,
    /// Cached liveness status. Set to `true` once the connection is explicitly
    /// closed or an I/O operation observes it broken. Surfaced by
    /// `connection_known_dead()` as a cheap, socket-free liveness check.
    known_dead: bool,
    /// Reusable NBCROW null-bitmap allocation. Refilled in place for every
    /// NBCROW row of a result set instead of reallocating per row; see
    /// `read_nbc_bitmap`.
    nbc_bitmap_scratch: Option<Arc<[u8]>>,
    column_encryption_supported: bool,
    /// Data Classification version from login, used to parse `0xA3` tokens.
    data_classification_version: Option<DataClassificationVersion>,
    /// Tokens drained by the transport but still needed by client state handling.
    attention_settlement: Option<Box<AttentionSettlement>>,
}

impl std::fmt::Debug for NetworkTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkTransport")
            .field("encryption", &self.encryption)
            .field("packet_size", &self.packet_size)
            .field("stream", &"<stream>")
            .field("ssl_handler", &self.ssl_handler)
            .field("encryption_setting", &self.encryption_setting)
            .finish()
    }
}

impl Drop for NetworkTransport {
    /// A dropped `[MC-SMP]` session is closed with a `FIN`, which ends a request
    /// still running there with the server session in the kill state; the
    /// connection is retired instead (see `retire_if_request_may_be_active`).
    fn drop(&mut self) {
        self.retire_if_request_may_be_active("was closed without being settled");
    }
}

impl NetworkReaderWriter for NetworkTransport {
    fn notify_encryption_setting_change(&mut self, setting: NegotiatedEncryptionSetting) {
        self.notify_encryption_negotiation(setting);
    }

    fn notify_session_setting_change(&mut self, setting: &SessionSettings) {
        self.packet_size = setting.packet_size;
        self.data_classification_version = setting.data_classification_version();
        // Note: The read buffer's max_packet_size is updated in reset_reader(),
        // which is called before each command execution. This ensures the buffer
        // is properly sized when we start reading the server's response.
    }

    fn as_writer(&mut self) -> &mut dyn NetworkWriter {
        self
    }
}

#[async_trait]
impl NetworkReader for NetworkTransport {
    fn packet_size(&self) -> u32 {
        self.packet_size
    }
}

#[async_trait]
impl NetworkWriter for NetworkTransport {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
        if self.known_dead {
            return Err(crate::error::Error::ConnectionClosed(
                "Cannot send: connection or session is closed or broken".to_string(),
            ));
        }
        if matches!(self.stream, Some(TransportIo::Smp(_))) {
            // A FIN the server sent while another session's response streamed may
            // still be unread. A request then reaches a session the server closed,
            // which ignores it (MC-SMP 3.1.5.1.1, FIN SENT), and its response read
            // finds the FIN: the outcome a FIN in flight has with eager reads.
            self.frame_previous_response(data).await?;
        }
        let io = self.stream.as_mut().ok_or_else(|| {
            crate::error::Error::ConnectionClosed(
                "Cannot send: connection has been closed".to_string(),
            )
        })?;
        match io {
            TransportIo::Direct(stream) => {
                if let Err(e) = stream.write_all(data).await {
                    // A write failure means the socket is broken; record it so the cached
                    // liveness check reports the connection as dead.
                    self.set_known_dead();
                    return Err(e.into());
                }
                Ok(())
            }
            TransportIo::Smp(smp) => {
                let SmpTransportIo {
                    session,
                    on_reset_enqueued,
                    ..
                } = smp.as_mut();
                let carries_reset = data.len() >= 2
                    && (data[1]
                        & (PacketStatusFlags::ResetConnection as u8
                            | PacketStatusFlags::ResetConnectionSkipTran as u8))
                        != 0;
                // The response cannot start before the EOM packet, so only it waits
                // for the wire; a failed earlier write kills the transport, which this
                // EOM send or the next read reports.
                let is_eom = data.len() >= 2 && data[1] & PacketStatusFlags::Eom as u8 != 0;
                let inline = is_eom
                    || self.smp_request.sent_packets < SMP_INLINE_PACKETS
                    || self.smp_request.window_bound;
                let is_ignored = data.len() >= 2 && data[1] & PacketStatusFlags::Ignore as u8 != 0;
                let packet_type = data.first().copied().unwrap_or_default();
                let packet_id = data.get(6).copied().unwrap_or_default();
                let hook = if carries_reset {
                    on_reset_enqueued.clone()
                } else {
                    None
                };
                let session: &SmpSession = session;
                let reset_dispatched = &mut self.reset_dispatched;
                let committed = &mut self.smp_send_committed;
                let mid_message = &mut self.smp_mid_message;
                let response_owed = &mut self.smp_response_owed;
                let request = &mut self.smp_request;
                let res = session
                    .send_data_with_hook(data, None, None, is_eom, inline, || {
                        *committed = true;
                        if !*mid_message {
                            request.response_done = false;
                        }
                        *mid_message = !is_eom;
                        if is_eom {
                            // A message withdrawn with EOM | IGNORE is answered too, with
                            // a DONE_ERROR (MS-TDS 2.2.1.7).
                            *response_owed = true;
                            request.withdrawal_owed = is_ignored;
                            request.sent_packets = 0;
                            if request.pending_bulk_load_preamble {
                                request.pending_bulk_load_preamble = false;
                                if !is_ignored {
                                    request.awaiting_bulk_load = true;
                                }
                            }
                        } else {
                            request.partial_type = packet_type;
                            request.partial_next_id = packet_id.wrapping_add(1);
                            request.sent_packets = request.sent_packets.saturating_add(1);
                        }
                        if packet_type == PacketType::BulkLoad as u8 {
                            request.awaiting_bulk_load = false;
                        } else if packet_type == PacketType::Attention as u8 {
                            session.set_attention_outstanding(true);
                        }
                        if carries_reset {
                            *reset_dispatched = true;
                            if let Some(cb) = &hook {
                                cb();
                            }
                        }
                    })
                    .await;
                match res {
                    Ok(waited_for_peer) => {
                        self.smp_request.window_bound = waited_for_peer && !is_eom;
                        Ok(())
                    }
                    Err(err) => {
                        if session.is_dead() {
                            self.set_known_dead();
                        }
                        Err(err)
                    }
                }
            }
        }
    }

    fn packet_size(&self) -> u32 {
        self.packet_size
    }

    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        self.encryption
            .unwrap_or(NegotiatedEncryptionSetting::NoEncryption)
    }

    fn set_reset_mode(&mut self, mode: ResetConnectionMode) {
        self.pending_reset = mode;
        // A newly armed reset supersedes any earlier one, so the record of a
        // previous dispatch must not be attributed to it.
        self.reset_dispatched = false;
    }

    fn take_reset_mode(&mut self) -> ResetConnectionMode {
        std::mem::replace(&mut self.pending_reset, ResetConnectionMode::None)
    }

    fn note_reset_dispatched(&mut self) {
        self.reset_dispatched = true;
    }

    fn take_reset_dispatched(&mut self) -> bool {
        std::mem::replace(&mut self.reset_dispatched, false)
    }

    fn atomic_packet_sends(&self) -> bool {
        matches!(self.stream, Some(TransportIo::Smp(_)))
    }

    fn begin_packet_send(&mut self) {
        self.smp_send_committed = false;
    }

    fn take_last_send_committed(&mut self) -> bool {
        std::mem::replace(&mut self.smp_send_committed, false)
    }

    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        // After a successful TLS handshake `self.stream` holds the encrypted
        // stream; the call forwards through `Box<dyn Stream>` to the TLS
        // engine, which returns its `tls-unique` token (Windows Schannel-direct
        // only today). Plaintext / unencrypted connections return `None`.
        match self.stream.as_ref()? {
            TransportIo::Direct(stream) => stream.channel_binding_token(),
            TransportIo::Smp(_) => None,
        }
    }
}

impl NetworkTransport {
    pub fn new(
        stream: Box<dyn Stream>,
        ssl_handler: SslHandler,
        packet_size: u32,
        encryption_setting: EncryptionSetting,
        use_tds74_tls_wrapping: bool,
    ) -> Self {
        Self {
            encryption: None,
            stream: Some(TransportIo::Direct(SharedStream::new(stream))),
            ssl_handler: Some(Box::new(ssl_handler)),
            packet_size,
            encryption_setting,
            tds_read_buffer: TdsReadBuffer::new(packet_size as usize),
            use_tds74_tls_wrapping,
            extractable_stream_handle: None,
            pending_reset: ResetConnectionMode::None,
            reset_dispatched: false,
            smp_send_committed: false,
            smp_mid_message: false,
            smp_response_owed: false,
            smp_request: SmpRequestFacts::default(),
            known_dead: false,
            nbc_bitmap_scratch: None,
            column_encryption_supported: false,
            data_classification_version: None,
            attention_settlement: None,
        }
    }

    /// Captures the negotiated transport metadata needed to create sibling
    /// [`NetworkTransport`] instances over `[MC-SMP]` sessions.
    pub(crate) fn smp_transport_template(&self) -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: self.encryption,
            packet_size: self.packet_size,
            encryption_setting: self.encryption_setting,
            use_tds74_tls_wrapping: self.use_tds74_tls_wrapping,
            column_encryption_supported: self.column_encryption_supported,
            data_classification_version: self.data_classification_version,
        }
    }

    /// Extracts the raw post-login [`Stream`] so [`SmpMultiplexer`](crate::connection::transport::smp::SmpMultiplexer)
    /// can take exclusive ownership of it when activating MARS.
    ///
    /// The multiplexer reads frames from the stream's next byte, so bytes the
    /// transport already read past the login response would be lost to it.
    pub(crate) fn take_raw_stream(&mut self) -> TdsResult<Box<dyn Stream>> {
        if self.tds_read_buffer.pending_bytes > 0
            || self.tds_read_buffer.get_remaining_byte_count() > 0
        {
            return Err(crate::error::Error::ProtocolError(
                "The server sent data after the login response; MARS cannot start".to_string(),
            ));
        }
        match self.stream.take() {
            Some(TransportIo::Direct(shared)) => shared.into_inner(),
            Some(TransportIo::Smp(_)) => Err(crate::error::Error::ImplementationError(
                "Cannot extract raw stream: transport is already in SMP mode".to_string(),
            )),
            None => Err(crate::error::Error::ConnectionClosed(
                "Cannot activate SMP: transport stream is closed".to_string(),
            )),
        }
    }

    /// Wraps a logical [`SmpSession`] into a [`NetworkTransport`] sharing the
    /// connection's negotiated settings.
    pub(crate) fn from_smp_session(session: SmpSession, template: &SmpTransportTemplate) -> Self {
        debug!(
            sid = session.sid(),
            "Created NetworkTransport over SMP session"
        );
        Self {
            encryption: template.encryption,
            stream: Some(TransportIo::Smp(Box::new(SmpTransportIo {
                session: Arc::new(session),
                pending: bytes::Bytes::new(),
                pending_offset: 0,
                on_reset_enqueued: None,
                unended_packets: 0,
            }))),
            ssl_handler: None,
            packet_size: template.packet_size,
            encryption_setting: template.encryption_setting,
            tds_read_buffer: TdsReadBuffer::new(template.packet_size as usize),
            use_tds74_tls_wrapping: template.use_tds74_tls_wrapping,
            extractable_stream_handle: None,
            pending_reset: ResetConnectionMode::None,
            reset_dispatched: false,
            smp_send_committed: false,
            smp_mid_message: false,
            smp_response_owed: false,
            smp_request: SmpRequestFacts::default(),
            known_dead: false,
            nbc_bitmap_scratch: None,
            column_encryption_supported: template.column_encryption_supported,
            data_classification_version: template.data_classification_version,
            attention_settlement: None,
        }
    }

    /// Builds a parked [`NetworkTransport`] carrying negotiated metadata without
    /// an active stream, used by the primary MARS [`TdsClient`] while idle so
    /// cached `[MC-SMP]` sessions remain in [`MarsSessionCache`].
    ///
    /// Nothing is read through a parked transport, so its read buffer starts
    /// empty; `reset_reader` sizes it on first use. A parked placeholder is built
    /// on every MARS session release.
    pub(crate) fn from_smp_template_parked(template: &SmpTransportTemplate) -> Self {
        Self {
            encryption: template.encryption,
            stream: None,
            ssl_handler: None,
            packet_size: template.packet_size,
            encryption_setting: template.encryption_setting,
            tds_read_buffer: TdsReadBuffer::new(0),
            use_tds74_tls_wrapping: template.use_tds74_tls_wrapping,
            extractable_stream_handle: None,
            pending_reset: ResetConnectionMode::None,
            reset_dispatched: false,
            smp_send_committed: false,
            smp_mid_message: false,
            smp_response_owed: false,
            smp_request: SmpRequestFacts::default(),
            known_dead: false,
            nbc_bitmap_scratch: None,
            column_encryption_supported: template.column_encryption_supported,
            data_classification_version: template.data_classification_version,
            attention_settlement: None,
        }
    }

    /// Installs a hook called immediately when an SMP packet carrying
    /// `RESETCONNECTION`/`RESETCONNECTIONSKIPTRAN` is committed to `SmpDriver`.
    pub(crate) fn set_on_reset_enqueued(&mut self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.on_reset_enqueued = hook;
        }
    }

    /// Drops a reset armed on this transport and the record of one dispatched.
    /// A MARS reset is armed per request by its carrier guard, so a cached
    /// session must not keep one for whichever request checks it out next.
    pub(crate) fn clear_reset_arm(&mut self) {
        self.pending_reset = ResetConnectionMode::None;
        self.reset_dispatched = false;
    }

    #[cfg(test)]
    pub(crate) fn smp_response_owed(&self) -> bool {
        self.smp_response_owed
    }

    /// Arms (or disarms) promotion of `awaiting_bulk_load` when the next
    /// non-ignored EOM packet commits to `SmpDriver`.
    pub(crate) fn set_pending_bulk_load_preamble(&mut self, pending: bool) {
        self.smp_request.pending_bulk_load_preamble = pending;
    }

    /// Clears `awaiting_bulk_load` once the server has confirmed rejection of
    /// the `INSERT BULK` preamble (a complete `SqlServerError` through final
    /// `DONE`).
    pub(crate) fn clear_awaiting_bulk_load(&mut self) {
        self.smp_request.awaiting_bulk_load = false;
    }

    /// True when an `INSERT BULK` preamble committed to the wire and the
    /// bulk-load obligation has not yet been cleared by a `BulkLoad` packet,
    /// confirmed rejection, or `ATTENTION` acknowledgement.
    pub(crate) fn awaiting_bulk_load(&self) -> bool {
        self.smp_request.awaiting_bulk_load
    }

    /// The server waits for the bulk data an INSERT BULK preamble announced; any
    /// other request on the session would fail, so it is cancelled first.
    #[cfg(test)]
    pub(crate) fn note_awaiting_bulk_load(&mut self) {
        self.smp_request.awaiting_bulk_load = true;
    }

    fn smp_session(&self) -> Option<&SmpSession> {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => Some(smp.session.as_ref()),
            _ => None,
        }
    }

    fn attention_outstanding(&self) -> bool {
        self.smp_session()
            .is_some_and(SmpSession::attention_outstanding)
    }

    /// An ATTENTION's acknowledgement was read: the request it cancelled is over,
    /// a bulk load it cancelled included.
    fn note_attention_acknowledged(&mut self) {
        if let Some(session) = self.smp_session() {
            session.set_attention_outstanding(false);
        }
        self.smp_request.awaiting_bulk_load = false;
    }

    /// A request on this `[MC-SMP]` session may still be running on the server,
    /// which a `FIN` would put in the kill state (spec-ambiguities.md, MC-SMP
    /// 3.1.4.4): part of a message is sent, a response whose final DONE was not
    /// read is owed, bulk data is awaited, or an ATTENTION is unacknowledged.
    fn smp_request_may_be_active(&self) -> bool {
        self.smp_mid_message
            || (self.smp_response_owed && !self.smp_request.response_done)
            || self.smp_request.awaiting_bulk_load
            || self.attention_outstanding()
    }

    /// Ends the connection instead of leaving a live `[MC-SMP]` session whose
    /// request may still be running to a `FIN` or to a later release, logging
    /// `cause`. This is the backstop for every path that drops, closes or fails
    /// such a session without settling it; the connection would fail on its next
    /// request otherwise.
    ///
    /// A connection that already failed is marked retired too: its failure hook
    /// may not have decided yet whether it recovers, and the request releases its
    /// admission once the session is gone (see
    /// `MarsConnection::on_physical_transport_failure`).
    fn retire_if_request_may_be_active(&self, cause: &str) {
        let Some(session) = self.smp_session() else {
            return;
        };
        if session.state() != SmpSessionState::Established || !self.smp_request_may_be_active() {
            return;
        }
        if session.is_dead() {
            debug!(
                sid = session.sid(),
                "Marking a failed MARS connection retired: a session whose request may still \
                 run {cause}"
            );
        } else {
            warn!(
                sid = session.sid(),
                "Retiring the MARS connection: a session whose request may still run {cause}"
            );
        }
        session.retire_connection();
    }

    /// Marks this transport dead. A `[MC-SMP]` session whose request may still
    /// run can then never be settled, and releasing it would retire the
    /// connection (`SmpSettlement::Unsettleable`), so it is retired now: the
    /// request's caller may hold that release off while the other sessions wait
    /// on a connection that may be stalled. SqlClient likewise breaks the
    /// connection when an attention goes unacknowledged.
    fn set_known_dead(&mut self) {
        if !std::mem::replace(&mut self.known_dead, true) {
            self.retire_if_request_may_be_active("failed before it was settled");
        }
    }

    /// How this `[MC-SMP]` session is settled before it is cached again; see
    /// [`SmpSettlement`].
    pub(crate) fn smp_settlement(&self) -> SmpSettlement {
        let Some(session) = self.smp_session() else {
            return SmpSettlement::Close;
        };
        if session.is_dead() {
            return SmpSettlement::Close;
        }
        match session.state() {
            SmpSessionState::Established => self.open_session_settlement(session),
            // Closed by the server (MC-SMP 3.1.5.1.3), so nothing of it can still
            // run. A response read whole skips nothing; the packets framing its
            // final DONE were queued before the FIN, and the tail read checks them.
            SmpSessionState::FinReceived => match self.open_session_settlement(session) {
                SmpSettlement::Clean if session.ended_by_peer() => SmpSettlement::Ended,
                SmpSettlement::Tail => SmpSettlement::Tail,
                _ => SmpSettlement::Close,
            },
            SmpSessionState::FinSent | SmpSessionState::Closed => SmpSettlement::Close,
        }
    }

    /// [`Self::smp_settlement`] of a session both sides keep open.
    fn open_session_settlement(&self, session: &SmpSession) -> SmpSettlement {
        let unread = self.tds_read_buffer.get_remaining_byte_count() > 0
            || self.attention_settlement.is_some();
        let unframed = self.tds_read_buffer.pending_bytes > 0
            || matches!(
                self.stream.as_ref(),
                Some(TransportIo::Smp(smp)) if smp.pending_offset < smp.pending.len()
            );
        if !self.smp_request_may_be_active() {
            // Owed with nothing active means the response's final DONE was read:
            // whatever is unframed is its framing, which the tail read checks.
            return if self.known_dead {
                SmpSettlement::Close
            } else if self.smp_response_owed {
                SmpSettlement::Tail
            } else if unframed {
                SmpSettlement::Close
            } else if unread {
                SmpSettlement::Discard
            } else {
                SmpSettlement::Clean
            };
        }
        if self.known_dead || session.attention_outstanding() {
            return SmpSettlement::Unsettleable;
        }
        if self.smp_mid_message {
            // No response can be under way for a message the server does not
            // have whole.
            return if unread || unframed {
                SmpSettlement::Unsettleable
            } else {
                SmpSettlement::Withdrawal
            };
        }
        if self.smp_request.withdrawal_owed {
            return SmpSettlement::Withdrawal;
        }
        SmpSettlement::Attention
    }

    /// Returns `true` when this SMP-backed transport is healthy and has no
    /// unread/pending bytes, response still owed, unsettled attention state, or
    /// partly sent message, so it can safely be returned to the MARS session
    /// cache.
    pub(crate) fn is_smp_clean(&self) -> bool {
        self.smp_settlement() == SmpSettlement::Clean
    }

    /// Receive-window growth this transport's `[MC-SMP]` session holds, in
    /// packets; `0` without one.
    pub(crate) fn smp_granted_growth(&self) -> u32 {
        match self.stream.as_ref() {
            Some(TransportIo::Smp(smp)) => smp.session.granted_growth(),
            _ => 0,
        }
    }

    /// Frees this transport's `[MC-SMP]` receive arena before the session idles
    /// in the MARS session cache.
    pub(crate) fn release_smp_recv_arena(&self) {
        if let Some(TransportIo::Smp(smp)) = self.stream.as_ref() {
            smp.session.release_recv_arena();
        }
    }

    #[cfg(test)]
    pub(crate) fn tds_read_buffer_remaining_for_test(&self) -> usize {
        self.tds_read_buffer.get_remaining_byte_count()
    }

    #[cfg(test)]
    pub(crate) fn smp_recv_arena_capacity(&self) -> Option<usize> {
        self.smp_session().map(SmpSession::recv_arena_capacity)
    }

    #[cfg(test)]
    pub(crate) fn smp_session_for_test(&self) -> &SmpSession {
        self.smp_session().expect("an [MC-SMP] transport")
    }

    /// The server closed this transport's `[MC-SMP]` session. While a response
    /// streams on the connection nobody may be reading its stream, so this first
    /// dispatches what arrived.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn smp_closed_by_server(&self) -> bool {
        self.smp_session().is_some_and(|session| {
            session.dispatch_received();
            session.state() == SmpSessionState::FinReceived
        })
    }

    /// Clones the out-of-band attention sender handle (Direct stream or SMP session).
    fn attention_sender(&self) -> Option<AttentionSender> {
        match self.stream.as_ref()? {
            TransportIo::Direct(shared) => Some(AttentionSender::Direct(shared.clone())),
            TransportIo::Smp(smp) => Some(AttentionSender::Smp(Arc::clone(&smp.session))),
        }
    }

    pub(crate) fn notify_encryption_negotiation(
        &mut self,
        encryption: NegotiatedEncryptionSetting,
    ) {
        assert!(self.encryption.is_none());
        self.encryption = Some(encryption);
    }

    /// Takes the last successful drain's control tokens for one-time client replay.
    pub(crate) fn take_attention_settlement(&mut self) -> Option<AttentionSettlement> {
        self.attention_settlement
            .take()
            .map(|settlement| *settlement)
    }

    async fn enable_ssl_internal(&mut self) -> TdsResult<()> {
        // Take ownership of the stream temporarily
        let base_stream = match self.stream.take() {
            Some(TransportIo::Direct(shared)) => shared.into_inner()?,
            _ => {
                return Err(crate::error::Error::ImplementationError(
                    "enable_ssl called without a direct stream".to_string(),
                ));
            }
        };

        // For TDS 7.4, wrap the stream in TlsOverTdsStream before TLS handshake
        // This is required because TLS packets must be framed within TDS packets during the handshake
        let base_stream: Box<dyn Stream> = if self.use_tds74_tls_wrapping {
            #[cfg(target_os = "macos")]
            {
                // On macOS, wrap in BufferedTdsStream to handle Security.framework's
                // multiple small writes during TLS handshake. Security.framework makes
                // separate poll_write calls for ClientKeyExchange, ChangeCipherSpec, and
                // Finished messages, but SQL Server expects them as a single TDS packet.
                let tls_over_tds =
                    crate::connection::transport::ssl_handler::TlsOverTdsStream::new(base_stream);
                Box::new(
                    crate::connection::transport::ssl_handler::BufferedTdsStream::new(tls_over_tds),
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                Box::new(
                    crate::connection::transport::ssl_handler::TlsOverTdsStream::new(base_stream),
                )
            }
        } else {
            base_stream
        };

        // Wrap the stream in ExtractableStream so we can reclaim it when disabling TLS
        // This is needed for "Login Only" encryption mode where TLS is disabled after login
        let (handle, extractable_stream) =
            extractable_stream::ExtractableStreamHandle::new(base_stream);
        self.extractable_stream_handle = Some(handle);

        // Perform TLS handshake (consumes extractable_stream, returns TlsStream)
        // enable_ssl_async will call tls_handshake_starting and tls_handshake_completed internally
        let negotiated = self
            .encryption
            .unwrap_or(NegotiatedEncryptionSetting::Mandatory);
        let ssl_handler = self.ssl_handler.as_ref().ok_or_else(|| {
            crate::error::Error::ImplementationError(
                "enable_ssl called on transport without SslHandler".to_string(),
            )
        })?;
        let encrypted_stream = ssl_handler
            .enable_ssl_async(Box::new(extractable_stream), negotiated)
            .await?;

        // Put back the encrypted stream
        self.stream = Some(TransportIo::Direct(SharedStream::new(encrypted_stream)));
        Ok(())
    }

    async fn disable_ssl_internal(&mut self) -> TdsResult<()> {
        // Take the current encrypted TLS stream
        let encrypted_stream = match self.stream.take() {
            Some(TransportIo::Direct(shared)) => shared.into_inner()?,
            _ => {
                return Err(crate::error::Error::ImplementationError(
                    "disable_ssl called but direct stream is not available".to_string(),
                ));
            }
        };

        // Extract the underlying stream from the ExtractableStream wrapper.
        // We use mem::forget on the TLS stream to avoid sending TLS close_notify,
        // which would confuse SQL Server in "Login Only" mode.
        std::mem::forget(encrypted_stream);

        // Get the underlying stream from our stored handle.
        // This can fail if:
        // 1. enable_ssl was never called (extractable_stream_handle is None)
        // 2. disable_ssl was called twice (stream already extracted)
        let handle = self.extractable_stream_handle.take().ok_or_else(|| {
            error!("disable_ssl called but enable_ssl was never called");
            crate::error::Error::ImplementationError(
                "Cannot disable TLS: TLS was never enabled (no extractable stream handle)"
                    .to_string(),
            )
        })?;

        let base_stream = handle
            .extract()
            .map_err(|e| {
                error!("Failed to lock extractable stream: {e}");
                crate::error::Error::ImplementationError(format!("Cannot disable TLS: {e}"))
            })?
            .ok_or_else(|| {
                error!("Failed to extract underlying stream - was disable_ssl called twice?");
                crate::error::Error::ImplementationError(
                    "Cannot disable TLS: underlying stream was already extracted".to_string(),
                )
            })?;

        info!("Successfully disabled TLS, reverting to unencrypted stream");
        self.stream = Some(TransportIo::Direct(SharedStream::new(base_stream)));
        Ok(())
    }

    pub(crate) async fn close_transport(&mut self) -> TdsResult<()> {
        self.retire_if_request_may_be_active("was closed without being settled");
        // Take ownership before any `.await` so cancelling or failing `shutdown`
        // still detaches, aborts, and drops the physical stream even if the
        // caller retains this transport.
        let stream = self.stream.take();
        self.extractable_stream_handle = None;
        self.set_known_dead();
        // Dropping an `Smp` stream here queues its FIN (MC-SMP 3.1.4.4) behind
        // its committed DATA, unless the connection was just retired, without
        // waiting for the wire: a peer that stopped reading another session's
        // frame must not hold the close open.
        if let Some(TransportIo::Direct(mut stream)) = stream {
            struct AbortDirectOnDrop<'a> {
                stream: &'a mut SharedStream,
                completed: bool,
            }
            impl Drop for AbortDirectOnDrop<'_> {
                fn drop(&mut self) {
                    if !self.completed {
                        self.stream.abort();
                    }
                }
            }
            let mut guard = AbortDirectOnDrop {
                stream: &mut stream,
                completed: false,
            };
            let res = guard.stream.shutdown().await;
            if res.is_ok() {
                guard.completed = true;
            }
            drop(guard);
            res?;
        }
        Ok(())
    }

    pub(crate) fn abort_transport(&mut self) {
        self.retire_if_request_may_be_active("was closed without being settled");
        if let Some(TransportIo::Direct(stream)) = &mut self.stream {
            stream.abort();
        }
        self.stream = None;
        self.extractable_stream_handle = None;
        self.set_known_dead();
    }

    /// Settles this `[MC-SMP]` session by its [`SmpSettlement`] using transport
    /// facts alone, all within `deadline`, so it is clean afterwards. Fails, and
    /// marks the transport known-dead, when it cannot be settled.
    pub(crate) async fn settle_smp_session(&mut self, deadline: Instant) -> TdsResult<()> {
        // Kept for a client that is gone; settling discards them unread.
        self.attention_settlement = None;
        let result = match self.smp_settlement() {
            SmpSettlement::Clean => Ok(()),
            SmpSettlement::Discard => {
                self.discard_unread();
                Ok(())
            }
            SmpSettlement::Tail => {
                self.drain_unparsed(deadline, UnparsedEnd::FramingTail)
                    .await
            }
            SmpSettlement::Withdrawal => self.withdraw_unparsed(deadline).await,
            SmpSettlement::Attention => self.cancel_unparsed(deadline).await,
            SmpSettlement::Close | SmpSettlement::Ended | SmpSettlement::Unsettleable => {
                Err(crate::error::Error::ConnectionClosed(
                    "The MARS session cannot be settled".to_string(),
                ))
            }
        };
        if result.is_err() {
            self.set_known_dead();
        }
        result
    }

    /// Discards the unread rest of a response whose final packet was read
    /// ([`SmpSettlement::Discard`]).
    pub(crate) fn discard_unread(&mut self) {
        self.tds_read_buffer.reset_to_length(0);
        self.attention_settlement = None;
    }

    /// Tokens an ATTENTION drain kept for its client that no client applied:
    /// settling the session discards them unread.
    pub(crate) fn has_unapplied_attention_settlement(&self) -> bool {
        self.attention_settlement.is_some()
    }

    /// Before a message starts on an `[MC-SMP]` session, reads the packets
    /// still framing the previous response, whose final DONE was read: the end
    /// of message they carry would otherwise be taken for the new message's
    /// response. An ATTENTION, which may cut into a response, is exempt.
    async fn frame_previous_response(&mut self, data: &[u8]) -> TdsResult<()> {
        if self.smp_mid_message
            || !self.smp_response_owed
            || data.first() == Some(&(PacketType::Attention as u8))
        {
            return Ok(());
        }
        if !self.smp_request.response_done {
            return Err(crate::error::Error::ImplementationError(
                "A request was sent on a MARS session still owed the previous response".to_string(),
            ));
        }
        self.read_framing_tail().await
    }

    /// Reads the packets still framing a response whose final DONE was read
    /// (`SmpSettlement::Tail`); a no-op for any other session state. Until they
    /// arrive the server counts the request as pending.
    pub(crate) async fn read_response_tail(&mut self) -> TdsResult<()> {
        if self.smp_settlement() != SmpSettlement::Tail {
            return Ok(());
        }
        self.read_framing_tail().await
    }

    /// Reads a response's framing tail within the attention timeout: the
    /// request's outcome is already known, so its own deadline does not apply.
    async fn read_framing_tail(&mut self) -> TdsResult<()> {
        let deadline = Instant::now() + Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
        let framed = self
            .drain_unparsed(deadline, UnparsedEnd::FramingTail)
            .await;
        if framed.is_err() {
            self.set_known_dead();
        }
        framed
    }

    /// Ends a partly sent message, or reads the answer to one already ended, with
    /// `EOM | IGNORE` (MS-TDS 2.2.1.7).
    async fn withdraw_unparsed(&mut self, deadline: Instant) -> TdsResult<()> {
        if self.smp_mid_message {
            // A last packet may be shorter than the packet size, so one with no
            // payload is well formed (MS-TDS 2.2.3.1.3); its PacketID is ignored
            // (2.2.3.1.5). The reset bit belongs to a first packet only.
            let terminator = [
                self.smp_request.partial_type,
                PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
                0x00,
                0x08,
                0x00,
                0x00,
                self.smp_request.partial_next_id,
                0x00,
            ];
            timeout_at(deadline, NetworkWriter::send(self, &terminator))
                .await
                .map_err(|_| Self::unparsed_timeout("sending the withdrawal packet"))??;
        }
        self.drain_unparsed(deadline, UnparsedEnd::Withdrawal).await
    }

    /// Cancels a request that may still be running with ATTENTION (MS-TDS
    /// 2.2.1.7), whose acknowledgement ends the drain.
    async fn cancel_unparsed(&mut self, deadline: Instant) -> TdsResult<()> {
        let mut attention = Vec::with_capacity(PacketWriter::PACKET_HEADER_SIZE);
        PacketWriter::build_header(
            &mut attention,
            PacketWriter::PACKET_HEADER_SIZE,
            PacketType::Attention,
            1,
            true,
            false,
            ResetConnectionMode::None,
        )?;
        timeout_at(deadline, NetworkWriter::send(self, &attention))
            .await
            .map_err(|_| Self::unparsed_timeout("sending the attention packet"))??;
        self.drain_unparsed(deadline, UnparsedEnd::AttentionAck)
            .await
    }

    #[cold]
    fn unparsed_timeout(what: &str) -> crate::error::Error {
        crate::error::Error::TimeoutError(TimeoutErrorType::String(format!(
            "Timed out {what} to settle a MARS session"
        )))
    }

    /// Reads whole packets until a message ends the way `end` expects, without
    /// parsing tokens: every message the server sends ends with a 13-byte
    /// DONE-family token (MS-TDS 2.2.7.6), so its final bytes are enough. A
    /// withdrawal's answer, which is small, is kept whole and checked by
    /// [`answers_withdrawal`].
    ///
    /// For an ATTENTION, the unread bytes of the current packet are skipped. Its
    /// acknowledgement is a DONE with ATTN and without MORE, the last token of its
    /// message (MS-TDS 2.2.1.7); all of its bytes arrive after the ATTENTION was
    /// sent, which no earlier ATTENTION preceded, so it is never partly read.
    async fn drain_unparsed(&mut self, deadline: Instant, end: UnparsedEnd) -> TdsResult<()> {
        // A withdrawal's answer is checked whole; INFO tokens and a DONE stay far
        // below this.
        const MAX_WITHDRAWAL_ANSWER: usize = 8 * 1024;
        if end != UnparsedEnd::AttentionAck && self.tds_read_buffer.get_remaining_byte_count() > 0 {
            return Err(crate::error::Error::ProtocolError(
                "A MARS session holds response data where none can be".to_string(),
            ));
        }
        let mut last = [0u8; DONE_TOKEN_LEN];
        let mut last_len = 0usize;
        let mut message_len = 0usize;
        let mut answer = Vec::new();
        let mut packets = 0u32;
        loop {
            // A server that keeps packets ready never parks the read, so neither
            // the timeout nor other tasks would get a turn otherwise.
            if Instant::now() >= deadline {
                return Err(Self::unparsed_timeout("reading the response"));
            }
            packets += 1;
            if packets.is_multiple_of(16) {
                tokio::task::yield_now().await;
            }
            self.tds_read_buffer.reset_to_length(0);
            let size = timeout_at(deadline, self.get_new_tds_packet())
                .await
                .map_err(|_| Self::unparsed_timeout("reading the response"))??;
            let payload =
                &self.tds_read_buffer.working_buffer[PacketWriter::PACKET_HEADER_SIZE..size];
            message_len += payload.len();
            if end == UnparsedEnd::Withdrawal {
                if message_len > MAX_WITHDRAWAL_ANSWER {
                    return Err(crate::error::Error::ProtocolError(
                        "A withdrawn MARS request was answered with more than a DONE_ERROR"
                            .to_string(),
                    ));
                }
                answer.extend_from_slice(payload);
            }
            if payload.len() >= DONE_TOKEN_LEN {
                last.copy_from_slice(&payload[payload.len() - DONE_TOKEN_LEN..]);
                last_len = DONE_TOKEN_LEN;
            } else if !payload.is_empty() {
                let keep = (DONE_TOKEN_LEN - payload.len()).min(last_len);
                last.copy_within(last_len - keep..last_len, 0);
                last[keep..keep + payload.len()].copy_from_slice(payload);
                last_len = keep + payload.len();
            }
            if !self.tds_read_buffer.end_of_message {
                continue;
            }
            let done = (last_len == DONE_TOKEN_LEN
                && [
                    TokenType::Done as u8,
                    TokenType::DoneProc as u8,
                    TokenType::DoneInProc as u8,
                ]
                .contains(&last[0]))
            .then(|| DoneStatus::from(u16::from_le_bytes([last[1], last[2]])));
            let settled = match end {
                // Nothing may follow the final DONE.
                UnparsedEnd::FramingTail => {
                    if message_len != 0 {
                        return Err(crate::error::Error::ProtocolError(
                            "Response data followed a response's final DONE".to_string(),
                        ));
                    }
                    true
                }
                UnparsedEnd::Withdrawal => {
                    if !answers_withdrawal(&answer) {
                        return Err(crate::error::Error::ProtocolError(
                            "A withdrawn MARS request was not answered with a DONE_ERROR"
                                .to_string(),
                        ));
                    }
                    true
                }
                UnparsedEnd::AttentionAck => done.is_some_and(|status| {
                    status.contains(DoneStatus::ATTN) && !status.contains(DoneStatus::MORE)
                }),
            };
            if settled {
                if end == UnparsedEnd::AttentionAck {
                    self.note_attention_acknowledged();
                }
                self.tds_read_buffer.reset_to_length(0);
                return Ok(());
            }
            last_len = 0;
            message_len = 0;
        }
    }

    /// How many consecutive payload-free end-of-message packets a bulk read
    /// tolerates before giving up.
    ///
    /// One is legitimate: a read that begins exactly at a message boundary
    /// consumes the empty packet terminating the *previous* message before its
    /// own data arrives. A second in a row means the peer emitted two empty
    /// messages back to back, so nothing advanced between iterations and the
    /// loop would spin until the command timeout.
    const MAX_CONSECUTIVE_EMPTY_MESSAGES: u32 = 1;

    /// Error for a bulk read that kept receiving empty messages without
    /// advancing.
    #[cold]
    fn stalled_on_empty_messages_error(outstanding: usize) -> crate::error::Error {
        crate::error::Error::ProtocolError(format!(
            "TDS read stalled: {outstanding} more byte(s) required but the peer sent {} \
             consecutive payload-free end-of-message packets without advancing.",
            Self::MAX_CONSECUTIVE_EMPTY_MESSAGES + 1
        ))
    }

    /// Error for a bulk read that needed more bytes but got a packet carrying
    /// none.
    ///
    /// Unreachable as the framing layer stands today, and deliberately kept.
    /// [`get_new_tds_packet`](Self::get_new_tds_packet) rejects a payload-free
    /// packet unless it is end-of-message, so every successful refill leaves
    /// either payload in the buffer or `end_of_message` set. In all three bulk
    /// loops `to_read == 0` means the buffer is empty, which means the refill
    /// framed a payload-free packet, which therefore means the message ended —
    /// and that case is handled by the two branches below this one.
    ///
    /// It stays as a guard on that invariant. If the framing layer ever
    /// tolerates a payload-free non-EOM packet, the loop would re-enter the
    /// refill with the same unmet demand and block on the socket forever, which
    /// is the hang this whole rule exists to prevent. Failing loudly is the
    /// right answer if that day comes; the alternative is a silent infinite
    /// loop. It is also the one branch here with no scalar counterpart, so were
    /// it reachable the two reader families would genuinely disagree — bulk
    /// would error where scalar hangs.
    #[cold]
    fn no_progress_error(outstanding: usize) -> crate::error::Error {
        crate::error::Error::ProtocolError(format!(
            "TDS read made no progress: {outstanding} more byte(s) required but the packet \
             carried no payload. The value extends past the end of the message."
        ))
    }

    /// True when the request for `needed` bytes cannot possibly be satisfied.
    ///
    /// The terminating packet of the current message has already been framed,
    /// so the buffer holds every byte the server is going to send until the
    /// client issues a new request. If the caller wants more than what remains,
    /// waiting is futile — the refill would block on a socket that stays silent.
    fn message_cannot_satisfy(&self, needed: usize) -> bool {
        self.tds_read_buffer.end_of_message
            && needed > self.tds_read_buffer.get_remaining_byte_count()
    }

    /// True when a read that is already partway through a value cannot be
    /// completed, because the message it is being read from has ended.
    ///
    /// `consumed_any` reports whether the caller has already copied bytes of
    /// this value out of the buffer; bytes still sitting in the buffer count
    /// too. Either way the value has started, so the remainder can only arrive
    /// in the current message — and that message is over.
    ///
    /// A read that begins *exactly* at a boundary is deliberately not caught.
    /// The transport cannot tell a caller starting the next message apart from
    /// one over-reading the last, and both handshake and attention paths
    /// legitimately do the former: the login exchange is multi-leg, and the
    /// DONE carrying ATTN arrives in a message of its own. Distinguishing them
    /// needs a layer that knows whether another message is expected, which the
    /// transport is not. See the note in `refill_for`.
    fn value_truncated_by_message_end(&self, consumed_any: bool, needed: usize) -> bool {
        (consumed_any || self.tds_read_buffer.get_remaining_byte_count() > 0)
            && self.message_cannot_satisfy(needed)
    }

    /// Error for a read that extends past the end of the current message.
    #[cold]
    fn past_end_of_message_error(outstanding: usize, available: usize) -> crate::error::Error {
        crate::error::Error::ProtocolError(format!(
            "TDS read extends past the end of the message: {outstanding} more byte(s) required \
             but only {available} remain in the final packet of the message."
        ))
    }

    /// Refills the read buffer for a scalar read that still needs `needed`
    /// bytes, failing if the value is truncated by the end of the message.
    ///
    /// Every reader loops until the buffer holds enough bytes. When part of a
    /// value sits in the final packet of a message the rest can never arrive —
    /// the server sends nothing further until the client issues a new request —
    /// so the loop would go back to the socket forever instead of failing.
    ///
    /// The bulk loops apply the identical rule through
    /// [`Self::value_truncated_by_message_end`], so the two families agree on
    /// every input. That agreement leans on the framing invariant described on
    /// [`Self::no_progress_error`]: the extra branch the bulk loops carry, and
    /// the scalar readers do not, cannot fire while framing rejects
    /// payload-free non-EOM packets.
    ///
    /// Known gap: a read that begins exactly at a message boundary is still
    /// allowed through, so it can block if the server has nothing more to send.
    /// Catching that needs the caller to say whether another message is
    /// expected — the handshake and attention paths cross boundaries here on
    /// purpose — which is a layer above this one.
    async fn refill_for(&mut self, needed: usize) -> TdsResult<()> {
        if self.value_truncated_by_message_end(false, needed) {
            return Err(Self::past_end_of_message_error(
                needed,
                self.tds_read_buffer.get_remaining_byte_count(),
            ));
        }
        self.read_tds_packet().await
    }

    async fn read_tds_packet(&mut self) -> TdsResult<()> {
        let remaining_bytes = self.tds_read_buffer.get_remaining_byte_count();
        if remaining_bytes > 0 {
            // Move the remaining bytes to the beginning of the buffer.
            self.tds_read_buffer.shift_data_to_front();
            let new_packet_size = self.get_new_tds_packet().await?;
            self.tds_read_buffer
                .remove_header_from_packet(new_packet_size);
        } else {
            self.tds_read_buffer.reset_to_length(0);
            let new_packet_size = self.get_new_tds_packet().await?;
            self.tds_read_buffer
                .remove_header_from_packet(new_packet_size);
        }
        Ok(())
    }

    /// Non-blocking attempt to append one more complete TDS packet to the working buffer.
    ///
    /// Returns `Ok(true)` when a new packet was read and finalized synchronously (via
    /// `poll_new_tds_packet_with_budget`'s no-op-waker poll). Returns `Ok(false)` when there is
    /// nothing more to read right now: either the buffer already reached end-of-message, or
    /// another maximum-sized packet cannot fit beside the unconsumed bytes, or the underlying
    /// poll reported `Poll::Pending`. Callers must treat `Ok(false)` as "not ready", not as an
    /// error or true end-of-data.
    #[cfg(test)]
    fn try_read_tds_packet(&mut self) -> TdsResult<bool> {
        let mut budget = MAX_INLINE_FRAMES;
        self.try_read_tds_packet_with_budget(&mut budget)
    }

    fn try_read_tds_packet_with_budget(&mut self, budget: &mut usize) -> TdsResult<bool> {
        if self.tds_read_buffer.end_of_message {
            return Ok(false);
        }

        let remaining_bytes = self.tds_read_buffer.get_remaining_byte_count();
        // The async reader consumes this remainder while refilling; the
        // synchronous probe cannot, so defer before another packet could overflow.
        if remaining_bytes.saturating_add(self.tds_read_buffer.max_packet_size)
            > self.tds_read_buffer.working_buffer.len()
        {
            return Ok(false);
        }
        if remaining_bytes > 0 {
            self.tds_read_buffer.shift_data_to_front();
        } else {
            self.tds_read_buffer.reset_to_length(0);
        }
        let Some(new_packet_size) = self.poll_new_tds_packet_with_budget(
            &mut Context::from_waker(Waker::noop()),
            false,
            budget,
        )?
        else {
            return Ok(false);
        };
        self.tds_read_buffer
            .remove_header_from_packet(new_packet_size);
        Ok(true)
    }

    /// Waits at most `wait` for the response's next token to be buffered whole,
    /// reading none of it, and returns whether it is one `wanted` accepts.
    /// Another type ends the wait at once. Packets are appended as they arrive,
    /// so a token split across them is measured whole; a packet that arrives
    /// only in part is parked, so ending the wait, or a cancellation, loses
    /// nothing and needs no ATTENTION. A cancellation wins over a packet ready
    /// at the same time, as in `await_read_or_interrupt`.
    pub(crate) async fn wanted_token_within(
        &mut self,
        wait: Duration,
        cancel_handle: Option<&CancelHandle>,
        wanted: fn(u8) -> bool,
    ) -> TdsResult<bool> {
        let deadline = Instant::now() + wait;
        let check_buffered = |transport: &Self| match measure_buffered_token(
            transport.tds_read_buffer.get_buffered_slice(),
        ) {
            BufferedToken::Whole(kind) => Some(wanted(kind)),
            BufferedToken::Partial(kind) if wanted(kind) => None,
            BufferedToken::Absent => None,
            BufferedToken::Partial(_) | BufferedToken::Unsized(_) => Some(false),
        };
        if let Some(done) = check_buffered(self) {
            return Ok(done);
        }
        let cancelled = async {
            match cancel_handle {
                Some(handle) => handle.cancel_token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let mut read_wait = SmpReadWait::default();
        let arrival = poll_fn(|context| {
            let mut budget = MAX_INLINE_FRAMES;
            loop {
                if let Some(done) = check_buffered(self) {
                    return Poll::Ready(Ok(done));
                }
                let has_room = self.tds_read_buffer.get_remaining_byte_count()
                    + self.tds_read_buffer.max_packet_size
                    <= self.tds_read_buffer.working_buffer.len();
                if self.tds_read_buffer.end_of_message || !has_room {
                    return Poll::Ready(Ok(false));
                }
                if self.tds_read_buffer.get_remaining_byte_count() > 0 {
                    self.tds_read_buffer.shift_data_to_front();
                } else {
                    self.tds_read_buffer.reset_to_length(0);
                }
                match self.poll_new_tds_packet_with_budget(context, true, &mut budget) {
                    Ok(Some(packet_size)) => {
                        self.tds_read_buffer.remove_header_from_packet(packet_size);
                    }
                    Ok(None) => {
                        if let Some(TransportIo::Smp(smp)) = self.stream.as_ref() {
                            read_wait.arm(&smp.session);
                        }
                        return Poll::Pending;
                    }
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
        });
        tokio::select! {
            biased;
            () = cancelled => Ok(false),
            arrived = timeout_at(deadline, arrival) => arrived.unwrap_or(Ok(false)),
        }
    }

    /// Reads a complete TDS packet from the network into the working buffer.
    ///
    /// This method handles the case where a single `read()` call returns data for multiple
    /// TDS packets (TCP coalescing, Named Pipes message boundaries, etc.). Extra bytes
    /// beyond the current packet are tracked in `pending_bytes` for the next call.
    ///
    /// # Buffer Layout
    ///
    /// ```text
    /// ┌─────────────────────────────────────────────────────────────────────────┐
    /// │                          working_buffer                                 │
    /// ├─────────────────────────────────────────────────────────────────────────┤
    /// │ [existing data]  │  [new packet starts at base_offset]                  │
    /// │ (buffer_length)  │                                                      │
    /// └─────────────────────────────────────────────────────────────────────────┘
    ///                    ▲
    ///                    base_offset = buffer_length (where new packet goes)
    /// ```
    ///
    /// # Scenario 1: Single Packet Read (Normal Case)
    ///
    /// ```text
    /// Network read() returns exactly one TDS packet:
    ///
    /// ┌────────────────────────────────────────┐
    /// │  TDS Packet (e.g., 200 bytes)          │
    /// │  [HDR 8B][    PAYLOAD 192B    ]        │
    /// └────────────────────────────────────────┘
    ///           ▲
    ///           bytes_available = 200
    ///           packet_size_from_header = 200
    ///           extra_bytes = 0  ← No pending bytes
    /// ```
    ///
    /// # Scenario 2: Multiple Packets in One Read (Coalescing)
    ///
    /// ```text
    /// Network read() returns TWO TDS packets at once (e.g., TCP coalescing):
    ///
    /// ┌────────────────────────────────────────┬────────────────────────────────┐
    /// │  TDS Packet 1 (200 bytes)              │  TDS Packet 2 (150 bytes)      │
    /// │  [HDR 8B][    PAYLOAD 192B    ]        │  [HDR 8B][ PAYLOAD 142B ]      │
    /// └────────────────────────────────────────┴────────────────────────────────┘
    ///           ▲                                         ▲
    ///           │                                         │
    ///           bytes_available = 350                     pending_bytes = 150
    ///           packet_size_from_header = 200             pending_bytes_offset = base_offset + 200
    ///           extra_bytes = 150
    ///
    /// After this call returns:
    ///   - Returns packet_size = 200 (first packet)
    ///   - pending_bytes = 150, pending_bytes_offset points to Packet 2
    /// ```
    ///
    /// # Scenario 3: Next Call Uses Pending Bytes
    ///
    /// ```text
    /// On next call, pending_bytes > 0, so we move them to base_offset first:
    ///
    /// BEFORE:
    /// ┌──────────────────────────────────────────────────────────────────────────┐
    /// │  [Packet 1 data - already processed]  │  [Packet 2 - pending]            │
    /// │                                       │  (pending_bytes_offset)          │
    /// └──────────────────────────────────────────────────────────────────────────┘
    ///
    /// AFTER copy_within():
    /// ┌──────────────────────────────────────────────────────────────────────────┐
    /// │  [Packet 2 moved to base_offset]      │  ...                             │
    /// │  bytes_available = 150                │                                  │
    /// └──────────────────────────────────────────────────────────────────────────┘
    ///
    /// If Packet 2 is complete (150 >= header's length), no network read needed!
    /// ```
    ///
    /// # Why This Matters
    ///
    /// Without tracking `pending_bytes`:
    /// - TCP: Rare data corruption on high-latency networks where packets coalesce
    /// - Named Pipes: **100% failure** - message mode returns multiple packets per read
    /// - Shared Memory: Same as Named Pipes (uses Named Pipes internally)
    ///
    /// The fix ensures all bytes from `read()` are accounted for, not just the first packet.
    fn move_pending_packet_bytes(&mut self, base_offset: usize) -> TdsResult<usize> {
        let bytes_available = self.tds_read_buffer.pending_bytes;
        let pending_offset = self.tds_read_buffer.pending_bytes_offset;

        if bytes_available > 0 {
            let src_end = pending_offset.saturating_add(bytes_available);
            let dest_end = base_offset.saturating_add(bytes_available);
            let buffer_len = self.tds_read_buffer.working_buffer.len();
            if src_end > buffer_len || dest_end > buffer_len {
                return Err(crate::error::Error::ProtocolError(format!(
                    "Invalid pending bytes range: src {}..{}, dest {}, buffer_len {}",
                    pending_offset, src_end, base_offset, buffer_len
                )));
            }
            if pending_offset != base_offset {
                self.tds_read_buffer
                    .working_buffer
                    .copy_within(pending_offset..src_end, base_offset);
            }
            self.tds_read_buffer.pending_bytes = 0;
            self.tds_read_buffer.pending_bytes_offset = 0;
        }
        Ok(bytes_available)
    }

    /// Finalizes the packet at `base_offset` once `bytes_available` covers the full size
    /// declared by its length header.
    ///
    /// Returns `Ok(None)` when fewer than a header's worth of bytes are available yet, or the
    /// header is present but `bytes_available` doesn't yet cover the declared `packet_size`
    /// (caller must read more before retrying). Returns `Ok(Some(packet_size))` once the
    /// packet is complete: sets `end_of_message` from the packet's status flags and records
    /// any bytes beyond `packet_size` as pending for the next packet. Returns `Err` for a
    /// malformed, oversized, or out-of-bounds length header.
    fn complete_tds_packet_if_available(
        &mut self,
        base_offset: usize,
        bytes_available: usize,
    ) -> TdsResult<Option<usize>> {
        if bytes_available < PacketWriter::PACKET_HEADER_SIZE {
            return Ok(None);
        }

        let length_from_packet_header = BigEndian::read_u16(
            &self.tds_read_buffer.working_buffer[base_offset + 2..base_offset + 4],
        );
        let packet_size = usize::from(length_from_packet_header);
        if packet_size < PacketWriter::PACKET_HEADER_SIZE {
            return Err(crate::error::Error::ProtocolError(format!(
                "Invalid TDS packet length {}: must be at least {} bytes (header size)",
                packet_size,
                PacketWriter::PACKET_HEADER_SIZE
            )));
        }
        if packet_size > self.tds_read_buffer.max_packet_size {
            return Err(crate::error::Error::ProtocolError(format!(
                "TDS packet length {} exceeds negotiated max packet size {}",
                packet_size, self.tds_read_buffer.max_packet_size
            )));
        }
        let buffer_len = self.tds_read_buffer.working_buffer.len();
        if base_offset.saturating_add(packet_size) > buffer_len {
            return Err(crate::error::Error::ProtocolError(format!(
                "TDS packet length {} at offset {} exceeds buffer capacity {}",
                packet_size, base_offset, buffer_len
            )));
        }
        if bytes_available < packet_size {
            return Ok(None);
        }

        let is_end_of_message = self.tds_read_buffer.working_buffer[base_offset + 1]
            & PacketStatusFlags::Eom as u8
            != 0;
        if packet_size == PacketWriter::PACKET_HEADER_SIZE && !is_end_of_message {
            return Err(crate::error::Error::ProtocolError(
                "Received a payload-free TDS packet that is not end-of-message".to_string(),
            ));
        }
        self.tds_read_buffer.end_of_message = is_end_of_message;
        if let Some(TransportIo::Smp(smp)) = self.stream.as_mut() {
            smp.note_packet_framed(is_end_of_message);
        }
        if is_end_of_message {
            self.smp_response_owed = false;
            self.smp_request.withdrawal_owed = false;
        }

        let extra_bytes = bytes_available - packet_size;
        if extra_bytes > 0 {
            self.tds_read_buffer.pending_bytes = extra_bytes;
            self.tds_read_buffer.pending_bytes_offset = base_offset + packet_size;
        } else {
            self.tds_read_buffer.pending_bytes = 0;
            self.tds_read_buffer.pending_bytes_offset = 0;
        }

        event!(
            tracing::Level::DEBUG,
            "Received packet of size: {:?}",
            packet_size
        );
        use pretty_hex::PrettyHex;
        event!(
            tracing::Level::DEBUG,
            "Packet content: {:?}",
            &mut self.tds_read_buffer.working_buffer[base_offset..base_offset + packet_size]
                .hex_dump()
        );
        Ok(Some(packet_size))
    }

    /// Records an in-progress, not-yet-complete packet's read position so the next call to
    /// `try_get_new_tds_packet` resumes appending at `base_offset` with `bytes_available`
    /// bytes already collected, instead of restarting.
    ///
    /// Debug-asserts that no pending bytes were already parked, since a fresh partial read
    /// must never overwrite an unconsumed parked range.
    fn park_partial_packet(&mut self, base_offset: usize, bytes_available: usize) {
        debug_assert_eq!(self.tds_read_buffer.pending_bytes, 0);
        self.tds_read_buffer.pending_bytes = bytes_available;
        self.tds_read_buffer.pending_bytes_offset = base_offset;
    }

    /// Non-blocking probe for a complete TDS packet.
    ///
    /// A no-op waker makes `Poll::Pending` terminal for this probe, so callers
    /// must treat `Ok(None)` as "not ready" and ultimately fall back to
    /// `get_new_tds_packet`, which registers a real waker. The `&mut self`
    /// receiver prevents this poll from replacing a parked async reader's waker.
    #[cfg(test)]
    fn try_get_new_tds_packet(&mut self) -> TdsResult<Option<usize>> {
        self.poll_new_tds_packet(&mut Context::from_waker(Waker::noop()), false)
    }

    /// Polls for a complete TDS packet. A packet only partly read is parked on
    /// `Pending`, so the next poll or read resumes it and dropping the poller in
    /// between loses nothing. Without `wait` (the synchronous probe) an `[MC-SMP]`
    /// session registers nothing for `Pending`.
    fn poll_new_tds_packet(
        &mut self,
        context: &mut Context<'_>,
        wait: bool,
    ) -> TdsResult<Option<usize>> {
        let mut budget = MAX_INLINE_FRAMES;
        self.poll_new_tds_packet_with_budget(context, wait, &mut budget)
    }

    /// Like [`Self::poll_new_tds_packet`], drawing all `[MC-SMP]` session reads
    /// in this outer poll from the caller's shared `budget`.
    fn poll_new_tds_packet_with_budget(
        &mut self,
        context: &mut Context<'_>,
        wait: bool,
        budget: &mut usize,
    ) -> TdsResult<Option<usize>> {
        let base_offset = self.tds_read_buffer.buffer_length;
        let mut bytes_available = self.move_pending_packet_bytes(base_offset)?;

        loop {
            if let Some(packet_size) =
                self.complete_tds_packet_if_available(base_offset, bytes_available)?
            {
                return Ok(Some(packet_size));
            }

            let io = self.stream.as_mut().ok_or_else(|| {
                crate::error::Error::ConnectionClosed(
                    "Cannot read TDS packet: connection has been closed".to_string(),
                )
            })?;
            let dst = read_room(
                &mut self.tds_read_buffer.working_buffer,
                base_offset + bytes_available,
            )?;
            let read = match io {
                TransportIo::Direct(stream) => {
                    let mut read_buffer = ReadBuf::new(dst);
                    match Pin::new(stream).poll_read(context, &mut read_buffer) {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(Err(error)) => {
                            self.set_known_dead();
                            return Err(error.into());
                        }
                        Poll::Ready(Ok(())) => Poll::Ready(read_buffer.filled().len()),
                    }
                }
                TransportIo::Smp(smp) => match smp.poll_read(context, dst, wait, budget) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Err(error)) => {
                        if smp.session.is_dead() {
                            self.set_known_dead();
                        }
                        return Err(error);
                    }
                    Poll::Ready(Ok(bytes_read)) => Poll::Ready(bytes_read),
                },
            };
            match read {
                Poll::Pending => {
                    self.park_partial_packet(base_offset, bytes_available);
                    return Ok(None);
                }
                Poll::Ready(0) => return Err(self.closed_mid_packet(bytes_available)),
                Poll::Ready(bytes_read) => bytes_available += bytes_read,
            }
        }
    }

    /// The error for a stream that ended `bytes_available` bytes into a TDS
    /// packet, which leaves the transport dead.
    fn closed_mid_packet(&mut self, bytes_available: usize) -> crate::error::Error {
        self.set_known_dead();
        let section = if bytes_available < PacketWriter::PACKET_HEADER_SIZE {
            "header"
        } else {
            "payload"
        };
        crate::error::Error::ConnectionClosed(format!(
            "Connection closed by server while reading TDS packet {section}"
        ))
    }

    async fn get_new_tds_packet(&mut self) -> TdsResult<usize> {
        if matches!(self.stream, Some(TransportIo::Smp(_))) {
            // One outer `poll_fn` gives each poll of this future a single shared
            // `MAX_INLINE_FRAMES` budget via `poll_new_tds_packet`, and parks any
            // partial packet on `Pending` so dropping mid-packet loses nothing.
            let mut read_wait = SmpReadWait::default();
            return poll_fn(|cx| match self.poll_new_tds_packet(cx, true) {
                Ok(Some(packet_size)) => Poll::Ready(Ok(packet_size)),
                Ok(None) => {
                    if let Some(TransportIo::Smp(smp)) = self.stream.as_ref() {
                        read_wait.arm(&smp.session);
                    }
                    Poll::Pending
                }
                Err(error) => Poll::Ready(Err(error)),
            })
            .await;
        }
        let base_offset = self.tds_read_buffer.buffer_length;
        let mut bytes_available = self.move_pending_packet_bytes(base_offset)?;

        loop {
            if let Some(packet_size) =
                self.complete_tds_packet_if_available(base_offset, bytes_available)?
            {
                return Ok(packet_size);
            }

            let io = self.stream.as_mut().ok_or_else(|| {
                crate::error::Error::ConnectionClosed(
                    "Cannot read TDS packet: connection has been closed".to_string(),
                )
            })?;
            // Parked across the read as the poll path parks on `Pending`: a caller
            // dropping this future between two reads of one packet leaves its first
            // part for the next read, which a settlement draining packet by packet
            // relies on. Framing the packet replaces the park.
            self.tds_read_buffer.pending_bytes = bytes_available;
            self.tds_read_buffer.pending_bytes_offset = base_offset;
            let dst = read_room(
                &mut self.tds_read_buffer.working_buffer,
                base_offset + bytes_available,
            )?;
            let bytes_read = match io {
                TransportIo::Direct(stream) => match stream.read(dst).await {
                    Ok(bytes_read) => bytes_read,
                    Err(error) => {
                        self.set_known_dead();
                        return Err(error.into());
                    }
                },
                TransportIo::Smp(_) => unreachable!("SMP reads use poll_new_tds_packet above"),
            };
            if bytes_read == 0 {
                return Err(self.closed_mid_packet(bytes_available));
            }
            bytes_available += bytes_read;
        }
    }

    /// Sends ATTENTION and drains to the acknowledgement, both under a single
    /// `attention_timeout` deadline.
    ///
    /// The send is bounded too. Writing the packet parks until the socket
    /// accepts it, so a peer that has stopped reading stalls the send and the
    /// acknowledgement deadline would never be armed. The drain gets whatever
    /// the send left of the deadline.
    ///
    /// Anything other than an acknowledgement leaves the stream parked at an
    /// unknown point, so every such outcome marks the connection known-dead
    /// here. Callers can then ignore the return value and still not reuse a
    /// connection with an ATTENTION outstanding on it.
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - Attention acknowledged by server
    /// * `Ok(false)` - The bound elapsed, sending or waiting
    /// * `Err(_)` - Error sending attention or reading the response
    async fn send_attention_and_wait(
        &mut self,
        parser_context: &ParserContext,
        attention_timeout: Duration,
    ) -> TdsResult<bool> {
        self.attention_settlement = None;
        let deadline = Instant::now() + attention_timeout;
        match timeout_at(deadline, self.cancel_read_stream()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.set_known_dead();
                return Err(e);
            }
            Err(_elapsed) => {
                // A stalled write leaves a partial packet on the wire, so the
                // stream can never be resynchronised.
                warn!(
                    timeout = ?attention_timeout,
                    "Timed out sending the attention packet; marking the connection dead"
                );
                self.set_known_dead();
                return Ok(false);
            }
        }

        match self
            .wait_for_attention_ack(parser_context, None, deadline)
            .await
        {
            Ok(true) => Ok(true),
            Ok(false) => {
                warn!(
                    timeout = ?attention_timeout,
                    "Attention went unacknowledged within the bound; marking the connection dead"
                );
                self.set_known_dead();
                Ok(false)
            }
            Err(e) => {
                self.set_known_dead();
                Err(e)
            }
        }
    }

    /// Wait for attention acknowledgment from server until `deadline`.
    ///
    /// Reads tokens until a DONE token with the ATTN flag arrives, discarding
    /// everything else the server was still sending.
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - Attention acknowledged by server
    /// * `Ok(false)` - `deadline` passed before the acknowledgement
    /// * `Err(_)` - Error reading response
    async fn wait_for_attention_ack(
        &mut self,
        parser_context: &ParserContext,
        first_token: Option<Tokens>,
        deadline: Instant,
    ) -> TdsResult<bool> {
        let start = Instant::now();

        match timeout_at(
            deadline,
            self.drain_to_attention_ack(parser_context, first_token),
        )
        .await
        {
            Ok(Ok(settlement)) => {
                // The acknowledgement ends its message, but packets may still
                // frame it; left unread, their end of message would be taken for
                // the next request's.
                if !self.tds_read_buffer.end_of_message {
                    self.drain_unparsed(deadline, UnparsedEnd::FramingTail)
                        .await?;
                }
                self.attention_settlement = Some(Box::new(settlement));
                self.note_attention_acknowledged();
                debug!("Attention ACK received after {:?}", start.elapsed());
                Ok(true)
            }
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => {
                debug!("Attention ACK timeout after {:?}", start.elapsed());
                Ok(false)
            }
        }
    }

    /// Seeds drain decoding from the parser state active when interruption occurred.
    fn attention_drain_context(&self, parser_context: &ParserContext) -> AttentionDrainContext {
        match parser_context {
            ParserContext::ColumnMetadata(metadata, _) => AttentionDrainContext {
                metadata: Some(Arc::clone(metadata)),
                column_encryption_supported: self.column_encryption_supported,
            },
            ParserContext::ColumnEncryption(enabled) => AttentionDrainContext {
                metadata: None,
                column_encryption_supported: *enabled,
            },
            ParserContext::None(()) => AttentionDrainContext {
                // None is reserved for DONE-only responses. Any path that may
                // encounter COLMETADATA must supply its encryption setting,
                // which also refreshes this cache before later DONE-only reads.
                metadata: None,
                column_encryption_supported: self.column_encryption_supported,
            },
        }
    }

    /// Advances drain metadata and records client-visible control tokens.
    ///
    /// Returns true only for a final DONE-family ATTN. [MS-TDS: DONE] defines
    /// `DONE_MORE` as non-final with subsequent data streams to follow; stopping
    /// there would leave those streams unread rather than realign the connection.
    ///
    /// [MS-TDS: DONE]: https://learn.microsoft.com/openspecs/windows_protocols/ms-tds/3c06f110-98bd-4d5b-b836-b1ba66452cb7
    fn apply_attention_token(
        context: &mut AttentionDrainContext,
        settlement: &mut AttentionSettlement,
        token: Tokens,
    ) -> bool {
        match token {
            Tokens::ColMetadata(metadata) => {
                context.metadata = Some(Arc::new(metadata));
                false
            }
            Tokens::Row(_) => false,
            // Result-set metadata for a cancelled result; the client never
            // replays it, so retaining it would only count toward the limit.
            Tokens::DataClassification(_) => false,
            Tokens::Done(done) => {
                let acknowledged = done.status.contains(DoneStatus::ATTN) && !done.has_more();
                context.metadata = None;
                settlement.push(Tokens::Done(done));
                acknowledged
            }
            Tokens::DoneProc(done) => {
                let acknowledged = done.status.contains(DoneStatus::ATTN) && !done.has_more();
                context.metadata = None;
                settlement.push(Tokens::DoneProc(done));
                acknowledged
            }
            Tokens::DoneInProc(done) => {
                let acknowledged = done.status.contains(DoneStatus::ATTN) && !done.has_more();
                context.metadata = None;
                settlement.push(Tokens::DoneInProc(done));
                acknowledged
            }
            token => {
                settlement.push(token);
                false
            }
        }
    }

    /// Finishes a partially decoded row without materializing its remaining columns.
    ///
    /// Reaching the row boundary is required before token-oriented ATTENTION
    /// draining can resume safely.
    async fn discard_paused_row(&mut self, pause_state: RowPauseState) -> TdsResult<()> {
        let mut writer = crate::datatypes::row_writer::DiscardRowWriter;
        match resume_row_into_internal(self, pause_state, ColumnPolicy::SkipAll, &mut writer)
            .await?
        {
            RowReadResult::RowWritten => Ok(()),
            RowReadResult::RowPaused(_) | RowReadResult::PlpPaused(_) => {
                Err(crate::error::Error::ProtocolError(
                    "Attention drain paused while discarding a row".to_string(),
                ))
            }
            RowReadResult::Token(_) => Err(crate::error::Error::ProtocolError(
                "Attention drain reached a control token inside a row".to_string(),
            )),
        }
    }

    /// Discards an owned paused PLP value and then the rest of its row.
    ///
    /// PLP chunk framing must be consumed before the drain can recognize later
    /// row or DONE tokens.
    async fn discard_paused_plp(&mut self, mut plp_state: PlpPauseState) -> TdsResult<()> {
        let mut buffer = vec![0u8; 8192];
        while !plp_state.reached_end() {
            let read = read_active_plp_bytes_internal(self, &mut plp_state, &mut buffer).await?;
            if read == 0 && !plp_state.reached_end() {
                return Err(crate::error::Error::ProtocolError(
                    "Attention drain made no progress while discarding a PLP value".to_string(),
                ));
            }
        }
        self.discard_paused_row(plp_state.row_pause_state).await
    }

    /// Discards a caller-owned active PLP value and completes its containing row.
    ///
    /// This variant is needed when cancellation interrupts incremental PLP
    /// delivery and the pause state must remain available to the caller.
    async fn discard_active_plp(&mut self, plp_state: &mut PlpPauseState) -> TdsResult<()> {
        let mut buffer = vec![0u8; 8192];
        while !plp_state.reached_end() {
            let read = read_active_plp_bytes_internal(self, plp_state, &mut buffer).await?;
            if read == 0 && !plp_state.reached_end() {
                return Err(crate::error::Error::ProtocolError(
                    "Attention drain made no progress while discarding an active PLP value"
                        .to_string(),
                ));
            }
        }
        self.discard_paused_row(plp_state.row_pause_state.clone())
            .await
    }

    /// Converts any completed row-parser outcome into an optional first control token.
    ///
    /// Paused row and PLP outcomes are finished here so every variant reaches
    /// the token boundary expected by the acknowledgement drain.
    async fn discard_interrupted_row_result(
        &mut self,
        result: RowReadResult,
    ) -> TdsResult<Option<Tokens>> {
        match result {
            RowReadResult::RowWritten => Ok(None),
            RowReadResult::Token(token) => Ok(Some(token)),
            RowReadResult::RowPaused(pause_state) => {
                self.discard_paused_row(pause_state).await?;
                Ok(None)
            }
            RowReadResult::PlpPaused(plp_state) => {
                self.discard_paused_plp(plp_state).await?;
                Ok(None)
            }
        }
    }

    /// Settles a completed row-parser result, then drains to DONE_ATTN.
    ///
    /// The shared deadline prevents row completion from extending the
    /// cancellation bound.
    async fn wait_for_attention_after_row_result(
        &mut self,
        parser_context: &ParserContext,
        result: RowReadResult,
        deadline: Instant,
    ) -> TdsResult<bool> {
        let first_token =
            match timeout_at(deadline, self.discard_interrupted_row_result(result)).await {
                Ok(result) => result?,
                Err(_) => return Ok(false),
            };
        self.wait_for_attention_ack(parser_context, first_token, deadline)
            .await
    }

    /// Finishes a positioned row header, then drains to DONE_ATTN.
    ///
    /// A header can leave the reader inside a row, so token draining cannot
    /// start until that row has been discarded.
    async fn wait_for_attention_after_row_header(
        &mut self,
        parser_context: &ParserContext,
        header: RowHeader,
        deadline: Instant,
    ) -> TdsResult<bool> {
        let first_token = match header {
            RowHeader::Positioned(pause_state) => {
                match timeout_at(deadline, self.discard_paused_row(pause_state)).await {
                    Ok(result) => result?,
                    Err(_) => return Ok(false),
                }
                None
            }
            RowHeader::Token(token) => Some(token),
        };
        self.wait_for_attention_ack(parser_context, first_token, deadline)
            .await
    }

    /// Finishes an interrupted incremental PLP read, then drains to DONE_ATTN.
    ///
    /// The active PLP and the rest of its row must be consumed before control
    /// tokens are parseable again.
    async fn wait_for_attention_after_plp(
        &mut self,
        parser_context: &ParserContext,
        plp_state: &mut PlpPauseState,
        deadline: Instant,
    ) -> TdsResult<bool> {
        match timeout_at(deadline, self.discard_active_plp(plp_state)).await {
            Ok(result) => result?,
            Err(_) => return Ok(false),
        }
        self.wait_for_attention_ack(parser_context, None, deadline)
            .await
    }

    /// Reads and discards complete rows and control tokens until DONE_ATTN.
    ///
    /// The caller preserves any parser future that was active when cancellation
    /// won, so this starts at a proven token boundary. Current metadata seeds the
    /// row parser, and later COLMETADATA tokens replace it for queued result sets.
    async fn drain_to_attention_ack(
        &mut self,
        parser_context: &ParserContext,
        first_token: Option<Tokens>,
    ) -> TdsResult<AttentionSettlement> {
        let mut context = self.attention_drain_context(parser_context);
        let mut settlement = AttentionSettlement::default();

        if let Some(token) = first_token
            && Self::apply_attention_token(&mut context, &mut settlement, token)
        {
            return Ok(settlement);
        }

        loop {
            if let Some(metadata) = context.metadata.as_ref().cloned() {
                let parser_context = ParserContext::ColumnMetadata(metadata, None);
                let mut writer = crate::datatypes::row_writer::DiscardRowWriter;
                let mut nbc_bitmap_scratch = self.nbc_bitmap_scratch.take();
                let result = receive_row_into_internal(
                    self,
                    &*PARSER_REGISTRY,
                    &parser_context,
                    ColumnPolicy::SkipAll,
                    &mut writer,
                    &mut nbc_bitmap_scratch,
                )
                .await;
                self.nbc_bitmap_scratch = nbc_bitmap_scratch;

                if let Some(token) = self.discard_interrupted_row_result(result?).await?
                    && Self::apply_attention_token(&mut context, &mut settlement, token)
                {
                    return Ok(settlement);
                }
                continue;
            }

            let parser_context =
                ParserContext::ColumnEncryption(context.column_encryption_supported);
            let token = receive_token_internal(self, &*PARSER_REGISTRY, &parser_context).await?;
            if Self::apply_attention_token(&mut context, &mut settlement, token) {
                return Ok(settlement);
            }
        }
    }
}

#[async_trait]
impl TransportSslHandler for NetworkTransport {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        self.enable_ssl_internal().await
    }

    async fn disable_ssl(&mut self) -> TdsResult<()> {
        if self.encryption_setting == EncryptionSetting::Strict {
            return Err(crate::error::Error::from(Error::new(
                std::io::ErrorKind::InvalidInput,
                "Under strict mode the client must communicate over TLS",
            )));
        }

        self.disable_ssl_internal().await
    }
}

impl TdsPacketReader for NetworkTransport {
    #[inline]
    fn buffered_slice(&self) -> &[u8] {
        self.tds_read_buffer.get_buffered_slice()
    }

    fn negotiated_data_classification_version(&self) -> Option<DataClassificationVersion> {
        self.data_classification_version
    }

    fn reset_reader(&mut self) {
        // Callers reset before starting a new message, so the buffer is
        // expected to be fully consumed. Log a violation instead of asserting:
        // `buffer_length` comes from the packet header the peer sent, so a
        // malformed or truncated response must not be able to abort the
        // process. Discarding the leftover bytes is what a reset means, so the
        // outcome is the same either way.
        let unread = self
            .tds_read_buffer
            .buffer_length
            .saturating_sub(self.tds_read_buffer.buffer_position);
        if unread > 0 {
            warn!(
                unread_bytes = unread,
                "Discarding unread bytes while resetting the packet reader"
            );
        }
        self.tds_read_buffer
            .change_packet_size(NetworkReader::packet_size(self));
        self.tds_read_buffer.reset_to_length(0);
    }

    #[inline(always)]
    fn try_read_byte(&mut self) -> Option<u8> {
        self.tds_read_buffer.try_read_byte()
    }

    #[inline(always)]
    fn try_read_int16(&mut self) -> Option<i16> {
        self.tds_read_buffer.try_read_int16()
    }

    #[inline(always)]
    fn try_read_uint16(&mut self) -> Option<u16> {
        self.tds_read_buffer.try_read_uint16()
    }

    #[inline(always)]
    fn try_read_slice(&mut self, length: usize) -> Option<&[u8]> {
        self.tds_read_buffer.try_read_slice(length)
    }

    #[inline]
    fn note_response_done(&mut self) {
        self.smp_request.response_done = true;
    }

    #[inline(always)]
    fn try_read_uint24(&mut self) -> Option<u32> {
        self.tds_read_buffer.try_read_uint24()
    }

    #[inline(always)]
    fn try_read_int32(&mut self) -> Option<i32> {
        self.tds_read_buffer.try_read_int32()
    }

    #[inline(always)]
    fn try_read_uint32(&mut self) -> Option<u32> {
        self.tds_read_buffer.try_read_uint32()
    }

    #[inline(always)]
    fn try_read_uint40(&mut self) -> Option<u64> {
        self.tds_read_buffer.try_read_uint40()
    }

    #[inline(always)]
    fn try_read_int64(&mut self) -> Option<i64> {
        self.tds_read_buffer.try_read_int64()
    }

    #[inline(always)]
    fn try_read_float32(&mut self) -> Option<f32> {
        self.tds_read_buffer.try_read_float32()
    }

    #[inline(always)]
    fn try_read_float64(&mut self) -> Option<f64> {
        self.tds_read_buffer.try_read_float64()
    }

    async fn read_byte(&mut self) -> TdsResult<u8> {
        loop {
            if let Some(value) = self.try_read_byte() {
                return Ok(value);
            }
            self.refill_for(1).await?;
        }
    }

    async fn read_int16_big_endian(&mut self) -> TdsResult<i16> {
        while !self.tds_read_buffer.do_we_have_enough_data(2) {
            self.refill_for(2).await?;
        }
        let result = BigEndian::read_i16(self.tds_read_buffer.get_slice());
        self.tds_read_buffer.consume_bytes(2)?;
        Ok(result)
    }
    async fn read_int32_big_endian(&mut self) -> TdsResult<i32> {
        while !self.tds_read_buffer.do_we_have_enough_data(4) {
            self.refill_for(4).await?;
        }
        let result = BigEndian::read_i32(self.tds_read_buffer.get_slice());
        self.tds_read_buffer.consume_bytes(4)?;
        Ok(result)
    }

    async fn read_uint40(&mut self) -> TdsResult<u64> {
        loop {
            if let Some(value) = self.try_read_uint40() {
                return Ok(value);
            }
            self.refill_for(5).await?;
        }
    }

    async fn read_float32(&mut self) -> TdsResult<f32> {
        loop {
            if let Some(value) = self.try_read_float32() {
                return Ok(value);
            }
            self.refill_for(4).await?;
        }
    }
    async fn read_float64(&mut self) -> TdsResult<f64> {
        loop {
            if let Some(value) = self.try_read_float64() {
                return Ok(value);
            }
            self.refill_for(8).await?;
        }
    }
    async fn read_int16(&mut self) -> TdsResult<i16> {
        loop {
            if let Some(value) = self.try_read_int16() {
                return Ok(value);
            }
            self.refill_for(2).await?;
        }
    }
    async fn read_uint16(&mut self) -> TdsResult<u16> {
        loop {
            if let Some(value) = self.try_read_uint16() {
                return Ok(value);
            }
            self.refill_for(2).await?;
        }
    }
    async fn read_uint24(&mut self) -> TdsResult<u32> {
        loop {
            if let Some(value) = self.try_read_uint24() {
                return Ok(value);
            }
            self.refill_for(3).await?;
        }
    }

    async fn read_int32(&mut self) -> TdsResult<i32> {
        loop {
            if let Some(value) = self.try_read_int32() {
                return Ok(value);
            }
            self.refill_for(4).await?;
        }
    }

    async fn read_uint32(&mut self) -> TdsResult<u32> {
        loop {
            if let Some(value) = self.try_read_uint32() {
                return Ok(value);
            }
            self.refill_for(4).await?;
        }
    }
    async fn read_int64(&mut self) -> TdsResult<i64> {
        loop {
            if let Some(value) = self.try_read_int64() {
                return Ok(value);
            }
            self.refill_for(8).await?;
        }
    }
    async fn read_uint64(&mut self) -> TdsResult<u64> {
        while !self.tds_read_buffer.do_we_have_enough_data(8) {
            self.refill_for(8).await?;
        }
        let result = LittleEndian::read_u64(self.tds_read_buffer.get_slice());
        self.tds_read_buffer.consume_bytes(8)?;
        Ok(result)
    }

    async fn read_bytes(&mut self, buffer: &mut [u8]) -> TdsResult<usize> {
        let mut total_read = 0;
        let mut length_to_read = buffer.len();
        let mut offset = 0;
        let mut empty_messages = 0u32;
        while length_to_read > 0 {
            if self.value_truncated_by_message_end(total_read > 0, length_to_read) {
                return Err(Self::past_end_of_message_error(
                    length_to_read,
                    self.tds_read_buffer.get_remaining_byte_count(),
                ));
            }
            if !self
                .tds_read_buffer
                .do_we_have_enough_data(min(self.tds_read_buffer.max_packet_size, length_to_read))
            {
                self.read_tds_packet().await?;
            }
            let available = self.tds_read_buffer.get_remaining_byte_count();

            // We can read the minimum of what is available, or the actual length needed or the packet size.
            let to_read = min(
                available,
                min(length_to_read, self.tds_read_buffer.max_packet_size - 8),
            );

            if to_read == 0 {
                if !self.tds_read_buffer.end_of_message {
                    return Err(Self::no_progress_error(length_to_read));
                }
                if total_read > 0 {
                    return Err(Self::past_end_of_message_error(length_to_read, available));
                }
                // Nothing of this value has been read yet, so the empty
                // end-of-message packet belongs to the previous message rather
                // than truncating this read. Refill and carry on, matching what
                // the scalar readers do at the same boundary. Only so many in a
                // row can be legitimate; past that nothing is advancing.
                empty_messages += 1;
                if empty_messages > Self::MAX_CONSECUTIVE_EMPTY_MESSAGES {
                    return Err(Self::stalled_on_empty_messages_error(length_to_read));
                }
                continue;
            }

            // Copy from self.working_buffer to buffer from self.buffer_position to offset.
            buffer[offset..offset + to_read].copy_from_slice(
                &self.tds_read_buffer.working_buffer[self.tds_read_buffer.buffer_position
                    ..self.tds_read_buffer.buffer_position + to_read],
            );
            offset += to_read;
            length_to_read -= to_read;
            total_read += to_read;

            self.tds_read_buffer.consume_bytes(to_read)?;
        }
        Ok(total_read)
    }

    async fn read_bytes_uninit(
        &mut self,
        buffer: &mut [std::mem::MaybeUninit<u8>],
    ) -> TdsResult<usize> {
        let mut total_read = 0;
        let mut length_to_read = buffer.len();
        let mut offset = 0;
        let mut empty_messages = 0u32;
        while length_to_read > 0 {
            if self.value_truncated_by_message_end(total_read > 0, length_to_read) {
                return Err(Self::past_end_of_message_error(
                    length_to_read,
                    self.tds_read_buffer.get_remaining_byte_count(),
                ));
            }
            if !self
                .tds_read_buffer
                .do_we_have_enough_data(min(self.tds_read_buffer.max_packet_size, length_to_read))
            {
                self.read_tds_packet().await?;
            }
            let available = self.tds_read_buffer.get_remaining_byte_count();
            let to_read = min(
                available,
                min(length_to_read, self.tds_read_buffer.max_packet_size - 8),
            );

            if to_read == 0 {
                if !self.tds_read_buffer.end_of_message {
                    return Err(Self::no_progress_error(length_to_read));
                }
                if total_read > 0 {
                    return Err(Self::past_end_of_message_error(length_to_read, available));
                }
                empty_messages += 1;
                if empty_messages > Self::MAX_CONSECUTIVE_EMPTY_MESSAGES {
                    return Err(Self::stalled_on_empty_messages_error(length_to_read));
                }
                continue;
            }

            let source = &self.tds_read_buffer.working_buffer[self.tds_read_buffer.buffer_position
                ..self.tds_read_buffer.buffer_position + to_read];
            // SAFETY: `source` and the destination are valid for `to_read`
            // non-overlapping bytes. Writing initializes those destination elements.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    source.as_ptr(),
                    buffer.as_mut_ptr().cast::<u8>().add(offset),
                    to_read,
                );
            }
            offset += to_read;
            length_to_read -= to_read;
            total_read += to_read;
            self.tds_read_buffer.consume_bytes(to_read)?;
        }
        Ok(total_read)
    }

    async fn read_u8_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        let length: u8 = self.read_byte().await?;
        let mut result: Vec<u8> = vec![0; length as usize];
        self.read_bytes(&mut result[0..]).await?;
        Ok(result)
    }

    async fn read_u16_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        let length: u16 = self.read_uint16().await?;
        let mut result: Vec<u8> = vec![0; length as usize];
        self.read_bytes(&mut result[0..]).await?;
        Ok(result)
    }

    async fn read_varchar_u16_length(&mut self) -> TdsResult<Option<String>> {
        let length: u16 = self.read_uint16().await?;
        if length == LENGTH_NULL {
            return Ok(None);
        }

        let string = self
            .read_unicode_with_byte_length((length as usize) << 1)
            .await?;
        Ok(Some(string))
    }

    async fn read_varchar_u8_length(&mut self) -> TdsResult<String> {
        let length: u8 = self.read_byte().await?;
        let string = self
            .read_unicode_with_byte_length((length as usize) << 1)
            .await?;
        Ok(string)
    }
    async fn read_unicode(&mut self, string_length: usize) -> TdsResult<String> {
        let result = self
            .read_unicode_with_byte_length(string_length * 2)
            .await?;
        Ok(result)
    }
    async fn read_unicode_with_byte_length(&mut self, byte_length: usize) -> TdsResult<String> {
        let mut byte_buffer: Vec<u8> = vec![0; byte_length];
        let _ = self.read_bytes(&mut byte_buffer[0..]).await?;

        // TODO: This smells like a performance problem. We are copy from a u8 vector to u16.
        // We will revisit this and fix it. Needs some rust research.
        let mut u16_buffer = Vec::with_capacity(byte_buffer.len() / 2);
        for chunk in byte_buffer.chunks(2) {
            let value = u16::from_le_bytes([chunk[0], chunk[1]]);
            u16_buffer.push(value);
        }
        // Convert byte_buffer to a unicode string
        let string =
            String::from_utf16(&u16_buffer).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        Ok(string)
    }

    async fn skip_bytes(&mut self, skip_count: usize) -> TdsResult<()> {
        let mut length_to_read = skip_count;
        let mut empty_messages = 0u32;
        while length_to_read > 0 {
            let skipped_any = length_to_read < skip_count;
            if self.value_truncated_by_message_end(skipped_any, length_to_read) {
                return Err(Self::past_end_of_message_error(
                    length_to_read,
                    self.tds_read_buffer.get_remaining_byte_count(),
                ));
            }
            if !self.tds_read_buffer.do_we_have_enough_data(min(
                self.tds_read_buffer.max_packet_size - 8,
                length_to_read,
            )) {
                self.read_tds_packet().await?;
            }
            let available = self.tds_read_buffer.get_remaining_byte_count();

            // We can read the minimum of what is available, or the actual length needed or the packet size.
            let to_read = min(
                available,
                min(length_to_read, self.tds_read_buffer.max_packet_size - 8),
            );

            if to_read == 0 {
                if !self.tds_read_buffer.end_of_message {
                    return Err(Self::no_progress_error(length_to_read));
                }
                if skipped_any {
                    return Err(Self::past_end_of_message_error(length_to_read, available));
                }
                empty_messages += 1;
                if empty_messages > Self::MAX_CONSECUTIVE_EMPTY_MESSAGES {
                    return Err(Self::stalled_on_empty_messages_error(length_to_read));
                }
                continue;
            }

            length_to_read -= to_read;
            self.tds_read_buffer.consume_bytes(to_read)?;
        }
        Ok(())
    }

    async fn cancel_read_stream(&mut self) -> TdsResult<()> {
        // This standalone path has no outstanding parser borrow, so it can use
        // the regular packet writer rather than a cloned SharedStream.
        let attention = AttentionRequest::new();
        let mut packet_writer = attention.create_packet_writer(self.as_writer(), None, None);
        attention.serialize(&mut packet_writer).await?;
        Ok(())
    }
}

impl NetworkTransport {
    /// Parses a buffered ROW/NBCROW header without refilling the network buffer.
    pub(crate) fn try_receive_row_header(
        &mut self,
        context: &ParserContext,
    ) -> TdsResult<Option<RowPauseState>> {
        let ParserContext::ColumnMetadata(metadata, decryptor) = context else {
            return Err(crate::error::Error::ProtocolError(
                "Expected ColumnMetadata in context for row decoding".to_string(),
            ));
        };
        let buffered = self.tds_read_buffer.get_buffered_slice();
        let Some(&token) = buffered.first() else {
            return Ok(None);
        };

        if token == TokenType::Row as u8 {
            self.tds_read_buffer.consume_bytes(1)?;
            return Ok(Some(RowPauseState {
                next_column_index: 0,
                metadata: Arc::clone(metadata),
                nbc_null_bitmap: None,
                decryptor: decryptor.clone(),
            }));
        }

        if token != TokenType::NbcRow as u8 {
            return Ok(None);
        }

        let bitmap_len = metadata.columns.len().div_ceil(8);
        let Some(bitmap_bytes) = buffered.get(1..1 + bitmap_len) else {
            return Ok(None);
        };
        let bitmap = if let Some(mut cached) = self.nbc_bitmap_scratch.take()
            && cached.len() == bitmap_len
            && let Some(buffer) = Arc::get_mut(&mut cached)
        {
            buffer.copy_from_slice(bitmap_bytes);
            self.nbc_bitmap_scratch = Some(Arc::clone(&cached));
            cached
        } else {
            let bitmap: Arc<[u8]> = Arc::from(bitmap_bytes);
            self.nbc_bitmap_scratch = Some(Arc::clone(&bitmap));
            bitmap
        };
        self.tds_read_buffer.consume_bytes(1 + bitmap_len)?;
        Ok(Some(RowPauseState {
            next_column_index: 0,
            metadata: Arc::clone(metadata),
            nbc_null_bitmap: Some(bitmap),
            decryptor: decryptor.clone(),
        }))
    }

    /// Decodes the next ordinary buffered column without consuming on a miss.
    #[cfg_attr(not(any(test, feature = "test-util", fuzzing)), allow(dead_code))]
    pub(crate) fn try_read_buffered_column(
        &mut self,
        pause_state: &RowPauseState,
        target: usize,
    ) -> TdsResult<Option<ColumnValues>> {
        if target != pause_state.next_column_index {
            return Ok(None);
        }
        let Some(metadata) = pause_state.metadata.columns.get(target) else {
            return Ok(None);
        };
        if pause_state
            .nbc_null_bitmap
            .as_ref()
            .is_some_and(|bitmap| bitmap[target / 8] & (1 << (target % 8)) != 0)
        {
            return Ok(Some(ColumnValues::Null));
        }
        if pause_state.decryptor.is_some() {
            return Ok(None);
        }

        let decoder = GenericDecoder::default();
        let Some((value, used)) =
            decoder.try_decode_buffered(self.tds_read_buffer.get_buffered_slice(), metadata)?
        else {
            return Ok(None);
        };
        self.tds_read_buffer.consume_bytes(used)?;
        Ok(Some(value))
    }

    /// Attempts to read `target`'s 8-byte PLP header from bytes already buffered in
    /// `tds_read_buffer`, consuming those bytes only on success.
    ///
    /// Returns `Ok(None)` when `target` has no column metadata, the header isn't fully
    /// buffered yet (not ready; retry once more bytes arrive), or the value is encrypted and
    /// not NULL. `Ok(Some(None))` means the column is SQL NULL. `Ok(Some(Some(stream)))`
    /// returns a [`PlpColumnStream`] positioned to read chunk payload via the buffered path.
    pub(crate) fn try_begin_buffered_plp(
        &mut self,
        pause_state: &RowPauseState,
        target: usize,
    ) -> TdsResult<Option<Option<PlpColumnStream>>> {
        let Some(metadata) = pause_state.metadata.columns.get(target) else {
            return Ok(None);
        };
        let Some((stream, used)) = PlpColumnStream::try_begin_buffered(
            metadata,
            self.tds_read_buffer.get_buffered_slice(),
        )?
        else {
            return Ok(None);
        };
        // The async reader rejects streaming an encrypted PLP value rather
        // than hand out its ciphertext. PLP_NULL is not encrypted.
        if stream.is_some() && metadata.crypto_metadata.is_some() {
            return Ok(None);
        }
        self.tds_read_buffer.consume_bytes(used)?;
        Ok(Some(stream))
    }

    /// Attempts to fully decode `target`'s known-length, single-chunk PLP column from bytes
    /// already buffered in `tds_read_buffer`, in one call, without leaving a resumable
    /// [`PlpColumnStream`] behind.
    ///
    /// See [`CompleteBufferedPlp`] for the exact outer/inner/tuple semantics of the result;
    /// `Ok(None)` also covers `target` having no column metadata or an encrypted value that
    /// is not NULL (left to the async reader), and a known-length header whose chunk isn't a
    /// single complete chunk (caller must fall back to `try_begin_buffered_plp` +
    /// `try_read_buffered_plp`).
    pub(crate) fn try_read_complete_buffered_plp_column(
        &mut self,
        pause_state: &RowPauseState,
        target: usize,
        out: &mut [u8],
    ) -> TdsResult<CompleteBufferedPlp> {
        let Some(metadata) = pause_state.metadata.columns.get(target) else {
            return Ok(None);
        };
        let buffered = self.tds_read_buffer.get_buffered_slice();
        let Some((stream, header_used)) = PlpColumnStream::try_begin_buffered(metadata, buffered)?
        else {
            return Ok(None);
        };
        let Some(mut stream) = stream else {
            self.tds_read_buffer.consume_bytes(header_used)?;
            return Ok(Some(None));
        };
        if metadata.crypto_metadata.is_some() {
            return Ok(None);
        }
        let Some(remaining) = buffered.get(header_used..) else {
            return Ok(None);
        };
        let Some((payload_used, written)) = stream.try_read_complete_buffered(remaining, out)?
        else {
            return Ok(None);
        };
        let total_used = header_used.checked_add(payload_used).ok_or_else(|| {
            crate::error::Error::ProtocolError("Buffered PLP byte count overflowed".to_string())
        })?;
        let known_total = stream.known_len();
        let total_read = stream.total_read();
        self.tds_read_buffer.consume_bytes(total_used)?;
        Ok(Some(Some((written, known_total, total_read))))
    }

    /// Continues reading payload for an in-progress buffered `plp_state`, pulling additional
    /// TDS packets via `try_read_tds_packet` (non-blocking) whenever the currently buffered
    /// bytes aren't enough.
    ///
    /// Returns `Ok(None)` once `try_read_tds_packet` reports no more data is available right
    /// now (not ready). Returns `Ok(Some(written))` with the number of payload bytes copied
    /// into `out` this call.
    pub(crate) fn try_read_buffered_plp(
        &mut self,
        plp_state: &mut PlpPauseState,
        out: &mut [u8],
    ) -> TdsResult<Option<usize>> {
        let mut budget = MAX_INLINE_FRAMES;
        loop {
            if let Some((used, written)) = plp_state
                .plp_stream
                .try_read_buffered(self.tds_read_buffer.get_buffered_slice(), out)?
            {
                self.tds_read_buffer.consume_bytes(used)?;
                return Ok(Some(written));
            }
            if !self.try_read_tds_packet_with_budget(&mut budget)? {
                return Ok(None);
            }
        }
    }

    /// Decodes consecutive buffered columns directly into `writer`.
    ///
    /// Returns `false` after preserving the partially advanced row state when
    /// the next value needs async continuation.
    #[cfg(test)]
    pub(crate) fn try_read_buffered_row_into<W: RowWriter + ?Sized>(
        &mut self,
        pause_state: &mut RowPauseState,
        writer: &mut W,
    ) -> TdsResult<bool> {
        self.try_read_buffered_row_prefix_into(pause_state, usize::MAX, writer)
    }

    /// Decodes consecutive buffered columns before `end_column` into `writer`.
    pub(crate) fn try_read_buffered_row_prefix_into<W: RowWriter + ?Sized>(
        &mut self,
        pause_state: &mut RowPauseState,
        end_column: usize,
        writer: &mut W,
    ) -> TdsResult<bool> {
        if pause_state.decryptor.is_some() {
            return Ok(false);
        }

        let decoder = GenericDecoder::default();
        let mut consumed = 0usize;
        // The index lives in a local and is stored back once: kept in the state,
        // each column's increment went through a pointer reloaded from the stack
        // (about 1% of a 600-column fetch's instructions).
        let mut next_column = pause_state.next_column_index;
        let outcome = {
            let buffered = self.tds_read_buffer.get_buffered_slice();
            let columns = &pause_state.metadata.columns;
            let null_bitmap = pause_state.nbc_null_bitmap.as_ref();
            let mut outcome = Ok(true);
            while next_column < end_column
                && let Some(metadata) = columns.get(next_column)
            {
                let col = next_column;
                if null_bitmap.is_some_and(|bitmap| bitmap[col / 8] & (1 << (col % 8)) != 0) {
                    writer.write_null(col);
                    next_column += 1;
                    continue;
                }

                let Some(remaining) = buffered.get(consumed..) else {
                    outcome = Err(crate::error::Error::ProtocolError(
                        "Buffered row decoder consumed past the available data".to_string(),
                    ));
                    break;
                };
                match decoder.try_decode_buffered_into(remaining, metadata, col, writer) {
                    Ok(Some(used)) => {
                        let Some(total) = consumed.checked_add(used) else {
                            outcome = Err(crate::error::Error::ProtocolError(
                                "Buffered row decoder byte count overflowed".to_string(),
                            ));
                            break;
                        };
                        consumed = total;
                        next_column += 1;
                    }
                    Ok(None) => {
                        outcome = Ok(false);
                        break;
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            outcome
        };
        pause_state.next_column_index = next_column;
        self.tds_read_buffer.consume_bytes(consumed)?;
        outcome.map(|complete| {
            complete
                && (next_column >= end_column || next_column >= pause_state.metadata.columns.len())
        })
    }

    pub(crate) async fn receive_token(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Tokens> {
        if let ParserContext::ColumnEncryption(enabled) = context {
            self.column_encryption_supported = *enabled;
        }
        self.attention_settlement = None;
        // A ready read also wins over a zero timeout in await_read_or_interrupt.
        // A pre-cancelled read must take its existing ATTENTION settlement path.
        if !cancel_handle.is_some_and(|handle| handle.cancel_token.is_cancelled())
            && let Some((token, consumed)) = crate::io::token_stream::buffered_control_token(
                self.tds_read_buffer.get_buffered_slice(),
            )
        {
            let token_type_byte = self.tds_read_buffer.get_buffered_slice()[0];
            log_received_token(&TokenType::try_from(token_type_byte)?, token_type_byte);
            self.tds_read_buffer.consume_bytes(consumed)?;
            if let Tokens::Done(done) | Tokens::DoneProc(done) = &token
                && done.ends_response()
            {
                self.note_response_done();
            }
            return Ok(token);
        }
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let outcome = {
            let mut read = std::pin::pin!(receive_token_internal(self, &*PARSER_REGISTRY, context));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        match completed {
            Ok(token) => match self
                .wait_for_attention_ack(context, Some(token), deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(
                        ?attention_error,
                        "Failed to settle an interrupted token read"
                    );
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(
                    ?attention_error,
                    "Failed to finish an interrupted token read"
                );
                self.set_known_dead();
            }
        }
        Err(*error)
    }

    /// Reads a DATACLASSIFICATION token when it is the next token, leaving any
    /// other token unread.
    ///
    /// SQL Server sends the token directly after the COLMETADATA it
    /// classifies, before the first row; SqlClient's `TdsParser.TryRun`
    /// likewise peeks for it right after COLMETADATA. `context` must carry
    /// that metadata so an interrupted read can skip the result set's rows
    /// while draining to DONE_ATTN. Nothing is read when the feature was not
    /// negotiated, which leaves an unexpected token to the parser's rejection.
    pub(crate) async fn receive_data_classification(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Option<DataClassificationMetadata>> {
        let Some(version) = self.data_classification_version else {
            return Ok(None);
        };
        self.attention_settlement = None;
        if !cancel_handle.is_some_and(|handle| handle.cancel_token.is_cancelled())
            && self
                .tds_read_buffer
                .get_buffered_slice()
                .first()
                .is_some_and(|&kind| kind != TokenType::DataClassification as u8)
        {
            return Ok(None);
        }
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let outcome = {
            let mut read = std::pin::pin!(receive_data_classification_internal(self, version));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        // Either way the reader stops on a token boundary: the classification
        // is consumed whole or nothing was consumed. It is discarded with the
        // rest of the cancelled response.
        match completed {
            Ok(_) => match self.wait_for_attention_ack(context, None, deadline).await {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(
                        ?attention_error,
                        "Failed to settle an interrupted classification read"
                    );
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(
                    ?attention_error,
                    "Failed to finish an interrupted classification read"
                );
                self.set_known_dead();
            }
        }
        Err(*error)
    }

    pub(crate) async fn receive_row_into<W>(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        plan: ColumnPolicy,
        writer: &mut W,
    ) -> TdsResult<RowReadResult>
    where
        W: RowWriter + Send + ?Sized,
    {
        // `self` is the packet reader, so the scratch slot has to be moved out
        // for the duration of the read and put back afterwards. The restore
        // below must stay unconditional, and no `?` may be introduced between
        // these two points: an early return would drop the cached bitmap and
        // silently cost an allocation on every subsequent row.
        self.attention_settlement = None;
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let mut nbc_bitmap_scratch = self.nbc_bitmap_scratch.take();
        let outcome = {
            let mut read = std::pin::pin!(receive_row_into_internal(
                self,
                &*PARSER_REGISTRY,
                context,
                plan,
                writer,
                &mut nbc_bitmap_scratch,
            ));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        self.nbc_bitmap_scratch = nbc_bitmap_scratch;
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        match completed {
            Ok(result) => match self
                .wait_for_attention_after_row_result(context, result, deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(?attention_error, "Failed to settle an interrupted row read");
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(?attention_error, "Failed to finish an interrupted row read");
                self.set_known_dead();
            }
        }
        Err(*error)
    }

    pub(crate) async fn receive_row_header(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<RowHeader> {
        // Same take/restore as `receive_row_into`: unconditional restore, no `?`
        // between the two points.
        self.attention_settlement = None;
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let mut nbc_bitmap_scratch = self.nbc_bitmap_scratch.take();
        let outcome = {
            let mut read = std::pin::pin!(receive_row_header_internal(
                self,
                &*PARSER_REGISTRY,
                context,
                &mut nbc_bitmap_scratch,
            ));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        self.nbc_bitmap_scratch = nbc_bitmap_scratch;
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        match completed {
            Ok(header) => match self
                .wait_for_attention_after_row_header(context, header, deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(
                        ?attention_error,
                        "Failed to settle an interrupted row header"
                    );
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(
                    ?attention_error,
                    "Failed to finish an interrupted row header"
                );
                self.set_known_dead();
            }
        }
        Err(*error)
    }

    pub(crate) async fn resume_row_into<W>(
        &mut self,
        pause_state: RowPauseState,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        plan: ColumnPolicy,
        writer: &mut W,
    ) -> TdsResult<RowReadResult>
    where
        W: RowWriter + Send + ?Sized,
    {
        self.attention_settlement = None;
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let drain_context = ParserContext::ColumnMetadata(Arc::clone(&pause_state.metadata), None);
        let outcome = {
            let mut read =
                std::pin::pin!(resume_row_into_internal(self, pause_state, plan, writer));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        match completed {
            Ok(result) => match self
                .wait_for_attention_after_row_result(&drain_context, result, deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(
                        ?attention_error,
                        "Failed to settle an interrupted row continuation"
                    );
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(
                    ?attention_error,
                    "Failed to finish an interrupted row continuation"
                );
                self.set_known_dead();
            }
        }
        Err(*error)
    }

    pub(crate) async fn read_active_plp_bytes(
        &mut self,
        plp_state: &mut PlpPauseState,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        out: &mut [u8],
    ) -> TdsResult<usize> {
        self.attention_settlement = None;
        let attention_stream = self.attention_sender();
        let already_dead = self.known_dead;
        let drain_context =
            ParserContext::ColumnMetadata(Arc::clone(&plp_state.row_pause_state.metadata), None);
        let outcome = {
            let mut read = std::pin::pin!(read_active_plp_bytes_internal(self, plp_state, out));
            read_to_attention_boundary(
                read.as_mut(),
                remaining_request_timeout,
                cancel_handle,
                attention_stream,
                already_dead,
            )
            .await
        };
        let (error, boundary) = match outcome {
            InterruptibleRead::Completed(result) => return result,
            InterruptibleRead::Interrupted { error, boundary } => (error, boundary),
        };
        let Some((deadline, completed)) = boundary else {
            self.set_known_dead();
            return Err(*error);
        };

        match completed {
            Ok(_) => match self
                .wait_for_attention_after_plp(&drain_context, plp_state, deadline)
                .await
            {
                Ok(true) => {}
                Ok(false) => self.set_known_dead(),
                Err(attention_error) => {
                    debug!(?attention_error, "Failed to settle an interrupted PLP read");
                    self.set_known_dead();
                }
            },
            Err(attention_error) => {
                debug!(?attention_error, "Failed to finish an interrupted PLP read");
                self.set_known_dead();
            }
        }
        Err(*error)
    }
}

#[async_trait]
impl TdsTokenStreamReader for NetworkTransport {
    fn try_receive_row_header(
        &mut self,
        context: &ParserContext,
    ) -> TdsResult<Option<RowPauseState>> {
        NetworkTransport::try_receive_row_header(self, context)
    }

    fn try_read_buffered_column(
        &mut self,
        pause_state: &RowPauseState,
        target: usize,
    ) -> TdsResult<Option<ColumnValues>> {
        NetworkTransport::try_read_buffered_column(self, pause_state, target)
    }

    async fn receive_token(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Tokens> {
        NetworkTransport::receive_token(self, context, remaining_request_timeout, cancel_handle)
            .await
    }

    async fn receive_data_classification(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Option<DataClassificationMetadata>> {
        NetworkTransport::receive_data_classification(
            self,
            context,
            remaining_request_timeout,
            cancel_handle,
        )
        .await
    }

    async fn receive_row_into(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        plan: ColumnPolicy,
        writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        NetworkTransport::receive_row_into(
            self,
            context,
            remaining_request_timeout,
            cancel_handle,
            plan,
            writer,
        )
        .await
    }

    async fn receive_row_header(
        &mut self,
        context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<RowHeader> {
        NetworkTransport::receive_row_header(
            self,
            context,
            remaining_request_timeout,
            cancel_handle,
        )
        .await
    }

    async fn resume_row_into(
        &mut self,
        pause_state: RowPauseState,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        plan: ColumnPolicy,
        writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        NetworkTransport::resume_row_into(
            self,
            pause_state,
            remaining_request_timeout,
            cancel_handle,
            plan,
            writer,
        )
        .await
    }

    async fn read_active_plp_bytes(
        &mut self,
        plp_state: &mut PlpPauseState,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
        out: &mut [u8],
    ) -> TdsResult<usize> {
        NetworkTransport::read_active_plp_bytes(
            self,
            plp_state,
            remaining_request_timeout,
            cancel_handle,
            out,
        )
        .await
    }
}

#[async_trait]
impl crate::connection::transport::tds_transport::TdsTransport for NetworkTransport {
    fn as_writer_ref(&self) -> &dyn NetworkWriter {
        self
    }

    fn as_writer(&mut self) -> &mut dyn NetworkWriter {
        self
    }

    fn reset_reader(&mut self) {
        self.tds_read_buffer.change_packet_size(self.packet_size);
        self.tds_read_buffer.reset_to_length(0);
    }

    fn packet_size(&self) -> u32 {
        self.packet_size
    }

    async fn close_transport(&mut self) -> TdsResult<()> {
        Self::close_transport(self).await
    }

    fn abort_transport(&mut self) {
        Self::abort_transport(self);
    }

    async fn wanted_token_within(
        &mut self,
        wait: Duration,
        cancel_handle: Option<&CancelHandle>,
        wanted: fn(u8) -> bool,
    ) -> TdsResult<bool> {
        NetworkTransport::wanted_token_within(self, wait, cancel_handle, wanted).await
    }

    /// Send an attention packet and wait for acknowledgment with a timeout.
    ///
    /// This implements the attention sending flow with a configurable timeout:
    /// 1. Send MT_ATTN (0x06) packet to the server
    /// 2. Wait for DONE token with ATTN (0x0020) status flag
    /// 3. If no acknowledgment within timeout, return false
    ///
    /// `attention_timeout` covers the whole flow, not just step 2. Writing the
    /// packet parks until the socket accepts it, so a peer that has stopped
    /// reading stalls the send and the acknowledgement deadline would never be
    /// armed. Both steps therefore share one deadline, and the drain gets
    /// whatever the send left of it.
    ///
    /// This is used by bulk copy timeout handling to implement the 5-second
    /// attention ACK timeout per SqlClient behavior.
    async fn send_attention_with_timeout(
        &mut self,
        context: &ParserContext,
        attention_timeout: Duration,
    ) -> TdsResult<bool> {
        self.send_attention_and_wait(context, attention_timeout)
            .await
    }

    fn is_connection_dead(&self) -> bool {
        match &self.stream {
            Some(TransportIo::Direct(stream)) => stream.is_connection_dead(),
            // Driver-published cached liveness only: never peek/read on an SMP socket.
            Some(TransportIo::Smp(smp)) => self.known_dead || smp.session.is_dead(),
            None => true,
        }
    }

    fn connection_known_dead(&self) -> bool {
        self.known_dead
    }

    fn response_fully_received(&self) -> bool {
        self.tds_read_buffer.end_of_message
    }

    fn mark_known_dead(&mut self) {
        self.set_known_dead();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    /// Connects in order to `addresses`, as a normal connection, with
    /// `connect`.
    async fn connect_in_order_to<S, F>(
        addresses: &[std::net::SocketAddr],
        connect: impl Fn(std::net::SocketAddr) -> F,
    ) -> crate::core::TdsResult<S>
    where
        F: std::future::Future<Output = Result<S, super::AttemptError>>,
    {
        super::connect_in_order_with(
            addresses.to_vec(),
            "test",
            1433,
            30_000,
            1_000,
            1_000,
            None,
            false,
            |address| Ok(connect(address)),
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn abort_transport_drops_the_stream_before_explicit_close() {
        use super::SharedStream;
        use crate::connection::transport::extractable_stream::ExtractableStreamHandle;
        use crate::connection::transport::tds_transport::TdsTransport;
        use crate::test_packet_support::build_duplex_transport;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, duplex};

        for with_extraction_handle in [false, true] {
            let (stream, mut peer) = duplex(16);
            let mut transport = build_duplex_transport(stream);
            let events = Arc::new(Mutex::new([false; 5]));
            let underlying = transport.take_raw_stream().unwrap();
            transport.stream = Some(TransportIo::Direct(SharedStream::new(Box::new(
                HookTrackingStream {
                    inner: underlying,
                    events: Arc::clone(&events),
                },
            ))));
            if with_extraction_handle {
                let underlying = transport.take_raw_stream().unwrap();
                let (handle, wrapper) = ExtractableStreamHandle::new(underlying);
                transport.stream = Some(TransportIo::Direct(SharedStream::new(Box::new(wrapper))));
                transport.extractable_stream_handle = Some(handle);
            }
            assert!(transport.stream.is_some());

            TdsTransport::abort_transport(&mut transport);

            assert!(transport.stream.is_none());
            assert!(transport.known_dead);
            transport.close_transport().await.unwrap();
            assert_eq!(*events.lock().unwrap(), [false, false, false, false, true]);
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte))
                    .await
                    .expect("abort must release the underlying connection, not just its TLS owner")
                    .unwrap(),
                0,
            );
            assert!(transport.extractable_stream_handle.is_none());
        }
    }

    #[tokio::test]
    async fn sequential_connect_walks_every_address_without_a_parallel_limit() {
        use std::cell::RefCell;
        use std::net::SocketAddr;

        for count in [0, 1, 2, 64, 65] {
            let addresses: Vec<_> = (0..count)
                .map(|port| SocketAddr::from(([192, 0, 2, 1], 1000 + port)))
                .collect();
            let attempts = RefCell::new(Vec::new());
            let error = connect_in_order_to(&addresses, |address| {
                attempts.borrow_mut().push(address);
                async {
                    Err::<(), _>(super::AttemptError::Unreachable(
                        std::io::ErrorKind::ConnectionRefused.into(),
                    ))
                }
            })
            .await
            .unwrap_err();
            assert_eq!(*attempts.borrow(), addresses);
            let expected = if count == 0 {
                std::io::ErrorKind::NotConnected
            } else {
                std::io::ErrorKind::ConnectionRefused
            };
            assert!(matches!(
                error,
                crate::error::Error::Io(error) if error.kind() == expected
            ));
        }
    }

    #[tokio::test]
    async fn sequential_connect_stops_at_an_address_that_rejects() {
        use crate::error::Error;
        use std::cell::RefCell;
        use std::net::SocketAddr;

        let addresses: Vec<_> = (0..3)
            .map(|port| SocketAddr::from(([192, 0, 2, 1], 1000 + port)))
            .collect();
        let attempts = RefCell::new(Vec::new());
        let error = connect_in_order_to(&addresses, |address| {
            attempts.borrow_mut().push(address);
            let first = address == addresses[0];
            async move {
                if first {
                    Err::<(), _>(super::AttemptError::Unreachable(
                        std::io::ErrorKind::ConnectionRefused.into(),
                    ))
                } else {
                    Err(super::AttemptError::Rejected(Error::CertificateMismatch))
                }
            }
        })
        .await
        .unwrap_err();
        assert_eq!(*attempts.borrow(), addresses[..2]);
        assert!(matches!(error, Error::CertificateMismatch));
    }

    #[tokio::test]
    async fn sequential_connect_can_succeed_after_sixty_four_failures() {
        use std::cell::Cell;
        use std::net::SocketAddr;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap();
        let mut addresses = vec![SocketAddr::from(([192, 0, 2, 1], 1433)); 64];
        addresses.push(live);
        let attempts = Cell::new(0);
        let stream = connect_in_order_to(&addresses, |address| {
            attempts.set(attempts.get() + 1);
            async move {
                if address == live {
                    tokio::net::TcpStream::connect(address)
                        .await
                        .map_err(super::AttemptError::Unreachable)
                } else {
                    Err(super::AttemptError::Unreachable(
                        std::io::ErrorKind::ConnectionRefused.into(),
                    ))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.get(), 65);
        assert_eq!(stream.peer_addr().unwrap(), live);
    }

    use super::*; // Brings in NetworkTransport, SslHandler, StreamRecoverer, etc.
    use crate::connection::client_context::ClientContext;
    use crate::connection::transport::network_transport::Stream;
    use crate::connection::transport::ssl_handler::SslHandler;
    use crate::core::EncryptionOptions;
    use crate::datatypes::row_writer::DefaultRowWriter;
    use crate::datatypes::sqldatatypes::{TdsDataType, TypeInfo};
    use crate::message::messages::PacketType;
    use crate::query::metadata::ColumnMetadata;
    use crate::test_packet_support::{
        TestPacketBuilder, build_duplex_transport, create_network_transport_with_chunked_data,
        create_network_transport_with_data, create_network_transport_with_live_peer,
        create_network_transport_with_live_peer_capturing_writes, encode_utf16_le,
    };
    use crate::token::tokens::ColMetadataToken;
    use bytes::Bytes;
    use futures::SinkExt;
    use futures::StreamExt;
    use rand::Rng;
    use tokio::io::{DuplexStream, duplex};
    use tokio_util::codec::{BytesCodec, FramedRead, FramedWrite};

    // The choice of 8192 is large enough for sending data. This stream should have a buffer large enough for send.
    // The test would keep the payload lower than this size to make sure that the duplex stream can handle it.
    pub(crate) const MAX_BUFFER_SIZE: usize = 8192;

    mod data_classification {
        use super::*;
        use crate::handler::handler_factory::create_test_negotiated_settings_internal;
        use crate::message::features::data_classification::DataClassificationFeature;
        use crate::message::login::Feature;
        use crate::token::data_classification::SensitivityRank;

        /// One unclassified column; v2 adds a NotDefined result-set rank.
        fn classification_token(version: DataClassificationVersion) -> Vec<u8> {
            let mut bytes = vec![TokenType::DataClassification as u8, 0, 0, 0, 0];
            if version == DataClassificationVersion::Version2 {
                bytes.extend_from_slice(&(-1i32).to_le_bytes());
            }
            bytes.extend_from_slice(&[1, 0, 0, 0]);
            bytes
        }

        fn transport_with(tokens: &[u8]) -> NetworkTransport {
            let done = [TokenType::Done as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            create_network_transport_with_data(
                &TestPacketBuilder::new(PacketType::TabularResult)
                    .append_bytes(tokens)
                    .append_bytes(&done)
                    .build(),
            )
        }

        fn negotiate(transport: &mut NetworkTransport, ack: &[u8]) {
            negotiate_requesting(transport, DataClassificationVersion::Version2, ack);
        }

        fn negotiate_requesting(
            transport: &mut NetworkTransport,
            requested: DataClassificationVersion,
            ack: &[u8],
        ) {
            let mut settings = create_test_negotiated_settings_internal().session_settings;
            let mut feature = DataClassificationFeature::new(requested);
            feature.set_acknowledged(true);
            feature.deserialize(ack).unwrap();
            settings.supported_features.push(Box::new(feature));
            transport.notify_session_setting_change(&settings);
        }

        /// [MS-TDS] 2.2.7.5 sends ranks only when the request and the
        /// acknowledgement are both V2, so either mixed pair carries the V1
        /// layout. Parsing it as V2 would read the column count as a rank.
        #[tokio::test]
        async fn mixed_versions_parse_the_v1_layout() {
            for (requested, ack_version) in [
                (DataClassificationVersion::Version1, 0x02),
                (DataClassificationVersion::Version2, 0x01),
            ] {
                let mut transport =
                    transport_with(&classification_token(DataClassificationVersion::Version1));
                negotiate_requesting(&mut transport, requested, &[ack_version, 0x01]);

                let token = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                let Tokens::DataClassification(metadata) = token else {
                    panic!("expected a DataClassification token, got {token:?}");
                };
                assert_eq!(metadata.version, DataClassificationVersion::Version1);
                assert_eq!(metadata.rank, None);
                assert_eq!(metadata.columns.len(), 1);

                let next = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(next, Tokens::Done(_)), "{next:?}");
            }
        }

        #[tokio::test]
        async fn login_negotiated_version_drives_0xa3_parsing() {
            for (ack_version, version, rank) in [
                (0x01, DataClassificationVersion::Version1, None),
                (
                    0x02,
                    DataClassificationVersion::Version2,
                    Some(SensitivityRank::NotDefined),
                ),
            ] {
                let mut transport = transport_with(&classification_token(version));
                negotiate(&mut transport, &[ack_version, 0x01]);

                let token = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                let Tokens::DataClassification(metadata) = token else {
                    panic!("expected a DataClassification token, got {token:?}");
                };
                assert_eq!(metadata.version, version);
                assert_eq!(metadata.rank, rank);
                assert_eq!(metadata.columns.len(), 1);
                assert!(!metadata.columns[0].is_classified());

                let next = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(next, Tokens::Done(_)), "{next:?}");
            }
        }

        #[tokio::test]
        async fn rejects_0xa3_unless_the_server_enabled_the_feature() {
            let version = DataClassificationVersion::Version2;
            for ack in [None, Some([0x02, 0x00])] {
                let mut transport = transport_with(&classification_token(version));
                if let Some(ack) = ack {
                    negotiate(&mut transport, &ack);
                }

                let error = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("not negotiated"), "{error}");
            }
        }

        /// A reconnect or redirect performs a fresh login, whose settings
        /// replace the cached version rather than adding to it.
        #[tokio::test]
        async fn a_new_login_replaces_the_cached_version() {
            let mut transport = transport_with(&[]);
            negotiate(&mut transport, &[0x02, 0x01]);
            assert_eq!(
                transport.negotiated_data_classification_version(),
                Some(DataClassificationVersion::Version2)
            );

            transport.notify_session_setting_change(
                &create_test_negotiated_settings_internal().session_settings,
            );
            assert_eq!(transport.negotiated_data_classification_version(), None);
        }

        /// A label split across two packets, at every byte offset including
        /// inside a UTF-16 code unit, decodes the same as one that arrives
        /// whole, and leaves the DONE after the token in place.
        #[tokio::test]
        async fn a_label_split_across_packets_decodes_at_every_offset() {
            let label = "Confidentiel-機密";
            let label_units = label.encode_utf16().count();
            let mut message = vec![TokenType::DataClassification as u8];
            message.extend_from_slice(&1u16.to_le_bytes()); // label count
            for value in [label, "L1"] {
                message.push(u8::try_from(value.encode_utf16().count()).unwrap());
                message.extend_from_slice(&encode_utf16_le(value));
            }
            message.extend_from_slice(&0u16.to_le_bytes()); // information-type count
            message.extend_from_slice(&40i32.to_le_bytes()); // result-set rank
            message.extend_from_slice(&1u16.to_le_bytes()); // column count
            message.extend_from_slice(&1u16.to_le_bytes()); // property count
            message.extend_from_slice(&0u16.to_le_bytes()); // label index
            message.extend_from_slice(&u16::MAX.to_le_bytes()); // no information type
            message.extend_from_slice(&30i32.to_le_bytes()); // property rank
            message.extend_from_slice(&[TokenType::Done as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            // Token id, label count and the label's length byte precede it.
            let label_start = 4;

            for split in label_start..=label_start + 2 * label_units {
                let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
                    .continuation()
                    .append_bytes(&message[..split])
                    .build();
                stream.extend_from_slice(
                    &TestPacketBuilder::new(PacketType::TabularResult)
                        .append_bytes(&message[split..])
                        .build(),
                );
                let mut transport = create_network_transport_with_data(&stream);
                negotiate(&mut transport, &[0x02, 0x01]);

                let token = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                let Tokens::DataClassification(metadata) = token else {
                    panic!("split at {split}: expected a DataClassification token, got {token:?}");
                };
                let parsed = &metadata.sensitivity_labels[0];
                assert_eq!(
                    (parsed.name.as_str(), parsed.id.as_str()),
                    (label, "L1"),
                    "split at {split}"
                );
                assert_eq!(
                    metadata.rank,
                    Some(SensitivityRank::Critical),
                    "split at {split}"
                );
                assert_eq!(
                    metadata.columns[0].properties[0].rank,
                    Some(SensitivityRank::High),
                    "split at {split}"
                );

                let next = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(
                    matches!(next, Tokens::Done(_)),
                    "split at {split}: {next:?}"
                );
            }
        }

        /// A cancelled classified result set drains through DONE_ATTN without
        /// retaining its DATACLASSIFICATION tokens for replay.
        #[tokio::test(start_paused = true)]
        async fn attention_drain_discards_classification_tokens() {
            let version = DataClassificationVersion::Version2;
            let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
                .continuation()
                .append_bytes(&classification_token(version))
                .append_bytes(&classification_token(version))
                .build();
            stream.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
            let (mut transport, _written) =
                create_network_transport_with_live_peer_capturing_writes(&stream);
            negotiate(&mut transport, &[0x02, 0x01]);

            let result = timeout(
                Duration::from_secs(600),
                transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
            )
            .await
            .expect("the attention drain hung on a classification token");

            assert!(
                matches!(result, Err(OperationCancelledError(_))),
                "{result:?}"
            );
            assert!(!is_known_dead(&transport));
            let settlement = transport
                .take_attention_settlement()
                .expect("the acknowledgement must produce settlement state");
            assert!(
                settlement
                    .tokens
                    .iter()
                    .all(|token| !matches!(token, Tokens::DataClassification(_))),
                "{:?}",
                settlement.tokens
            );
            assert_eq!(settlement.tokens.len(), 1, "only DONE_ATTN is retained");
        }

        #[tokio::test]
        async fn reads_the_classification_that_follows_colmetadata() {
            let version = DataClassificationVersion::Version2;
            let mut transport = transport_with(&classification_token(version));
            negotiate(&mut transport, &[0x02, 0x01]);

            let metadata = transport
                .receive_data_classification(&int4_row_context(1), None, None)
                .await
                .unwrap()
                .expect("the classification after COLMETADATA");
            assert_eq!(metadata.version, version);
            assert_eq!(metadata.rank, Some(SensitivityRank::NotDefined));

            let next = transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap();
            assert!(matches!(next, Tokens::Done(_)), "{next:?}");
        }

        /// The first look refills an empty buffer; the second sees the
        /// buffered DONE. Neither may consume it.
        #[tokio::test]
        async fn leaves_any_other_token_unread() {
            let mut transport = transport_with(&[]);
            negotiate(&mut transport, &[0x02, 0x01]);

            for _ in 0..2 {
                let classification = transport
                    .receive_data_classification(&int4_row_context(1), None, None)
                    .await
                    .unwrap();
                assert!(classification.is_none());
            }
            let next = transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap();
            assert!(matches!(next, Tokens::Done(_)), "{next:?}");
        }

        /// Without the feature nothing is consumed, so the token reaches the
        /// parser's rejection unchanged.
        #[tokio::test]
        async fn reads_nothing_unless_negotiated() {
            let mut transport =
                transport_with(&classification_token(DataClassificationVersion::Version2));

            let classification = transport
                .receive_data_classification(&int4_row_context(1), None, None)
                .await
                .unwrap();
            assert!(classification.is_none());

            let error = transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("not negotiated"), "{error}");
        }

        /// The interrupted read drains the result set's row, using the
        /// metadata in `context`, and keeps nothing but DONE_ATTN.
        #[tokio::test(start_paused = true)]
        async fn a_cancelled_classification_read_drains_to_done_attn() {
            let version = DataClassificationVersion::Version2;
            let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
                .continuation()
                .append_bytes(&classification_token(version))
                .append_bytes(&[TokenType::Row as u8, 7, 0, 0, 0])
                .build();
            stream.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
            let (mut transport, mut written) =
                create_network_transport_with_live_peer_capturing_writes(&stream);
            negotiate(&mut transport, &[0x02, 0x01]);

            let result = timeout(
                Duration::from_secs(600),
                transport.receive_data_classification(
                    &int4_row_context(1),
                    None,
                    Some(&cancelled_handle()),
                ),
            )
            .await
            .expect("the attention drain hung");

            assert!(
                matches!(result, Err(OperationCancelledError(_))),
                "{result:?}"
            );
            assert!(written.try_recv().is_ok(), "ATTENTION was not sent");
            assert!(!is_known_dead(&transport));
            let settlement = transport
                .take_attention_settlement()
                .expect("the acknowledgement must produce settlement state");
            assert_eq!(settlement.tokens.len(), 1, "only DONE_ATTN is retained");
        }
    }

    fn int4_row_context(column_count: usize) -> ParserContext {
        ParserContext::ColumnMetadata(
            Arc::new(ColMetadataToken {
                column_count: u16::try_from(column_count).unwrap(),
                columns: (0..column_count)
                    .map(|index| ColumnMetadata {
                        user_type: 0,
                        flags: 0,
                        type_info: TypeInfo::fixed_len(TdsDataType::Int4).unwrap(),
                        data_type: TdsDataType::Int4,
                        column_name: format!("value{index}"),
                        multi_part_name: None,
                        crypto_metadata: None,
                    })
                    .collect(),
                cek_table: vec![],
            }),
            None,
        )
    }

    fn plp_varbinary_metadata() -> Arc<ColMetadataToken> {
        Arc::new(ColMetadataToken {
            column_count: 1,
            columns: vec![ColumnMetadata {
                user_type: 0,
                flags: 0,
                type_info: TypeInfo::partial_len(
                    TdsDataType::BigVarBinary,
                    usize::from(u16::MAX),
                    None,
                )
                .unwrap(),
                data_type: TdsDataType::BigVarBinary,
                column_name: "payload".to_string(),
                multi_part_name: None,
                crypto_metadata: None,
            }],
            cek_table: vec![],
        })
    }

    fn plp_varbinary_row_context() -> ParserContext {
        ParserContext::ColumnMetadata(plp_varbinary_metadata(), None)
    }

    impl Stream for DuplexStream {
        fn tls_handshake_starting(&mut self) {
            // No-op for duplex streams
        }

        fn tls_handshake_completed(&mut self) {
            // No-op for duplex streams
        }

        fn delimits_writes(&self) -> bool {
            false
        }
    }

    pub(crate) fn create_readable_network_transport(
        context: &ClientContext,
    ) -> (NetworkTransport, DuplexStream) {
        let (client_side, server_side) = duplex(MAX_BUFFER_SIZE);

        let ssl_handler = SslHandler {
            server_host_name: context.transport_context.get_server_name().clone(),
            encryption_options: context.encryption_options.clone(),
        };

        (
            NetworkTransport::new(
                Box::new(client_side),
                ssl_handler,
                context.packet_size as u32,
                context.encryption_options.mode,
                false,
            ),
            server_side,
        )
    }

    /// A stream whose reads always fail, used to exercise the I/O-error arm of
    /// `try_get_new_tds_packet` that a duplex stream's plain EOF can't reach.
    struct ErroringStream;

    impl AsyncRead for ErroringStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(Error::new(
                ErrorKind::ConnectionReset,
                "synthetic read failure",
            )))
        }
    }

    impl AsyncWrite for ErroringStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for ErroringStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    struct HookTrackingStream {
        inner: Box<dyn Stream>,
        events: Arc<Mutex<[bool; 5]>>,
    }

    #[tokio::test]
    async fn abort_transport_drops_tls_base_stream_without_shutdown() {
        use crate::connection::transport::tds_transport::TdsTransport;

        let (inner, mut peer) = duplex(1);
        let events = Arc::new(Mutex::new([false; 5]));
        let (handle, stream) =
            extractable_stream::ExtractableStreamHandle::new(Box::new(HookTrackingStream {
                inner: Box::new(inner),
                events: Arc::clone(&events),
            }));
        let context = ClientContext::default();
        let mut transport = NetworkTransport::new(
            Box::new(stream),
            SslHandler {
                server_host_name: context.transport_context.get_server_name().clone(),
                encryption_options: context.encryption_options.clone(),
            },
            context.packet_size as u32,
            context.encryption_options.mode,
            false,
        );
        transport.extractable_stream_handle = Some(handle);
        TdsTransport::abort_transport(&mut transport);
        transport.close_transport().await.unwrap();
        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), peer.read_to_end(&mut received))
            .await
            .expect("abort must release all stream owners")
            .unwrap();
        assert!(received.is_empty());
        assert_eq!(*events.lock().unwrap(), [false, false, false, false, true]);
        assert!(transport.stream.is_none());
        assert!(transport.extractable_stream_handle.is_none());
        assert!(transport.connection_known_dead());
    }

    #[tokio::test(start_paused = true)]
    async fn close_transport_aborts_and_drops_direct_stream_on_cancel_or_error_but_not_clean_close()
    {
        use crate::connection::transport::tds_transport::TdsTransport;
        use std::sync::atomic::{AtomicBool, Ordering};

        enum ShutdownMode {
            Pending,
            Error,
            ReadyOk,
        }

        struct ShutdownTestStream {
            mode: ShutdownMode,
            aborted: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
        }

        impl Drop for ShutdownTestStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl AsyncRead for ShutdownTestStream {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }

        impl AsyncWrite for ShutdownTestStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                match self.mode {
                    ShutdownMode::Pending => Poll::Pending,
                    ShutdownMode::Error => Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "shutdown failed",
                    ))),
                    ShutdownMode::ReadyOk => Poll::Ready(Ok(())),
                }
            }
        }

        impl Stream for ShutdownTestStream {
            fn abort(&mut self) {
                self.aborted.store(true, Ordering::SeqCst);
            }
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        fn make_transport(
            mode: ShutdownMode,
        ) -> (NetworkTransport, Arc<AtomicBool>, Arc<AtomicBool>) {
            let aborted = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let context = ClientContext::default();
            let transport = NetworkTransport::new(
                Box::new(ShutdownTestStream {
                    mode,
                    aborted: Arc::clone(&aborted),
                    dropped: Arc::clone(&dropped),
                }),
                SslHandler {
                    server_host_name: context.transport_context.get_server_name().clone(),
                    encryption_options: context.encryption_options.clone(),
                },
                context.packet_size as u32,
                context.encryption_options.mode,
                false,
            );
            (transport, aborted, dropped)
        }

        // 1. Cancelled via outer timeout while transport is retained: aborts and drops stream.
        {
            let (mut transport, aborted, dropped) = make_transport(ShutdownMode::Pending);
            let res =
                tokio::time::timeout(Duration::from_millis(50), transport.close_transport()).await;
            assert!(res.is_err());
            assert!(transport.stream.is_none());
            assert!(transport.connection_known_dead());
            assert!(
                aborted.load(Ordering::SeqCst),
                "cancelled direct close_transport must abort stream"
            );
            assert!(
                dropped.load(Ordering::SeqCst),
                "cancelled direct close_transport must drop stream while transport is retained"
            );
        }

        // 2. Error from poll_shutdown: still aborts, drops stream, and marks dead.
        {
            let (mut transport, aborted, dropped) = make_transport(ShutdownMode::Error);
            let res = transport.close_transport().await;
            assert!(res.is_err());
            assert!(transport.stream.is_none());
            assert!(transport.connection_known_dead());
            assert!(aborted.load(Ordering::SeqCst));
            assert!(dropped.load(Ordering::SeqCst));
        }

        // 3. Control: clean shutdown completes Ok(()) without invoking abort().
        {
            let (mut transport, aborted, dropped) = make_transport(ShutdownMode::ReadyOk);
            transport.close_transport().await.unwrap();
            assert!(transport.stream.is_none());
            assert!(transport.connection_known_dead());
            assert!(
                !aborted.load(Ordering::SeqCst),
                "clean direct close_transport must not call abort()"
            );
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    impl AsyncRead for HookTrackingStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for HookTrackingStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            this.events.lock().unwrap()[0] = true;
            Pin::new(&mut this.inner).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            this.events.lock().unwrap()[1] = true;
            Pin::new(&mut this.inner).poll_shutdown(cx)
        }
    }

    impl Stream for HookTrackingStream {
        fn abort(&mut self) {
            self.events.lock().unwrap()[4] = true;
            self.inner.abort();
        }

        fn tls_handshake_starting(&mut self) {
            self.events.lock().unwrap()[2] = true;
        }

        fn tls_handshake_completed(&mut self) {
            self.events.lock().unwrap()[3] = true;
        }

        fn channel_binding_token(&self) -> Option<Vec<u8>> {
            Some(vec![1, 2, 3])
        }

        fn delimits_writes(&self) -> bool {
            self.inner.delimits_writes()
        }
    }

    #[tokio::test]
    async fn shared_stream_forwards_hooks_and_requires_exclusive_extraction() {
        let (inner, mut peer) = duplex(MAX_BUFFER_SIZE);
        let events = Arc::new(Mutex::new([false; 5]));
        let mut stream = SharedStream::new(Box::new(HookTrackingStream {
            inner: Box::new(inner),
            events: Arc::clone(&events),
        }));

        stream.write_all(b"x").await.unwrap();
        let mut byte = [0_u8; 1];
        peer.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, *b"x");

        peer.write_all(b"y").await.unwrap();
        stream.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, *b"y");

        stream.flush().await.unwrap();
        assert_eq!(stream.channel_binding_token(), Some(vec![1, 2, 3]));
        stream.tls_handshake_starting();
        stream.tls_handshake_completed();
        stream.shutdown().await.unwrap();
        stream.abort();
        assert_eq!(*events.lock().unwrap(), [true; 5]);

        let outstanding = stream.clone();
        let error = stream
            .into_inner()
            .err()
            .expect("a shared stream must not be extracted");
        assert!(matches!(
            error,
            crate::error::Error::ImplementationError(message)
                if message.contains("still holds it")
        ));
        drop(outstanding.into_inner().unwrap());
    }

    /// A stream that only answers whether its writes are delimited.
    struct Delimiting(bool);

    impl AsyncRead for Delimiting {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Delimiting {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for Delimiting {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            self.0
        }
    }

    /// Whether SQL Server reads each write on its own belongs to the physical
    /// stream, so each wrapper the transport can hold reports its inner stream's
    /// answer, both ways. `TlsOverTdsStream` is what login-only TLS leaves
    /// around a named pipe (spec-ambiguities.md, MC-SMP 2.1).
    #[test]
    fn every_stream_wrapper_reports_whether_its_inner_stream_delimits_writes() {
        use crate::connection::transport::ssl_handler::TlsOverTdsStream;

        for delimits in [true, false] {
            let leaf = || -> Box<dyn Stream> { Box::new(Delimiting(delimits)) };
            let (_handle, extractable) = extractable_stream::ExtractableStreamHandle::new(leaf());
            let wrappers: [(&str, Box<dyn Stream>); 4] = [
                ("Box<dyn Stream>", leaf()),
                ("SharedStream", Box::new(SharedStream::new(leaf()))),
                ("TlsOverTdsStream", Box::new(TlsOverTdsStream::new(leaf()))),
                ("ExtractableStream", Box::new(extractable)),
            ];
            for (wrapper, stream) in &wrappers {
                assert_eq!(
                    stream.delimits_writes(),
                    delimits,
                    "{wrapper} over a stream whose writes are delimited: {delimits}"
                );
            }
        }
    }

    #[tokio::test]
    async fn get_new_tds_packet_surfaces_a_read_error_and_marks_the_connection_dead() {
        let context = ClientContext::default();
        let ssl_handler = SslHandler {
            server_host_name: context.transport_context.get_server_name().clone(),
            encryption_options: context.encryption_options.clone(),
        };
        let mut transport = NetworkTransport::new(
            Box::new(ErroringStream),
            ssl_handler,
            context.packet_size as u32,
            context.encryption_options.mode,
            false,
        );

        let err = transport
            .read_tds_packet()
            .await
            .expect_err("a failing stream must surface its read error");
        assert!(matches!(err, crate::error::Error::Io(_)));
        assert!(transport.known_dead);
    }

    #[tokio::test]
    async fn try_get_new_tds_packet_surfaces_a_read_error_and_marks_the_connection_dead() {
        // Same as above, but through the synchronous, non-blocking
        // `try_get_new_tds_packet` poll used by the buffered PLP read loop.
        let context = ClientContext::default();
        let ssl_handler = SslHandler {
            server_host_name: context.transport_context.get_server_name().clone(),
            encryption_options: context.encryption_options.clone(),
        };
        let mut transport = NetworkTransport::new(
            Box::new(ErroringStream),
            ssl_handler,
            context.packet_size as u32,
            context.encryption_options.mode,
            false,
        );

        let err = transport
            .try_read_tds_packet()
            .expect_err("a failing stream must surface its read error");
        assert!(matches!(err, crate::error::Error::Io(_)));
        assert!(transport.known_dead);
    }

    #[tokio::test]
    async fn test_network_transport_send() {
        let context = ClientContext {
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };
        let (mut transport, server_side) = create_readable_network_transport(&context);

        // Fill data_to_send with random values
        let mut rng = rand::rng();
        let data_vector: Vec<u8> = (0..MAX_BUFFER_SIZE).map(|_| rng.random()).collect();

        // Setup the reader to read the data.
        let mut framed_reader = FramedRead::new(server_side, BytesCodec::new());

        // Send the data and read it from the other end of the pipe.
        let result = transport.send(&data_vector[..]).await;
        match result {
            Ok(_) => {}
            Err(e) => panic!("Error sending data: {e}"),
        }

        let received = framed_reader
            .next()
            .await
            .expect("No data")
            .expect("Decode error");

        assert_eq!(received.as_ref(), &data_vector[..]);
    }

    /// Test that TdsTransport::reset_reader() properly resizes the buffer after packet size change.
    ///
    /// This test validates the fix for the buffer overflow bug that occurred when:
    /// 1. Connection starts with packet_size = 4096 (buffer = 8192 bytes)
    /// 2. Login negotiates packet_size = 8000
    /// 3. reset_reader() is called before first command
    /// 4. Without the fix, buffer stayed at 8192 bytes, causing panic on 8000-byte packets
    ///
    /// The fix ensures reset_reader() calls change_packet_size() to resize the buffer.
    #[test]
    fn test_tds_transport_reset_reader_resizes_buffer_after_packet_size_change() {
        use crate::connection::transport::tds_transport::TdsTransport;

        let initial_packet_size: u32 = 4096;
        let negotiated_packet_size: u32 = 8000;

        let context = ClientContext {
            packet_size: initial_packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, _server_side) = create_readable_network_transport(&context);

        // Verify initial state: buffer sized for 4096 packets
        assert_eq!(transport.packet_size, initial_packet_size);
        assert_eq!(transport.tds_read_buffer.working_buffer.len(), 8192); // 4096 * 2
        assert_eq!(transport.tds_read_buffer.max_packet_size, 4096);

        // Simulate packet size negotiation (what happens after login)
        transport.packet_size = negotiated_packet_size;

        // Call reset_reader via TdsTransport trait - this is what TdsClient does
        TdsTransport::reset_reader(&mut transport);

        // Verify the fix: buffer should now be sized for 8000-byte packets
        assert_eq!(
            transport.tds_read_buffer.working_buffer.len(),
            16000,
            "Buffer should be resized to 8000 * 2 = 16000 bytes after reset_reader()"
        );
        assert_eq!(
            transport.tds_read_buffer.max_packet_size, 8000,
            "max_packet_size should be updated to 8000"
        );
        assert_eq!(
            transport.tds_read_buffer.buffer_position, 0,
            "buffer_position should be reset to 0"
        );
        assert_eq!(
            transport.tds_read_buffer.buffer_length, 0,
            "buffer_length should be reset to 0"
        );
    }

    /// Test that reset_reader() is idempotent when packet size hasn't changed.
    #[test]
    fn test_tds_transport_reset_reader_same_size_preserves_buffer() {
        use crate::connection::transport::tds_transport::TdsTransport;

        let packet_size: u32 = 4096;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, _server_side) = create_readable_network_transport(&context);

        // Verify initial buffer size
        let initial_buffer_len = transport.tds_read_buffer.working_buffer.len();
        assert_eq!(initial_buffer_len, 8192);

        // Call reset_reader - packet size hasn't changed
        TdsTransport::reset_reader(&mut transport);

        // Buffer size should remain the same (no unnecessary reallocation)
        assert_eq!(
            transport.tds_read_buffer.working_buffer.len(),
            initial_buffer_len
        );
        assert_eq!(transport.tds_read_buffer.max_packet_size, 4096);
    }

    /// Test that get_new_tds_packet correctly handles multiple TDS packets arriving in a single read.
    ///
    /// This test validates the pending_bytes fix:
    /// - When a single network read returns data for multiple TDS packets (e.g., due to TCP coalescing
    ///   or Named Pipes message mode), the extra bytes beyond the current packet must be preserved.
    /// - Without the fix, these extra bytes would be lost, causing data corruption or hangs.
    ///
    /// The test simulates:
    /// 1. Two complete TDS packets (32 bytes each) sent together in one write
    /// 2. The transport should correctly read both packets, using pending_bytes to track the second
    #[tokio::test]
    async fn test_get_new_tds_packet_handles_multiple_packets_in_single_read() {
        use byteorder::{BigEndian, ByteOrder};

        // Use a small packet size for testing
        let packet_size: u32 = 512;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, server_side) = create_readable_network_transport(&context);

        // Create two TDS packets with distinct payload patterns
        // TDS packet header is 8 bytes:
        //   [0]: packet type
        //   [1]: status (0x01 = EOM)
        //   [2-3]: length (big endian, includes header)
        //   [4-5]: SPID
        //   [6]: packet ID
        //   [7]: window

        let packet1_payload = vec![0xAA; 24]; // 24 bytes of 0xAA
        let packet2_payload = vec![0xBB; 24]; // 24 bytes of 0xBB

        let packet1_total_len: u16 = 8 + packet1_payload.len() as u16; // 32 bytes
        let packet2_total_len: u16 = 8 + packet2_payload.len() as u16; // 32 bytes

        // Build packet 1
        let mut packet1 = vec![0u8; packet1_total_len as usize];
        packet1[0] = 0x04; // TDS_TABULAR_RESULT
        packet1[1] = 0x00; // Not EOM (more packets coming)
        BigEndian::write_u16(&mut packet1[2..4], packet1_total_len);
        packet1[4] = 0x00; // SPID low
        packet1[5] = 0x00; // SPID high
        packet1[6] = 0x01; // Packet ID
        packet1[7] = 0x00; // Window
        packet1[8..].copy_from_slice(&packet1_payload);

        // Build packet 2
        let mut packet2 = vec![0u8; packet2_total_len as usize];
        packet2[0] = 0x04; // TDS_TABULAR_RESULT
        packet2[1] = 0x01; // EOM (end of message)
        BigEndian::write_u16(&mut packet2[2..4], packet2_total_len);
        packet2[4] = 0x00;
        packet2[5] = 0x00;
        packet2[6] = 0x02; // Packet ID
        packet2[7] = 0x00;
        packet2[8..].copy_from_slice(&packet2_payload);

        // Concatenate both packets - simulating TCP coalescing or a transport
        // that returns multiple packets in a single read
        let mut combined_data = packet1.clone();
        combined_data.extend_from_slice(&packet2);

        // Send both packets at once
        let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
        framed_writer
            .send(Bytes::copy_from_slice(&combined_data))
            .await
            .expect("Failed to send test data");

        // First call to get_new_tds_packet should return packet 1
        let size1 = transport
            .get_new_tds_packet()
            .await
            .expect("Failed to read first packet");
        assert_eq!(
            size1, packet1_total_len as usize,
            "First packet size mismatch"
        );

        // Verify packet 1 payload is correct (starts at buffer_length which is 0 initially)
        let packet1_in_buffer = &transport.tds_read_buffer.working_buffer[0..size1];
        assert_eq!(
            packet1_in_buffer,
            &packet1[..],
            "First packet content mismatch"
        );

        // Check that pending_bytes was set correctly for the second packet
        assert_eq!(
            transport.tds_read_buffer.pending_bytes, packet2_total_len as usize,
            "pending_bytes should track the second packet"
        );

        // Reset buffer state to simulate processing the first packet
        transport.tds_read_buffer.buffer_length = 0;
        transport.tds_read_buffer.buffer_position = 0;

        // Second call to get_new_tds_packet should return packet 2 from pending bytes
        let size2 = transport
            .get_new_tds_packet()
            .await
            .expect("Failed to read second packet");
        assert_eq!(
            size2, packet2_total_len as usize,
            "Second packet size mismatch"
        );

        // Verify packet 2 payload is correct
        let packet2_in_buffer = &transport.tds_read_buffer.working_buffer[0..size2];
        assert_eq!(
            packet2_in_buffer,
            &packet2[..],
            "Second packet content mismatch"
        );

        // After reading both packets, pending_bytes should be 0
        assert_eq!(
            transport.tds_read_buffer.pending_bytes, 0,
            "pending_bytes should be 0 after consuming all data"
        );
    }

    /// Test that get_new_tds_packet works correctly when packets arrive one at a time.
    /// This is the normal case and should work with or without the pending_bytes fix.
    #[tokio::test]
    async fn test_get_new_tds_packet_single_packet_per_read() {
        use byteorder::{BigEndian, ByteOrder};

        let packet_size: u32 = 512;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, server_side) = create_readable_network_transport(&context);

        // Create a single TDS packet
        let payload = vec![0xCC; 100];
        let total_len: u16 = 8 + payload.len() as u16;

        let mut packet = vec![0u8; total_len as usize];
        packet[0] = 0x04; // TDS_TABULAR_RESULT
        packet[1] = 0x01; // EOM
        BigEndian::write_u16(&mut packet[2..4], total_len);
        packet[4] = 0x00;
        packet[5] = 0x00;
        packet[6] = 0x01;
        packet[7] = 0x00;
        packet[8..].copy_from_slice(&payload);

        // Send just one packet
        let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
        framed_writer
            .send(Bytes::copy_from_slice(&packet))
            .await
            .expect("Failed to send test data");

        // Read the packet
        let size = transport
            .get_new_tds_packet()
            .await
            .expect("Failed to read packet");
        assert_eq!(size, total_len as usize);

        // Verify content
        let packet_in_buffer = &transport.tds_read_buffer.working_buffer[0..size];
        assert_eq!(packet_in_buffer, &packet[..]);

        // No pending bytes
        assert_eq!(transport.tds_read_buffer.pending_bytes, 0);
    }

    fn tabular_packet(payload: &[u8], end_of_message: bool) -> Vec<u8> {
        let packet_len = PacketWriter::PACKET_HEADER_SIZE + payload.len();
        let mut packet = vec![0; packet_len];
        packet[0] = PacketType::TabularResult as u8;
        packet[1] = u8::from(end_of_message);
        BigEndian::write_u16(&mut packet[2..4], u16::try_from(packet_len).unwrap());
        packet[PacketWriter::PACKET_HEADER_SIZE..].copy_from_slice(payload);
        packet
    }

    #[tokio::test]
    async fn nonblocking_packet_probe_appends_an_available_packet() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server
            .write_all(&tabular_packet(b"first", false))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();

        server
            .write_all(&tabular_packet(b"second", true))
            .await
            .unwrap();
        assert!(transport.try_read_tds_packet().unwrap());
        assert_eq!(
            transport.tds_read_buffer.get_buffered_slice(),
            b"firstsecond"
        );
    }

    #[tokio::test]
    async fn nonblocking_packet_probe_returns_pending_without_losing_payload() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server
            .write_all(&tabular_packet(b"first", false))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();

        assert!(!transport.try_read_tds_packet().unwrap());
        assert_eq!(transport.tds_read_buffer.get_buffered_slice(), b"first");
    }

    /// Drops a read that has the first 12 bytes of a packet, then delivers the
    /// rest through `deliver`: the next read must frame the whole packet.
    async fn assert_a_dropped_read_leaves_its_part<F: Future<Output = ()>>(
        transport: &mut NetworkTransport,
        packet: &[u8],
        deliver: impl FnOnce(Vec<u8>) -> F,
    ) {
        let read = timeout(Duration::from_millis(200), transport.read_tds_packet()).await;
        assert!(read.is_err(), "part of a packet must not complete a read");
        assert_eq!(
            transport.tds_read_buffer.pending_bytes, 12,
            "the dropped read took the first part"
        );
        deliver(packet[12..].to_vec()).await;
        transport.read_tds_packet().await.unwrap();
        assert_eq!(
            transport.tds_read_buffer.get_buffered_slice(),
            &packet[PacketWriter::PACKET_HEADER_SIZE..]
        );
    }

    #[tokio::test]
    async fn a_read_dropped_mid_packet_leaves_its_part_for_the_next_read() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        let packet = tabular_packet(b"first part, then the rest", true);
        server.write_all(&packet[..12]).await.unwrap();
        assert_a_dropped_read_leaves_its_part(&mut transport, &packet, |rest| async move {
            server.write_all(&rest).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_smp_read_dropped_mid_packet_leaves_its_part_for_the_next_read() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let packet = tabular_packet(b"first part, then the rest", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, 12, 1, 4).unwrap(),
            &packet[..12],
        )
        .await;
        assert_a_dropped_read_leaves_its_part(&mut transport, &packet, |rest| async move {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, rest.len(), 2, 4).unwrap(),
                &rest,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn buffered_plp_probe_defers_before_exhausting_packet_buffer() {
        const PACKET_SIZE: usize = 512;
        const PACKET_PAYLOAD: usize = PACKET_SIZE - PacketWriter::PACKET_HEADER_SIZE;
        const VALUE_LEN: usize = 1600;

        let mut plp_wire = Vec::with_capacity(VALUE_LEN + 8);
        plp_wire.extend_from_slice(&u32::try_from(VALUE_LEN).unwrap().to_le_bytes());
        plp_wire.extend(std::iter::repeat_n(0xAB, VALUE_LEN));
        plp_wire.extend_from_slice(&0_u32.to_le_bytes());

        let chunks = plp_wire.chunks(PACKET_PAYLOAD);
        let packet_count = chunks.len();
        let mut packets = Vec::new();
        for (index, chunk) in chunks.enumerate() {
            packets.extend_from_slice(&tabular_packet(chunk, index + 1 == packet_count));
        }

        let context = ClientContext {
            packet_size: u16::try_from(PACKET_SIZE).unwrap(),
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server.write_all(&packets).await.unwrap();

        let metadata = ColumnMetadata {
            user_type: 0,
            flags: 0,
            type_info: TypeInfo::partial_len(
                TdsDataType::BigVarBinary,
                usize::from(u16::MAX),
                None,
            )
            .unwrap(),
            data_type: TdsDataType::BigVarBinary,
            column_name: "payload".to_string(),
            multi_part_name: None,
            crypto_metadata: None,
        };
        let (stream, _) =
            PlpColumnStream::try_begin_buffered(&metadata, &(VALUE_LEN as u64).to_le_bytes())
                .unwrap()
                .unwrap();
        let mut plp_state = PlpPauseState {
            row_pause_state: RowPauseState {
                next_column_index: 1,
                metadata: Arc::new(ColMetadataToken {
                    column_count: 1,
                    columns: vec![metadata],
                    cek_table: Vec::new(),
                }),
                nbc_null_bitmap: None,
                decryptor: None,
            },
            plp_stream: stream.unwrap(),
        };
        let mut out = vec![0; 1300];

        assert!(matches!(
            transport.try_read_buffered_plp(&mut plp_state, &mut out),
            Ok(None)
        ));
        assert_eq!(
            transport
                .read_active_plp_bytes(&mut plp_state, None, None, &mut out)
                .await
                .unwrap(),
            out.len()
        );
        assert!(out.iter().all(|byte| *byte == 0xAB));
    }

    #[tokio::test]
    async fn nonblocking_packet_probe_preserves_a_fragmented_header() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server
            .write_all(&tabular_packet(b"first", false))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();

        let second = tabular_packet(b"second", true);
        server.write_all(&second[..4]).await.unwrap();
        assert!(!transport.try_read_tds_packet().unwrap());
        server.write_all(&second[4..]).await.unwrap();
        assert!(transport.try_read_tds_packet().unwrap());
        assert_eq!(
            transport.tds_read_buffer.get_buffered_slice(),
            b"firstsecond"
        );
    }

    #[tokio::test]
    async fn nonblocking_packet_probe_preserves_a_fragmented_payload() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server
            .write_all(&tabular_packet(b"first", false))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();

        let second = tabular_packet(b"second", true);
        server.write_all(&second[..10]).await.unwrap();
        assert!(!transport.try_read_tds_packet().unwrap());
        server.write_all(&second[10..]).await.unwrap();
        assert!(transport.try_read_tds_packet().unwrap());
        assert_eq!(
            transport.tds_read_buffer.get_buffered_slice(),
            b"firstsecond"
        );
    }

    #[tokio::test]
    async fn nonblocking_packet_probe_stops_at_end_of_message() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        server
            .write_all(&tabular_packet(b"only", true))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();

        assert!(!transport.try_read_tds_packet().unwrap());
        assert_eq!(transport.tds_read_buffer.get_buffered_slice(), b"only");
    }

    /// Statement close skips ATTENTION only once the response's final packet
    /// has arrived; a new request's reader reset clears that knowledge.
    #[tokio::test]
    async fn response_fully_received_tracks_the_framed_end_of_message() {
        use crate::connection::transport::tds_transport::TdsTransport;

        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        assert!(!TdsTransport::response_fully_received(&transport));
        server
            .write_all(&tabular_packet(b"first", false))
            .await
            .unwrap();
        transport.read_tds_packet().await.unwrap();
        assert!(!TdsTransport::response_fully_received(&transport));
        server
            .write_all(&tabular_packet(b"last", true))
            .await
            .unwrap();
        assert!(transport.try_read_tds_packet().unwrap());
        assert!(TdsTransport::response_fully_received(&transport));
        transport.tds_read_buffer.consume_bytes(9).unwrap();
        TdsTransport::reset_reader(&mut transport);
        assert!(!TdsTransport::response_fully_received(&transport));
    }

    /// Waiting for a token reads none of the response, and ending the wait
    /// loses nothing: a DONEPROC split across two packets, the second arriving
    /// only in part, is measured whole once the rest arrives, and the read that
    /// follows gets it.
    #[tokio::test]
    async fn waiting_for_a_wanted_token_resumes_across_packets() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        let done_proc = [vec![TokenType::DoneProc as u8], vec![0; 12]].concat();
        let second = tabular_packet(&done_proc[5..], true);
        let wanted = |kind: u8| kind == TokenType::DoneProc as u8;
        server
            .write_all(&tabular_packet(&done_proc[..5], false))
            .await
            .unwrap();
        server.write_all(&second[..4]).await.unwrap();

        assert!(
            !transport
                .wanted_token_within(Duration::from_millis(20), None, wanted)
                .await
                .unwrap()
        );
        server.write_all(&second[4..]).await.unwrap();
        assert!(
            transport
                .wanted_token_within(Duration::from_secs(5), None, wanted)
                .await
                .unwrap()
        );
        assert!(
            !transport
                .wanted_token_within(Duration::ZERO, None, |_| false)
                .await
                .unwrap(),
            "another type ends the wait at once"
        );
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::DoneProc(_)
        ));
    }

    /// A cancellation ends the wait without failing it or the connection.
    #[tokio::test]
    async fn waiting_for_a_wanted_token_ends_when_cancelled() {
        let (mut transport, _server) = create_readable_network_transport(&ClientContext::default());
        let handle = cancelled_handle();

        let wanted = timeout(
            Duration::from_secs(60),
            transport.wanted_token_within(Duration::from_secs(600), Some(&handle), |_| true),
        )
        .await
        .expect("a cancelled wait must return");

        assert!(!wanted.unwrap());
        assert!(!is_known_dead(&transport));
    }

    /// A cancellation wins over a packet that is ready at the same time, and
    /// the packet stays unread for the next read. An unbiased choice would take
    /// either one at random, so the race is run repeatedly.
    #[tokio::test]
    async fn waiting_for_a_wanted_token_prefers_a_cancellation_to_a_ready_packet() {
        let done_proc = [vec![TokenType::DoneProc as u8], vec![0; 12]].concat();
        let wanted = |kind: u8| kind == TokenType::DoneProc as u8;
        for _ in 0..32 {
            let (mut transport, mut server) =
                create_readable_network_transport(&ClientContext::default());
            server
                .write_all(&tabular_packet(&done_proc, true))
                .await
                .unwrap();
            let handle = cancelled_handle();

            assert!(
                !transport
                    .wanted_token_within(Duration::from_secs(600), Some(&handle), wanted)
                    .await
                    .unwrap()
            );
            assert!(
                transport
                    .wanted_token_within(Duration::from_secs(5), None, wanted)
                    .await
                    .unwrap()
            );
        }
    }

    /// A parked MARS placeholder, built on every session release, allocates no
    /// read buffer until a reader is reset on it.
    #[test]
    fn parked_smp_transport_defers_its_read_buffer() {
        use crate::connection::transport::tds_transport::TdsTransport;
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 4096,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_template_parked(&template);
        assert_eq!(transport.tds_read_buffer.working_buffer.capacity(), 0);

        TdsTransport::reset_reader(&mut transport);
        assert_eq!(transport.tds_read_buffer.working_buffer.len(), 2 * 4096);
        assert_eq!(transport.tds_read_buffer.max_packet_size, 4096);
    }

    /// An SMP-backed transport whose peer has already consumed the session's SYN.
    async fn create_smp_network_transport(packet_size: u32) -> (NetworkTransport, DuplexStream) {
        create_smp_network_transport_with_window(
            packet_size,
            crate::connection::transport::smp::INITIAL_SMP_WINDOW,
        )
        .await
    }

    /// As [`create_smp_network_transport`], with a session receive window of
    /// `window` packets.
    async fn create_smp_network_transport_with_window(
        packet_size: u32,
        window: u32,
    ) -> (NetworkTransport, DuplexStream) {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader, SmpMultiplexer};
        let (client_side, mut server_side) = duplex(MAX_BUFFER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), window);
        let session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server_side.read_exact(&mut syn).await.unwrap();
        assert_eq!(SmpHeader::decode(&syn).unwrap(), SmpHeader::syn(0, window));
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        (
            NetworkTransport::from_smp_session(session, &template),
            server_side,
        )
    }

    async fn write_smp_frame(
        peer: &mut DuplexStream,
        header: crate::connection::transport::smp::SmpHeader,
        payload: &[u8],
    ) {
        let mut raw = [0u8; crate::connection::transport::smp::SMP_HEADER_SIZE];
        header.encode(&mut raw);
        peer.write_all(&raw).await.unwrap();
        peer.write_all(payload).await.unwrap();
    }

    /// Closing a session queues its FIN behind the frames already committed and
    /// returns at once, so a peer that stopped reading another session's frame
    /// cannot hold the close open (MC-SMP 3.1.4.4).
    #[tokio::test(start_paused = true)]
    async fn closing_a_smp_session_does_not_wait_for_its_fin_to_reach_the_wire() {
        use crate::connection::transport::smp::{
            INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpFlags, SmpHeader, SmpMultiplexer,
        };
        let (client_side, mut server_side) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling = mux.open_session().unwrap();
        let closing = mux.open_session().unwrap();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server_side.read_exact(&mut syns).await.unwrap();
        // Larger than the pipe, which the peer no longer drains.
        let payload = vec![0xAB; 16 * SMP_HEADER_SIZE];
        sibling
            .send_data_with_hook(&payload, None, None, false, false, || {})
            .await
            .unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 4096,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(closing, &template);

        timeout(Duration::from_secs(1), transport.close_transport())
            .await
            .expect("closing must not wait for the wire")
            .unwrap();

        let mut frame = vec![0u8; SMP_HEADER_SIZE + payload.len()];
        server_side.read_exact(&mut frame).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        server_side.read_exact(&mut fin).await.unwrap();
        let fin = SmpHeader::decode(&fin).unwrap();
        assert_eq!((fin.flags, fin.sid), (SmpFlags::Fin, 1));
        drop(sibling);
        drop(mux);
    }

    /// Frames `count` packets of a response without EOM on the first session.
    async fn frame_unended_packets(
        transport: &mut NetworkTransport,
        server: &mut DuplexStream,
        count: u32,
    ) {
        use crate::connection::transport::smp::SmpHeader;
        for seq in 1..=count {
            let packet = tabular_packet(&[0xAB; 8], false);
            write_smp_frame(
                server,
                SmpHeader::data(0, packet.len(), seq, 4).unwrap(),
                &packet,
            )
            .await;
            timeout(Duration::from_secs(5), transport.get_new_tds_packet())
                .await
                .expect("the packet is read")
                .unwrap();
            transport.tds_read_buffer.reset_to_length(0);
        }
    }

    /// A response streams once it runs to 16 packets without EOM, until its EOM
    /// packet: the connection reads on demand only in between, and a shorter
    /// response is read eagerly throughout.
    #[tokio::test]
    async fn a_smp_response_streams_until_its_eom_packet() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session().unwrap().multiplexer();
        for seq in 1..=17u32 {
            let packet = tabular_packet(&[0xAB; 8], seq == 17);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), seq, 4).unwrap(),
                &packet,
            )
            .await;
            timeout(Duration::from_secs(5), transport.get_new_tds_packet())
                .await
                .expect("the packet is read")
                .unwrap();
            transport.tds_read_buffer.reset_to_length(0);
            assert_eq!(mux.shared.demand_mode(), seq == 16, "packet {seq}");
        }
    }

    /// While a response streams, the reader frames its packets straight from the
    /// connection's read buffer and lets go of each payload once it has copied all
    /// of it out, even one holding more packets than its own buffer takes at once,
    /// so its next read reuses that buffer.
    #[tokio::test]
    async fn a_streaming_smp_reader_reads_into_the_same_buffer_again() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session().unwrap().multiplexer();
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        assert!(mux.shared.demand_mode());
        let unread_at = || mux.read_cell().unwrap().unread_at();

        let payload = tabular_packet(&[0xAB; 504], false).repeat(3);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, payload.len(), STREAMED_RESPONSE_PACKETS + 1, 4).unwrap(),
            &payload,
        )
        .await;
        timeout(Duration::from_secs(5), transport.get_new_tds_packet())
            .await
            .expect("the packet is read")
            .unwrap();
        transport.tds_read_buffer.reset_to_length(0);
        let start = unread_at().wrapping_sub(SMP_HEADER_SIZE + payload.len());
        let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
            unreachable!("an SMP transport")
        };
        assert_eq!(smp.pending.as_ptr(), start.wrapping_add(SMP_HEADER_SIZE));
        assert!(smp.pending_offset < payload.len(), "copied out in parts");
        for _ in 0..2 {
            timeout(Duration::from_secs(5), transport.get_new_tds_packet())
                .await
                .expect("the packet is read")
                .unwrap();
            transport.tds_read_buffer.reset_to_length(0);
        }

        let packet = tabular_packet(&[0xCD; 8], false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, packet.len(), STREAMED_RESPONSE_PACKETS + 2, 4).unwrap(),
            &packet,
        )
        .await;
        timeout(Duration::from_secs(5), transport.get_new_tds_packet())
            .await
            .expect("the packet is read")
            .unwrap();
        assert_eq!(
            unread_at(),
            start.wrapping_add(SMP_HEADER_SIZE + packet.len())
        );
    }

    /// While another session's response streams, nobody may have read a FIN the
    /// server sent for an idle session. A request on it then reaches a session the
    /// server closed, which ignores it (MC-SMP 3.1.5.1.1, FIN SENT), and fails as
    /// its response read finds the FIN; the connection and the streaming session
    /// go on.
    #[tokio::test]
    async fn a_smp_request_on_a_session_closed_while_another_streams_fails_alone() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        let (mut streaming, mut server) = create_smp_network_transport(512).await;
        let mux = streaming.smp_session().unwrap().multiplexer();
        let mut idle = NetworkTransport::from_smp_session(
            mux.open_session().unwrap(),
            &streaming.smp_transport_template(),
        );
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        frame_unended_packets(&mut streaming, &mut server, STREAMED_RESPONSE_PACKETS).await;
        assert!(mux.shared.demand_mode());
        write_smp_frame(&mut server, SmpHeader::fin(1, 0, 4), &[]).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            idle.smp_session().unwrap().state(),
            SmpSessionState::Established,
            "nobody reads while the response streams"
        );

        idle.send(&tabular_packet(b"request", true)).await.unwrap();
        let response = timeout(Duration::from_secs(5), idle.get_new_tds_packet())
            .await
            .expect("the FIN ends the response read");
        assert!(
            matches!(&response, Err(crate::error::Error::ConnectionClosed(_))),
            "{response:?}"
        );
        assert!(!mux.is_dead());
        let last = tabular_packet(&[0xCD; 8], true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, last.len(), STREAMED_RESPONSE_PACKETS + 1, 4).unwrap(),
            &last,
        )
        .await;
        timeout(Duration::from_secs(5), streaming.get_new_tds_packet())
            .await
            .expect("the streaming session reads on")
            .unwrap();
    }

    /// However a read that waited is abandoned, at its deadline, cancelled while it
    /// waits, or dropped, it leaves no read demand behind, nor does a probe, which
    /// never waits. The connection would otherwise read on for a reader that is
    /// gone: a streamed response's next packet would be read with nobody asking.
    #[tokio::test]
    async fn an_abandoned_smp_read_leaves_no_read_demand() {
        use crate::connection::transport::smp::SmpHeader;
        for abandon in [
            "probe",
            "lookahead past its deadline",
            "cancelled lookahead",
            "dropped read",
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session().unwrap().multiplexer();
            frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
            assert!(mux.shared.demand_mode());
            let counted = || async {
                while !mux.shared.has_read_waiters() {
                    tokio::task::yield_now().await;
                }
            };
            match abandon {
                "probe" => assert!(!transport.try_read_tds_packet().unwrap()),
                "lookahead past its deadline" => assert!(
                    !transport
                        .wanted_token_within(Duration::from_millis(20), None, |_| true)
                        .await
                        .unwrap()
                ),
                "cancelled lookahead" => {
                    let canceller = CancelHandle::new();
                    let cancel = canceller.child_handle();
                    let lookahead = transport.wanted_token_within(
                        Duration::from_secs(10),
                        Some(&cancel),
                        |_| true,
                    );
                    let (wanted, ()) = tokio::join!(lookahead, async {
                        timeout(Duration::from_secs(5), counted())
                            .await
                            .expect("the lookahead waits");
                        canceller.cancel();
                    });
                    assert!(!wanted.unwrap());
                }
                _ => tokio::select! {
                    read = transport.get_new_tds_packet() => panic!("nothing arrives: {read:?}"),
                    () = counted() => {}
                },
            }
            assert!(!mux.shared.has_read_waiters(), "{abandon}");

            let packet = tabular_packet(&[0xCD; 8], false);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), STREAMED_RESPONSE_PACKETS + 1, 4).unwrap(),
                &packet,
            )
            .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                transport.smp_session().unwrap().recv_queue_len(),
                0,
                "{abandon}: read with nobody asking"
            );
            timeout(Duration::from_secs(5), transport.get_new_tds_packet())
                .await
                .expect("read when asked")
                .unwrap();
        }
    }

    /// A packet arriving after an SMP-backed wait began ends the wait: the poll
    /// registers the caller's waker with the session rather than being polled
    /// again only when the deadline fires.
    #[tokio::test]
    async fn waiting_for_a_wanted_token_wakes_on_a_later_smp_packet() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let done_proc = [vec![TokenType::DoneProc as u8], vec![0; 12]].concat();
        let packet = tabular_packet(&done_proc, true);
        let peer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), 1, 4).unwrap(),
                &packet,
            )
            .await;
            server
        });

        let started = Instant::now();
        let wanted = transport
            .wanted_token_within(Duration::from_secs(10), None, |kind| {
                kind == TokenType::DoneProc as u8
            })
            .await
            .unwrap();
        assert!(wanted, "the DONEPROC that arrived must end the wait");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _server = peer.await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::DoneProc(_)
        ));
    }

    /// A peer FIN during an SMP-backed wait fails the read as an async read would,
    /// instead of leaving the wait parked until its deadline.
    #[tokio::test]
    async fn a_smp_fin_during_a_wanted_token_wait_closes_the_transport() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let peer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            write_smp_frame(&mut server, SmpHeader::fin(0, 0, 4), &[]).await;
            server
        });

        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(5),
            transport.wanted_token_within(Duration::from_secs(10), None, |_| true),
        )
        .await
        .expect("the FIN must end the wait");
        assert!(matches!(
            result,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the FIN must wake the wait"
        );
        assert!(is_known_dead(&transport));
        let _server = peer.await.unwrap();
    }

    /// One `[MC-SMP]` DATA frame may carry more TDS packets than the read buffer
    /// holds; what does not fit is kept for the following reads, on the async
    /// path and the poll path alike.
    #[tokio::test]
    async fn a_smp_frame_larger_than_the_read_buffer_is_read_packet_by_packet() {
        use crate::connection::transport::smp::SmpHeader;
        for poll in [false, true] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let packets: Vec<Vec<u8>> = (1..=3u8)
                .map(|id| {
                    let mut packet = tabular_packet(&[id; 504], id == 3);
                    packet[6] = id;
                    packet
                })
                .collect();
            let frame = packets.concat();
            assert!(frame.len() > transport.tds_read_buffer.working_buffer.len());
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, frame.len(), 1, 4).unwrap(),
                &frame,
            )
            .await;

            for packet in &packets {
                let size = timeout(Duration::from_secs(5), async {
                    if !poll {
                        return transport.get_new_tds_packet().await.unwrap();
                    }
                    loop {
                        if let Some(size) = transport.try_get_new_tds_packet().unwrap() {
                            return size;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("every packet of the frame is read");
                assert_eq!(
                    &transport.tds_read_buffer.working_buffer[..size],
                    &packet[..]
                );
                transport.tds_read_buffer.reset_to_length(0);
            }
        }
    }

    /// The transport skips a burst of empty SMP `DATA` frames a budget per poll
    /// too (see `SmpSession::poll_recv_data`): the synchronous probe reports "not
    /// ready" after one budget, and the waiting read wakes itself past each budget
    /// without another frame arriving, while the first part of a TDS packet split
    /// around the burst stays parked across the yields.
    #[tokio::test]
    async fn a_tds_packet_split_around_a_burst_of_empty_smp_frames_is_read_a_budget_per_poll() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::connection::transport::smp::driver::MAX_INLINE_FRAMES;
        use std::sync::atomic::{AtomicUsize, Ordering};
        const EMPTY: usize = 3 * MAX_INLINE_FRAMES;
        struct CountedWaker(Waker, Arc<AtomicUsize>);
        impl std::task::Wake for CountedWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.wake_by_ref();
            }
        }
        for probe_first in [true, false] {
            let (mut transport, mut server) =
                create_smp_network_transport_with_window(512, 32).await;
            let packet = tabular_packet(b"split around the burst", true);
            let (head, tail) = packet.split_at(5);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, head.len(), 1, 4).unwrap(),
                head,
            )
            .await;
            for seq in 2..2 + EMPTY as u32 {
                write_smp_frame(&mut server, SmpHeader::data(0, 0, seq, 4).unwrap(), &[]).await;
            }
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, tail.len(), EMPTY as u32 + 2, 4).unwrap(),
                tail,
            )
            .await;
            let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                panic!("an SMP-backed transport");
            };
            let session = Arc::clone(&smp.session);
            timeout(Duration::from_secs(5), async {
                while session.recv_queue_len() < EMPTY + 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver task queues the frames");

            if probe_first {
                assert_eq!(transport.try_get_new_tds_packet().unwrap(), None);
                assert_eq!(
                    session.recv_queue_len(),
                    EMPTY + 2 - MAX_INLINE_FRAMES,
                    "the probe took one budget of frames, the head included"
                );
            }
            // Counted on the read's own waker: the guard's expiry polls the read
            // as well, which would hide a missing self-wake.
            let wakes = Arc::new(AtomicUsize::new(0));
            let mut polls = 0;
            let size = {
                let read = transport.get_new_tds_packet();
                tokio::pin!(read);
                timeout(
                    Duration::from_secs(5),
                    poll_fn(|cx| {
                        polls += 1;
                        let waker = Waker::from(Arc::new(CountedWaker(
                            cx.waker().clone(),
                            Arc::clone(&wakes),
                        )));
                        read.as_mut().poll(&mut Context::from_waker(&waker))
                    }),
                )
                .await
                .expect("the read finishes")
                .unwrap()
            };
            assert_eq!(
                (polls, wakes.load(Ordering::SeqCst)),
                if probe_first { (3, 2) } else { (4, 3) },
                "probe first: {probe_first}: polls of the waiting read, and the wakes it gave itself"
            );
            assert_eq!(
                &transport.tds_read_buffer.working_buffer[..size],
                &packet[..]
            );
        }
    }

    /// One outer poll of a packet reader (`poll_new_tds_packet`, `get_new_tds_packet`,
    /// `wanted_token_within`, or `try_read_buffered_plp`) shares a single
    /// `MAX_INLINE_FRAMES` budget across session reads, so neither empty SMP `DATA`
    /// frames interleaved with small fragments nor many 1-byte non-empty fragments
    /// can bypass the per-poll yield cap.
    #[tokio::test]
    async fn fragmented_smp_reads_share_one_budget_per_outer_poll() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::connection::transport::smp::driver::MAX_INLINE_FRAMES;
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn count_polls<F: Future>(future: F) -> (F::Output, usize, usize) {
            struct CountedWaker(Waker, Arc<AtomicUsize>);
            impl std::task::Wake for CountedWaker {
                fn wake(self: Arc<Self>) {
                    self.wake_by_ref();
                }
                fn wake_by_ref(self: &Arc<Self>) {
                    self.1.fetch_add(1, Ordering::SeqCst);
                    self.0.wake_by_ref();
                }
            }
            let wakes = Arc::new(AtomicUsize::new(0));
            let mut polls = 0usize;
            tokio::pin!(future);
            let output = timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    polls += 1;
                    let waker = Waker::from(Arc::new(CountedWaker(
                        cx.waker().clone(),
                        Arc::clone(&wakes),
                    )));
                    future.as_mut().poll(&mut Context::from_waker(&waker))
                }),
            )
            .await
            .expect("the read finishes");
            (output, polls, wakes.load(Ordering::SeqCst))
        }

        // Case 1 & 2: single TDS packet fragmented across SMP DATA frames, with
        // (a) 7 empty frames before each 1-byte fragment (64 frames total, 56 empty)
        // and (b) 24 1-byte non-empty fragments with 0 empty frames.
        for (label, packet, empties_per_byte) in [
            (
                "interleaved empty and 1-byte fragments",
                tabular_packet(&[], true),
                MAX_INLINE_FRAMES - 1,
            ),
            (
                "non-empty 1-byte fragments",
                tabular_packet(&[0x5A; 16], true),
                0usize,
            ),
        ] {
            let total_frames = packet.len() * (empties_per_byte + 1);
            let expected_polls = total_frames.div_ceil(MAX_INLINE_FRAMES);
            for path in ["try_probe", "poll_wait", "get_async"] {
                let (mut transport, mut server) =
                    create_smp_network_transport_with_window(512, 64).await;
                let mut seq = 1u32;
                for &byte in &packet {
                    for _ in 0..empties_per_byte {
                        write_smp_frame(&mut server, SmpHeader::data(0, 0, seq, 4).unwrap(), &[])
                            .await;
                        seq += 1;
                    }
                    write_smp_frame(&mut server, SmpHeader::data(0, 1, seq, 4).unwrap(), &[byte])
                        .await;
                    seq += 1;
                }
                let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                    panic!("an SMP-backed transport");
                };
                let session = Arc::clone(&smp.session);
                timeout(Duration::from_secs(5), async {
                    while session.recv_queue_len() < total_frames {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the driver task queues all frames");

                match path {
                    "try_probe" => {
                        assert_eq!(
                            transport.try_get_new_tds_packet().unwrap(),
                            None,
                            "{label}: synchronous probe must stop after one budget"
                        );
                        assert_eq!(
                            session.recv_queue_len(),
                            total_frames - MAX_INLINE_FRAMES,
                            "{label}: synchronous probe consumed more than one budget"
                        );
                    }
                    "poll_wait" => {
                        let (size, polls, wakes) = count_polls(poll_fn(|cx| {
                            match transport.poll_new_tds_packet(cx, true) {
                                Ok(Some(size)) => Poll::Ready(Ok(size)),
                                Ok(None) => Poll::Pending,
                                Err(err) => Poll::Ready(Err(err)),
                            }
                        }))
                        .await;
                        let size = size.unwrap();
                        assert_eq!(
                            (polls, wakes),
                            (expected_polls, expected_polls - 1),
                            "{label} ({path}): polls and self-wakes"
                        );
                        assert_eq!(
                            &transport.tds_read_buffer.working_buffer[..size],
                            &packet[..]
                        );
                    }
                    _ => {
                        let (size, polls, wakes) =
                            count_polls(transport.get_new_tds_packet()).await;
                        let size = size.unwrap();
                        assert_eq!(
                            (polls, wakes),
                            (expected_polls, expected_polls - 1),
                            "{label} ({path}): polls and self-wakes"
                        );
                        assert_eq!(
                            &transport.tds_read_buffer.working_buffer[..size],
                            &packet[..]
                        );
                    }
                }
            }
        }

        // Case 3: `wanted_token_within` assembling a 13-byte DONEPROC across 4 tiny
        // TDS packets, each preceded by 7 empty SMP DATA frames (32 frames total).
        {
            let (mut transport, mut server) =
                create_smp_network_transport_with_window(512, 64).await;
            let done_proc = done_of(TokenType::DoneProc, 0x0000);
            let chunks = [
                &done_proc[0..3],
                &done_proc[3..6],
                &done_proc[6..9],
                &done_proc[9..13],
            ];
            let mut seq = 1u32;
            for (i, chunk) in chunks.iter().enumerate() {
                for _ in 0..(MAX_INLINE_FRAMES - 1) {
                    write_smp_frame(&mut server, SmpHeader::data(0, 0, seq, 4).unwrap(), &[]).await;
                    seq += 1;
                }
                let pkt = tabular_packet(chunk, i + 1 == chunks.len());
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, pkt.len(), seq, 4).unwrap(),
                    &pkt,
                )
                .await;
                seq += 1;
            }
            let total_frames = chunks.len() * MAX_INLINE_FRAMES;
            let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                panic!("an SMP-backed transport");
            };
            let session = Arc::clone(&smp.session);
            timeout(Duration::from_secs(5), async {
                while session.recv_queue_len() < total_frames {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver task queues all frames");

            let (found, polls, wakes) = count_polls(transport.wanted_token_within(
                Duration::from_secs(5),
                None,
                |kind| kind == TokenType::DoneProc as u8,
            ))
            .await;
            assert!(found.unwrap());
            assert_eq!(
                (polls, wakes),
                (chunks.len(), chunks.len() - 1),
                "wanted_token_within must yield after each budget across multi-packet tokens"
            );
        }

        // Case 4: `try_read_buffered_plp` across tiny 9-byte TDS packets (1 byte PLP
        // payload each) must stop after one budget instead of draining all packets
        // synchronously.
        {
            let (mut transport, mut server) =
                create_smp_network_transport_with_window(512, 64).await;
            const VALUE_LEN: usize = 16;
            let mut plp_payload = Vec::with_capacity(4 + VALUE_LEN + 4);
            plp_payload.extend_from_slice(&(VALUE_LEN as u32).to_le_bytes());
            plp_payload.extend_from_slice(&[0xAB; VALUE_LEN]);
            plp_payload.extend_from_slice(&0u32.to_le_bytes());
            for (i, &byte) in plp_payload.iter().enumerate() {
                let pkt = tabular_packet(&[byte], i + 1 == plp_payload.len());
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, pkt.len(), (i + 1) as u32, 4).unwrap(),
                    &pkt,
                )
                .await;
            }
            let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                panic!("an SMP-backed transport");
            };
            let session = Arc::clone(&smp.session);
            timeout(Duration::from_secs(5), async {
                while session.recv_queue_len() < plp_payload.len() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver task queues all PLP packets");

            let metadata = ColumnMetadata {
                user_type: 0,
                flags: 0,
                type_info: TypeInfo::partial_len(
                    TdsDataType::BigVarBinary,
                    usize::from(u16::MAX),
                    None,
                )
                .unwrap(),
                data_type: TdsDataType::BigVarBinary,
                column_name: "payload".to_string(),
                multi_part_name: None,
                crypto_metadata: None,
            };
            let (stream, _) =
                PlpColumnStream::try_begin_buffered(&metadata, &(VALUE_LEN as u64).to_le_bytes())
                    .unwrap()
                    .unwrap();
            let mut plp_state = PlpPauseState {
                row_pause_state: RowPauseState {
                    next_column_index: 1,
                    metadata: Arc::new(ColMetadataToken {
                        column_count: 1,
                        columns: vec![metadata],
                        cek_table: Vec::new(),
                    }),
                    nbc_null_bitmap: None,
                    decryptor: None,
                },
                plp_stream: stream.unwrap(),
            };
            let mut out = vec![0u8; VALUE_LEN];
            assert_eq!(
                transport
                    .try_read_buffered_plp(&mut plp_state, &mut out)
                    .unwrap(),
                None,
                "try_read_buffered_plp must stop after one budget"
            );
            assert_eq!(
                session.recv_queue_len(),
                plp_payload.len() - MAX_INLINE_FRAMES,
                "try_read_buffered_plp consumed more than one budget"
            );
            assert_eq!(
                transport
                    .read_active_plp_bytes(&mut plp_state, None, None, &mut out)
                    .await
                    .unwrap(),
                VALUE_LEN
            );
            assert!(out.iter().all(|byte| *byte == 0xAB));
        }

        // Case 5: streaming (`demand_mode`) inline read over 7 empty + 1-byte
        // fragments sitting on the stream (64 frames total) must yield instead
        // of draining all 64 frames in one poll.
        {
            let (mut transport, mut server) =
                create_smp_network_transport_with_window(512, 64).await;
            let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                panic!("an SMP-backed transport");
            };
            let session = Arc::clone(&smp.session);
            session.set_streaming(true);
            let packet = tabular_packet(&[], true);
            let mut seq = 1u32;
            for &byte in &packet {
                for _ in 0..(MAX_INLINE_FRAMES - 1) {
                    write_smp_frame(&mut server, SmpHeader::data(0, 0, seq, 4).unwrap(), &[]).await;
                    seq += 1;
                }
                write_smp_frame(&mut server, SmpHeader::data(0, 1, seq, 4).unwrap(), &[byte]).await;
                seq += 1;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                session.recv_queue_len(),
                0,
                "left on the stream in demand mode"
            );

            let (size, polls, wakes) = count_polls(transport.get_new_tds_packet()).await;
            let size = size.unwrap();
            assert!(
                polls >= packet.len(),
                "streaming inline read must yield across budgets, not drain 64 frames in {polls} poll(s)"
            );
            assert!(
                wakes >= polls - 1,
                "each yield must wake the reader ({polls} polls, {wakes} wakes)"
            );
            assert_eq!(
                &transport.tds_read_buffer.working_buffer[..size],
                &packet[..]
            );
        }

        // Case 6: in streaming (`demand_mode`), an inline-dispatched non-empty
        // frame must be charged once (by `read_inline`), not a second time by
        // `take_recv_data`. Delivering 8 one-byte frames one frame per stream
        // read completes an 8-byte TDS packet in 1 poll with 0 self-wakes.
        {
            use crate::connection::transport::smp::{
                INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpMultiplexer,
            };
            struct OneFrameAtATime {
                inner: DuplexStream,
                limit: usize,
            }
            impl AsyncRead for OneFrameAtATime {
                fn poll_read(
                    mut self: Pin<&mut Self>,
                    cx: &mut Context<'_>,
                    buf: &mut ReadBuf<'_>,
                ) -> Poll<std::io::Result<()>> {
                    let cap = buf.remaining().min(self.limit);
                    let mut limited = ReadBuf::new(buf.initialize_unfilled_to(cap));
                    match Pin::new(&mut self.inner).poll_read(cx, &mut limited) {
                        Poll::Ready(Ok(())) => {
                            let n = limited.filled().len();
                            buf.advance(n);
                            Poll::Ready(Ok(()))
                        }
                        other => other,
                    }
                }
            }
            impl AsyncWrite for OneFrameAtATime {
                fn poll_write(
                    mut self: Pin<&mut Self>,
                    cx: &mut Context<'_>,
                    buf: &[u8],
                ) -> Poll<std::io::Result<usize>> {
                    Pin::new(&mut self.inner).poll_write(cx, buf)
                }
                fn poll_flush(
                    mut self: Pin<&mut Self>,
                    cx: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Pin::new(&mut self.inner).poll_flush(cx)
                }
                fn poll_shutdown(
                    mut self: Pin<&mut Self>,
                    cx: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Pin::new(&mut self.inner).poll_shutdown(cx)
                }
            }
            impl Stream for OneFrameAtATime {
                fn tls_handshake_starting(&mut self) {}
                fn tls_handshake_completed(&mut self) {}
                fn delimits_writes(&self) -> bool {
                    false
                }
            }

            let (client_side, mut server) = duplex(MAX_BUFFER_SIZE);
            let mux = SmpMultiplexer::start(
                Box::new(OneFrameAtATime {
                    inner: client_side,
                    limit: SMP_HEADER_SIZE + 1,
                }),
                64,
            );
            let session = mux.open_session().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            assert_eq!(SmpHeader::decode(&syn).unwrap(), SmpHeader::syn(0, 64));
            let template = SmpTransportTemplate {
                encryption: None,
                packet_size: 512,
                encryption_setting: EncryptionSetting::PreferOff,
                use_tds74_tls_wrapping: false,
                column_encryption_supported: false,
                data_classification_version: None,
            };
            let mut transport = NetworkTransport::from_smp_session(session, &template);
            let Some(TransportIo::Smp(smp)) = transport.stream.as_ref() else {
                panic!("an SMP-backed transport");
            };
            let session = Arc::clone(&smp.session);
            session.set_streaming(true);
            let packet = tabular_packet(&[], true);
            assert_eq!(packet.len(), MAX_INLINE_FRAMES);
            for (i, &byte) in packet.iter().enumerate() {
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, 1, (i + 1) as u32, INITIAL_SMP_WINDOW).unwrap(),
                    &[byte],
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(session.recv_queue_len(), 0);

            let (size, polls, wakes) = count_polls(transport.get_new_tds_packet()).await;
            let size = size.unwrap();
            assert_eq!(
                (polls, wakes),
                (1, 0),
                "8 inline-dispatched frames must fit in one MAX_INLINE_FRAMES budget without double-charging"
            );
            assert_eq!(
                &transport.tds_read_buffer.working_buffer[..size],
                &packet[..]
            );
        }
    }

    /// A read with no room left in the buffer is an error of its own, not the
    /// end of the stream.
    #[tokio::test]
    async fn a_smp_read_into_a_full_buffer_does_not_look_like_a_closed_stream() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let packet = tabular_packet(&[1; 8], true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, packet.len(), 1, 4).unwrap(),
            &packet,
        )
        .await;
        let full = transport.tds_read_buffer.working_buffer.len();
        transport.tds_read_buffer.buffer_length = full;

        let result = timeout(Duration::from_secs(5), transport.get_new_tds_packet())
            .await
            .expect("a full buffer fails at once");
        assert!(
            matches!(result, Err(crate::error::Error::ImplementationError(_))),
            "{result:?}"
        );
        assert!(!is_known_dead(&transport));
    }

    /// Bytes read past the login response would be lost to the multiplexer that
    /// takes the stream over, so MARS refuses to start over them.
    #[tokio::test]
    async fn mars_cannot_start_over_bytes_read_past_the_login_response() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        for read_ahead in [false, true] {
            let (mut transport, mut server) = create_readable_network_transport(&context);
            let mut bytes = tabular_packet(&[0; 8], true);
            if read_ahead {
                bytes.extend_from_slice(&tabular_packet(&[0; 8], true)[..4]);
            }
            server.write_all(&bytes).await.unwrap();
            transport.get_new_tds_packet().await.unwrap();
            transport.tds_read_buffer.reset_to_length(0);

            let taken = transport.take_raw_stream();
            assert_eq!(
                matches!(taken, Err(crate::error::Error::ProtocolError(_))),
                read_ahead,
                "read ahead: {read_ahead}"
            );
            assert_eq!(taken.is_ok(), !read_ahead);
        }
    }

    /// A request owes its session a response from the packet that ends it until
    /// the response's final packet is read, whatever the statement state, and
    /// the session is never clean meanwhile. A message withdrawn with
    /// EOM | IGNORE is owed its DONE_ERROR the same way (MS-TDS 2.2.1.7).
    #[tokio::test]
    async fn a_smp_request_is_owed_its_response_until_the_final_packet() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let request = |eom| tabular_packet(b"request", eom);

        transport.send(&request(false)).await.unwrap();
        assert!(!transport.smp_response_owed());
        transport.send(&request(true)).await.unwrap();
        assert!(transport.smp_response_owed());
        assert!(!transport.is_smp_clean());

        let first = tabular_packet(b"first", false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, first.len(), 1, 4).unwrap(),
            &first,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(transport.smp_response_owed());
        let last = tabular_packet(b"last", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, last.len(), 2, 4).unwrap(),
            &last,
        )
        .await;
        while !transport.try_read_tds_packet().unwrap() {
            tokio::task::yield_now().await;
        }
        assert!(!transport.smp_response_owed());
        transport.tds_read_buffer.consume_bytes(9).unwrap();
        assert!(transport.is_smp_clean());

        let mut ignored = request(true);
        ignored[1] |= PacketStatusFlags::Ignore as u8;
        transport.send(&ignored).await.unwrap();
        assert!(transport.smp_response_owed());
        assert!(!transport.is_smp_clean());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);

        let done_error = tabular_packet(&[0xFD, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done_error.len(), 3, 4).unwrap(),
            &done_error,
        )
        .await;
        transport.tds_read_buffer.reset_to_length(0);
        while !transport.try_read_tds_packet().unwrap() {
            tokio::task::yield_now().await;
        }
        assert!(!transport.smp_response_owed());
        transport.tds_read_buffer.consume_bytes(13).unwrap();
        assert!(transport.is_smp_clean());
    }

    /// A message's first `SMP_INLINE_PACKETS` packets and its EOM packet are
    /// written on the sender's thread while the writer is idle, on the wire before
    /// the driver task runs; a long message's later packets go to the task, and
    /// the next message counts from its start again.
    #[tokio::test]
    async fn a_smp_message_writes_its_first_packets_and_its_eom_inline() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        use futures::FutureExt;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        // Credit for every packet below, so none waits for it.
        write_smp_frame(&mut server, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        let messages: [&[bool]; 2] = [&[false, false, false, false, false, true], &[false, true]];
        let mut inline = Vec::new();
        let mut seqnum = 0u32;
        for (response_seqnum, eoms) in (1..).zip(messages) {
            for &eom in eoms {
                seqnum += 1;
                let packet = tabular_packet(&[seqnum as u8], eom);
                let sent = transport.send(&packet).now_or_never();
                assert!(matches!(sent, Some(Ok(()))), "packet {seqnum}: {sent:?}");
                let mut frame = vec![0u8; SMP_HEADER_SIZE + packet.len()];
                let on_wire = server.read_exact(&mut frame).now_or_never().is_some();
                if !on_wire {
                    server.read_exact(&mut frame).await.unwrap();
                }
                inline.push(on_wire);
                let header =
                    SmpHeader::decode(frame[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
                assert_eq!(header.seqnum, seqnum);
                assert_eq!(&frame[SMP_HEADER_SIZE..], &packet[..]);
            }
            // The response's final packet, read so the session takes the next message.
            let response = tabular_packet(&done_token(0), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, response.len(), response_seqnum, 100).unwrap(),
                &response,
            )
            .await;
            transport.tds_read_buffer.reset_to_length(0);
            while !transport.try_read_tds_packet().unwrap() {
                tokio::task::yield_now().await;
            }
            assert!(!transport.smp_response_owed());
        }
        assert_eq!(inline, [true, true, true, true, false, true, true, true]);
    }

    /// Sends one message of `eoms.len()` packets. A packet that waits for send
    /// credit gets `grant` more packets of it in an `ACK`. Returns, per packet,
    /// whether it reached the wire before the driver task ran (written inline),
    /// whether it waited, and the transport's `window_bound` after it.
    async fn send_granting_credit(
        transport: &mut NetworkTransport,
        server: &mut DuplexStream,
        eoms: &[bool],
        grant: u32,
    ) -> Vec<(bool, bool, bool)> {
        use crate::connection::transport::smp::{INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpHeader};
        use futures::FutureExt;
        let mut window = INITIAL_SMP_WINDOW;
        let mut sent = Vec::new();
        for (seqnum, &eom) in (1u32..).zip(eoms) {
            let packet = tabular_packet(&[seqnum as u8], eom);
            let waited = {
                let send = transport.send(&packet);
                tokio::pin!(send);
                match futures::poll!(&mut send) {
                    Poll::Ready(result) => {
                        result.unwrap();
                        false
                    }
                    Poll::Pending => {
                        window += grant;
                        write_smp_frame(server, SmpHeader::ack(0, 0, window), &[]).await;
                        send.await.unwrap();
                        true
                    }
                }
            };
            let mut frame = vec![0u8; SMP_HEADER_SIZE + packet.len()];
            let on_wire = server.read_exact(&mut frame).now_or_never().is_some();
            if !on_wire {
                server.read_exact(&mut frame).await.unwrap();
            }
            let header = SmpHeader::decode(frame[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
            assert_eq!(header.seqnum, seqnum);
            sent.push((on_wire, waited, transport.smp_request.window_bound));
        }
        sent
    }

    /// Past its first packets, a message that keeps running out of credit writes
    /// each packet that waited for it inline, and the packet after it, which the
    /// same `ACK` admits: SQL Server grants two packets per `ACK`
    /// (spec-ambiguities.md, MC-SMP 3.1.3.1).
    #[tokio::test]
    async fn a_message_waiting_for_credit_writes_what_each_ack_admits_inline() {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let eoms = [false, false, false, false, false, false, false, true];
        let sent = send_granting_credit(&mut transport, &mut server, &eoms, 2).await;
        let quiet = (true, false, false);
        assert_eq!(
            sent,
            [
                quiet,
                quiet,
                quiet,
                quiet,
                (true, true, true),
                quiet,
                (true, true, true),
                quiet,
            ],
            "(inline, waited, window_bound) per packet"
        );
    }

    /// Only the packet right after a credit wait follows it inline: one that
    /// finds credit without waiting goes back to the driver task, so a sender
    /// that keeps ahead of the peer's credit keeps overlapping its encoding with
    /// the task's writes.
    #[tokio::test]
    async fn only_the_packet_after_a_credit_wait_follows_it_inline() {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let eoms = [false, false, false, false, false, false, false, true];
        let sent = send_granting_credit(&mut transport, &mut server, &eoms, 4).await;
        let on_wire: Vec<bool> = sent.iter().map(|&(inline, ..)| inline).collect();
        assert_eq!(on_wire, [true, true, true, true, true, true, false, true]);
    }

    /// An EOM packet that waited for credit leaves no wait behind for the next
    /// message.
    #[tokio::test]
    async fn an_eom_packet_that_waited_for_credit_ends_the_wait() {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let eoms = [false, false, false, false, true];
        let sent = send_granting_credit(&mut transport, &mut server, &eoms, 2).await;
        assert_eq!(
            sent[4],
            (true, true, false),
            "(inline, waited, window_bound)"
        );
    }

    /// A DONE-family token of the given type and status (MS-TDS 2.2.7.6).
    fn done_of(kind: TokenType, status: u16) -> [u8; 13] {
        let mut done = [0u8; 13];
        done[0] = kind as u8;
        done[1..3].copy_from_slice(&status.to_le_bytes());
        done
    }

    fn done_token(status: u16) -> [u8; 13] {
        done_of(TokenType::Done, status)
    }

    /// The next frame the client sent the peer, skipping ACKs; `None` once the
    /// client ended the stream.
    async fn read_peer_frame(
        peer: &mut DuplexStream,
    ) -> Option<(crate::connection::transport::smp::SmpHeader, Vec<u8>)> {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        loop {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            timeout(Duration::from_secs(5), peer.read_exact(&mut raw))
                .await
                .expect("the client writes or ends the stream")
                .ok()?;
            let header = SmpHeader::decode(&raw).unwrap();
            let mut payload = vec![0u8; header.length as usize - SMP_HEADER_SIZE];
            peer.read_exact(&mut payload).await.ok()?;
            if header.flags != SmpFlags::Ack {
                return Some((header, payload));
            }
        }
    }

    async fn settle_in_background(
        mut transport: NetworkTransport,
    ) -> tokio::task::JoinHandle<(NetworkTransport, TdsResult<()>)> {
        tokio::spawn(async move {
            let result = transport
                .settle_smp_session(Instant::now() + Duration::from_secs(5))
                .await;
            (transport, result)
        })
    }

    /// A request may still run when its parser state is lost: it is cancelled
    /// with ATTENTION, and the drain stops only at a message whose last token is
    /// a DONE with ATTN and without MORE (MS-TDS 2.2.1.7), the acknowledgement,
    /// whose 13 bytes may straddle packets.
    #[tokio::test]
    async fn a_smp_session_owed_a_response_is_settled_with_attention() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Attention);
        let settle = settle_in_background(transport).await;

        assert_eq!(read_peer_frame(&mut server).await.unwrap().1[0], 0x04);
        let (_, attention) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
        let ack = done_of(TokenType::DoneProc, 0x0020);
        let messages: [Vec<u8>; 4] = [
            // The response ends before the server sees the ATTENTION.
            tabular_packet(&[b"rows".as_slice(), &done_token(0x0010)].concat(), true),
            // ATTN with MORE is not the last DONE of its response.
            tabular_packet(&done_token(0x0021), true),
            tabular_packet(&[b"x".as_slice(), &ack[..5]].concat(), false),
            tabular_packet(&ack[5..], true),
        ];
        for (seqnum, packet) in (1..).zip(&messages) {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), seqnum, 4).unwrap(),
                packet,
            )
            .await;
        }
        let (transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean());
        // The drain stopped at the acknowledgement, not at a message before it.
        let mut transport = transport;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!transport.try_read_tds_packet().unwrap());
    }

    /// Settling a session ends at its one deadline in every wait it makes: for the
    /// answer to its ATTENTION, and for the send credit to write an ATTENTION or a
    /// withdrawal (MS-TDS 2.2.1.7). The session then counts as dead; a settlement
    /// answered in time is not cut short.
    #[tokio::test(start_paused = true)]
    async fn settling_a_smp_session_ends_at_its_deadline_in_every_wait() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::connection::transport::tds_transport::TdsTransport;
        const BUDGET: Duration = Duration::from_millis(300);
        for wait in [
            "reading the response",
            "sending the attention packet",
            "sending the withdrawal packet",
            "nothing: answered in time",
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            // Unacknowledged, four packets spend the session's initial send credit.
            let spent = wait.starts_with("sending");
            let withdrawn = wait == "sending the withdrawal packet";
            let packets = if spent { 4 } else { 1 };
            for packet in 1..=packets {
                let eom = packet == packets && !withdrawn;
                transport
                    .send(&tabular_packet(b"request", eom))
                    .await
                    .unwrap();
            }
            let started = Instant::now();
            let settle = tokio::spawn(async move {
                let result = transport.settle_smp_session(started + BUDGET).await;
                (transport, result)
            });
            if !spent {
                let _request = read_peer_frame(&mut server).await.unwrap();
                let (_, attention) = read_peer_frame(&mut server).await.unwrap();
                assert_eq!(
                    attention,
                    crate::test_packet_support::ATTENTION_PACKET,
                    "{wait}"
                );
                if wait.starts_with("nothing") {
                    tokio::time::sleep(BUDGET / 2).await;
                    let ack = tabular_packet(&done_token(0x0020), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, ack.len(), 1, 4).unwrap(),
                        &ack,
                    )
                    .await;
                }
            }
            let (transport, result) = timeout(Duration::from_secs(10), settle)
                .await
                .expect("settling ends")
                .unwrap();
            let elapsed = started.elapsed();
            match &result {
                Ok(()) => {
                    assert!(wait.starts_with("nothing"), "{wait}");
                    assert!(
                        elapsed <= BUDGET / 2 + Duration::from_millis(1),
                        "{elapsed:?}"
                    );
                    assert!(transport.is_smp_clean());
                }
                Err(TimeoutError(TimeoutErrorType::String(m))) => {
                    assert_eq!(m, &format!("Timed out {wait} to settle a MARS session"));
                    assert!(
                        elapsed >= BUDGET && elapsed <= BUDGET + Duration::from_millis(1),
                        "{wait}: {elapsed:?}"
                    );
                    assert!(TdsTransport::is_connection_dead(&transport), "{wait}");
                }
                other => panic!("{wait}: {other:?}"),
            }
        }
    }

    /// A settlement's drain stops at its deadline even while the server keeps
    /// packets ready, as rows of a cancelled response arriving as fast as they are
    /// read within the receive window: a ready read never parks, so no read timeout
    /// would ever fire.
    #[tokio::test]
    async fn a_settlement_drain_ends_at_its_deadline_while_packets_keep_coming() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        const WINDOW: u32 = 64;
        let (mut transport, mut server) =
            create_smp_network_transport_with_window(512, WINDOW).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        // Sends frames of 32 packets of rows as long as the client's window allows,
        // reading the window from each frame the client sends.
        let flood = tokio::spawn(async move {
            let rows = tabular_packet(&[0xAB; 64], false).repeat(32);
            let (mut seqnum, mut window) = (0u32, WINDOW);
            loop {
                while seqnum < window {
                    seqnum += 1;
                    let mut frame = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(0, rows.len(), seqnum, 4)
                        .unwrap()
                        .encode(&mut frame);
                    if server
                        .write_all(&[&frame[..], &rows].concat())
                        .await
                        .is_err()
                    {
                        return seqnum;
                    }
                }
                let mut raw = [0u8; SMP_HEADER_SIZE];
                if server.read_exact(&mut raw).await.is_err() {
                    return seqnum;
                }
                let header = SmpHeader::decode(&raw).unwrap();
                let mut payload = vec![0u8; header.length as usize - SMP_HEADER_SIZE];
                if server.read_exact(&mut payload).await.is_err() {
                    return seqnum;
                }
                window = window.max(header.wndw);
            }
        });

        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(3),
            transport.settle_smp_session(started + Duration::from_millis(300)),
        )
        .await
        .expect("the drain stops at its deadline");
        assert!(
            matches!(&result, Err(TimeoutError(TimeoutErrorType::String(m)))
                if m == "Timed out reading the response to settle a MARS session"),
            "{result:?}"
        );
        drop(transport);
        let frames = timeout(Duration::from_secs(5), flood)
            .await
            .unwrap()
            .unwrap();
        assert!(
            frames > 2 * WINDOW,
            "frames kept coming past the window: {frames}"
        );
    }

    /// The packets still framing a response whose final DONE was read are read
    /// before the session's next message, within the attention timeout since the
    /// request's outcome is known: a server that never sends them fails that
    /// message then, and the session counts as dead.
    #[tokio::test(start_paused = true)]
    async fn a_framing_tail_that_never_comes_fails_the_next_message_at_the_attention_timeout() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::connection::transport::tds_transport::TdsTransport;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"first", true))
            .await
            .unwrap();
        let last_done = tabular_packet(&done_token(0x0000), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, last_done.len(), 1, 4).unwrap(),
            &last_done,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        let started = Instant::now();
        let sent = timeout(
            Duration::from_secs(10),
            transport.send(&tabular_packet(b"second", true)),
        )
        .await
        .expect("the send ends");
        assert!(
            matches!(&sent, Err(TimeoutError(TimeoutErrorType::String(m)))
                if m == "Timed out reading the response to settle a MARS session"),
            "{sent:?}"
        );
        let budget = Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= budget && elapsed <= budget + Duration::from_millis(1),
            "{elapsed:?}"
        );
        assert!(TdsTransport::is_connection_dead(&transport));
    }

    /// SQL Server 2025's answer to a withdrawn bulk load's data (BulkLoad, 0x07),
    /// captured live: INFO 3621 "The statement has been terminated." from `sql1`,
    /// then a DONE with DONE_ERROR (spec-ambiguities.md, MS-TDS 2.2.1.7).
    const WITHDRAWN_BULK_LOAD_ANSWER: [u8; 106] = [
        0xab, 0x5a, 0x00, 0x25, 0x0e, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x54, 0x00, 0x68, 0x00,
        0x65, 0x00, 0x20, 0x00, 0x73, 0x00, 0x74, 0x00, 0x61, 0x00, 0x74, 0x00, 0x65, 0x00, 0x6d,
        0x00, 0x65, 0x00, 0x6e, 0x00, 0x74, 0x00, 0x20, 0x00, 0x68, 0x00, 0x61, 0x00, 0x73, 0x00,
        0x20, 0x00, 0x62, 0x00, 0x65, 0x00, 0x65, 0x00, 0x6e, 0x00, 0x20, 0x00, 0x74, 0x00, 0x65,
        0x00, 0x72, 0x00, 0x6d, 0x00, 0x69, 0x00, 0x6e, 0x00, 0x61, 0x00, 0x74, 0x00, 0x65, 0x00,
        0x64, 0x00, 0x2e, 0x00, 0x04, 0x73, 0x00, 0x71, 0x00, 0x6c, 0x00, 0x31, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0xfd, 0x02, 0x00, 0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];

    /// A message the server holds only part of is ended by a packet carrying
    /// IGNORE and EOM, of the message's type and with its next PacketID, and no
    /// payload (MS-TDS 2.2.1.7, 2.2.3.1.3); no ATTENTION may follow an incomplete
    /// request. Only an answer that ends in a DONE_ERROR after nothing but INFO
    /// tokens settles it, in however many packets it arrives.
    #[tokio::test]
    async fn a_smp_session_holding_part_of_a_message_is_withdrawn() {
        use crate::connection::transport::smp::SmpHeader;
        let partial = [0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4];
        let answers: [(&str, Vec<u8>, bool); 8] = [
            ("DONE_ERROR", done_token(0x0002).to_vec(), true),
            (
                "SQL Server's answer to a withdrawn bulk load",
                WITHDRAWN_BULK_LOAD_ANSWER.to_vec(),
                true,
            ),
            ("DONE without ERROR", done_token(0x0000).to_vec(), false),
            (
                "DONE_ERROR with SRVERROR",
                done_token(0x0102).to_vec(),
                false,
            ),
            (
                "DONEPROC_ERROR",
                done_of(TokenType::DoneProc, 0x0002).to_vec(),
                false,
            ),
            (
                "a token before the DONE_ERROR",
                [&[0x79, 0, 0, 0, 0][..], &done_token(0x0002)].concat(),
                false,
            ),
            (
                "an ERROR before the DONE_ERROR",
                [&[0xAA, 0, 0][..], &done_token(0x0002)].concat(),
                false,
            ),
            (
                "an INFO longer than the answer",
                [&[0xAB, 0x20, 0][..], &done_token(0x0002)].concat(),
                false,
            ),
        ];
        for (answer, payload, accepted) in answers {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            transport.send(&partial).await.unwrap();
            assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);
            let settle = settle_in_background(transport).await;

            assert_eq!(read_peer_frame(&mut server).await.unwrap().1, partial);
            let (_, terminator) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!(
                terminator,
                [0x03, 0x03, 0x00, 0x08, 0x00, 0x00, 0x06, 0x00],
                "{answer}"
            );
            let chunks: Vec<&[u8]> = payload.chunks(64).collect();
            for (seqnum, chunk) in (1..).zip(&chunks) {
                let packet =
                    tabular_packet(chunk, usize::try_from(seqnum).unwrap() == chunks.len());
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, packet.len(), seqnum, 4).unwrap(),
                    &packet,
                )
                .await;
            }
            let (transport, result) = settle.await.unwrap();
            assert_eq!(result.is_ok(), accepted, "{answer}: {result:?}");
            assert_eq!(transport.is_smp_clean(), accepted, "{answer}");
        }
    }

    /// A withdrawal's answer is kept whole to be checked, so one larger than a
    /// few INFO tokens and a DONE ends the settlement instead of growing without
    /// bound.
    #[tokio::test]
    async fn an_oversized_withdrawal_answer_is_refused() {
        let context = ClientContext {
            packet_size: 512,
            ..Default::default()
        };
        let (mut transport, mut server) = create_readable_network_transport(&context);
        let text = [0u8; 9000];
        let info = [&[0xAB][..], &9000u16.to_le_bytes(), &text].concat();
        let answer = [&info[..], &done_token(0x0002)].concat();
        let writer = tokio::spawn(async move {
            let chunks: Vec<&[u8]> = answer.chunks(500).collect();
            for (index, chunk) in chunks.iter().enumerate() {
                let packet = tabular_packet(chunk, index + 1 == chunks.len());
                if server.write_all(&packet).await.is_err() {
                    break;
                }
            }
            server
        });
        let result = transport
            .drain_unparsed(
                Instant::now() + Duration::from_secs(5),
                UnparsedEnd::Withdrawal,
            )
            .await;
        assert!(
            matches!(&result, Err(crate::error::Error::ProtocolError(message)) if message.contains("more than")),
            "{result:?}"
        );
        drop(transport);
        let _server = writer.await.unwrap();
    }

    /// A session holding part of a message and response data the client has not
    /// read cannot be withdrawn: the withdrawal's answer could not be told from
    /// that data.
    #[tokio::test]
    async fn a_smp_session_holding_part_of_a_message_and_unread_data_is_unsettleable() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&[0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4])
            .await
            .unwrap();
        let packet = tabular_packet(&done_token(0x0002), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, packet.len(), 1, 4).unwrap(),
            &packet,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Unsettleable);
    }

    /// Once the response's final DONE is read, the server has finished, so the
    /// packets still framing it are read without an ATTENTION, and nothing but
    /// framing may follow. A final DONE is noticed on both token read paths.
    #[tokio::test]
    async fn a_smp_response_whose_final_done_was_read_is_settled_by_its_framing() {
        use crate::connection::transport::smp::SmpHeader;
        for (buffered, trailer, settles) in [
            (true, Vec::new(), true),
            (false, Vec::new(), true),
            (true, b"more".to_vec(), false),
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();
            let last_done = tabular_packet(&done_token(0x0010), false);
            let frame = SmpHeader::data(0, last_done.len(), 1, 4).unwrap();
            let mut server = if buffered {
                write_smp_frame(&mut server, frame, &last_done).await;
                transport.read_tds_packet().await.unwrap();
                let token = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(token, Tokens::Done(_)));
                server
            } else {
                let write = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    write_smp_frame(&mut server, frame, &last_done).await;
                    server
                });
                let token = transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(token, Tokens::Done(_)));
                write.await.unwrap()
            };
            assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

            let framing = tabular_packet(&trailer, true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, framing.len(), 2, 4).unwrap(),
                &framing,
            )
            .await;
            let result = transport
                .settle_smp_session(Instant::now() + Duration::from_secs(5))
                .await;
            assert_eq!(result.is_ok(), settles, "{trailer:?}: {result:?}");
            assert_eq!(transport.is_smp_clean(), settles);
            // Only the request went out: no ATTENTION.
            drop(transport);
            assert_eq!(read_peer_frame(&mut server).await.unwrap().1[0], 0x04);
            assert!(
                read_peer_frame(&mut server)
                    .await
                    .is_none_or(|(_, payload)| payload.is_empty())
            );
        }
    }

    /// An INSERT BULK preamble's response leaves the server waiting for bulk
    /// data, so the session is cancelled with ATTENTION, not reused, until a
    /// BulkLoad packet follows.
    #[tokio::test]
    async fn a_smp_session_awaiting_bulk_data_is_settled_with_attention() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport.note_awaiting_bulk_load();
        assert!(!transport.is_smp_clean());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Attention);
        let settle = settle_in_background(transport).await;
        assert_eq!(
            read_peer_frame(&mut server).await.unwrap().1,
            crate::test_packet_support::ATTENTION_PACKET
        );
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), 1, 4).unwrap(),
            &ack,
        )
        .await;
        let (mut transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean());

        transport.note_awaiting_bulk_load();
        transport
            .send(&[0x07, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x00, 0x81])
            .await
            .unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);
    }

    /// `pending_bulk_load_preamble` promotes `awaiting_bulk_load` atomically
    /// when a non-ignored EOM packet commits (not on non-EOM or `EOM | IGNORE`),
    /// so even when a complete EOM response containing unexpected tokens + DONE
    /// is already buffered (`smp_response_owed() == false`), `smp_settlement()`
    /// stays `Attention` rather than `Discard`/`Clean`/`Close` until confirmed
    /// rejection clears it.
    #[tokio::test]
    async fn pending_bulk_load_preamble_arms_awaiting_bulk_load_at_eom_commit() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::io::packet_reader::TdsPacketReader;

        let (mut transport, mut server) = create_smp_network_transport(512).await;

        // 1. Non-EOM followed by EOM | IGNORE consumes the pending arm without
        // setting awaiting_bulk_load.
        transport.set_pending_bulk_load_preamble(true);
        transport
            .send(&[0x01, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x00, 0xAA])
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();
        assert!(!transport.awaiting_bulk_load());
        transport
            .send(&[0x01, 0x03, 0x00, 0x08, 0x00, 0x00, 0x02, 0x00])
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();
        assert!(!transport.awaiting_bulk_load());
        // Acknowledge the withdrawal DONE_ERROR so the session is clean again.
        let withdraw_ack = tabular_packet(&done_token(0x0002), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, withdraw_ack.len(), 1, 4).unwrap(),
            &withdraw_ack,
        )
        .await;
        let mut drain = [0u8; 13];
        transport.read_bytes(&mut drain).await.unwrap();
        assert!(transport.is_smp_clean());

        // 2. Non-ignored EOM commits awaiting_bulk_load immediately; even after
        // reading the first token of a fully buffered EOM reply (so
        // smp_response_owed() is already false while DONE stays unread),
        // smp_settlement() must be Attention, never Discard or Clean.
        transport.set_pending_bulk_load_preamble(true);
        transport
            .send(&[0x01, 0x01, 0x00, 0x09, 0x00, 0x00, 0x01, 0x00, 0xAA])
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();
        assert!(transport.awaiting_bulk_load());

        let mut malformed_tokens = vec![0xA9, 0x00, 0x00]; // ORDER + DONE in one EOM packet
        malformed_tokens.extend_from_slice(&done_token(0x0000));
        let pkt = tabular_packet(&malformed_tokens, true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, pkt.len(), 2, 5).unwrap(),
            &pkt,
        )
        .await;
        let mut order = [0u8; 3];
        transport.read_bytes(&mut order).await.unwrap();
        assert!(
            !transport.smp_response_owed(),
            "entire single-packet EOM reply is already framed in the read buffer"
        );
        assert!(transport.awaiting_bulk_load());
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Attention,
            "buffered unread bytes after failed preamble must settle with Attention, not Discard"
        );

        // 3. Clearing awaiting_bulk_load after draining the rest of a confirmed
        // rejection restores Clean settlement.
        let mut rest = [0u8; 13];
        transport.read_bytes(&mut rest).await.unwrap();
        transport.clear_awaiting_bulk_load();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Clean);
    }

    /// A session whose request may still run is never closed with a FIN, which
    /// would put the server session in the kill state (spec-ambiguities.md,
    /// MC-SMP 3.1.4.4): dropping it ends the connection instead. Settled or idle
    /// sessions still close with a FIN.
    #[tokio::test]
    async fn dropping_a_smp_session_whose_request_may_run_retires_the_connection() {
        use crate::connection::transport::smp::SmpFlags;
        for request_running in [true, false] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            transport
                .send(&tabular_packet(b"request", request_running))
                .await
                .unwrap();
            if !request_running {
                transport
                    .send(&tabular_packet(b"rest", true))
                    .await
                    .unwrap();
                let done = tabular_packet(&done_token(0x0000), true);
                write_smp_frame(
                    &mut server,
                    crate::connection::transport::smp::SmpHeader::data(0, done.len(), 1, 4)
                        .unwrap(),
                    &done,
                )
                .await;
                while !transport.try_read_tds_packet().unwrap() {
                    tokio::task::yield_now().await;
                }
                transport.discard_unread();
                assert!(transport.is_smp_clean());
            }
            let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
                panic!("an SMP transport");
            };
            // Owned as the connection owns it: dropping the last owner aborts the
            // transport without writing what is still queued.
            let _mux = session.multiplexer();
            drop(transport);
            assert_eq!(session.is_dead(), request_running);
            // The session's FIN goes out once its last handle is gone.
            drop(session);
            let mut flags = Vec::new();
            while let Some((header, _)) = read_peer_frame(&mut server).await {
                flags.push(header.flags);
                if header.flags == SmpFlags::Fin {
                    break;
                }
            }
            assert_eq!(
                flags.contains(&SmpFlags::Fin),
                !request_running,
                "{flags:?}"
            );
        }
    }

    /// A session whose request may still run marks its connection retired even
    /// once the connection failed: the failure hook may not have decided yet
    /// whether the connection recovers, and the request releases its admission
    /// once the session is gone.
    #[tokio::test]
    async fn dropping_a_smp_session_after_its_connection_failed_still_retires_it() {
        let (mut transport, server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        drop(server);
        timeout(Duration::from_secs(5), async {
            while !session.is_dead() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the end of stream fails the connection");
        assert!(!session.connection_retired());
        drop(transport);
        assert!(session.connection_retired());
    }

    /// Only a DONE or DONEPROC with neither MORE nor DONE_RPCINBATCH, which marks
    /// an RPC that is not its batch's last (MS-TDS 2.2.7.8), ends a response.
    /// After any other DONE-family token the request may still be running, so the
    /// session is cancelled, not settled by its framing.
    #[tokio::test]
    async fn a_smp_response_does_not_end_before_its_final_done() {
        use crate::connection::transport::smp::SmpHeader;
        for (token, label) in [
            (done_of(TokenType::Done, 0x0001), "DONE with MORE"),
            (
                done_of(TokenType::DoneProc, 0x0080),
                "DONEPROC with DONE_RPCINBATCH",
            ),
            (done_of(TokenType::DoneInProc, 0x0000), "DONEINPROC"),
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();
            let packet = tabular_packet(&token, false);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), 1, 4).unwrap(),
                &packet,
            )
            .await;
            transport.read_tds_packet().await.unwrap();
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap();
            assert_eq!(
                transport.smp_settlement(),
                SmpSettlement::Attention,
                "{label}"
            );
        }
    }

    /// The packets framing a response's final DONE may share its `[MC-SMP]`
    /// frame, and are then left unframed when the DONE is read: they are read as
    /// its framing all the same, not taken for a reason to close the session.
    #[tokio::test]
    async fn a_smp_response_framed_within_its_last_frame_is_settled_by_its_framing() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let frame = [
            tabular_packet(&done_token(0x0000), false),
            tabular_packet(&[], true),
        ]
        .concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, frame.len(), 1, 4).unwrap(),
            &frame,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);
        transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        assert!(transport.is_smp_clean());
    }

    /// The packets still framing a response whose final DONE was read are read
    /// before the next message starts: left unread, their end of message would be
    /// taken for the new message's response. No message may start while a
    /// response is still under way.
    #[tokio::test]
    async fn a_smp_session_reads_the_previous_responses_framing_before_a_new_message() {
        use crate::connection::transport::smp::SmpHeader;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"first", true))
            .await
            .unwrap();
        assert!(matches!(
            transport.send(&tabular_packet(b"second", true)).await,
            Err(crate::error::Error::ImplementationError(_))
        ));
        for (seqnum, packet) in (1..).zip([
            tabular_packet(&done_token(0x0000), false),
            tabular_packet(&[], true),
        ]) {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), seqnum, 4).unwrap(),
                &packet,
            )
            .await;
        }
        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));

        transport
            .send(&tabular_packet(b"second", true))
            .await
            .unwrap();
        assert!(transport.smp_response_owed());
        let done = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done.len(), 3, 4).unwrap(),
            &done,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert_eq!(
            transport.tds_read_buffer.get_remaining_byte_count(),
            13,
            "the first packet read is the second response's"
        );
    }

    /// A request starts from none of the facts its session's previous request left,
    /// however that one ended: answered (its final DONE read and its framing),
    /// failed (that DONE marked DONE_ERROR), rejected (its packet dropped before it
    /// committed), withdrawn and answered, or cancelled with its ATTENTION
    /// acknowledged, by the session's settlement or by its interrupted read; an
    /// ATTENTION carries no data (MS-TDS 2.2.3.1.1). The previous request asks for
    /// RESETCONNECTION, recorded as dispatched only once its packet commits (MS-TDS
    /// 2.2.3.1.2); re-arming a reset whose message was withdrawn is the client's.
    /// While its own response is owed the next request may still run, so a session
    /// dropped then is cancelled with an ATTENTION, neither closed with a FIN nor
    /// cached (spec-ambiguities.md, MC-SMP 3.1.4.4).
    #[tokio::test]
    async fn a_smp_request_starts_from_none_of_the_previous_requests_facts() {
        use crate::connection::transport::smp::SmpHeader;
        let with_reset = |payload: &[u8], eom: bool| {
            let mut packet = tabular_packet(payload, eom);
            packet[1] |= PacketStatusFlags::ResetConnection as u8;
            packet
        };
        for previous in [
            "answered",
            "failed",
            "rejected",
            "withdrawn",
            "cancelled",
            "interrupted",
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            match previous {
                "answered" | "failed" => {
                    transport.send(&with_reset(b"first", true)).await.unwrap();
                    let status = if previous == "failed" { 0x0002 } else { 0x0000 };
                    for (seqnum, packet) in (1..).zip([
                        tabular_packet(&done_token(status), false),
                        tabular_packet(&[], true),
                    ]) {
                        write_smp_frame(
                            &mut server,
                            SmpHeader::data(0, packet.len(), seqnum, 4).unwrap(),
                            &packet,
                        )
                        .await;
                    }
                    transport.read_tds_packet().await.unwrap();
                    assert!(matches!(
                        transport
                            .receive_token(&ParserContext::None(()), None, None)
                            .await
                            .unwrap(),
                        Tokens::Done(_)
                    ));
                    assert_eq!(
                        transport.smp_settlement(),
                        SmpSettlement::Tail,
                        "{previous}"
                    );
                    transport
                        .settle_smp_session(Instant::now() + Duration::from_secs(5))
                        .await
                        .unwrap();
                }
                "rejected" => {
                    // An answered request of four packets spends the session's initial
                    // send credit (MC-SMP 3.1.3.1), so the next one's packet waits for
                    // credit until its deadline drops the send.
                    for packet in 1..=4 {
                        transport
                            .send(&tabular_packet(b"earlier", packet == 4))
                            .await
                            .unwrap();
                    }
                    let answer = tabular_packet(&done_token(0x0000), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, answer.len(), 1, 4).unwrap(),
                        &answer,
                    )
                    .await;
                    transport.read_tds_packet().await.unwrap();
                    assert!(matches!(
                        transport
                            .receive_token(&ParserContext::None(()), None, None)
                            .await
                            .unwrap(),
                        Tokens::Done(_)
                    ));
                    assert!(transport.is_smp_clean());
                    timeout(
                        Duration::from_millis(50),
                        transport.send(&with_reset(b"first", true)),
                    )
                    .await
                    .expect_err("the packet waits for send credit");
                    write_smp_frame(&mut server, SmpHeader::ack(0, 1, 8), &[]).await;
                }
                "interrupted" => {
                    transport.send(&with_reset(b"first", true)).await.unwrap();
                    let context = ParserContext::None(());
                    let cancel = cancelled_handle();
                    let (read, attention) = tokio::join!(
                        transport.receive_token(&context, None, Some(&cancel)),
                        async {
                            let _request = read_peer_frame(&mut server).await.unwrap();
                            let (_, attention) = read_peer_frame(&mut server).await.unwrap();
                            let answer = tabular_packet(&done_token(0x0020), true);
                            write_smp_frame(
                                &mut server,
                                SmpHeader::data(0, answer.len(), 1, 4).unwrap(),
                                &answer,
                            )
                            .await;
                            attention
                        }
                    );
                    assert!(matches!(read, Err(OperationCancelledError(_))), "{read:?}");
                    assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
                    assert_eq!(
                        transport
                            .take_attention_settlement()
                            .map(|settlement| settlement.tokens.len()),
                        Some(1),
                        "only DONE_ATTN is kept"
                    );
                }
                _ => {
                    let withdrawn = previous == "withdrawn";
                    transport
                        .send(&with_reset(b"first", !withdrawn))
                        .await
                        .unwrap();
                    let settle = settle_in_background(transport).await;
                    let _request = read_peer_frame(&mut server).await.unwrap();
                    let (_, sent) = read_peer_frame(&mut server).await.unwrap();
                    let (expected, answer) = if withdrawn {
                        // The partial message's EOM | IGNORE terminator.
                        (
                            [0x04, 0x03, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00],
                            done_token(0x0002),
                        )
                    } else {
                        (
                            crate::test_packet_support::ATTENTION_PACKET,
                            done_token(0x0020),
                        )
                    };
                    assert_eq!(sent, expected, "{previous}");
                    let answer = tabular_packet(&answer, true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, answer.len(), 1, 4).unwrap(),
                        &answer,
                    )
                    .await;
                    let (settled, result) = settle.await.unwrap();
                    result.unwrap();
                    transport = settled;
                }
            }
            assert_eq!(
                transport.take_reset_dispatched(),
                previous != "rejected",
                "{previous}: whether the reset reached the server"
            );
            assert!(transport.is_smp_clean(), "{previous}");

            transport
                .send(&tabular_packet(b"next", true))
                .await
                .unwrap();
            assert_eq!(
                transport.smp_settlement(),
                SmpSettlement::Attention,
                "{previous}: the next request may run until its own final DONE"
            );
            assert!(
                !transport.take_reset_dispatched(),
                "{previous}: the next request asked for no reset"
            );
        }
    }

    /// A read dropped once its ATTENTION reached the wire, before the
    /// acknowledgement, leaves its session unsettleable: the acknowledgement still
    /// to come (MS-TDS 2.2.1.7) would be taken for a second ATTENTION's or for the
    /// next request's response.
    #[tokio::test]
    async fn an_unacknowledged_smp_attention_leaves_its_session_unsettleable() {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let context = ParserContext::None(());
        let cancel = cancelled_handle();
        {
            let mut read = std::pin::pin!(transport.receive_token(&context, None, Some(&cancel)));
            tokio::select! {
                read = &mut read => panic!("nothing acknowledges the ATTENTION: {read:?}"),
                attention = async {
                    let _request = read_peer_frame(&mut server).await.unwrap();
                    read_peer_frame(&mut server).await.unwrap().1
                } => assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET),
            }
        }
        assert_eq!(transport.smp_settlement(), SmpSettlement::Unsettleable);
    }

    /// Each response streams from its own sixteenth packet without EOM, whatever
    /// response came before it on the session: none, a short one, or one that
    /// streamed (`MS-TDS 2.2.3.1.2`).
    #[tokio::test]
    async fn each_smp_response_streams_from_its_own_sixteenth_unended_packet() {
        use crate::connection::transport::smp::SmpHeader;
        for previous in [None, Some(5), Some(STREAMED_RESPONSE_PACKETS)] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session().unwrap().multiplexer();
            let responses = previous
                .into_iter()
                .chain([STREAMED_RESPONSE_PACKETS])
                .map(|unended| unended + 1);
            let mut seqnum = 0;
            let mut streamed_at = Vec::new();
            for packets in responses {
                for packet in 1..=packets {
                    seqnum += 1;
                    let tds = tabular_packet(&[0xAB; 8], packet == packets);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, tds.len(), seqnum, 4).unwrap(),
                        &tds,
                    )
                    .await;
                    timeout(Duration::from_secs(5), transport.get_new_tds_packet())
                        .await
                        .expect("the packet is read")
                        .unwrap();
                    transport.tds_read_buffer.reset_to_length(0);
                    if mux.shared.demand_mode() {
                        streamed_at.push(packet);
                    }
                }
            }
            let last = vec![STREAMED_RESPONSE_PACKETS];
            let expected = if previous == Some(STREAMED_RESPONSE_PACKETS) {
                [last.clone(), last].concat()
            } else {
                last
            };
            assert_eq!(
                streamed_at, expected,
                "after {previous:?} packets without EOM"
            );
        }
    }

    /// An ATTENTION's acknowledgement may end before the packets carrying it do:
    /// they are read before the wait returns, or their end of message would be
    /// taken for the next request's.
    #[tokio::test]
    async fn a_smp_attention_acknowledgement_is_read_to_its_last_packet() {
        use crate::connection::transport::smp::SmpHeader;
        use crate::connection::transport::tds_transport::TdsTransport;
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let peer = tokio::spawn(async move {
            assert_eq!(
                read_peer_frame(&mut server).await.unwrap().1[0],
                PacketType::TabularResult as u8
            );
            assert_eq!(
                read_peer_frame(&mut server).await.unwrap().1,
                crate::test_packet_support::ATTENTION_PACKET
            );
            for (seqnum, packet) in (1..).zip([
                tabular_packet(&done_token(0x0020), false),
                tabular_packet(&[], true),
            ]) {
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, packet.len(), seqnum, 4).unwrap(),
                    &packet,
                )
                .await;
            }
            server
        });
        assert!(
            TdsTransport::send_attention_with_timeout(
                &mut transport,
                &ParserContext::None(()),
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        );
        let _server = peer.await.unwrap();
        assert!(!transport.smp_response_owed());
        assert!(!transport.attention_outstanding());
    }

    /// Test that demonstrates the multi-packet read bug WITHOUT checking internal fields.
    ///
    /// This test verifies the observable behavior: when two TDS packets arrive in a single
    /// network read, BOTH packets must be readable. This test does NOT check `pending_bytes`
    /// or any other internal tracking fields - it only verifies the actual packet data.
    ///
    /// Bug demonstration:
    /// - UNFIXED CODE: The second `get_new_tds_packet()` call will HANG indefinitely because
    ///   the extra bytes from the first read were discarded. The read() call waits for new
    ///   data that will never arrive.
    /// - FIXED CODE: Both packets are correctly read because pending bytes are preserved.
    ///
    /// This test uses a timeout to detect the hang condition in unfixed code.
    #[tokio::test]
    async fn test_multi_packet_coalescing_behavior_only() {
        use byteorder::{BigEndian, ByteOrder};
        use tokio::time::{Duration, timeout};

        let packet_size: u32 = 512;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, server_side) = create_readable_network_transport(&context);

        // Create two TDS packets with DIFFERENT payloads so we can verify correct data
        let packet1_payload: Vec<u8> = (0..24).map(|i| i as u8).collect(); // 0, 1, 2, ... 23
        let packet2_payload: Vec<u8> = (0..24).map(|i| (100 + i) as u8).collect(); // 100, 101, ... 123

        let packet1_total_len: u16 = 8 + packet1_payload.len() as u16;
        let packet2_total_len: u16 = 8 + packet2_payload.len() as u16;

        // Build packet 1
        let mut packet1 = vec![0u8; packet1_total_len as usize];
        packet1[0] = 0x04; // TDS_TABULAR_RESULT
        packet1[1] = 0x00; // Not EOM
        BigEndian::write_u16(&mut packet1[2..4], packet1_total_len);
        packet1[6] = 0x01; // Packet ID = 1
        packet1[8..].copy_from_slice(&packet1_payload);

        // Build packet 2
        let mut packet2 = vec![0u8; packet2_total_len as usize];
        packet2[0] = 0x04; // TDS_TABULAR_RESULT
        packet2[1] = 0x01; // EOM
        BigEndian::write_u16(&mut packet2[2..4], packet2_total_len);
        packet2[6] = 0x02; // Packet ID = 2
        packet2[8..].copy_from_slice(&packet2_payload);

        // Send BOTH packets in a single write - simulating TCP coalescing
        let mut combined_data = packet1.clone();
        combined_data.extend_from_slice(&packet2);

        let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
        framed_writer
            .send(Bytes::copy_from_slice(&combined_data))
            .await
            .expect("Failed to send test data");

        // ============================================================
        // READ FIRST PACKET - should always work
        // ============================================================
        let size1 = transport
            .get_new_tds_packet()
            .await
            .expect("Failed to read first packet");

        assert_eq!(size1, packet1_total_len as usize, "First packet size wrong");

        // Verify first packet content (especially the payload bytes 8..32)
        // Copy data to owned values to avoid borrow issues
        let read_packet1_id = transport.tds_read_buffer.working_buffer[6];
        let read_packet1_payload: Vec<u8> =
            transport.tds_read_buffer.working_buffer[8..size1].to_vec();

        assert_eq!(
            &read_packet1_payload[..],
            &packet1_payload[..],
            "First packet payload corrupted"
        );
        assert_eq!(read_packet1_id, 0x01, "First packet should have ID=1");

        // Reset buffer to prepare for second packet read.
        // We use reset_to_length(0) to properly reset position and length via the API.
        // Note: pending_bytes/pending_bytes_offset are preserved - they track data
        // that hasn't been processed yet (the second packet).
        transport.tds_read_buffer.reset_to_length(0);

        // ============================================================
        // READ SECOND PACKET - THIS IS WHERE THE BUG MANIFESTS
        // ============================================================
        // With UNFIXED code: This will HANG because the second packet's bytes
        // were discarded, and read() waits for data that never comes.
        //
        // With FIXED code: The pending bytes are used, no network read needed.

        let read_result = timeout(
            Duration::from_millis(500), // 500ms is plenty for in-memory data
            transport.get_new_tds_packet(),
        )
        .await;

        // Check if we timed out (BUG) or got a result (FIXED)
        let size2 = match read_result {
            Ok(Ok(size)) => size,
            Ok(Err(e)) => panic!("Error reading second packet: {:?}", e),
            Err(_elapsed) => {
                panic!(
                    "BUG DETECTED: Timed out waiting for second packet!\n\
                     The second packet's bytes were discarded after the first read.\n\
                     This is the multi-packet coalescing bug."
                );
            }
        };

        assert_eq!(
            size2, packet2_total_len as usize,
            "Second packet size wrong"
        );

        // Verify second packet content - this catches data corruption bugs
        let read_packet2_id = transport.tds_read_buffer.working_buffer[6];
        let read_packet2_payload: Vec<u8> =
            transport.tds_read_buffer.working_buffer[8..size2].to_vec();

        assert_eq!(
            &read_packet2_payload[..],
            &packet2_payload[..],
            "Second packet payload corrupted - got wrong data!"
        );
        assert_eq!(read_packet2_id, 0x02, "Second packet should have ID=2");
    }

    /// Test that get_new_tds_packet returns an error (not panic) when pending_bytes
    /// fields contain invalid values that would cause an out-of-bounds access.
    ///
    /// This protects against corrupted or malicious packet data that could cause
    /// the pending_bytes_offset or pending_bytes to point outside the buffer.
    ///
    /// NOTE: This test intentionally mutates internal buffer fields directly to simulate
    /// corrupted state that cannot occur through normal API usage. This is necessary
    /// because we're testing defensive bounds checking against malformed wire data.
    #[tokio::test]
    async fn test_get_new_tds_packet_bounds_check_on_pending_bytes() {
        let packet_size: u32 = 512;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        let (mut transport, _server_side) = create_readable_network_transport(&context);

        // Simulate corrupted state: pending_bytes_offset points way past buffer end.
        // Direct field mutation is intentional here - we're testing defense against
        // invalid state that could only arise from malformed packet data.
        let buffer_len = transport.tds_read_buffer.working_buffer.len();
        transport.tds_read_buffer.pending_bytes = 100;
        transport.tds_read_buffer.pending_bytes_offset = buffer_len + 1000; // Way out of bounds

        // This should return an error, not panic
        let result = transport.get_new_tds_packet().await;
        assert!(
            result.is_err(),
            "Expected error for out-of-bounds pending_bytes_offset"
        );

        let err = result.unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProtocolError(_)),
            "Expected ProtocolError, got {:?}",
            err
        );

        // Reset buffer to clean state, then inject another invalid scenario.
        // Direct mutation is intentional - testing defense against malformed data.
        transport.tds_read_buffer.reset_to_length(0);
        transport.tds_read_buffer.pending_bytes = buffer_len + 500; // Larger than buffer
        transport.tds_read_buffer.pending_bytes_offset = 0;

        let result = transport.get_new_tds_packet().await;
        assert!(
            result.is_err(),
            "Expected error for oversized pending_bytes"
        );

        // Reset buffer, then test: src range valid but dest would overflow.
        // We set buffer_length near the end so base_offset leaves no room for pending bytes.
        transport.tds_read_buffer.reset_to_length(buffer_len - 10);
        transport.tds_read_buffer.pending_bytes = 100; // 100 bytes won't fit at dest
        transport.tds_read_buffer.pending_bytes_offset = 0; // src is valid

        let result = transport.get_new_tds_packet().await;
        assert!(
            result.is_err(),
            "Expected error when dest range exceeds buffer"
        );
    }

    /// Test that get_new_tds_packet validates packet_size_from_header from the wire.
    ///
    /// A malicious or corrupted server could send invalid packet lengths that would
    /// cause panics or incorrect state. This test verifies we return errors instead.
    #[tokio::test]
    async fn test_get_new_tds_packet_validates_packet_length_from_header() {
        use byteorder::{BigEndian, ByteOrder};

        let packet_size: u32 = 512;

        let context = ClientContext {
            packet_size: packet_size as u16,
            encryption_options: EncryptionOptions {
                mode: EncryptionSetting::On,
                trust_server_certificate: true,
                ..EncryptionOptions::default()
            },
            ..Default::default()
        };

        // Test 1: Packet length smaller than header size (8 bytes)
        {
            let (mut transport, server_side) = create_readable_network_transport(&context);

            // Create a malformed packet with length = 4 (less than 8-byte header)
            let mut malformed_packet = vec![0u8; 16];
            malformed_packet[0] = 0x04; // TDS_TABULAR_RESULT
            malformed_packet[1] = 0x01; // EOM
            BigEndian::write_u16(&mut malformed_packet[2..4], 4); // Invalid: only 4 bytes
            malformed_packet[6] = 0x01;

            let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
            framed_writer
                .send(Bytes::copy_from_slice(&malformed_packet))
                .await
                .expect("Failed to send test data");

            let result = transport.get_new_tds_packet().await;
            assert!(
                result.is_err(),
                "Expected error for packet length < header size"
            );
            let err = result.unwrap_err();
            assert!(
                matches!(err, crate::error::Error::ProtocolError(_)),
                "Expected ProtocolError, got {:?}",
                err
            );
        }

        // Test 2: Packet length larger than negotiated max_packet_size
        {
            let (mut transport, server_side) = create_readable_network_transport(&context);

            // Create a packet claiming to be 60000 bytes (way larger than 512 max)
            let mut oversized_packet = vec![0u8; 16];
            oversized_packet[0] = 0x04;
            oversized_packet[1] = 0x01;
            BigEndian::write_u16(&mut oversized_packet[2..4], 60000); // Way too large
            oversized_packet[6] = 0x01;

            let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
            framed_writer
                .send(Bytes::copy_from_slice(&oversized_packet))
                .await
                .expect("Failed to send test data");

            let result = transport.get_new_tds_packet().await;
            assert!(
                result.is_err(),
                "Expected error for packet length > max_packet_size"
            );
            let err = result.unwrap_err();
            assert!(
                matches!(err, crate::error::Error::ProtocolError(_)),
                "Expected ProtocolError, got {:?}",
                err
            );
        }

        // Test 3: Valid packet should still work
        {
            let (mut transport, server_side) = create_readable_network_transport(&context);

            let payload = vec![0xAA; 24];
            let total_len: u16 = 8 + payload.len() as u16;
            let mut valid_packet = vec![0u8; total_len as usize];
            valid_packet[0] = 0x04;
            valid_packet[1] = 0x01;
            BigEndian::write_u16(&mut valid_packet[2..4], total_len);
            valid_packet[6] = 0x01;
            valid_packet[8..].copy_from_slice(&payload);

            let mut framed_writer = FramedWrite::new(server_side, BytesCodec::new());
            framed_writer
                .send(Bytes::copy_from_slice(&valid_packet))
                .await
                .expect("Failed to send test data");

            let result = transport.get_new_tds_packet().await;
            assert!(result.is_ok(), "Valid packet should succeed");
            assert_eq!(result.unwrap(), total_len as usize);
        }
    }

    mod is_connection_dead_tests {
        use super::*;
        use crate::connection::transport::tds_transport::TdsTransport;
        use tokio::net::TcpListener;

        #[tokio::test]
        async fn tcp_stream_alive_returns_false() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let _server = listener.accept().await.unwrap();

            assert!(!client.is_connection_dead());
        }

        #[tokio::test]
        async fn tcp_stream_server_closed_returns_true() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();

            // Close the server side
            drop(server);

            // Give the OS a moment to propagate the TCP FIN
            tokio::time::sleep(Duration::from_millis(50)).await;

            assert!(client.is_connection_dead());
        }

        #[tokio::test]
        async fn network_transport_no_stream_returns_true() {
            let ssl_handler = SslHandler {
                server_host_name: "test".to_string(),
                encryption_options: EncryptionOptions::new(),
            };

            let mut transport = NetworkTransport::new(
                Box::new(tokio::io::duplex(64).0),
                ssl_handler,
                4096,
                EncryptionSetting::Strict,
                false,
            );

            // Remove the stream to simulate a closed transport
            transport.stream = None;

            assert!(transport.is_connection_dead());
        }

        #[tokio::test]
        async fn network_transport_alive_tcp_returns_false() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let _server = listener.accept().await.unwrap();

            let ssl_handler = SslHandler {
                server_host_name: "test".to_string(),
                encryption_options: EncryptionOptions::new(),
            };

            let transport = NetworkTransport::new(
                Box::new(client),
                ssl_handler,
                4096,
                EncryptionSetting::Strict,
                false,
            );

            assert!(!transport.is_connection_dead());
        }

        #[tokio::test]
        async fn network_transport_dead_tcp_returns_true() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();

            let ssl_handler = SslHandler {
                server_host_name: "test".to_string(),
                encryption_options: EncryptionOptions::new(),
            };

            let transport = NetworkTransport::new(
                Box::new(client),
                ssl_handler,
                4096,
                EncryptionSetting::Strict,
                false,
            );

            drop(server);
            tokio::time::sleep(Duration::from_millis(50)).await;

            assert!(transport.is_connection_dead());
        }

        #[tokio::test]
        async fn duplex_stream_uses_default_false() {
            // DuplexStream doesn't override is_connection_dead, so it returns false (default)
            let (client_side, _server_side) = duplex(64);
            assert!(!client_side.is_connection_dead());
        }

        #[tokio::test]
        async fn box_dyn_stream_delegates_to_inner() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();

            let boxed: Box<dyn Stream> = Box::new(client);

            // Alive
            assert!(!boxed.is_connection_dead());

            drop(server);
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Dead
            assert!(boxed.is_connection_dead());
        }
    }

    mod payload_eof_marks_dead_tests {
        use super::*;
        use crate::connection::transport::tds_transport::TdsTransport;
        use tokio::io::AsyncWriteExt;

        /// A packet whose header declares more bytes than are delivered before
        /// the peer closes the socket must mark the connection known-dead, so the
        /// cached liveness check (`connection_known_dead`) reports it without a
        /// fresh socket probe.
        #[tokio::test]
        async fn partial_packet_then_eof_sets_known_dead() {
            let (client_side, mut server_side) = duplex(MAX_BUFFER_SIZE);

            let ssl_handler = SslHandler {
                server_host_name: "test".to_string(),
                encryption_options: EncryptionOptions::new(),
            };

            let mut transport = NetworkTransport::new(
                Box::new(client_side),
                ssl_handler,
                4096,
                EncryptionSetting::On,
                false,
            );

            // Send a complete 8-byte TDS header that declares a 16-byte packet,
            // then close the writer without sending the 8-byte payload. The header
            // loop completes; the payload loop hits EOF.
            let header = [0x04u8, 0x01, 0x00, 0x10, 0x00, 0x00, 0x01, 0x00];
            server_side.write_all(&header).await.unwrap();
            server_side.flush().await.unwrap();
            drop(server_side); // signal EOF to the reader

            let result = transport.read_tds_packet().await;

            assert!(
                result.is_err(),
                "reading a truncated packet must return an error"
            );
            assert!(
                transport.connection_known_dead(),
                "payload EOF must mark the connection known-dead"
            );
        }
    }

    fn generate_random_bytes(length: usize) -> Vec<u8> {
        let mut rng = rand::rng();
        let mut bytes = vec![0u8; length];
        rng.fill(&mut bytes[..]);
        bytes
    }

    #[tokio::test]
    async fn test_read_byte() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let byte_value = rand::rng().random::<u8>();
        let builder = binding.append_byte(byte_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_byte().await.unwrap(), byte_value);
    }

    #[tokio::test]
    async fn test_read_int16() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let int16_value = rand::rng().random::<i16>();
        let builder = binding.append_i16(int16_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_int16().await.unwrap(), int16_value);
    }

    #[tokio::test]
    async fn test_read_uint16() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let uint16_value = rand::rng().random::<u16>();
        let builder = binding.append_u16(uint16_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_uint16().await.unwrap(), uint16_value);
    }

    #[tokio::test]
    async fn test_read_int32() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let int32_value = rand::rng().random::<i32>();
        let builder = binding.append_i32(int32_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_int32().await.unwrap(), int32_value);
    }

    #[tokio::test]
    async fn test_read_uint32() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let uint32_value = rand::rng().random::<u32>();
        let builder = binding.append_u32(uint32_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_uint32().await.unwrap(), uint32_value);
    }

    #[tokio::test]
    async fn test_read_int64() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let int64_value = rand::rng().random::<i64>();
        let builder = binding.append_i64(int64_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_int64().await.unwrap(), int64_value);
    }

    #[tokio::test]
    async fn test_read_uint64() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let uint64_value = rand::rng().random::<u64>();
        let builder = binding.append_u64(uint64_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_uint64().await.unwrap(), uint64_value);
    }

    #[tokio::test]
    async fn test_read_float32() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let float32_value = rand::rng().random::<f32>();
        let builder = binding.append_f32(float32_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_float32().await.unwrap(), float32_value);
    }

    #[tokio::test]
    async fn test_read_float64() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let float64_value = rand::rng().random::<f64>();
        let builder = binding.append_f64(float64_value);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_float64().await.unwrap(), float64_value);
    }

    #[tokio::test]
    async fn test_read_unicode() {
        let unicode_string = "Hello, world";
        let char_count = unicode_string.encode_utf16().count();

        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let builder = binding.append_bytes(&encode_utf16_le(unicode_string));

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(
            reader.read_unicode(char_count).await.unwrap(),
            unicode_string
        );
    }

    #[tokio::test]
    async fn test_read_bytes() {
        let bytes_len = 2000;
        let bytes = generate_random_bytes(bytes_len);
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let builder = binding.append_bytes(&bytes);

        let mut reader = create_network_transport_with_data(&builder.build());

        let mut buffer = vec![0; bytes_len];
        assert_eq!(reader.read_bytes(&mut buffer).await.unwrap(), bytes_len);
        assert_eq!(buffer, bytes);
    }

    #[tokio::test]
    async fn test_read_u8_varbyte() {
        let bytes_len: u8 = 200;
        let data_bytes = generate_random_bytes(bytes_len as usize);
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_byte(bytes_len);
        let builder = binding.append_bytes(&data_bytes);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_u8_varbyte().await.unwrap(), data_bytes);
    }

    #[tokio::test]
    async fn test_read_u16_varbyte() {
        let bytes_len: u16 = 1000;
        let data_bytes = generate_random_bytes(bytes_len as usize);
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_u16(bytes_len);
        let builder = binding.append_bytes(&data_bytes);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_u16_varbyte().await.unwrap(), data_bytes);
    }

    #[tokio::test]
    async fn test_read_varchar_u16_length() {
        let unicode_string = "Hello, world";
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_u16(unicode_string.encode_utf16().count() as u16);
        let builder = binding.append_bytes(&encode_utf16_le(unicode_string));

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(
            reader.read_varchar_u16_length().await.unwrap(),
            Some(unicode_string.to_string())
        );
    }

    #[tokio::test]
    async fn test_read_varchar_u16_length_null() {
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        let builder = binding.append_u16(LENGTH_NULL);

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(reader.read_varchar_u16_length().await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_read_varchar_u8_length() {
        let unicode_string = "Hello, world";
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_byte(unicode_string.encode_utf16().count() as u8);
        let builder = binding.append_bytes(&encode_utf16_le(unicode_string));

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(
            reader.read_varchar_u8_length().await.unwrap(),
            unicode_string
        );
    }

    #[tokio::test]
    async fn test_read_varchar_u8_length_long_string() {
        // A length above 127 truncates if the shift is applied before widening
        // to usize: `200u8 << 1 == 144`, which would read 144 bytes instead of
        // 400 and desynchronize the stream.
        let unicode_string = "a".repeat(200);
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_byte(unicode_string.encode_utf16().count() as u8);
        let builder = binding.append_bytes(&encode_utf16_le(&unicode_string));

        let mut reader = create_network_transport_with_data(&builder.build());

        assert_eq!(
            reader.read_varchar_u8_length().await.unwrap(),
            unicode_string
        );
    }

    #[tokio::test]
    async fn test_packet_header_split_across_reads() {
        let unicode_string = "Hello, world";
        let mut binding = TestPacketBuilder::new(PacketType::PreLogin);
        binding.append_byte(unicode_string.encode_utf16().count() as u8);
        let builder = binding.append_bytes(&encode_utf16_le(unicode_string));

        // 3-byte chunks split the 8-byte header across three reads.
        let mut reader = create_network_transport_with_chunked_data(&builder.build(), 3);

        assert_eq!(
            reader.read_varchar_u8_length().await.unwrap(),
            unicode_string
        );
    }

    #[tokio::test]
    async fn test_truncated_packet_reports_error() {
        let mut binding = TestPacketBuilder::new(PacketType::TabularResult);
        let mut packet = binding
            .append_bytes(&[0xAB; 100 - PacketWriter::PACKET_HEADER_SIZE])
            .build();
        assert_eq!(packet.len(), 100);

        // Claim 200 bytes but supply only the 100 actually built, so the reader
        // hits EOF mid-packet.
        BigEndian::write_u16(&mut packet[2..4], 200);

        let mut reader = create_network_transport_with_data(&packet);

        assert!(reader.read_byte().await.is_err());
    }

    /// Two packets, with a single `u32` split across the boundary. This is the
    /// case the deleted reader mishandled: it returned the raw byte count from
    /// the transport rather than the header length, so the second packet's
    /// header leaked into the payload.
    #[tokio::test]
    async fn test_read_value_spanning_packet_boundary() {
        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second = TestPacketBuilder::new(PacketType::TabularResult);
        let mut stream = first.continuation().append_bytes(&[0x11, 0x22]).build();
        stream.extend_from_slice(&second.append_bytes(&[0x33, 0x44]).build());

        let mut reader = create_network_transport_with_data(&stream);

        assert_eq!(reader.read_uint32().await.unwrap(), 0x4433_2211);
    }

    #[tokio::test]
    async fn test_read_value_spanning_packet_boundary_fragmented() {
        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second = TestPacketBuilder::new(PacketType::TabularResult);
        let mut stream = first.continuation().append_bytes(&[0x11, 0x22]).build();
        stream.extend_from_slice(&second.append_bytes(&[0x33, 0x44]).build());

        let mut reader = create_network_transport_with_chunked_data(&stream, 3);

        assert_eq!(reader.read_uint32().await.unwrap(), 0x4433_2211);
    }

    #[tokio::test]
    async fn buffered_cursor_reads_complete_row_header_and_column() {
        let expected = 0x1234_5678_i32;
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let mut payload = vec![TokenType::Row as u8];
        payload.extend_from_slice(&expected.to_le_bytes());
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();

        let pause_state = reader
            .try_receive_row_header(&int4_row_context(1))
            .unwrap()
            .expect("complete buffered row header");
        assert_eq!(
            reader.try_read_buffered_column(&pause_state, 0).unwrap(),
            Some(ColumnValues::Int(expected))
        );
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 0);
    }

    #[tokio::test]
    async fn buffered_row_writer_finishes_a_complete_row_without_continuation() {
        let expected = [0x1234_5678_i32, -42_i32];
        let mut payload = vec![TokenType::Row as u8];
        payload.extend(expected.iter().flat_map(|value| value.to_le_bytes()));
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();

        let mut pause_state = reader
            .try_receive_row_header(&int4_row_context(expected.len()))
            .unwrap()
            .expect("complete buffered row header");
        let mut writer = DefaultRowWriter::new(expected.len());

        assert!(
            reader
                .try_read_buffered_row_into(&mut pause_state, &mut writer)
                .unwrap()
        );
        assert_eq!(
            writer.take_row(),
            expected
                .into_iter()
                .map(ColumnValues::Int)
                .collect::<Vec<_>>()
        );
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 0);
    }

    #[tokio::test]
    async fn buffered_row_writer_keeps_partial_column_for_async_continuation() {
        let expected = [0x1234_5678_i32, -42_i32, 123_i32, -456_i32];
        let second = expected[1].to_le_bytes();
        let mut first_payload = vec![TokenType::Row as u8];
        first_payload.extend_from_slice(&expected[0].to_le_bytes());
        first_payload.extend_from_slice(&second[..2]);

        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second_packet = TestPacketBuilder::new(PacketType::TabularResult);
        let mut stream = first.continuation().append_bytes(&first_payload).build();
        let mut remaining = second[2..].to_vec();
        remaining.extend(expected[2..].iter().flat_map(|value| value.to_le_bytes()));
        remaining.push(TokenType::Done as u8);
        stream.extend_from_slice(&second_packet.append_bytes(&remaining).build());
        let mut reader = create_network_transport_with_data(&stream);
        reader.read_tds_packet().await.unwrap();

        let mut pause_state = reader
            .try_receive_row_header(&int4_row_context(expected.len()))
            .unwrap()
            .expect("complete buffered row header");
        let mut writer = DefaultRowWriter::new(expected.len());

        assert!(
            !reader
                .try_read_buffered_row_into(&mut pause_state, &mut writer)
                .unwrap()
        );
        assert_eq!(pause_state.next_column_index, 1);
        assert_eq!(
            reader.tds_read_buffer.get_remaining_byte_count(),
            2,
            "the partial second value must remain buffered"
        );

        let result = reader
            .resume_row_into(
                pause_state,
                None,
                None,
                ColumnPolicy::DecodeAll,
                &mut writer,
            )
            .await
            .unwrap();
        assert!(matches!(result, RowReadResult::RowWritten));
        assert_eq!(
            writer.take_row(),
            expected
                .into_iter()
                .map(ColumnValues::Int)
                .collect::<Vec<_>>()
        );
        assert_eq!(reader.buffered_slice(), &[TokenType::Done as u8]);
    }

    #[tokio::test]
    async fn buffered_cursor_miss_preserves_bytes_for_async_continuation() {
        let expected = 0x1234_5678_i32;
        let value = expected.to_le_bytes();
        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second = TestPacketBuilder::new(PacketType::TabularResult);
        let mut first_payload = vec![TokenType::Row as u8];
        first_payload.extend_from_slice(&value[..2]);
        let mut stream = first.continuation().append_bytes(&first_payload).build();
        stream.extend_from_slice(&second.append_bytes(&value[2..]).build());
        let mut reader = create_network_transport_with_data(&stream);
        reader.read_tds_packet().await.unwrap();

        let pause_state = reader
            .try_receive_row_header(&int4_row_context(1))
            .unwrap()
            .expect("row header is wholly buffered");
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 2);
        assert_eq!(
            reader.try_read_buffered_column(&pause_state, 0).unwrap(),
            None
        );
        assert_eq!(
            reader.tds_read_buffer.get_remaining_byte_count(),
            2,
            "a miss must not consume the partial scalar"
        );

        let mut writer = DefaultRowWriter::new(1);
        let result = reader
            .resume_row_into(
                pause_state,
                None,
                None,
                ColumnPolicy::DecodeOne(0),
                &mut writer,
            )
            .await
            .unwrap();
        assert!(matches!(result, RowReadResult::RowWritten));
        assert_eq!(writer.take_row(), vec![ColumnValues::Int(expected)]);
    }

    #[tokio::test]
    async fn buffered_nbcrow_null_column_needs_no_payload_bytes() {
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let payload = [TokenType::NbcRow as u8, 0b0000_0001];
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();

        let pause_state = reader
            .try_receive_row_header(&int4_row_context(1))
            .unwrap()
            .expect("complete NBCROW header");
        assert_eq!(
            reader.try_read_buffered_column(&pause_state, 0).unwrap(),
            Some(ColumnValues::Null)
        );
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 0);
    }

    #[tokio::test]
    async fn buffered_cursor_rejects_invalid_context_and_preserves_non_rows() {
        let mut empty_packet = TestPacketBuilder::new(PacketType::TabularResult);
        let mut empty = create_network_transport_with_data(&empty_packet.build());
        empty.read_tds_packet().await.unwrap();
        assert!(
            empty
                .try_receive_row_header(&int4_row_context(1))
                .unwrap()
                .is_none()
        );

        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let payload = [TokenType::Done as u8];
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();

        assert!(
            reader
                .try_receive_row_header(&ParserContext::None(()))
                .is_err()
        );
        assert!(
            reader
                .try_receive_row_header(&int4_row_context(1))
                .unwrap()
                .is_none()
        );
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 1);

        let pause_state = RowPauseState {
            next_column_index: 1,
            metadata: match int4_row_context(1) {
                ParserContext::ColumnMetadata(metadata, _) => metadata,
                _ => unreachable!(),
            },
            nbc_null_bitmap: None,
            decryptor: None,
        };
        assert_eq!(
            reader.try_read_buffered_column(&pause_state, 1).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn buffered_row_writer_propagates_decoder_errors() {
        let metadata = Arc::new(ColMetadataToken {
            column_count: 1,
            columns: vec![ColumnMetadata {
                user_type: 0,
                flags: 0,
                type_info: TypeInfo::var_len(TdsDataType::IntN, 8).unwrap(),
                data_type: TdsDataType::IntN,
                column_name: "value".to_string(),
                multi_part_name: None,
                crypto_metadata: None,
            }],
            cek_table: Vec::new(),
        });
        let mut pause_state = RowPauseState {
            next_column_index: 0,
            metadata,
            nbc_null_bitmap: None,
            decryptor: None,
        };
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let mut reader =
            create_network_transport_with_data(&packet.append_bytes(&[3, 0, 0, 0]).build());
        reader.read_tds_packet().await.unwrap();
        let mut writer = DefaultRowWriter::new(1);

        assert!(
            reader
                .try_read_buffered_row_into(&mut pause_state, &mut writer)
                .is_err()
        );
    }

    #[tokio::test]
    async fn buffered_row_writer_writes_nbcrow_nulls() {
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let payload = [TokenType::NbcRow as u8, 0b0000_0001];
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();
        let mut pause_state = reader
            .try_receive_row_header(&int4_row_context(1))
            .unwrap()
            .unwrap();
        let mut writer = DefaultRowWriter::new(1);

        assert!(
            reader
                .try_read_buffered_row_into(&mut pause_state, &mut writer)
                .unwrap()
        );
        assert_eq!(writer.take_row(), vec![ColumnValues::Null]);
    }

    #[tokio::test]
    async fn buffered_variant_column_honors_nbcrow_null_bitmap() {
        let metadata = Arc::new(ColMetadataToken {
            column_count: 1,
            columns: vec![ColumnMetadata {
                user_type: 0,
                flags: 0,
                type_info: TypeInfo::var_len(TdsDataType::SsVariant, 8009).unwrap(),
                data_type: TdsDataType::SsVariant,
                column_name: "variant".to_string(),
                multi_part_name: None,
                crypto_metadata: None,
            }],
            cek_table: Vec::new(),
        });
        let mut pause_state = RowPauseState {
            next_column_index: 0,
            metadata,
            nbc_null_bitmap: Some(Arc::from([1_u8])),
            decryptor: None,
        };
        let mut reader = create_network_transport_with_data(&[]);
        let mut writer = DefaultRowWriter::new(1);

        assert!(
            reader
                .try_read_buffered_row_prefix_into(&mut pause_state, 1, &mut writer)
                .unwrap()
        );
        assert_eq!(writer.variant_base(0), None);
        assert_eq!(writer.take_row(), vec![ColumnValues::Null]);
        assert_eq!(pause_state.next_column_index, 1);
    }

    #[tokio::test]
    async fn buffered_nbcrow_reuses_unaliased_bitmap_allocation() {
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let payload = [
            TokenType::NbcRow as u8,
            0b0000_0001,
            0b0000_0010,
            TokenType::NbcRow as u8,
            0b0000_0100,
            0b0000_1000,
        ];
        let mut reader = create_network_transport_with_data(&packet.append_bytes(&payload).build());
        reader.read_tds_packet().await.unwrap();
        let context = int4_row_context(9);

        let first = reader
            .try_receive_row_header(&context)
            .unwrap()
            .expect("first NBCROW header");
        let first_bitmap = first.nbc_null_bitmap.as_ref().expect("first bitmap");
        assert_eq!(first_bitmap.as_ref(), &[0b0000_0001, 0b0000_0010]);
        let first_allocation = first_bitmap.as_ptr();
        drop(first);

        let second = reader
            .try_receive_row_header(&context)
            .unwrap()
            .expect("second NBCROW header");
        let second_bitmap = second.nbc_null_bitmap.as_ref().expect("second bitmap");
        assert_eq!(second_bitmap.as_ref(), &[0b0000_0100, 0b0000_1000]);
        assert_eq!(
            second_bitmap.as_ptr(),
            first_allocation,
            "the uniquely owned scratch bitmap should be refilled in place"
        );
    }

    #[tokio::test]
    async fn buffered_nbcrow_bitmap_miss_preserves_header_for_async_continuation() {
        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second = TestPacketBuilder::new(PacketType::TabularResult);
        let mut stream = first
            .continuation()
            .append_bytes(&[TokenType::NbcRow as u8, 0])
            .build();
        stream.extend_from_slice(&second.append_bytes(&[0]).build());
        let mut reader = create_network_transport_with_data(&stream);
        reader.read_tds_packet().await.unwrap();
        let context = int4_row_context(9);

        assert!(reader.try_receive_row_header(&context).unwrap().is_none());
        assert_eq!(
            reader.tds_read_buffer.get_remaining_byte_count(),
            2,
            "the token and partial bitmap must remain buffered"
        );

        let header = reader
            .receive_row_header(&context, None, None)
            .await
            .unwrap();
        let RowHeader::Positioned(pause_state) = header else {
            panic!("expected an NBCROW position");
        };
        assert_eq!(
            pause_state
                .nbc_null_bitmap
                .as_ref()
                .expect("NBCROW bitmap")
                .as_ref(),
            &[0, 0]
        );
    }

    #[tokio::test]
    async fn test_sync_scalar_probe_fallback_across_packet_boundaries() {
        let expected_uint16 = 0x1234u16;
        let expected_int16 = -0x1234i16;
        let expected_uint24 = 0x00A1_B2C3u32;
        let expected_int32 = -0x0123_4567i32;
        let expected_uint32 = 0x89AB_CDEFu32;
        let expected_uint40 = 0xAB_CDEF_0123u64;
        let expected_int64 = -0x0102_0304_0506_0708i64;
        let expected_float32 = 1.5f32;
        let expected_float64 = -2.25f64;

        let uint16 = expected_uint16.to_le_bytes();
        let int16 = expected_int16.to_le_bytes();
        let uint24 = expected_uint24.to_le_bytes();
        let int32 = expected_int32.to_le_bytes();
        let uint32 = expected_uint32.to_le_bytes();
        let uint40 = expected_uint40.to_le_bytes();
        let int64 = expected_int64.to_le_bytes();
        let float32 = expected_float32.to_le_bytes();
        let float64 = expected_float64.to_le_bytes();

        let payloads = [
            vec![0xAB, uint16[0]],
            vec![uint16[1], int16[0]],
            vec![int16[1], uint24[0], uint24[1]],
            vec![uint24[2], int32[0], int32[1], int32[2]],
            vec![int32[3], uint32[0], uint32[1], uint32[2]],
            vec![uint32[3], uint40[0], uint40[1], uint40[2], uint40[3]],
            vec![
                uint40[4], int64[0], int64[1], int64[2], int64[3], int64[4], int64[5], int64[6],
            ],
            vec![int64[7], float32[0], float32[1], float32[2]],
            vec![
                float32[3], float64[0], float64[1], float64[2], float64[3], float64[4], float64[5],
                float64[6],
            ],
            vec![float64[7]],
        ];

        let mut stream = Vec::new();
        let last_index = payloads.len() - 1;
        for (index, payload) in payloads.iter().enumerate() {
            let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
            // Every value below spans a packet boundary *inside one message*,
            // so only the final packet carries EOM.
            if index != last_index {
                packet.continuation();
            }
            stream.extend_from_slice(&packet.append_bytes(payload).build());
        }

        let mut reader = create_network_transport_with_data(&stream);

        assert_eq!(reader.try_read_byte(), None);
        assert_eq!(reader.read_byte().await.unwrap(), 0xAB);

        assert_eq!(reader.try_read_uint16(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 1);
        assert_eq!(reader.read_uint16().await.unwrap(), expected_uint16);

        assert_eq!(reader.try_read_int16(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 1);
        assert_eq!(reader.read_int16().await.unwrap(), expected_int16);

        assert_eq!(reader.try_read_uint24(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 2);
        assert_eq!(reader.read_uint24().await.unwrap(), expected_uint24);

        assert_eq!(reader.try_read_int32(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 3);
        assert_eq!(reader.read_int32().await.unwrap(), expected_int32);

        assert_eq!(reader.try_read_uint32(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 3);
        assert_eq!(reader.read_uint32().await.unwrap(), expected_uint32);

        assert_eq!(reader.try_read_uint40(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 4);
        assert_eq!(reader.read_uint40().await.unwrap(), expected_uint40);

        assert_eq!(reader.try_read_int64(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 7);
        assert_eq!(reader.read_int64().await.unwrap(), expected_int64);

        assert_eq!(reader.try_read_float32(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 3);
        assert_eq!(reader.read_float32().await.unwrap(), expected_float32);

        assert_eq!(reader.try_read_float64(), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 7);
        assert_eq!(reader.read_float64().await.unwrap(), expected_float64);
    }

    #[tokio::test]
    async fn test_slice_probe_hits_within_a_packet() {
        let payload: Vec<u8> = (0..32u8).collect();
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        let stream = packet.append_bytes(&payload).build();

        let mut reader = create_network_transport_with_data(&stream);

        // Nothing is buffered until the first awaiting read pulls a packet in.
        assert_eq!(reader.try_read_slice(1), None);
        assert_eq!(reader.read_byte().await.unwrap(), 0);

        // The rest of the packet is now resident, so the probe serves it.
        assert_eq!(reader.try_read_slice(31), Some(&payload[1..]));
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 0);
    }

    #[tokio::test]
    async fn test_slice_probe_falls_back_across_a_packet_boundary() {
        // Ten bytes split five and five across two packets of one message, so a
        // value crossing the split is never resident in one packet. That is the
        // case the borrowed path declines.
        let mut first = TestPacketBuilder::new(PacketType::TabularResult);
        let mut second = TestPacketBuilder::new(PacketType::TabularResult);
        let mut stream = first.append_bytes(&[0, 1, 2, 3, 4]).continuation().build();
        stream.extend_from_slice(&second.append_bytes(&[5, 6, 7, 8, 9]).build());

        let mut reader = create_network_transport_with_data(&stream);
        assert_eq!(reader.read_byte().await.unwrap(), 0);

        // Four bytes left in this packet, so a nine byte value misses.
        assert_eq!(reader.try_read_slice(9), None);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 4);

        // The miss must leave those four bytes for the awaiting read.
        let mut owned = vec![0u8; 9];
        reader.read_bytes(&mut owned).await.unwrap();
        assert_eq!(owned, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    /// A payload-free non-EOM packet is malformed: it neither carries payload
    /// nor terminates a message.
    #[tokio::test]
    async fn test_payload_free_non_eom_packet_is_rejected() {
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult).build();
        assert_eq!(packet.len(), PacketWriter::PACKET_HEADER_SIZE);
        packet[1] = 0x00; // clear EOM

        let mut reader = create_network_transport_with_data(&packet);

        assert!(matches!(
            reader.read_byte().await,
            Err(crate::error::Error::ProtocolError(_))
        ));
    }

    /// The same packet *with* EOM set is legal — an empty end-of-message packet
    /// terminates a message — so it is consumed and the reader carries on to
    /// the payload of the next packet.
    ///
    /// The bulk loops must reach the same verdict on the same bytes: a read
    /// that has not yet consumed anything is starting a new message, not
    /// over-reading the last one.
    #[tokio::test]
    async fn test_payload_free_eom_packet_is_accepted() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult).build();
        let mut next = TestPacketBuilder::new(PacketType::TabularResult);
        stream.extend_from_slice(&next.append_byte(0x7F).build());

        let mut reader = create_network_transport_with_data(&stream);
        assert_eq!(reader.read_byte().await.unwrap(), 0x7F);

        let mut reader = create_network_transport_with_data(&stream);
        let mut one = [0u8; 1];
        assert_eq!(reader.read_bytes(&mut one).await.unwrap(), 1);
        assert_eq!(one[0], 0x7F, "read_bytes must agree with read_byte");

        let mut reader = create_network_transport_with_data(&stream);
        reader
            .skip_bytes(1)
            .await
            .expect("skip_bytes must agree with read_byte");
    }

    // ---------------------------------------------------------------------
    // No-progress edge cases in the bulk read loops
    //
    // An empty end-of-message packet is legal framing but carries no payload.
    // A bulk read still short of its target treats it as a refill that yielded
    // nothing, and — before the no-progress check — went straight back to the
    // socket. A real server has finished its message at that point and sends
    // nothing more until the client issues a new request, so the read blocked
    // forever.
    //
    // These use `create_network_transport_with_live_peer` so the connection
    // stays open after the data is drained: with a dropped writer the reader
    // would hit EOF and error out no matter how broken the loop is, which is
    // exactly the masking these tests exist to avoid. Each is bounded by an
    // outer timeout, so a regression shows up as an elapsed timeout.
    // ---------------------------------------------------------------------

    /// One payload byte, then an empty EOM packet, against a request for two
    /// bytes. The second byte can never arrive.
    #[tokio::test]
    async fn read_bytes_past_end_of_message_errors_instead_of_hanging() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x11)
            .build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 2];
        let result = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("read_bytes hung: the refill loop consumed an empty EOM packet forever");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// `read_bytes_uninit` carries its own copy of the loop and needs the same
    /// check.
    #[tokio::test]
    async fn read_bytes_uninit_past_end_of_message_errors_instead_of_hanging() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x22)
            .build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [std::mem::MaybeUninit::<u8>::uninit(); 2];
        let result = timeout(
            Duration::from_secs(5),
            reader.read_bytes_uninit(&mut destination),
        )
        .await
        .expect("read_bytes_uninit hung: the refill loop consumed an empty EOM packet forever");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// The scalar readers carry their own copies of the refill loop. A value
    /// that is *partially* delivered at the end of a message can never be
    /// completed, so it must error rather than park on a socket that will stay
    /// silent until the client sends a new request. `read_uint32` stands in for
    /// the whole family.
    ///
    /// This is the shape a drain hits after a mid-value error: the token-stream
    /// reader is parked partway through a value, and before this check the
    /// drain blocked here forever instead of surfacing the error.
    #[tokio::test]
    async fn read_uint32_spanning_end_of_message_errors_instead_of_hanging() {
        let stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x01)
            .append_byte(0x02)
            .build();

        let mut reader = create_network_transport_with_live_peer(&stream);

        let result = timeout(Duration::from_secs(5), reader.read_uint32())
            .await
            .expect("read_uint32 hung on a value truncated by the end of the message");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// Skipping a value that runs past the end of the message must terminate
    /// too — this is the path taken when a column is discarded rather than
    /// decoded.
    #[tokio::test]
    async fn skip_bytes_past_end_of_message_errors_instead_of_hanging() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x33)
            .build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let result = timeout(Duration::from_secs(5), reader.skip_bytes(2))
            .await
            .expect("skip_bytes hung: the refill loop consumed an empty EOM packet forever");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// Neither check must fire on legitimate traffic: a value split across
    /// packets still reads through, and an empty EOM packet that arrives when
    /// nothing is outstanding is simply consumed.
    ///
    /// The first packet is framed as a continuation — a multi-packet message
    /// sets EOM only on its final packet — so this exercises the real shape of
    /// a value that spans packets.
    #[tokio::test]
    async fn bulk_reads_still_span_packets_and_tolerate_a_trailing_empty_eom() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_bytes(&[0xA1, 0xA2])
            .build();
        stream.extend_from_slice(
            &TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&[0xA3, 0xA4])
                .build(),
        );
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 4];
        let read = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("a value spanning two packets must not hang")
            .expect("a value spanning two packets must read successfully");

        assert_eq!(read, 4);
        assert_eq!(destination, [0xA1, 0xA2, 0xA3, 0xA4]);
    }

    // ---------------------------------------------------------------------
    // Consecutive payload-free messages.
    //
    // A bulk read that has not yet consumed a byte tolerates an empty EOM
    // packet, because a read starting exactly at a message boundary consumes
    // the packet terminating the *previous* message. That `continue` re-enters
    // the loop with nothing changed, so a peer that keeps sending empty
    // messages spins the loop with no state advancing and no bytes delivered —
    // bounded only by the command timeout.
    //
    // One in a row is legitimate; two is not. No server sends two empty
    // messages back to back, and the attention acknowledgement carries a DONE
    // token, so it is not payload-free either.
    // ---------------------------------------------------------------------

    /// Two empty messages in a row, then a peer that stays open and silent.
    /// Without the cap this spins until the caller's timeout.
    #[tokio::test]
    async fn read_bytes_errors_on_consecutive_empty_messages_instead_of_spinning() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult).build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 2];
        let result = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("read_bytes spun: consecutive empty messages advanced nothing");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// `read_bytes_uninit` carries its own copy of the loop and needs the same
    /// cap.
    #[tokio::test]
    async fn read_bytes_uninit_errors_on_consecutive_empty_messages_instead_of_spinning() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult).build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [std::mem::MaybeUninit::<u8>::uninit(); 2];
        let result = timeout(
            Duration::from_secs(5),
            reader.read_bytes_uninit(&mut destination),
        )
        .await
        .expect("read_bytes_uninit spun: consecutive empty messages advanced nothing");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    // ---------------------------------------------------------------------
    // Regression coverage for AB#47704: `create_base_stream_sequential` used
    // to resolve DNS via the blocking `std::net::ToSocketAddrs`, which never
    // yields to the executor. That silently defeated the `timeout()`/deadline
    // wrapped around the whole connect attempt in `tds_connection_provider`,
    // so a slow or stuck resolver could hang the caller (and, since ODBC's
    // `SQLDriverConnectW` runs this via `block_on` on the caller's own
    // thread, the whole synchronous process) with no internal bound. The fix
    // switched to `tokio::net::lookup_host`, which awaits resolution instead.
    // These tests pin the address-sorting logic that moved as part of that
    // change (`sort_by_ip_preference`), since it has no prior direct coverage.
    // ---------------------------------------------------------------------

    fn addr(ip: &str, port: u16) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), port)
    }

    #[test]
    fn sort_by_ip_preference_platform_default_leaves_order_untouched() {
        let mut addrs = vec![
            addr("2001:db8::1", 1433),
            addr("192.0.2.1", 1433),
            addr("2001:db8::2", 1433),
        ];
        let original = addrs.clone();

        sort_by_ip_preference(&mut addrs, IPAddressPreference::UsePlatformDefault);

        assert_eq!(addrs, original);
    }

    #[test]
    fn sort_by_ip_preference_ipv4_first_orders_v4_before_v6() {
        let mut addrs = vec![
            addr("2001:db8::1", 1433),
            addr("192.0.2.1", 1433),
            addr("2001:db8::2", 1433),
            addr("192.0.2.2", 1433),
        ];

        sort_by_ip_preference(&mut addrs, IPAddressPreference::IPv4First);

        assert_eq!(
            addrs,
            vec![
                addr("192.0.2.1", 1433),
                addr("192.0.2.2", 1433),
                addr("2001:db8::1", 1433),
                addr("2001:db8::2", 1433),
            ],
            "IPv4 addresses must sort before IPv6, preserving relative order within each family"
        );
    }

    #[test]
    fn sort_by_ip_preference_ipv6_first_orders_v6_before_v4() {
        let mut addrs = vec![
            addr("192.0.2.1", 1433),
            addr("2001:db8::1", 1433),
            addr("192.0.2.2", 1433),
            addr("2001:db8::2", 1433),
        ];

        sort_by_ip_preference(&mut addrs, IPAddressPreference::IPv6First);

        assert_eq!(
            addrs,
            vec![
                addr("2001:db8::1", 1433),
                addr("2001:db8::2", 1433),
                addr("192.0.2.1", 1433),
                addr("192.0.2.2", 1433),
            ],
            "IPv6 addresses must sort before IPv4, preserving relative order within each family"
        );
    }

    #[test]
    fn sort_by_ip_preference_handles_single_family_lists() {
        let mut v4_only = vec![addr("192.0.2.1", 1433), addr("192.0.2.2", 1433)];
        let expected = v4_only.clone();
        sort_by_ip_preference(&mut v4_only, IPAddressPreference::IPv6First);
        assert_eq!(v4_only, expected, "no IPv6 entries to reorder against");
    }

    /// `tokio::net::lookup_host` must be used (not blocking `to_socket_addrs()`),
    /// so a slow/stuck resolver stays bounded by an enclosing `timeout()`
    /// instead of escaping it. Timing can't prove this — resolving `localhost`
    /// completes in single-digit ms either way — so this asserts the
    /// structural property instead: a concurrently spawned heartbeat must get
    /// scheduled while resolution is in flight. `lookup_host` bridges to
    /// `spawn_blocking` via a channel, so the awaiting task is guaranteed to
    /// yield at least once; a blocking `to_socket_addrs()` call never yields,
    /// so the heartbeat gets zero chances to run. Confirmed by mutation
    /// testing (reverting to `to_socket_addrs()` makes this fail).
    ///
    /// Must stay on the default `current_thread` runtime: a `multi_thread`
    /// flavor would let the heartbeat run on another worker even if
    /// resolution blocked, so the assertion would pass without proving
    /// anything.
    #[tokio::test(flavor = "current_thread")]
    async fn create_base_stream_sequential_resolution_yields_to_the_executor() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let heartbeats = Arc::new(AtomicUsize::new(0));
        let heartbeats_task = heartbeats.clone();
        // A short sleep (rather than `yield_now()`) still catches the same
        // scheduling gap — the first increment can't happen until the main
        // task yields either way — without busy-spinning a core for the
        // whole resolution.
        let heartbeat = tokio::spawn(async move {
            loop {
                heartbeats_task.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });

        // Port 0 is never listening, so the (fast, loopback) TCP connect
        // fails quickly once resolution completes; the call overall still
        // returns promptly either way.
        let _ = create_base_stream_sequential(
            IPAddressPreference::UsePlatformDefault,
            "localhost",
            0,
            30_000,
            1_000,
            200,
            None,
        )
        .await;

        heartbeat.abort();
        assert!(
            heartbeats.load(Ordering::SeqCst) > 0,
            "the heartbeat task never ran while resolving 'localhost' — \
             resolution is blocking the executor instead of awaiting it"
        );
    }

    /// Connects to `host`, a name the resolver fails (`.invalid`), after a
    /// login allowed DNS caching for it with a local listener's address, and
    /// checks the connect hands that resolution on to its own login.
    async fn connects_through_the_dns_cache(host: &str, multi_subnet_failover: bool) {
        use crate::connection::dns_cache::{DnsCache, Resolution};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        DnsCache::global().apply_verdict(&Resolution::new(host, vec![address]), true);

        let transport_context = TransportContext::Tcp {
            host: host.to_string(),
            port: address.port(),
            instance_name: None,
        };
        let (_stream, resolution) = create_base_stream(
            IPAddressPreference::IPv4First,
            &transport_context,
            30_000,
            1_000,
            multi_subnet_failover,
            5_000,
            None,
        )
        .await
        .expect("connects with the cached address");
        assert!(
            timeout(Duration::from_secs(5), listener.accept())
                .await
                .is_ok()
        );
        assert_eq!(resolution, Some(Resolution::new(host, vec![address])));
    }

    #[tokio::test]
    async fn sequential_connect_falls_back_to_the_dns_cache() {
        connects_through_the_dns_cache("sequential.dns-cache.invalid", false).await;
    }

    #[tokio::test]
    async fn multi_subnet_failover_connect_falls_back_to_the_dns_cache() {
        connects_through_the_dns_cache("parallel.dns-cache.invalid", true).await;
    }

    /// `skip_bytes` spins the same way, and it runs on the discard path that
    /// large-value reads use, so a stall there is just as unbounded.
    #[tokio::test]
    async fn skip_bytes_errors_on_consecutive_empty_messages_instead_of_spinning() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult).build();
        stream.extend_from_slice(&TestPacketBuilder::new(PacketType::TabularResult).build());

        let mut reader = create_network_transport_with_live_peer(&stream);

        let result = timeout(Duration::from_secs(5), reader.skip_bytes(2))
            .await
            .expect("skip_bytes spun: consecutive empty messages advanced nothing");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// Control: the cap must stay quiet on the legitimate case it tolerates —
    /// a read that begins exactly at a message boundary, so the first packet it
    /// sees is the empty one terminating the previous message.
    #[tokio::test]
    async fn bulk_reads_tolerate_a_single_leading_empty_message() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult).build();
        stream.extend_from_slice(
            &TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&[0xB1, 0xB2])
                .build(),
        );

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 2];
        let read = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("a read starting at a message boundary must not hang")
            .expect("a leading empty message must be consumed, not rejected");

        assert_eq!(read, 2);
        assert_eq!(destination, [0xB1, 0xB2]);
    }

    // ---------------------------------------------------------------------
    // End-of-message tracking.
    //
    // The tests above all append an explicit empty EOM packet after the short
    // value, which is what lets a purely reactive `to_read == 0` check notice
    // the problem. Real servers never send that packet: they finish the message
    // on the packet that carries the last payload byte and then go quiet.
    //
    // Without recording the EOM flag, a reader still short of its target walks
    // back into the socket and blocks there forever, so the reactive check is
    // never reached. These tests pin the realistic shape — a complete message
    // with payload and no trailing packet.
    // ---------------------------------------------------------------------

    /// A single EOM packet carrying one byte, against a request for two. No
    /// trailing packet follows, exactly as a real server would leave it.
    #[tokio::test]
    async fn read_bytes_past_end_of_message_without_a_trailing_packet_errors_instead_of_hanging() {
        let stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x11)
            .build();

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 2];
        let result = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("read_bytes hung: the reader re-entered the socket after end-of-message");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// Same shape through the uninitialised-buffer loop.
    #[tokio::test]
    async fn read_bytes_uninit_past_end_of_message_without_a_trailing_packet_errors() {
        let stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x22)
            .build();

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [std::mem::MaybeUninit::<u8>::uninit(); 2];
        let result = timeout(
            Duration::from_secs(5),
            reader.read_bytes_uninit(&mut destination),
        )
        .await
        .expect("read_bytes_uninit hung: the reader re-entered the socket after end-of-message");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// Same shape through the skip loop, taken when a column is discarded.
    #[tokio::test]
    async fn skip_bytes_past_end_of_message_without_a_trailing_packet_errors() {
        let stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0x33)
            .build();

        let mut reader = create_network_transport_with_live_peer(&stream);

        let result = timeout(Duration::from_secs(5), reader.skip_bytes(2))
            .await
            .expect("skip_bytes hung: the reader re-entered the socket after end-of-message");

        assert!(
            matches!(result, Err(crate::error::Error::ProtocolError(_))),
            "expected a protocol error, got {result:?}"
        );
    }

    /// A value that ends exactly on the message boundary must still succeed —
    /// the check fires on demand exceeding what remains, not on EOM alone.
    #[tokio::test]
    async fn a_value_ending_exactly_at_end_of_message_reads_successfully() {
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_bytes(&[0xB1, 0xB2])
            .build();
        stream.extend_from_slice(
            &TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&[0xB3])
                .build(),
        );

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut destination = [0u8; 3];
        let read = timeout(Duration::from_secs(5), reader.read_bytes(&mut destination))
            .await
            .expect("a value ending at the message boundary must not hang")
            .expect("a value ending at the message boundary must read successfully");

        assert_eq!(read, 3);
        assert_eq!(destination, [0xB1, 0xB2, 0xB3]);
    }

    /// `reset_reader` used to `assert!` that the buffer was fully consumed.
    /// `buffer_length` is taken from the packet header the peer sent, so that
    /// assertion put a peer-controlled value behind a process abort that stays
    /// active in release builds. Resetting with bytes still unread now just
    /// discards them, which is what a reset means.
    #[tokio::test]
    async fn reset_reader_discards_unread_bytes_instead_of_aborting() {
        let stream = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&[0xC1, 0xC2, 0xC3, 0xC4])
            .build();

        let mut reader = create_network_transport_with_live_peer(&stream);

        let mut first = [0u8; 1];
        reader
            .read_bytes(&mut first)
            .await
            .expect("the first byte must read");
        assert_eq!(first, [0xC1]);
        assert_eq!(reader.tds_read_buffer.get_remaining_byte_count(), 3);

        TdsPacketReader::reset_reader(&mut reader);

        assert_eq!(
            reader.tds_read_buffer.get_remaining_byte_count(),
            0,
            "reset_reader must leave an empty buffer"
        );
    }

    // ---------------------------------------------------------------------
    // Attention acknowledgement (DONE_ATTN) after cancellation or timeout.
    //
    // Cancelling or timing out a read sends TDS ATTENTION and then drains the
    // response until the server answers with a DONE carrying ATTN. Neither half
    // used to be bounded, so a server that never answers — or one that has
    // stopped reading, stalling the send — parked the caller inside its own
    // cancellation forever, past any deadline the caller had set.
    //
    // Most of these use `create_network_transport_with_live_peer_capturing_writes`
    // so the socket stays open and silent after the scripted bytes are drained.
    // A helper that drops its writer would hand the drain an EOF and end it no
    // matter how unbounded it is, which is exactly the masking these tests
    // exist to avoid. The peer also reads, so the ATTENTION write only blocks
    // in the one test that wants it to.
    //
    // Time is paused, so the bound elapses the moment the runtime goes idle: a
    // regression that arms no timer leaves only the outer guard, which then
    // fires and fails the test instead of running for real minutes. Every wait
    // here is under such a guard, including the channel receives — an
    // unguarded one would hang on the very regressions these tests target.
    // ---------------------------------------------------------------------

    /// A DONE-family token with `status`, framed as a message of its own.
    fn done_token_message_with_type(token_type: TokenType, status: u16) -> Vec<u8> {
        TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(token_type as u8)
            .append_u16(status)
            .append_u16(0) // CurCmd, unused by this path
            .append_u64(0) // RowCount
            .build()
    }

    /// A DONE token with `status`, framed as an attention acknowledgement.
    fn done_token_message(status: u16) -> Vec<u8> {
        done_token_message_with_type(TokenType::Done, status)
    }

    async fn transport_responding_after_attention(
        first_packet: Vec<u8>,
        completion_packet: Vec<u8>,
    ) -> (NetworkTransport, tokio::task::JoinHandle<()>) {
        let acknowledgement = done_token_message(DoneStatus::ATTN.bits());
        let (client_side, mut peer) = duplex(MAX_BUFFER_SIZE);
        peer.write_all(&first_packet).await.unwrap();
        let transport = build_duplex_transport(client_side);
        let peer_task = tokio::spawn(async move {
            let mut attention = [0_u8; PacketWriter::PACKET_HEADER_SIZE];
            peer.read_exact(&mut attention).await.unwrap();
            assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
            peer.write_all(&completion_packet).await.unwrap();
            peer.write_all(&acknowledgement).await.unwrap();
        });
        (transport, peer_task)
    }

    async fn cancel_row_read_after_first_poll(
        first_packet: Vec<u8>,
        completion_packet: Vec<u8>,
        context: &ParserContext,
        plan: ColumnPolicy,
    ) -> (TdsResult<RowReadResult>, NetworkTransport) {
        let column_count = match context {
            ParserContext::ColumnMetadata(metadata, _) => metadata.columns.len(),
            _ => panic!("row cancellation requires column metadata"),
        };
        let (mut transport, peer_task) =
            transport_responding_after_attention(first_packet, completion_packet).await;

        let parent = CancelHandle::new();
        let child = parent.child_handle();
        let mut writer = DefaultRowWriter::new(column_count);
        let result = {
            let mut read = std::pin::pin!(transport.receive_row_into(
                context,
                None,
                Some(&child),
                plan,
                &mut writer,
            ));
            let first_poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "the row read unexpectedly completed before cancellation"
            );
            parent.cancel();
            timeout(Duration::from_secs(5), read)
                .await
                .expect("the interrupted row did not settle")
        };
        peer_task.await.unwrap();
        (result, transport)
    }

    /// Encodes one INT4 COLMETADATA token for queued-result drain tests.
    fn int4_colmetadata_bytes(name: &str) -> Vec<u8> {
        let mut bytes = vec![TokenType::ColMetadata as u8];
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes.push(TdsDataType::Int4 as u8);
        bytes.push(u8::try_from(name.chars().count()).unwrap());
        bytes.extend_from_slice(&encode_utf16_le(name));
        bytes
    }

    /// Frames a one-column ROW or NBCROW message used to test metadata-aware drains.
    fn int4_row_message(token_type: u8, is_nbc: bool, value: i32) -> Vec<u8> {
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        packet.append_byte(token_type);
        if is_nbc {
            packet.append_byte(0);
        }
        packet.append_i32(value).build()
    }

    /// Buffered reads must complete without constructing a Tokio timer.
    #[test]
    fn ready_read_does_not_require_a_time_driver() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime without the time driver");

        runtime.block_on(async {
            let mut read = std::pin::pin!(async { Ok::<_, crate::error::Error>(7) });
            let result =
                await_read_or_interrupt(read.as_mut(), Some(Duration::from_secs(30)), None).await;

            assert!(matches!(result, Ok(Ok(7))));
        });
    }

    /// A spent budget still times out once the eager read poll suspends.
    #[tokio::test(start_paused = true)]
    async fn suspended_read_observes_an_exhausted_timeout_budget() {
        let mut read = std::pin::pin!(std::future::pending::<TdsResult<()>>());
        let result = await_read_or_interrupt(read.as_mut(), Some(Duration::ZERO), None).await;

        assert!(matches!(result, Err(ReadInterruption::TimedOut(_))));
    }

    /// A handle that is already cancelled, so the read it guards is abandoned
    /// before a byte is consumed.
    fn cancelled_handle() -> CancelHandle {
        let parent = CancelHandle::new();
        let child = parent.child_handle();
        parent.cancel();
        child
    }

    /// Reads the flag connection pools consult before handing a connection out
    /// again.
    fn is_known_dead(transport: &NetworkTransport) -> bool {
        use crate::connection::transport::tds_transport::TdsTransport;
        TdsTransport::connection_known_dead(transport)
    }

    /// Runs one cancelled read under the outer guard and reports how long the
    /// cancellation cleanup took.
    async fn time_one_cancelled_read(transport: &mut NetworkTransport) -> Duration {
        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("cancellation hung waiting for a DONE_ATTN the server never sent");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "the caller must still see its cancellation, got {result:?}"
        );
        started.elapsed()
    }

    /// The bug: cancellation waits for a `DONE_ATTN` that never comes.
    ///
    /// The peer acknowledges nothing, so before the bound the drain parked on
    /// the socket and the caller never got its cancellation back.
    #[tokio::test(start_paused = true)]
    async fn cancellation_does_not_wait_forever_for_an_attention_acknowledgement() {
        let (mut transport, mut written) =
            create_network_transport_with_live_peer_capturing_writes(&[]);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("cancellation hung waiting for a DONE_ATTN the server never sent");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "the caller must still see its cancellation, got {result:?}"
        );

        let sent = timeout(Duration::from_secs(600), written.recv())
            .await
            .expect("cancellation returned without ever putting ATTENTION on the wire")
            .expect("the peer must observe a write");
        assert_eq!(
            sent,
            crate::test_packet_support::ATTENTION_PACKET,
            "cancellation must put an ATTENTION packet on the wire"
        );
    }

    /// The bound has to cover the ATTENTION write, not just the drain that
    /// follows it.
    ///
    /// The duplex is one byte wide and the peer end is held without ever being
    /// read, so the client's ATTENTION packet fills that byte and the write
    /// parks — a peer whose receive window has closed, in miniature. Timing
    /// only the drain leaves the caller stuck here, before any deadline is
    /// armed.
    ///
    /// The sizing lives in the test rather than in a shared helper: borrowed,
    /// it could be widened for some other test's benefit, the write would then
    /// succeed, the drain would time out instead, and both assertions below
    /// would still hold — leaving a passing test that no longer covers the
    /// send. The last assertion pins the mechanism for the same reason.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_attention_write_does_not_park_cancellation() {
        /// A TDS header with no payload, which is all an ATTENTION packet is.
        const ATTENTION_PACKET_LEN: usize = 8;

        let (client_side, mut peer) = duplex(1);
        let mut transport = build_duplex_transport(client_side);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("cancellation hung writing ATTENTION to a peer that had stopped reading");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "the caller must still see its cancellation, got {result:?}"
        );
        assert!(
            is_known_dead(&transport),
            "a half-written attention leaves the stream unresynchronisable"
        );

        let mut buffer = [0u8; ATTENTION_PACKET_LEN];
        let delivered = timeout(Duration::from_secs(600), peer.read(&mut buffer))
            .await
            .expect("the write left nothing with the peer, so nothing stalled")
            .expect("reading the peer end must not fail");
        assert!(
            delivered < ATTENTION_PACKET_LEN,
            "the write must have stalled part-way; a completed one would have \
             delivered all {ATTENTION_PACKET_LEN} bytes, so this test would be \
             measuring the drain instead"
        );
    }

    /// The bound belongs to the connection, not to each call.
    ///
    /// Nothing consulted the known-dead flag on the way in, so a caller that
    /// re-entered `receive_token` after a cancellation — closing a cursor,
    /// draining what is left of a batch — paid the full bound again every
    /// time, and the advertised ceiling multiplied by however many reads
    /// followed.
    #[tokio::test(start_paused = true)]
    async fn a_second_cancellation_does_not_spend_the_bound_again() {
        let bound = Duration::from_secs(ATTENTION_TIMEOUT_SECONDS);
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&[]);

        let first = time_one_cancelled_read(&mut transport).await;
        assert!(
            first >= bound,
            "the first cancellation waits out the whole bound for an \
             acknowledgement that never comes, took {first:?}"
        );
        assert!(
            is_known_dead(&transport),
            "an unacknowledged attention must leave the connection dead"
        );

        let second = time_one_cancelled_read(&mut transport).await;
        assert_eq!(
            second,
            Duration::ZERO,
            "a connection already given up on has nothing left to acknowledge, \
             so a later cancellation must return without waiting at all"
        );
    }

    /// The same unbounded wait is reachable from a request timeout, which is
    /// the shape a caller hits without ever holding a cancellation handle.
    #[tokio::test(start_paused = true)]
    async fn request_timeout_does_not_wait_forever_for_an_attention_acknowledgement() {
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&[]);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(
                &ParserContext::None(()),
                Some(Duration::from_millis(50)),
                None,
            ),
        )
        .await
        .expect("the timeout path hung waiting for a DONE_ATTN the server never sent");

        assert!(
            matches!(result, Err(TimeoutError(_))),
            "the caller must still see its timeout, got {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn configured_cancel_timeout_bounds_attention_for_cancel_and_query_timeout() {
        for seconds in [1, 7, 120] {
            for cancelled in [false, true] {
                let (mut transport, _written) =
                    create_network_transport_with_live_peer_capturing_writes(&[]);
                let mut handle = CancelHandle::new();
                handle.set_cancel_timeout_secs(seconds);
                if cancelled {
                    handle.cancel();
                }
                let request_timeout = (!cancelled).then_some(Duration::from_millis(50));
                let start = Instant::now();
                let result = transport
                    .receive_token(&ParserContext::None(()), request_timeout, Some(&handle))
                    .await;
                assert!(
                    matches!(result, Err(OperationCancelledError(_))) && cancelled
                        || matches!(result, Err(TimeoutError(_))) && !cancelled
                );
                assert_eq!(
                    start.elapsed(),
                    Duration::from_secs(u64::from(seconds)) + request_timeout.unwrap_or_default()
                );
                assert!(is_known_dead(&transport));
            }
        }
    }

    /// An unacknowledged ATTENTION leaves the TDS stream at an unknown point,
    /// so the connection must become observably unusable rather than be handed
    /// back to a pool.
    #[tokio::test(start_paused = true)]
    async fn an_unacknowledged_attention_marks_the_connection_dead() {
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&[]);

        let _ = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("cancellation hung waiting for a DONE_ATTN the server never sent");

        assert!(
            is_known_dead(&transport),
            "a connection whose attention went unacknowledged must not be reused"
        );
    }

    #[tokio::test]
    async fn completion_tokens_log_once_on_buffered_and_fallback_paths() {
        use tracing::instrument::WithSubscriber;

        for kind in [
            TokenType::Done,
            TokenType::DoneProc,
            TokenType::DoneInProc,
            TokenType::ReturnStatus,
        ]
        .map(|kind| kind as u8)
        {
            let mut payload = vec![kind];
            payload.extend(if kind == TokenType::ReturnStatus as u8 {
                vec![0; 4]
            } else {
                vec![0; 12]
            });
            for prefix in [0, 1, payload.len()] {
                let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
                let wire = if prefix == 1 {
                    let mut wire = packet
                        .continuation()
                        .append_bytes(&payload[..prefix])
                        .build();
                    let mut rest = TestPacketBuilder::new(PacketType::TabularResult);
                    wire.extend(rest.append_bytes(&payload[prefix..]).build());
                    wire
                } else {
                    packet.append_bytes(&payload).build()
                };
                let mut transport = create_network_transport_with_data(&wire);
                if prefix != 0 {
                    transport.read_tds_packet().await.unwrap();
                }
                let logs = tempfile::NamedTempFile::new().unwrap();
                let subscriber = tracing_subscriber::fmt()
                    .with_env_filter("off,mssql_tds::io::token_stream=debug")
                    .without_time()
                    .with_ansi(false)
                    .with_writer(logs.reopen().unwrap())
                    .finish();
                transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .with_subscriber(subscriber)
                    .await
                    .unwrap();
                let logs = std::fs::read_to_string(logs.path()).unwrap();
                let expected = format!(
                    "DEBUG mssql_tds::io::token_stream: Received token type: {:?} ({kind})",
                    TokenType::try_from(kind).unwrap()
                );
                let received: Vec<_> = logs
                    .lines()
                    .filter(|line| line.contains("Received token type:"))
                    .collect();
                assert_eq!(
                    received,
                    vec![expected.as_str()],
                    "buffered prefix: {prefix}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn buffered_control_token_is_ready_with_zero_timeout() {
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&[]);
        let message = done_token_message(DoneStatus::COUNT.bits());
        let payload = &message[PacketWriter::PACKET_HEADER_SIZE..];
        transport.tds_read_buffer.working_buffer[..payload.len()].copy_from_slice(payload);
        transport.tds_read_buffer.buffer_position = 0;
        transport.tds_read_buffer.buffer_length = payload.len();

        let token = transport
            .receive_token(&ParserContext::None(()), Some(Duration::ZERO), None)
            .await
            .unwrap();
        assert!(matches!(token, Tokens::Done(_)));
        assert!(transport.tds_read_buffer.get_buffered_slice().is_empty());
        assert!(!is_known_dead(&transport));
    }

    #[tokio::test(start_paused = true)]
    async fn buffered_control_token_does_not_bypass_cancellation() {
        let (mut transport, mut written) = create_network_transport_with_live_peer_capturing_writes(
            &done_token_message(DoneStatus::ATTN.bits()),
        );
        let message = done_token_message(DoneStatus::COUNT.bits());
        let payload = &message[PacketWriter::PACKET_HEADER_SIZE..];
        transport.tds_read_buffer.working_buffer[..payload.len()].copy_from_slice(payload);
        transport.tds_read_buffer.buffer_position = 0;
        transport.tds_read_buffer.buffer_length = payload.len();

        let result = transport
            .receive_token(&ParserContext::None(()), None, Some(&cancelled_handle()))
            .await;
        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(written.try_recv().is_ok());
        assert!(!is_known_dead(&transport));
    }

    /// The ATTENTION drain cannot step over a token it has no parser for: the
    /// token's length is unknown, so it gives up and retires the connection
    /// rather than look for DONE_ATTN in bytes whose boundaries it has lost.
    #[tokio::test(start_paused = true)]
    async fn an_unknown_token_in_the_attention_drain_retires_the_connection() {
        let mut done_more = vec![TokenType::Done as u8, DoneStatus::MORE.bits() as u8, 0];
        done_more.extend_from_slice(&[0; 10]);
        let mut stream = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_bytes(&done_more)
            .append_bytes(&[0xA6, 0x02, 0x00, 0xAA, 0xBB])
            .build();
        stream.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&stream);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("the attention drain hung on an unknown token");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "{result:?}"
        );
        assert!(is_known_dead(&transport));
    }

    /// The check must stay quiet on a healthy cancellation: a server that
    /// acknowledges keeps its connection usable. Without this, bounding the
    /// wait could just condemn every cancelled connection and still pass the
    /// tests above.
    #[tokio::test(start_paused = true)]
    async fn an_acknowledged_attention_leaves_the_connection_usable() {
        let (mut transport, _written) = create_network_transport_with_live_peer_capturing_writes(
            &done_token_message(DoneStatus::ATTN.bits()),
        );

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("an acknowledged cancellation must not hang");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "the caller must still see its cancellation, got {result:?}"
        );
        assert!(
            !is_known_dead(&transport),
            "an acknowledged attention leaves the connection reusable"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn all_final_done_family_tokens_can_acknowledge_attention() {
        for (name, token_type) in [
            ("DONE", TokenType::Done),
            ("DONEPROC", TokenType::DoneProc),
            ("DONEINPROC", TokenType::DoneInProc),
        ] {
            let response = done_token_message_with_type(token_type, DoneStatus::ATTN.bits());
            let (mut transport, _written) =
                create_network_transport_with_live_peer_capturing_writes(&response);

            let result = timeout(
                Duration::from_secs(600),
                transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
            )
            .await
            .expect("a final DONE-family acknowledgement timed out");

            assert!(matches!(result, Err(OperationCancelledError(_))));
            assert!(
                !is_known_dead(&transport),
                "{name}_ATTN must leave the connection reusable"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn done_more_cannot_acknowledge_attention() {
        for (name, token_type) in [
            ("DONE", TokenType::Done),
            ("DONEPROC", TokenType::DoneProc),
            ("DONEINPROC", TokenType::DoneInProc),
        ] {
            let mut response = done_token_message_with_type(
                token_type,
                (DoneStatus::ATTN | DoneStatus::MORE).bits(),
            );
            response.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
            let (mut transport, _written) =
                create_network_transport_with_live_peer_capturing_writes(&response);

            let result = timeout(
                Duration::from_secs(600),
                transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
            )
            .await
            .expect("the drain stopped at a DONE_MORE token");

            assert!(matches!(result, Err(OperationCancelledError(_))));
            assert!(!is_known_dead(&transport));
            let settlement = transport
                .take_attention_settlement()
                .expect("the final acknowledgement must produce settlement state");
            assert_eq!(
                settlement.tokens.len(),
                2,
                "{name}_ATTN_MORE terminated the drain early"
            );
        }
    }

    #[test]
    fn attention_settlement_stops_retaining_tokens_at_its_limit() {
        let mut settlement = AttentionSettlement::default();

        for _ in 0..=MAX_ATTENTION_SETTLEMENT_TOKENS {
            settlement.push(Tokens::TabName);
        }

        assert_eq!(settlement.tokens.len(), MAX_ATTENTION_SETTLEMENT_TOKENS);
        assert!(settlement.overflowed);
    }

    /// The drain discards whatever the server was still sending and stops at
    /// the acknowledgement — tokens queued behind the ATTENTION must not be
    /// mistaken for it, and must not push the wait past its bound either.
    #[tokio::test(start_paused = true)]
    async fn the_drain_discards_trailing_tokens_before_the_acknowledgement() {
        // A plain DONE for the cancelled statement, then the acknowledgement.
        let mut stream = done_token_message(DoneStatus::FINAL.bits());
        stream.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));

        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&stream);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(&ParserContext::None(()), None, Some(&cancelled_handle())),
        )
        .await
        .expect("the drain hung instead of skipping past the trailing DONE");

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "the caller must still see its cancellation, got {result:?}"
        );
        assert!(
            !is_known_dead(&transport),
            "the acknowledgement arrived, so the connection stays usable"
        );
    }

    /// Verifies that queued ROW and NBCROW payloads are discarded with the
    /// interrupted result set's metadata rather than parsed as control tokens.
    #[tokio::test(start_paused = true)]
    async fn queued_rows_are_drained_with_current_metadata() {
        for (name, token_type, is_nbc) in [
            ("ROW", TokenType::Row as u8, false),
            ("NBCROW", TokenType::NbcRow as u8, true),
        ] {
            let mut stream = int4_row_message(token_type, is_nbc, 42);
            stream.extend_from_slice(&int4_row_message(token_type, is_nbc, 43));
            stream.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
            let (mut transport, _written) =
                create_network_transport_with_live_peer_capturing_writes(&stream);

            let result = timeout(
                Duration::from_secs(600),
                transport.receive_token(&int4_row_context(1), None, Some(&cancelled_handle())),
            )
            .await
            .expect("the attention drain hung on a queued row");

            assert!(
                matches!(result, Err(OperationCancelledError(_))),
                "the caller must see its cancellation, got {result:?}"
            );
            assert!(
                !is_known_dead(&transport),
                "{name} was drained through DONE_ATTN, so the connection is reusable"
            );
        }
    }

    /// Verifies that COLMETADATA encountered during a drain supplies the shape
    /// needed to discard rows from a later queued result set.
    #[tokio::test(start_paused = true)]
    async fn attention_drain_adopts_new_colmetadata() {
        let mut response = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&int4_colmetadata_bytes("value"))
            .append_byte(TokenType::Row as u8)
            .append_i32(42)
            .build();
        response.extend_from_slice(&done_token_message(DoneStatus::ATTN.bits()));
        let (mut transport, _written) =
            create_network_transport_with_live_peer_capturing_writes(&response);

        let result = timeout(
            Duration::from_secs(600),
            transport.receive_token(
                &ParserContext::ColumnEncryption(false),
                None,
                Some(&cancelled_handle()),
            ),
        )
        .await
        .expect("the attention drain hung after new column metadata");

        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            !is_known_dead(&transport),
            "the new metadata and its row were drained through DONE_ATTN"
        );
    }

    /// Verifies that cancellation retains a parser paused inside ROW bytes long
    /// enough to finish the row and reach DONE_ATTN.
    #[tokio::test]
    async fn cancellation_preserves_a_parser_paused_mid_row() {
        let first_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_byte(TokenType::Row as u8)
            .append_bytes(&42_i32.to_le_bytes()[..2])
            .build();
        let second_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&42_i32.to_le_bytes()[2..])
            .build();
        let context = int4_row_context(1);
        let (result, transport) = cancel_row_read_after_first_poll(
            first_packet,
            second_packet,
            &context,
            ColumnPolicy::DecodeAll,
        )
        .await;

        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            !is_known_dead(&transport),
            "finishing the in-flight row reached DONE_ATTN and preserved the connection"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn attention_timeout_while_draining_after_a_partial_row_retires_the_connection() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let first_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_byte(TokenType::Row as u8)
            .append_bytes(&42_i32.to_le_bytes()[..2])
            .build();
        let completion_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&42_i32.to_le_bytes()[2..])
            .build();
        let (client_side, mut peer) = duplex(MAX_BUFFER_SIZE);
        peer.write_all(&first_packet).await.unwrap();
        let mut transport = build_duplex_transport(client_side);
        let row_completed = Arc::new(AtomicBool::new(false));
        let peer_row_completed = Arc::clone(&row_completed);
        let peer_task = tokio::spawn(async move {
            let mut attention = [0_u8; PacketWriter::PACKET_HEADER_SIZE];
            peer.read_exact(&mut attention).await.unwrap();
            assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
            peer.write_all(&completion_packet).await.unwrap();
            peer_row_completed.store(true, Ordering::Release);
            std::future::pending::<()>().await;
        });

        let parent = CancelHandle::new();
        let child = parent.child_handle();
        let context = int4_row_context(1);
        let mut writer = DefaultRowWriter::new(1);
        let result = {
            let mut read = std::pin::pin!(transport.receive_row_into(
                &context,
                None,
                Some(&child),
                ColumnPolicy::DecodeAll,
                &mut writer,
            ));
            let first_poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
            assert!(first_poll.is_pending());
            parent.cancel();
            timeout(Duration::from_secs(600), read)
                .await
                .expect("the shared ATTENTION deadline did not bound the drain")
        };

        peer_task.abort();
        assert!(
            row_completed.load(Ordering::Acquire),
            "the peer must finish the interrupted row before withholding DONE_ATTN"
        );
        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            is_known_dead(&transport),
            "a mid-drain timeout must retire the unsynchronized connection"
        );
    }

    #[tokio::test]
    async fn cancellation_discards_columns_after_a_row_pause() {
        let first_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_byte(TokenType::Row as u8)
            .append_bytes(&42_i32.to_le_bytes()[..2])
            .build();
        let second_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&42_i32.to_le_bytes()[2..])
            .append_i32(43)
            .build();
        let context = int4_row_context(2);
        let (result, transport) = cancel_row_read_after_first_poll(
            first_packet,
            second_packet,
            &context,
            ColumnPolicy::DecodeOne(0),
        )
        .await;

        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            !is_known_dead(&transport),
            "the remaining column was discarded before DONE_ATTN"
        );
    }

    #[tokio::test]
    async fn cancellation_discards_a_paused_plp_before_the_acknowledgement() {
        let payload = b"cancelled PLP payload";
        let total_length = u64::try_from(payload.len()).unwrap().to_le_bytes();
        let first_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_byte(TokenType::Row as u8)
            .append_bytes(&total_length[..4])
            .build();
        let second_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&total_length[4..])
            .append_u32(u32::try_from(payload.len()).unwrap())
            .append_bytes(payload)
            .append_u32(0)
            .build();
        let context = plp_varbinary_row_context();
        let (result, transport) = cancel_row_read_after_first_poll(
            first_packet,
            second_packet,
            &context,
            ColumnPolicy::DecodeOne(0),
        )
        .await;

        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            !is_known_dead(&transport),
            "the PLP payload was discarded before DONE_ATTN"
        );
    }

    #[tokio::test]
    async fn cancellation_completes_an_interrupted_nbcrow_header() {
        let first_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_byte(TokenType::NbcRow as u8)
            .build();
        let completion_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_byte(0)
            .append_i32(42)
            .build();
        let (mut transport, peer_task) =
            transport_responding_after_attention(first_packet, completion_packet).await;
        let context = int4_row_context(1);
        let parent = CancelHandle::new();
        let child = parent.child_handle();

        let result = {
            let mut read =
                std::pin::pin!(transport.receive_row_header(&context, None, Some(&child),));
            let first_poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "the NBCROW header unexpectedly completed before cancellation"
            );
            parent.cancel();
            timeout(Duration::from_secs(5), read)
                .await
                .expect("the interrupted row header did not settle")
        };

        peer_task.await.unwrap();
        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(
            !is_known_dead(&transport),
            "finishing the header and row reached DONE_ATTN"
        );
    }

    #[tokio::test]
    async fn cancellation_discards_an_active_plp_before_the_acknowledgement() {
        let payload = b"active PLP payload";
        let metadata = plp_varbinary_metadata();
        let (plp_stream, _) = PlpColumnStream::try_begin_buffered(
            &metadata.columns[0],
            &u64::try_from(payload.len()).unwrap().to_le_bytes(),
        )
        .unwrap()
        .unwrap();
        let mut plp_state = PlpPauseState {
            row_pause_state: RowPauseState {
                next_column_index: 1,
                metadata,
                nbc_null_bitmap: None,
                decryptor: None,
            },
            plp_stream: plp_stream.unwrap(),
        };
        let completion_packet = TestPacketBuilder::new(PacketType::TabularResult)
            .append_u32(u32::try_from(payload.len()).unwrap())
            .append_bytes(payload)
            .append_u32(0)
            .build();
        let (mut transport, peer_task) =
            transport_responding_after_attention(Vec::new(), completion_packet).await;
        let parent = CancelHandle::new();
        let child = parent.child_handle();
        let mut out = [0_u8; 1];

        let result = {
            let mut read = std::pin::pin!(transport.read_active_plp_bytes(
                &mut plp_state,
                None,
                Some(&child),
                &mut out,
            ));
            let first_poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "the PLP read unexpectedly completed before cancellation"
            );
            parent.cancel();
            timeout(Duration::from_secs(5), read)
                .await
                .expect("the interrupted PLP read did not settle")
        };

        peer_task.await.unwrap();
        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert!(plp_state.reached_end());
        assert!(
            !is_known_dead(&transport),
            "draining the active PLP reached DONE_ATTN"
        );
    }
}

#[cfg(test)]
mod extra_connect_tests {
    use super::*;
    use crate::connection::connect_stage::tests::{Recorded, StageLog};

    /// Connects in order to `addresses` as a diagnostic connection and waits
    /// for the connects to the addresses after the one used. Gives the `tcp`
    /// stages recorded and how long that wait took.
    fn connect_to_all(
        addresses: Vec<SocketAddr>,
        connect_timeout_ms: u64,
        stop_after: Option<DiagnosticStop>,
    ) -> (Vec<Recorded>, Duration) {
        let log = StageLog::default();
        let waited = tracing::subscriber::with_default(log.clone(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let diagnosis = Diagnosis::new(stop_after);
                    let stream = connect_in_order(
                        addresses,
                        "test",
                        0,
                        30_000,
                        1_000,
                        connect_timeout_ms,
                        Some(&diagnosis),
                    )
                    .await
                    .expect("an address accepts");
                    let started = std::time::Instant::now();
                    diagnosis.finish_extra_connects(0).await;
                    drop(stream);
                    started.elapsed()
                })
        });
        (log.named(connect_stage::TCP), waited)
    }

    fn listener() -> (std::net::TcpListener, SocketAddr) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    /// A port nothing listens on.
    fn closed_port() -> SocketAddr {
        listener().1
    }

    /// An earlier address that takes the whole connect timeout leaves each
    /// connect to an address after the one used its own connect timeout, not
    /// what is left of a shared one. Windows retries a refused connect for
    /// about two seconds, so there a closed port times out; elsewhere it is
    /// refused at once.
    #[test]
    fn each_extra_connect_has_its_own_connect_timeout() {
        const TIMEOUT_MS: u64 = 500;
        let (_used, used) = listener();
        let (_listening, listening) = listener();

        let (tcp, waited) = connect_to_all(
            vec![closed_port(), used, closed_port(), listening],
            TIMEOUT_MS,
            None,
        );

        assert_eq!(tcp.len(), 4, "{tcp:#?}");
        assert_eq!(tcp[0].field(connect_stage::OK), Some("false"), "{tcp:#?}");
        assert_eq!(tcp[1].field(connect_stage::OK), Some("true"), "{tcp:#?}");
        assert_eq!(tcp[2].field(connect_stage::OK), Some("false"), "{tcp:#?}");
        assert_eq!(tcp[3].field(connect_stage::OK), Some("true"), "{tcp:#?}");
        if tcp[2].field(connect_stage::TIMED_OUT).is_some() {
            assert!(
                waited >= Duration::from_millis(TIMEOUT_MS * 4 / 5),
                "the extra connect timed out after {waited:?}"
            );
        }
    }

    /// A diagnostic connection that stops after the handshake does not
    /// connect to the addresses after the one used.
    #[test]
    fn a_tls_stop_makes_no_extra_connects() {
        let (_used, used) = listener();
        let (_extra, extra) = listener();
        let (tcp, _) = connect_to_all(vec![used, extra], 5_000, Some(DiagnosticStop::Tls));
        assert_eq!(tcp.len(), 1, "{tcp:#?}");
        let (tcp, _) = connect_to_all(vec![used, extra], 5_000, None);
        assert_eq!(tcp.len(), 2, "{tcp:#?}");
    }

    /// However many addresses the resolver gives, at most `MAX_PARALLEL_IPS`
    /// after the one used are tried.
    #[test]
    fn the_extra_connects_are_capped() {
        let (_used, used) = listener();
        let (_extra, extra) = listener();
        let mut addresses = vec![used];
        addresses.extend(std::iter::repeat_n(extra, MAX_PARALLEL_IPS + 6));

        let (tcp, _) = connect_to_all(addresses, 5_000, None);

        assert_eq!(tcp.len(), 1 + MAX_PARALLEL_IPS, "{tcp:#?}");
        assert!(tcp.iter().all(|attempt| attempt.closed), "{tcp:#?}");
    }

    /// An address that rejects the connection was reached: its `tcp` stage
    /// succeeds, a `tls` stage records the rejection, and the addresses after
    /// it are connected to as after one that accepts.
    #[test]
    fn a_rejecting_address_is_reached_and_starts_the_extra_connects() {
        let (_extra, extra) = listener();
        let rejecting = closed_port();
        let log = StageLog::default();
        let result = tracing::subscriber::with_default(log.clone(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let diagnosis = Diagnosis::new(None);
                    let result = connect_in_order_with(
                        vec![rejecting, extra],
                        "test",
                        0,
                        30_000,
                        1_000,
                        5_000,
                        Some(&diagnosis),
                        true,
                        |_| {
                            Ok(async {
                                Err::<(), _>(AttemptError::Rejected(
                                    crate::error::Error::CertificateMismatch,
                                ))
                            })
                        },
                    )
                    .await;
                    diagnosis.finish_extra_connects(0).await;
                    result
                })
        });

        assert!(matches!(
            result,
            Err(crate::error::Error::CertificateMismatch)
        ));
        let stages: Vec<_> = log.stages().iter().map(|stage| stage.name).collect();
        assert_eq!(
            stages,
            [connect_stage::TCP, connect_stage::TLS, connect_stage::TCP]
        );
        let tcp = log.named(connect_stage::TCP);
        assert_eq!(tcp[0].field(connect_stage::OK), Some("true"), "{tcp:#?}");
        assert_eq!(tcp[0].field(connect_stage::ERROR), None, "{tcp:#?}");
        assert_eq!(tcp[1].field(connect_stage::OK), Some("true"), "{tcp:#?}");
        let tls = &log.named(connect_stage::TLS)[0];
        assert_eq!(tls.field(connect_stage::OK), Some("false"));
        assert!(tls.field(connect_stage::ERROR).is_some(), "{tls:#?}");
    }

    /// A connect that cannot be set up ends before the address is tried: its
    /// `tcp` stage fails, and the addresses after it are not connected to.
    #[test]
    fn an_address_whose_connect_cannot_be_set_up_ends_the_connect_unreached() {
        let (_extra, extra) = listener();
        let log = StageLog::default();
        let result = tracing::subscriber::with_default(log.clone(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let diagnosis = Diagnosis::new(None);
                    let result = connect_in_order_with(
                        vec![closed_port(), extra],
                        "test",
                        0,
                        30_000,
                        1_000,
                        5_000,
                        Some(&diagnosis),
                        true,
                        |_| {
                            Err::<std::future::Ready<Result<(), AttemptError>>, _>(
                                std::io::Error::other("no connection object"),
                            )
                        },
                    )
                    .await;
                    diagnosis.finish_extra_connects(0).await;
                    result
                })
        });

        assert!(matches!(
            result,
            Err(crate::error::Error::Io(e)) if e.kind() == std::io::ErrorKind::Other
        ));
        let tcp = log.named(connect_stage::TCP);
        assert_eq!(tcp.len(), 1, "{tcp:#?}");
        assert_eq!(tcp[0].field(connect_stage::OK), Some("false"), "{tcp:#?}");
        assert!(tcp[0].field(connect_stage::ERROR).is_some(), "{tcp:#?}");
        assert!(log.named(connect_stage::TLS).is_empty());
    }
}

#[cfg(test)]
mod dns_stage_tests {
    use super::*;
    use crate::connection::connect_stage::tests::StageLog;
    use crate::connection::dns_cache::{DnsCache, Resolution};

    /// Runs `connect` to completion with a subscriber recording the stages.
    fn recording<T>(connect: impl std::future::Future<Output = T>) -> (T, StageLog) {
        let log = StageLog::default();
        let output = tracing::subscriber::with_default(log.clone(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(connect)
        });
        (output, log)
    }

    /// A diagnostic connect falls back to the DNS cache as a normal one does,
    /// since the cache is only read once the resolver has failed. Its `dns`
    /// stage keeps the resolver's error, says the addresses came from the
    /// cache, and the stop after resolution follows those addresses.
    #[test]
    fn a_diagnostic_dns_fallback_records_the_resolver_error_and_the_cache() {
        let host = "diagnosis.dns-cache.invalid";
        let cached: SocketAddr = "127.0.0.1:1".parse().unwrap();
        DnsCache::global().apply_verdict(&Resolution::new(host, vec![cached]), true);
        let diagnosis = Diagnosis::new(Some(DiagnosticStop::Resolution));

        let (result, log) = recording(create_base_stream_sequential(
            IPAddressPreference::IPv4First,
            host,
            1433,
            30_000,
            1_000,
            1_000,
            Some(&diagnosis),
        ));

        assert!(matches!(result, Err(OperationCancelledError(_))));
        let dns = log.named(connect_stage::DNS);
        assert_eq!(dns.len(), 1, "{dns:#?}");
        let dns = &dns[0];
        assert_eq!(dns.field(connect_stage::HOST), Some(host));
        assert_eq!(dns.field(connect_stage::ADDRESSES), Some("127.0.0.1"));
        assert_eq!(
            dns.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_FALLBACK_CACHE)
        );
        assert_eq!(dns.field(connect_stage::IO_KIND), Some("NotFound"));
        assert!(dns.field(connect_stage::ERROR).is_some(), "{dns:#?}");
        assert_eq!(dns.field(connect_stage::OK), Some("true"));
        assert!(dns.closed);
        assert!(log.named(connect_stage::TCP).is_empty());
    }

    /// Addresses the resolver answered with are recorded as such, without an
    /// error.
    #[test]
    fn a_resolved_host_records_the_resolver_as_the_source() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let (result, log) = recording(create_base_stream_sequential(
            IPAddressPreference::IPv4First,
            "127.0.0.1",
            port,
            30_000,
            1_000,
            5_000,
            None,
        ));

        let (_stream, resolution) = result.expect("connects");
        assert_eq!(
            resolution.addresses(),
            &[SocketAddr::from(([127, 0, 0, 1], port))]
        );
        let dns = &log.named(connect_stage::DNS)[0];
        assert_eq!(
            dns.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_RESOLVER)
        );
        assert_eq!(dns.field(connect_stage::ERROR), None);
        assert_eq!(dns.field(connect_stage::OK), Some("true"));
    }

    /// With MultiSubnetFailover the `tcp` stage covers resolving, so it
    /// records the fallback to the DNS cache, in the resolver's own fields.
    #[test]
    fn a_multi_subnet_failover_dns_fallback_is_recorded_on_the_tcp_stage() {
        let host = "parallel-stage.dns-cache.invalid";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        DnsCache::global().apply_verdict(&Resolution::new(host, vec![address]), true);

        let (result, log) = recording(create_base_stream_parallel(
            host,
            address.port(),
            30_000,
            1_000,
            5_000,
        ));

        result.expect("connects with the cached address");
        assert!(log.named(connect_stage::DNS).is_empty());
        let tcp = &log.named(connect_stage::TCP)[0];
        assert_eq!(
            tcp.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_FALLBACK_CACHE)
        );
        assert_eq!(tcp.field(connect_stage::RESOLVER_IO_KIND), Some("NotFound"));
        assert!(
            tcp.field(connect_stage::RESOLVER_ERROR).is_some(),
            "{tcp:#?}"
        );
        assert_eq!(tcp.field(connect_stage::IO_KIND), None);
        assert_eq!(tcp.field(connect_stage::ERROR), None);
        assert_eq!(tcp.field(connect_stage::ADDRESS), Some("127.0.0.1"));
        assert_eq!(tcp.field(connect_stage::OK), Some("true"));
    }

    /// With MultiSubnetFailover, when the DNS cache supplied the addresses and
    /// none of them accepts, the `tcp` stage's error is the connect's, and
    /// the resolver's error stays in its own fields.
    #[test]
    fn a_failed_multi_subnet_failover_connect_keeps_the_resolver_error_apart() {
        let host = "parallel-refused.dns-cache.invalid";
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        DnsCache::global().apply_verdict(&Resolution::new(host, vec![refused]), true);

        let (result, log) = recording(create_base_stream_parallel(
            host,
            refused.port(),
            30_000,
            1_000,
            5_000,
        ));

        assert!(result.is_err(), "nothing listens on {refused}");
        let tcp = &log.named(connect_stage::TCP)[0];
        assert_eq!(tcp.field(connect_stage::OK), Some("false"));
        assert_eq!(
            tcp.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_FALLBACK_CACHE)
        );
        assert_eq!(tcp.field(connect_stage::RESOLVER_IO_KIND), Some("NotFound"));
        let error = tcp
            .field(connect_stage::ERROR)
            .expect("the connect's error");
        assert_ne!(
            Some(error),
            tcp.field(connect_stage::RESOLVER_ERROR),
            "{tcp:#?}"
        );
        assert_ne!(
            tcp.field(connect_stage::IO_KIND),
            Some("NotFound"),
            "{tcp:#?}"
        );
    }

    /// With MultiSubnetFailover, a host the resolver answered for keeps
    /// `source: resolver` on the `tcp` stage even when no address accepts.
    #[test]
    fn a_refused_multi_subnet_failover_connect_keeps_the_resolver_as_the_source() {
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };

        let (result, log) = recording(create_base_stream_parallel(
            "127.0.0.1",
            refused.port(),
            30_000,
            1_000,
            5_000,
        ));

        assert!(result.is_err(), "nothing listens on {refused}");
        let tcp = &log.named(connect_stage::TCP)[0];
        assert_eq!(tcp.field(connect_stage::OK), Some("false"));
        assert_eq!(
            tcp.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_RESOLVER),
            "{tcp:#?}"
        );
        assert_eq!(tcp.field(connect_stage::RESOLVER_ERROR), None);
        assert!(tcp.field(connect_stage::ERROR).is_some(), "{tcp:#?}");
    }

    /// With MultiSubnetFailover, a host that does not resolve, and has no
    /// cached addresses, records no source.
    #[test]
    fn an_unresolved_multi_subnet_failover_host_records_no_source() {
        let (result, log) = recording(create_base_stream_parallel(
            "parallel-unresolved.no-cache.invalid",
            1433,
            30_000,
            1_000,
            5_000,
        ));

        assert!(result.is_err());
        let tcp = &log.named(connect_stage::TCP)[0];
        assert_eq!(tcp.field(connect_stage::OK), Some("false"));
        assert_eq!(tcp.field(connect_stage::SOURCE), None, "{tcp:#?}");
    }

    /// With MultiSubnetFailover, an address that rejects the connection was
    /// reached: the `tcp` stage records it as the one connected to, and a
    /// `tls` stage the rejection.
    #[test]
    fn combined_connect_deadlines_record_tls_inclusion_in_both_modes() {
        let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
        for parallel in [false, true] {
            let (result, log) = recording(async {
                if parallel {
                    race_to_connect("127.0.0.1", 1, 10, true, |_| {
                        std::future::pending::<Result<(), AttemptError>>()
                    })
                    .await
                    .map(|_| ())
                } else {
                    connect_in_order_with(
                        vec![address],
                        "127.0.0.1",
                        1,
                        30_000,
                        1_000,
                        10,
                        None,
                        true,
                        |_| Ok(std::future::pending::<Result<(), AttemptError>>()),
                    )
                    .await
                }
            });
            assert!(result.is_err());
            let tcp = log.named(connect_stage::TCP);
            assert_eq!(tcp.len(), 1);
            assert_eq!(tcp[0].field(connect_stage::INCLUDES_TLS), Some("true"));
            assert_eq!(tcp[0].field(connect_stage::TIMED_OUT), Some("true"));
            assert_eq!(tcp[0].field(connect_stage::OK), Some("false"));
        }
    }

    #[test]
    fn a_rejection_in_the_race_is_recorded_on_the_tls_stage() {
        let (result, log) = recording(race_to_connect("127.0.0.1", 1, 5_000, true, |_| async {
            Err::<(), _>(AttemptError::Rejected(
                crate::error::Error::CertificateMismatch,
            ))
        }));

        assert!(matches!(
            result,
            Err(crate::error::Error::CertificateMismatch)
        ));
        let stages: Vec<_> = log.stages().iter().map(|stage| stage.name).collect();
        assert_eq!(stages, [connect_stage::TCP, connect_stage::TLS]);
        let tcp = &log.named(connect_stage::TCP)[0];
        assert_eq!(tcp.field(connect_stage::ADDRESS), Some("127.0.0.1"));
        assert_eq!(
            tcp.field(connect_stage::SOURCE),
            Some(connect_stage::SOURCE_RESOLVER)
        );
        assert_eq!(tcp.field(connect_stage::OK), Some("true"));
        assert_eq!(tcp.field(connect_stage::ERROR), None, "{tcp:#?}");
        let tls = &log.named(connect_stage::TLS)[0];
        assert_eq!(tls.field(connect_stage::OK), Some("false"));
        assert!(tls.field(connect_stage::ERROR).is_some(), "{tls:#?}");
    }
}

#[cfg(all(test, target_os = "macos", feature = "tls-network-framework"))]
mod network_framework_stage_tests {
    use super::*;
    use crate::connection::connect_stage::tests::StageLog;
    use crate::connection::transport::tls::network_framework_engine::tests::{
        fixture, listen, refusing_address, serve, until_the_client_leaves,
    };
    use crate::error::Error;

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// Opens a Strict transport to `address`, pinning the certificate file
    /// `pin`, and gives the connect stages it recorded.
    async fn connect(
        address: SocketAddr,
        pin: &str,
        multi_subnet_failover: bool,
        diagnosis: Option<&Diagnosis>,
    ) -> (TdsResult<NetworkTransport>, StageLog) {
        let options = EncryptionOptions {
            server_certificate: Some(fixture(pin)),
            ..EncryptionOptions::new()
        };
        connect_with(address, options, multi_subnet_failover, diagnosis).await
    }

    async fn connect_with(
        address: SocketAddr,
        options: EncryptionOptions,
        multi_subnet_failover: bool,
        diagnosis: Option<&Diagnosis>,
    ) -> (TdsResult<NetworkTransport>, StageLog) {
        let log = StageLog::default();
        let _recording = tracing::subscriber::set_default(log.clone());
        let context = TransportContext::Tcp {
            host: address.ip().to_string(),
            port: address.port(),
            instance_name: None,
        };
        let connecting = create_transport(
            IPAddressPreference::IPv4First,
            TdsVersion::V8_0,
            &context,
            options,
            30_000,
            1_000,
            multi_subnet_failover,
            TIMEOUT.as_millis() as u64,
            diagnosis,
        );
        let result = timeout(TIMEOUT, connecting)
            .await
            .expect("timed out")
            .map(|(transport, _)| transport);
        (result, log)
    }

    fn names(log: &StageLog) -> Vec<&'static str> {
        log.stages().iter().map(|stage| stage.name).collect()
    }

    #[tokio::test]
    async fn stalled_strict_handshakes_leave_tcp_acceptance_unconfirmed() {
        for multi_subnet_failover in [false, true] {
            for partial_record in [false, true] {
                let (listener, address) = listen().await;
                let server = tokio::spawn(async move {
                    let (mut peer, _) = listener.accept().await.unwrap();
                    let mut hello = [0; 4096];
                    assert!(peer.read(&mut hello).await.unwrap() > 0);
                    if partial_record {
                        peer.write_all(&[0x16, 0x03, 0x03, 0x00, 0x04, 0x02])
                            .await
                            .unwrap();
                    }
                    let ended = timeout(Duration::from_secs(5), peer.read_to_end(&mut Vec::new()))
                        .await
                        .expect("timed-out attempt must release the connection");
                    assert!(
                        ended.is_ok()
                            || ended.as_ref().is_err_and(|e| {
                                matches!(
                                    e.kind(),
                                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                                )
                            }),
                        "{ended:?}"
                    );
                });
                let log = StageLog::default();
                let _recording = tracing::subscriber::set_default(log.clone());
                let context = TransportContext::Tcp {
                    host: address.ip().to_string(),
                    port: address.port(),
                    instance_name: None,
                };
                let diagnosis = Diagnosis::new(Some(DiagnosticStop::Transport));
                let started = std::time::Instant::now();
                let result = timeout(
                    Duration::from_secs(5),
                    create_transport(
                        IPAddressPreference::IPv4First,
                        TdsVersion::V8_0,
                        &context,
                        EncryptionOptions::new(),
                        30_000,
                        1_000,
                        multi_subnet_failover,
                        250,
                        Some(&diagnosis),
                    ),
                )
                .await
                .expect("the connect deadline must bound the stalled handshake");
                match result {
                    Err(Error::TimeoutError(_)) => {}
                    Err(Error::Io(error)) => assert_eq!(error.kind(), ErrorKind::TimedOut),
                    Err(error) => panic!("expected the connect deadline, got {error:?}"),
                    Ok(_) => panic!("a stalled handshake must not succeed"),
                }
                assert!(started.elapsed() >= Duration::from_millis(250));
                let tcp = log.named(connect_stage::TCP);
                assert_eq!(tcp.len(), 1);
                assert_eq!(tcp[0].field(connect_stage::INCLUDES_TLS), Some("true"));
                assert_eq!(tcp[0].field(connect_stage::OK), Some("false"));
                assert!(log.named(connect_stage::TLS).is_empty());
                timeout(Duration::from_secs(5), server)
                    .await
                    .unwrap()
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn the_tls_stage_follows_the_tcp_stage_that_covered_the_handshake() {
        for multi_subnet_failover in [false, true] {
            let (listener, address) = listen().await;
            let server = serve(listener, until_the_client_leaves);

            let (result, log) =
                connect(address, "valid_cert.pem", multi_subnet_failover, None).await;

            drop(result.expect("connects"));
            let expected = if multi_subnet_failover {
                vec![connect_stage::TCP, connect_stage::TLS]
            } else {
                vec![connect_stage::DNS, connect_stage::TCP, connect_stage::TLS]
            };
            // The pinned certificate is read for the diagnostic report: one
            // `certificate` stage, which is not part of the handshake's order.
            let stages: Vec<_> = names(&log)
                .into_iter()
                .filter(|name| *name != connect_stage::CERTIFICATE)
                .collect();
            assert_eq!(stages, expected);
            let certificate = log.named(connect_stage::CERTIFICATE);
            assert_eq!(certificate.len(), 1, "{certificate:#?}");
            assert_eq!(certificate[0].field(connect_stage::PINNED), Some("true"));
            let tcp = &log.named(connect_stage::TCP)[0];
            assert_eq!(tcp.field(connect_stage::ADDRESS), Some("127.0.0.1"));
            assert_eq!(tcp.field(connect_stage::OK), Some("true"));
            let tls = &log.named(connect_stage::TLS)[0];
            assert_eq!(tls.field(connect_stage::OK), Some("true"));
            assert!(log.stages().iter().all(|stage| stage.closed));
            timeout(TIMEOUT, server).await.unwrap().unwrap();
        }
    }

    /// A server that fails the handshake was reached, so its `tcp` stage
    /// succeeds and the `tls` stage records the failure.
    #[tokio::test]
    async fn a_failed_handshake_is_recorded_on_the_tls_stage() {
        for multi_subnet_failover in [false, true] {
            let (listener, address) = listen().await;
            let server = serve(listener, until_the_client_leaves);

            let (result, log) = connect(
                address,
                "no_such_certificate.pem",
                multi_subnet_failover,
                None,
            )
            .await;

            let Err(error) = result else {
                panic!("the pin file is missing");
            };
            assert!(
                matches!(error, Error::CertificateNotFound { .. }),
                "{error:?}"
            );
            let tcp = log.named(connect_stage::TCP);
            assert_eq!(tcp.len(), 1, "{tcp:#?}");
            assert_eq!(tcp[0].field(connect_stage::ADDRESS), Some("127.0.0.1"));
            assert_eq!(tcp[0].field(connect_stage::OK), Some("true"));
            assert_eq!(tcp[0].field(connect_stage::ERROR), None);
            let tls = log.named(connect_stage::TLS);
            assert_eq!(tls.len(), 1, "{tls:#?}");
            assert_eq!(tls[0].field(connect_stage::OK), Some("false"));
            assert!(tls[0].field(connect_stage::ERROR).is_some(), "{tls:#?}");
            timeout(TIMEOUT, server).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn an_unreachable_server_records_no_tls_stage() {
        for multi_subnet_failover in [false, true] {
            let address = refusing_address().await;

            let (result, log) =
                connect(address, "valid_cert.pem", multi_subnet_failover, None).await;

            assert!(result.is_err(), "nothing listens on {address}");
            let tcp = log.named(connect_stage::TCP);
            assert_eq!(tcp.len(), 1, "{tcp:#?}");
            assert_eq!(tcp[0].field(connect_stage::OK), Some("false"));
            assert!(log.named(connect_stage::TLS).is_empty());
        }
    }

    #[tokio::test]
    async fn a_diagnostic_connect_stops_after_resolution_before_connecting() {
        let diagnosis = Diagnosis::new(Some(DiagnosticStop::Resolution));

        let (result, log) = connect(
            refusing_address().await,
            "valid_cert.pem",
            false,
            Some(&diagnosis),
        )
        .await;

        assert!(matches!(result, Err(OperationCancelledError(_))));
        assert_eq!(names(&log), [connect_stage::DNS]);
        assert_eq!(
            log.named(connect_stage::DNS)[0].field(connect_stage::OK),
            Some("true")
        );
    }

    /// Options the socket path rejects in its `tls` stage, once connected.
    fn contradictory_tls_options() -> EncryptionOptions {
        EncryptionOptions {
            server_certificate: Some(fixture("valid_cert.pem")),
            host_name_in_cert: Some("sql.example.com".to_string()),
            ..EncryptionOptions::new()
        }
    }

    #[tokio::test]
    async fn a_diagnostic_connect_stops_after_resolution_before_checking_the_tls_options() {
        let diagnosis = Diagnosis::new(Some(DiagnosticStop::Resolution));

        let (result, log) = connect_with(
            refusing_address().await,
            contradictory_tls_options(),
            false,
            Some(&diagnosis),
        )
        .await;

        assert!(
            matches!(result, Err(OperationCancelledError(_))),
            "{:?}",
            result.as_ref().err()
        );
        assert_eq!(names(&log), [connect_stage::DNS]);
    }

    #[tokio::test]
    async fn contradictory_tls_options_fail_the_tls_stage_without_connecting() {
        for multi_subnet_failover in [false, true] {
            let (result, log) = connect_with(
                refusing_address().await,
                contradictory_tls_options(),
                multi_subnet_failover,
                None,
            )
            .await;

            assert!(
                matches!(result, Err(Error::UsageError(_))),
                "{:?}",
                result.as_ref().err()
            );
            let expected = if multi_subnet_failover {
                vec![connect_stage::TLS]
            } else {
                vec![connect_stage::DNS, connect_stage::TLS]
            };
            assert_eq!(names(&log), expected);
            let tls = &log.named(connect_stage::TLS)[0];
            assert_eq!(tls.field(connect_stage::OK), Some("false"));
            assert!(tls.field(connect_stage::ERROR).is_some(), "{tls:#?}");
        }
    }
}
