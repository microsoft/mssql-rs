// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test-only helpers for scripted TDS clients and faults in live network clients.
//! Scripted constructors need no live server. Gated behind the `test-util` feature so
//! downstream crates (e.g. `mssqlodbc`) can unit-test the code paths that
//! require a positioned client — statement-wise navigation, no-row results,
//! end-of-batch — which otherwise are only reachable through end-to-end tests.
//!
//! The scripted transport replays the queued tokens for both `receive_token` (result
//! boundaries) and `receive_row_into` (row draining, where every queued token
//! is surfaced as a control token, so a `DONE` terminates the current result
//! set exactly as it does on the wire). It has no row bytes, so it cannot yield
//! a materialized row (`RowReadResult::RowWritten`); tests that need to observe
//! end-of-rowset drive a terminal `DONE` instead.

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;

/// Metadata strategy for testing bulk copy with custom or cached metadata.
pub use crate::connection::metadata_retriever::MetadataRetriever;
/// Quote identifiers used in test setup SQL.
pub use crate::sql_identifier::escape_identifier;

pub use crate::message::parameters::rpc_parameters::rpc_parameter_status;

/// Seeds or revokes an allowed DNS fallback for isolated connection tests.
pub fn set_dns_cache_entry(host: &str, addresses: Vec<std::net::SocketAddr>, allowed: bool) {
    use crate::connection::dns_cache::{DnsCache, Resolution};

    DnsCache::global().apply_verdict(&Resolution::new(host, addresses), allowed);
}

/// Exercises DNS fallback without invoking the machine's resolver.
pub async fn dns_cache_fallback(
    host: &str,
    port: u16,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    crate::connection::dns_cache::DnsCache::global()
        .resolve(host, port, || async {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "test DNS failure",
            ))
        })
        .await
        .map(|resolution| resolution.addresses().to_vec())
}

/// Relays TDS between clients and `server`, withholding the login
/// acknowledgement sent on the `connection`-th accepted connection (zero-based).
///
/// The first receiver completes once that acknowledgement has arrived from
/// the server in full; sending on the returned sender then writes it to the
/// client in one write. Together with [`WakeRecorder`] this lets a test learn
/// that the client's own transport is ready to read it.
pub async fn relay_holding_login_ack(
    server: std::net::SocketAddr,
    connection: usize,
) -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut hold = Some((held_tx, release_rx));
        for accepted in 0.. {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let upstream = tokio::net::TcpStream::connect(server).await.unwrap();
            client.set_nodelay(true).unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = upstream.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                let _ = server_write.shutdown().await;
            });
            let mut withhold = if accepted == connection {
                hold.take()
            } else {
                None
            };
            tokio::spawn(async move {
                let mut messages = 0;
                let mut withheld = Vec::new();
                loop {
                    let mut header = [0; 8];
                    if server_read.read_exact(&mut header).await.is_err() {
                        break;
                    }
                    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                    let mut packet = header.to_vec();
                    packet.resize(length.max(header.len()), 0);
                    if server_read
                        .read_exact(&mut packet[header.len()..])
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let end_of_message = header[1] & 0x01 != 0;
                    // The pre-login response is message one; the login response is message two.
                    if messages == 1
                        && let Some((held, release)) = withhold.take()
                    {
                        withheld.extend_from_slice(&packet);
                        if !end_of_message {
                            withhold = Some((held, release));
                            continue;
                        }
                        let _ = held.send(());
                        if release.await.is_err() {
                            break;
                        }
                        packet = std::mem::take(&mut withheld);
                    }
                    messages += usize::from(end_of_message);
                    if client_write.write_all(&packet).await.is_err() {
                        break;
                    }
                }
                let _ = client_write.shutdown().await;
            });
        }
    });
    (addr, held, release)
}

/// Records wakes of the context a future is polled with. A future left pending
/// on a single socket read is woken once the runtime has seen that socket
/// ready, after which the next poll reads without waiting.
#[derive(Debug, Default)]
pub struct WakeRecorder {
    woken: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl WakeRecorder {
    /// A waker that records into `self`.
    pub fn waker(self: &std::sync::Arc<Self>) -> std::task::Waker {
        std::task::Waker::from(std::sync::Arc::clone(self))
    }

    /// Forgets earlier wakes.
    pub fn reset(&self) {
        self.woken.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Completes once woken since the last [`reset`](Self::reset).
    pub async fn woken(&self) {
        while !self.woken.load(std::sync::atomic::Ordering::SeqCst) {
            self.notify.notified().await;
        }
    }
}

impl std::task::Wake for WakeRecorder {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }
}

/// Uses the declaration generator used by prepared RPCs, without a server.
pub fn rpc_parameter_declaration(
    parameter: &crate::message::parameters::rpc_parameters::RpcParameter,
) -> TdsResult<String> {
    parameter.sql_declaration()
}

/// Returns the materialized value of an RPC parameter for downstream tests.
pub fn rpc_parameter_value(
    parameter: &crate::message::parameters::rpc_parameters::RpcParameter,
) -> TdsResult<&crate::datatypes::sqltypes::SqlType> {
    parameter.value()
}

/// The per-value serialization context [`serialized_value_wire_bytes`] needs.
///
/// Re-exported rather than made public on `datatypes`: the module itself stays
/// private, so this is reachable only with `test-util` on.
pub use crate::datatypes::tds_value_serializer::TdsTypeContext;

/// Serializes one value through the real parameter serializer and returns the
/// wire bytes it produced, without a server.
///
/// `TdsValueSerializer::serialize_value` needs a `PacketWriter`, and `io` is
/// `pub(crate)`, so an integration test cannot reach the serializer on its own.
/// This runs it over a capturing transport and hands back the message body with
/// every TDS packet header stripped, which is what the corresponding in-crate
/// unit tests assert against.
///
/// Exposed for the narrow-encoding tests in `tests/`, which need the collation
/// resolution (UTF-8 flag, then SQL sort ID, then LCID) exercised through
/// `serialize_value` rather than through the shared `encode_narrow` helper —
/// asserting the helper alone would pass whether or not the serializer actually
/// calls it (AB#48437).
///
/// Correct for a value of any size: `PacketWriter` flushes each full packet
/// through `NetworkWriter::send` and copies the overflow back to the start of
/// its buffer, so `CapturingWriter` keeps the flushed packets and only
/// `..position()` of the final buffer is read.
pub fn serialized_value_wire_bytes(
    value: &crate::datatypes::column_values::ColumnValues,
    ctx: &TdsTypeContext,
) -> TdsResult<Vec<u8>> {
    use crate::datatypes::tds_value_serializer::TdsValueSerializer;
    use crate::io::packet_writer::PacketWriter;
    use crate::message::messages::PacketType;

    let mut sink = CapturingWriter {
        size: CAPTURE_PACKET_SIZE,
        sent: Vec::new(),
    };

    // Scoped so the mutable borrow ends before the captured packets are read.
    let tail = {
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut sink, None, None);
        futures::executor::block_on(TdsValueSerializer::serialize_value(&mut writer, value, ctx))?;
        let cursor = writer.get_payload();
        let end = cursor.position() as usize;
        let buffer = cursor.into_inner();
        // `end` can sit at the header when a value ends exactly on a packet
        // boundary, which is an empty tail rather than an underflow.
        buffer[PacketWriter::PACKET_HEADER_SIZE..end].to_vec()
    };

    let mut out = Vec::new();
    for packet in &sink.sent {
        out.extend_from_slice(&packet[PacketWriter::PACKET_HEADER_SIZE..]);
    }
    out.extend_from_slice(&tail);
    Ok(out)
}

/// Packet size [`serialized_value_wire_bytes`] configures its sink with.
///
/// Public because it is load-bearing for a test asserting on multi-packet
/// behaviour: such a test must size its value against this rather than a
/// literal, or raising it would quietly reduce the test to the single-packet
/// path it was written to avoid.
pub const CAPTURE_PACKET_SIZE: u32 = 4096;

/// Captures a complete positional RPC parameter, including TVP metadata and
/// rows, through the production serializer with packet headers removed.
pub fn serialized_rpc_parameter_wire_bytes(
    parameter: &crate::message::parameters::rpc_parameters::RpcParameter,
    collation: &crate::token::tokens::SqlCollation,
) -> TdsResult<Vec<u8>> {
    use crate::datatypes::encoder::GenericEncoder;
    use crate::io::packet_writer::{PacketWriter, TdsPacketWriter};
    use crate::message::messages::PacketType;

    let mut sink = CapturingWriter {
        size: CAPTURE_PACKET_SIZE,
        sent: Vec::new(),
    };
    {
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut sink, None, None);
        futures::executor::block_on(parameter.serialize(
            &mut writer,
            collation,
            true,
            &GenericEncoder::new(),
        ))?;
        futures::executor::block_on(writer.finalize())?;
    }
    let mut out = Vec::new();
    for packet in sink.sent {
        out.extend_from_slice(&packet[PacketWriter::PACKET_HEADER_SIZE..]);
    }
    Ok(out)
}

/// A [`NetworkWriter`] that keeps whatever is sent to it.
///
/// Deliberately not a discard sink: `PacketWriter` flushes completed packets
/// through `send` and reuses its buffer for the remainder, so dropping them
/// would silently truncate any value larger than one packet.
struct CapturingWriter {
    size: u32,
    /// Each flushed packet, header included.
    sent: Vec<Vec<u8>>,
}

#[async_trait]
impl TransportSslHandler for CapturingWriter {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}

#[async_trait]
impl NetworkWriter for CapturingWriter {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
        self.sent.push(data.to_vec());
        Ok(())
    }
    fn packet_size(&self) -> u32 {
        self.size
    }
    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        NegotiatedEncryptionSetting::NoEncryption
    }
    fn note_reset_dispatched(&mut self) {}
    fn take_reset_dispatched(&mut self) -> bool {
        false
    }
}

use crate::connection::client_context::ClientContext;
use crate::connection::execution_context::ExecutionContext;
use crate::connection::tds_client::TdsClient;
use crate::connection::transport::any_transport::AnyTransport;
use crate::connection::transport::network_transport::TransportSslHandler;
use crate::connection::transport::tds_transport::TdsTransport;
use crate::core::{CancelHandle, NegotiatedEncryptionSetting, TdsResult};
use crate::datatypes::row_writer::RowWriter;
use crate::datatypes::sqldatatypes::{
    PartialLengthType, TdsDataType, TypeInfo, TypeInfoVariant, UdtInfo, UdtInfoInColMetadata,
};
use crate::handler::handler_factory::create_test_negotiated_settings_internal;
use crate::io::reader_writer::{NetworkReader, NetworkWriter};
use crate::io::token_stream::{
    ColumnPolicy, ParserContext, PlpPauseState, RowHeader, RowPauseState, RowReadResult,
    TdsTokenStreamReader,
};
use crate::message::messages::ResetConnectionMode;
use crate::query::metadata::ColumnMetadata;
use crate::token::tokens::{
    ColMetadataToken, CurrentCommand, DoneStatus, DoneToken, EnvChangeContainer, EnvChangeToken,
    EnvChangeTokenSubType, ErrorToken, InfoToken, Tokens,
};

#[cfg(feature = "test-util")]
pub(crate) use reset_ack_fault::ResetAckFilter;
#[cfg(feature = "test-util")]
pub use reset_ack_fault::{ResetAckInjection, inject_missing_reset_ack};

#[cfg(feature = "test-util")]
mod reset_ack_fault {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    #[derive(Debug, Default)]
    struct Evidence {
        suppressed: AtomicUsize,
        clients_dropped: AtomicUsize,
    }

    /// Evidence from withholding one decoded ACK from a real network client.
    #[derive(Debug)]
    pub struct ResetAckInjection(Arc<Evidence>);

    impl ResetAckInjection {
        /// Number of real parsed ACKs withheld; at most one per installation.
        pub fn suppressed(&self) -> usize {
            self.0.suppressed.load(Ordering::SeqCst)
        }

        /// Number of owning clients destroyed, recorded after their other fields.
        pub fn clients_dropped(&self) -> usize {
            self.0.clients_dropped.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    pub(crate) struct ResetAckFilter {
        evidence: Arc<Evidence>,
        armed: bool,
    }

    impl ResetAckFilter {
        pub(crate) fn suppress(&mut self, token: &Tokens) -> bool {
            if self.armed
                && matches!(token, Tokens::EnvChange(change)
                    if change.sub_type == EnvChangeTokenSubType::ResetConnection)
            {
                self.armed = false;
                self.evidence.suppressed.fetch_add(1, Ordering::SeqCst);
                return true;
            }
            false
        }
    }

    impl Drop for ResetAckFilter {
        fn drop(&mut self) {
            self.evidence.clients_dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Arms one omission at the batch token boundary, after real parsing/TLS.
    ///
    /// The server response is otherwise unchanged. The client keeps its normal
    /// reset verification; the observer outlives it to prove local retirement.
    pub fn inject_missing_reset_ack(client: &mut TdsClient) -> TdsResult<ResetAckInjection> {
        if !matches!(client.transport, AnyTransport::Network(_))
            || client.command_is_busy()
            || client.has_active_transaction()
            || client.reset_pending()
            || client.is_connection_dead()
            || client.reset_ack_filter.is_some()
        {
            return Err(crate::error::Error::UsageError(
                "reset ACK injection requires a quiet network client without an existing injector"
                    .into(),
            ));
        }
        let evidence = Arc::new(Evidence::default());
        client.reset_ack_filter = Some(Box::new(ResetAckFilter {
            evidence: evidence.clone(),
            armed: true,
        }));
        Ok(ResetAckInjection(evidence))
    }
}

/// An opaque, scripted TDS token produced by the constructor helpers in this
/// module and consumed by [`tds_client_from_tokens`]. It wraps the crate's
/// internal token representation so the token type itself stays sealed.
pub struct ScriptedToken(Tokens);

/// A transport that replays a fixed queue of [`Tokens`] and discards anything
/// written to the wire. Running out of queued tokens is reported as a closed
/// connection.
#[derive(Debug)]
pub(crate) struct TokenReplayTransport {
    pending_tokens: VecDeque<Tokens>,
    pending_rows: VecDeque<VecDeque<i32>>,
    pending_rowsets: VecDeque<Vec<Vec<i32>>>,
    active_row: Option<VecDeque<i32>>,
    buffered_prefix_columns: Option<usize>,
    reset_mode: ResetConnectionMode,
    reset_dispatched: bool,
    known_dead: bool,
    /// Packets written to the wire, headers included, when capture is on.
    sent: Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>,
    read_gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    dropped: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    /// Queued-token count at which the response stalls past the request's
    /// timeout: a read there times out, while a short wait for more of it finds
    /// nothing, after which the rest has arrived.
    pause_at: Option<usize>,
    close: Option<ScriptedClose>,
    released: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// How a scripted transport's graceful close ends.
#[derive(Clone, Copy, Debug)]
pub enum ScriptedClose {
    /// Never completes, like a shutdown an unresponsive peer holds pending.
    Pending,
    /// Fails and, like a network transport, keeps the stream open.
    Fails,
}

impl TokenReplayTransport {
    pub(crate) fn new(tokens: Vec<Tokens>) -> Self {
        Self {
            pending_tokens: VecDeque::from(tokens),
            pending_rows: VecDeque::new(),
            pending_rowsets: VecDeque::new(),
            active_row: None,
            buffered_prefix_columns: None,
            reset_mode: ResetConnectionMode::None,
            reset_dispatched: false,
            known_dead: false,
            sent: None,
            read_gate: None,
            dropped: None,
            pause_at: None,
            close: None,
            released: None,
        }
    }

    fn release(&self) {
        if let Some(released) = &self.released {
            released.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn wait_for_read(&self) {
        if let Some(gate) = &self.read_gate {
            gate.acquire()
                .await
                .expect("scripted read gate open")
                .forget();
        }
    }

    /// Creates a token replay transport with optional partial-row buffering.
    fn with_int_rows(
        metadata: Tokens,
        rows: Vec<Vec<i32>>,
        buffered_prefix_columns: Option<usize>,
    ) -> Self {
        let done = Tokens::Done(DoneToken {
            status: DoneStatus::FINAL,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        });
        let mut transport = Self::new(vec![metadata, done]);
        transport.pending_rows = rows.into_iter().map(VecDeque::from).collect();
        transport.buffered_prefix_columns = buffered_prefix_columns;
        transport
    }

    /// Positions the next scripted integer row under the supplied metadata.
    fn position_int_row(&mut self, context: &ParserContext) -> TdsResult<Option<RowPauseState>> {
        let Some(row) = self.pending_rows.pop_front() else {
            return Ok(None);
        };
        let ParserContext::ColumnMetadata(metadata, decryptor) = context else {
            return Err(crate::error::Error::ProtocolError(
                "Expected column metadata while positioning a scripted row".to_string(),
            ));
        };
        self.active_row = Some(row);
        Ok(Some(RowPauseState {
            next_column_index: 0,
            metadata: std::sync::Arc::clone(metadata),
            nbc_null_bitmap: None,
            decryptor: decryptor.clone(),
        }))
    }

    fn stalled(&self) -> bool {
        self.pause_at == Some(self.pending_tokens.len())
    }

    fn stall_timeout() -> crate::error::Error {
        crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(
            "the scripted response stalled past the request timeout".to_string(),
        ))
    }
}

/// The wire type of a scripted token. DONEPROC and DONEINPROC share
/// [`DoneToken`], whose own type is DONE.
pub(crate) fn scripted_token_type(token: &Tokens) -> u8 {
    use crate::token::tokens::{Token, TokenType};
    match token {
        Tokens::DoneProc(_) => TokenType::DoneProc as u8,
        Tokens::DoneInProc(_) => TokenType::DoneInProc as u8,
        other => other.token_type() as u8,
    }
}

impl Drop for TokenReplayTransport {
    fn drop(&mut self) {
        if let Some(dropped) = &self.dropped {
            dropped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl TdsTokenStreamReader for TokenReplayTransport {
    fn try_receive_row_header(
        &mut self,
        context: &ParserContext,
    ) -> TdsResult<Option<RowPauseState>> {
        self.position_int_row(context)
    }

    fn try_read_buffered_column(
        &mut self,
        _pause_state: &RowPauseState,
        _target: usize,
    ) -> TdsResult<Option<crate::datatypes::column_values::ColumnValues>> {
        Ok(self
            .active_row
            .as_mut()
            .and_then(VecDeque::pop_front)
            .map(crate::datatypes::column_values::ColumnValues::Int))
    }

    fn try_read_buffered_test_row(
        &mut self,
        _pause_state: &mut RowPauseState,
    ) -> TdsResult<Option<(Vec<i32>, bool)>> {
        let Some(row) = self.active_row.as_mut() else {
            return Ok(None);
        };
        let take = self
            .buffered_prefix_columns
            .unwrap_or(row.len())
            .min(row.len());
        let prefix = row.drain(..take).collect();
        let complete = row.is_empty();
        if complete {
            self.active_row = None;
        }
        Ok(Some((prefix, complete)))
    }

    async fn receive_token(
        &mut self,
        _context: &ParserContext,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Tokens> {
        self.wait_for_read().await;
        if self.stalled() {
            return Err(Self::stall_timeout());
        }
        if let Some(tok) = self.pending_tokens.pop_front() {
            if matches!(tok, Tokens::ColMetadata(_))
                && let Some(rows) = self.pending_rowsets.pop_front()
            {
                self.pending_rows = rows.into_iter().map(VecDeque::from).collect();
            }
            return Ok(tok);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn receive_row_into(
        &mut self,
        _context: &ParserContext,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _plan: ColumnPolicy,
        _writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        self.wait_for_read().await;
        if self.stalled() {
            return Err(Self::stall_timeout());
        }
        if let Some(tok) = self.pending_tokens.pop_front() {
            return Ok(RowReadResult::Token(tok));
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    // The scripted transport surfaces every queued token as a control token and
    // has no row bytes, so `receive_row_header` likewise only ever yields a
    // `RowHeader::Token`, never `Positioned`.
    async fn receive_row_header(
        &mut self,
        context: &ParserContext,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<RowHeader> {
        self.wait_for_read().await;
        if let Some(row) = self.position_int_row(context)? {
            return Ok(RowHeader::Positioned(row));
        }
        if let Some(tok) = self.pending_tokens.pop_front() {
            return Ok(RowHeader::Token(tok));
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    // The scripted transport surfaces every queued token as a control token and
    // has no row bytes, so it never produces a `RowPaused` / `PlpPaused` result;
    // these resume paths are therefore unreachable for it.
    async fn resume_row_into(
        &mut self,
        mut pause_state: RowPauseState,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _plan: ColumnPolicy,
        writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        if let Some(mut row) = self.active_row.take() {
            while let Some(value) = row.pop_front() {
                writer.write_i32(pause_state.next_column_index, value);
                pause_state.next_column_index += 1;
            }
            return Ok(RowReadResult::RowWritten);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn read_active_plp_bytes(
        &mut self,
        _plp_state: &mut PlpPauseState,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _out: &mut tokio::io::ReadBuf<'_>,
    ) -> TdsResult<usize> {
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }
}

#[async_trait]
impl TransportSslHandler for TokenReplayTransport {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}

#[async_trait]
impl NetworkWriter for TokenReplayTransport {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
        if let Some(sent) = &self.sent {
            sent.lock()
                .map_err(|_| crate::error::Error::UsageError("capture poisoned".to_string()))?
                .extend_from_slice(data);
        }
        Ok(())
    }
    fn packet_size(&self) -> u32 {
        4096
    }
    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
        NegotiatedEncryptionSetting::NoEncryption
    }
    fn set_reset_mode(&mut self, mode: ResetConnectionMode) {
        self.reset_mode = mode;
        self.reset_dispatched = false;
    }
    fn take_reset_mode(&mut self) -> ResetConnectionMode {
        std::mem::replace(&mut self.reset_mode, ResetConnectionMode::None)
    }
    fn note_reset_dispatched(&mut self) {
        self.reset_dispatched = true;
    }
    fn take_reset_dispatched(&mut self) -> bool {
        std::mem::replace(&mut self.reset_dispatched, false)
    }
}

#[async_trait]
impl NetworkReader for TokenReplayTransport {
    fn packet_size(&self) -> u32 {
        4096
    }
}

#[async_trait]
impl TdsTransport for TokenReplayTransport {
    fn as_writer_ref(&self) -> &dyn NetworkWriter {
        self
    }

    fn as_writer(&mut self) -> &mut dyn NetworkWriter {
        self
    }
    fn reset_reader(&mut self) {}
    fn packet_size(&self) -> u32 {
        4096
    }
    async fn close_transport(&mut self) -> TdsResult<()> {
        match self.close {
            Some(ScriptedClose::Pending) => std::future::pending().await,
            Some(ScriptedClose::Fails) => {
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into())
            }
            None => {
                self.release();
                Ok(())
            }
        }
    }
    fn abort_transport(&mut self) {
        self.known_dead = true;
        self.release();
    }
    async fn wanted_token_within(
        &mut self,
        _wait: Duration,
        _cancel_handle: Option<&CancelHandle>,
        wanted: fn(u8) -> bool,
    ) -> TdsResult<bool> {
        if self.stalled() {
            self.pause_at = None;
            return Ok(false);
        }
        Ok(self
            .pending_tokens
            .front()
            .is_none_or(|token| wanted(scripted_token_type(token))))
    }
    async fn send_attention_with_timeout(
        &mut self,
        _context: &ParserContext,
        _timeout: Duration,
    ) -> TdsResult<bool> {
        Ok(false)
    }
    fn is_connection_dead(&self) -> bool {
        true
    }
    fn connection_known_dead(&self) -> bool {
        self.known_dead
    }
    fn mark_known_dead(&mut self) {
        self.known_dead = true;
    }
}

/// Builds a [`TdsClient`] whose transport replays `tokens`. Combine with the
/// public statement-wise navigation API
/// ([`TdsClient::execute`](crate::connection::tds_client::TdsClient::execute)
/// / [`advance`](crate::connection::tds_client::TdsClient::advance))
/// to position the client on a scripted result before handing it to a
/// consumer under test.
pub fn tds_client_from_tokens(tokens: Vec<ScriptedToken>) -> TdsClient {
    client_over(TokenReplayTransport::new(
        tokens.into_iter().map(|t| t.0).collect(),
    ))
}

/// [`tds_client_from_tokens`] that also returns every byte the client sends,
/// packet headers included, so a consumer can assert the request it built.
pub fn tds_client_from_tokens_capturing(
    tokens: Vec<ScriptedToken>,
) -> (TdsClient, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    let sent = std::sync::Arc::default();
    let mut transport = TokenReplayTransport::new(tokens.into_iter().map(|t| t.0).collect());
    transport.sent = Some(std::sync::Arc::clone(&sent));
    (client_over(transport), sent)
}

/// [`tds_client_from_tokens_capturing`] whose every read consumes one `gate`
/// permit, so a consumer can also tell whether, and how far, the client read.
pub fn tds_client_from_tokens_capturing_gated(
    tokens: Vec<ScriptedToken>,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
) -> (TdsClient, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    let sent = std::sync::Arc::default();
    let mut transport = TokenReplayTransport::new(tokens.into_iter().map(|t| t.0).collect());
    transport.sent = Some(std::sync::Arc::clone(&sent));
    transport.read_gate = Some(gate);
    (client_over(transport), sent)
}

/// [`tds_client_pausing_before`] whose graceful close ends as `close`. The
/// returned flag is set once the transport is released, which only an abort
/// does: a pending or failed close keeps a network stream open.
pub fn tds_client_pausing_before_with_close(
    tokens: Vec<ScriptedToken>,
    rowsets: Vec<Vec<Vec<i32>>>,
    pause_before: usize,
    close: ScriptedClose,
) -> (TdsClient, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let released = std::sync::Arc::default();
    let mut transport = TokenReplayTransport::new(tokens.into_iter().map(|t| t.0).collect());
    transport.pause_at = transport.pending_tokens.len().checked_sub(pause_before);
    transport.pending_rowsets = rowsets.into();
    transport.close = Some(close);
    transport.released = Some(std::sync::Arc::clone(&released));
    (client_over(transport), released)
}

/// Consumes one permit per token read and counts synchronous transport destruction.
pub fn tds_client_from_tokens_gated(
    tokens: Vec<ScriptedToken>,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    dropped: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> TdsClient {
    let mut transport =
        TokenReplayTransport::new(tokens.into_iter().map(|token| token.0).collect());
    transport.read_gate = Some(gate);
    transport.dropped = Some(dropped);
    client_over(transport)
}

fn client_over(transport: TokenReplayTransport) -> TdsClient {
    let transport = AnyTransport::dynamic(transport);
    let negotiated_settings = create_test_negotiated_settings_internal();
    let execution_context = ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// Builds a client that first returns integer-column metadata and then replays
/// the supplied rows through the buffered cursor APIs.
pub fn tds_client_from_int_rows(rows: Vec<Vec<i32>>) -> TdsClient {
    tds_client_from_int_rows_with_trailing_tokens(rows, vec![done_select_no_more()])
}

/// Builds a client that replays integer rows followed by caller-supplied
/// tokens such as terminal INFO and DONE records.
pub fn tds_client_from_int_rows_with_trailing_tokens(
    rows: Vec<Vec<i32>>,
    trailing_tokens: Vec<ScriptedToken>,
) -> TdsClient {
    let width = rows.first().map_or(0, Vec::len);
    let metadata = Tokens::from(ColMetadataToken {
        column_count: u16::try_from(width).unwrap_or(u16::MAX),
        columns: int_columns(width),
        cek_table: Vec::new(),
    });
    let mut tokens = vec![metadata];
    tokens.extend(trailing_tokens.into_iter().map(|token| token.0));
    let mut transport = TokenReplayTransport::new(tokens);
    transport.pending_rows = rows.into_iter().map(VecDeque::from).collect();
    let transport = AnyTransport::dynamic(transport);
    let negotiated_settings = create_test_negotiated_settings_internal();
    let execution_context = ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// Replays integer result sets, then tokens for subsequent requests.
pub fn tds_client_from_int_rowsets_with_trailing_tokens(
    rowsets: Vec<Vec<Vec<i32>>>,
    trailing_tokens: Vec<ScriptedToken>,
) -> TdsClient {
    let mut tokens = Vec::new();
    for (index, rows) in rowsets.iter().enumerate() {
        tokens.push(col_metadata(int_columns(rows.first().map_or(0, Vec::len))).0);
        tokens.push(if index + 1 == rowsets.len() {
            done_select_no_more().0
        } else {
            done_more_select_with_count(0).0
        });
    }
    tokens.extend(trailing_tokens.into_iter().map(|token| token.0));
    let mut transport = TokenReplayTransport::new(tokens);
    transport.pending_rowsets = rowsets.into();
    TdsClient::new(
        AnyTransport::dynamic(transport),
        create_test_negotiated_settings_internal(),
        ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    )
}

/// Replays `tokens`, serving the next entry of `rowsets` as the integer rows of
/// each COLMETADATA. No DONE is added, so a row set can end with any tokens,
/// such as a failed statement's ERROR.
pub fn tds_client_from_tokens_with_int_rowsets(
    tokens: Vec<ScriptedToken>,
    rowsets: Vec<Vec<Vec<i32>>>,
) -> TdsClient {
    let mut transport = TokenReplayTransport::new(tokens.into_iter().map(|t| t.0).collect());
    transport.pending_rowsets = rowsets.into();
    client_over(transport)
}

/// [`tds_client_from_tokens_with_int_rowsets`] whose response stalls before
/// `tokens[pause_before]`, as while a later statement outlasts the request's
/// timeout: reading on times out, while a short wait for more finds nothing,
/// after which the rest has arrived.
pub fn tds_client_pausing_before(
    tokens: Vec<ScriptedToken>,
    rowsets: Vec<Vec<Vec<i32>>>,
    pause_before: usize,
) -> TdsClient {
    let mut transport = TokenReplayTransport::new(tokens.into_iter().map(|t| t.0).collect());
    transport.pause_at = transport.pending_tokens.len().checked_sub(pause_before);
    transport.pending_rowsets = rowsets.into();
    client_over(transport)
}

/// Builds an integer-row client whose buffered whole-row attempt writes only
/// `buffered_prefix_columns` before forcing async continuation.
pub fn tds_client_from_partial_int_rows(
    rows: Vec<Vec<i32>>,
    buffered_prefix_columns: usize,
) -> TdsClient {
    let width = rows.first().map_or(0, Vec::len);
    let metadata = Tokens::from(ColMetadataToken {
        column_count: u16::try_from(width).unwrap_or(u16::MAX),
        columns: int_columns(width),
        cek_table: Vec::new(),
    });
    let transport = AnyTransport::dynamic(TokenReplayTransport::with_int_rows(
        metadata,
        rows,
        Some(buffered_prefix_columns),
    ));
    let negotiated_settings = create_test_negotiated_settings_internal();
    let execution_context = ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// Like [`tds_client_from_tokens`], but the returned client already reports an
/// active local transaction with `descriptor`, as though the server had sent a
/// `BeginTransaction` ENVCHANGE.
///
/// Consumer tests use this to reach paths guarded by `has_active_transaction()`
/// — notably the connection-pool reset's rollback-before-reset branch — which
/// otherwise cannot be entered, because the scripted transport only surfaces
/// tokens during a round trip that happens after the guard is evaluated.
pub fn tds_client_from_tokens_in_transaction(
    tokens: Vec<ScriptedToken>,
    descriptor: u64,
) -> TdsClient {
    let tokens: Vec<Tokens> = tokens.into_iter().map(|t| t.0).collect();
    let transport = AnyTransport::dynamic(TokenReplayTransport::new(tokens));
    let negotiated_settings = create_test_negotiated_settings_internal();
    let mut execution_context = ExecutionContext::new();
    execution_context.set_transaction_descriptor(descriptor);
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// An empty COLMETADATA token — a row-returning result set with zero columns.
pub fn col_metadata_empty() -> ScriptedToken {
    ScriptedToken(Tokens::from(ColMetadataToken::default()))
}

/// A COLMETADATA token for the supplied columns.
pub fn col_metadata(columns: Vec<ColumnMetadata>) -> ScriptedToken {
    ScriptedToken(Tokens::from(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap_or(u16::MAX),
        columns,
        cek_table: Vec::new(),
    }))
}

/// A `Vec<ColumnMetadata>` of `n` nullable `int` columns named `c1..=cn`.
///
/// For consumer-side tests (e.g. the ODBC `SQLGetData` column-range and
/// forward-only guards) that only need a result set with a given column count;
/// the type detail is irrelevant to those checks.
pub fn int_columns(n: usize) -> Vec<ColumnMetadata> {
    (1..=n)
        .map(|i| ColumnMetadata {
            user_type: 0,
            flags: 0x01, // nullable
            type_info: TypeInfo::fixed_len(TdsDataType::Int4).expect("Int4 is a fixed-length type"),
            data_type: TdsDataType::Int4,
            column_name: format!("c{i}"),
            multi_part_name: None,
            crypto_metadata: None,
        })
        .collect()
}

/// A nullable CLR UDT column with the wire-declared maximum byte size.
pub fn udt_column(max_byte_size: u16) -> ColumnMetadata {
    ColumnMetadata {
        user_type: 0,
        flags: 0x01,
        type_info: TypeInfo::partial_len(TdsDataType::Udt, usize::from(max_byte_size), None)
            .expect("UDT is a PLP type"),
        data_type: TdsDataType::Udt,
        column_name: "udt".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    }
}

/// A nullable CLR UDT column with identity metadata from `COLMETADATA`.
pub fn udt_column_with_metadata(
    max_byte_size: u16,
    db_name: &str,
    schema_name: &str,
    type_name: &str,
    assembly_qualified_name: &str,
) -> ColumnMetadata {
    let mut column = udt_column(max_byte_size);
    column.type_info.type_info_variant = TypeInfoVariant::PartialLen(
        PartialLengthType::Udt,
        Some(usize::from(max_byte_size)),
        None,
        None,
        Some(UdtInfo::InColMetadata(UdtInfoInColMetadata::new(
            max_byte_size,
            db_name.to_string(),
            schema_name.to_string(),
            type_name.to_string(),
            assembly_qualified_name.to_string(),
        ))),
    );
    column
}

/// Inline integer columns followed by one deferred `nvarchar(max)` column.
pub fn mixed_lob_columns(prefix_columns: usize) -> Vec<ColumnMetadata> {
    let mut columns = int_columns(prefix_columns);
    columns.push(ColumnMetadata {
        user_type: 0,
        flags: 0x01,
        type_info: TypeInfo::partial_len(TdsDataType::NVarChar, usize::from(u16::MAX), None)
            .expect("nvarchar(max) is a PLP type"),
        data_type: TdsDataType::NVarChar,
        column_name: "lob".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    });
    columns
}

/// Builds mixed-LOB rows whose scripted payload contains only the inline prefix.
///
/// Consumer tests use this to verify fetch-time prefix capture and bypass
/// selection; PLP streaming itself is exercised by the real byte transport.
pub fn tds_client_from_mixed_lob_prefix_rows(rows: Vec<Vec<i32>>) -> TdsClient {
    let prefix_columns = rows.first().map_or(0, Vec::len);
    let columns = mixed_lob_columns(prefix_columns);
    let metadata = Tokens::from(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap_or(u16::MAX),
        columns,
        cek_table: Vec::new(),
    });
    let transport =
        AnyTransport::dynamic(TokenReplayTransport::with_int_rows(metadata, rows, None));
    let negotiated_settings = create_test_negotiated_settings_internal();
    let execution_context = ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// A DONE token with the MORE flag set (more results follow in the batch).
pub fn done_more() -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::Insert,
        row_count: 0,
    }))
}

/// A `DONEINPROC` token with MORE set, ending a row set inside an RPC.
pub fn done_in_proc_more() -> ScriptedToken {
    ScriptedToken(Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }))
}

/// The `DONEINPROC` of a `SET @v = ...` under `SET NOCOUNT OFF`: SQL Server
/// tags the assignment as a one-row SELECT and sets COUNT.
pub fn done_in_proc_assignment() -> ScriptedToken {
    ScriptedToken(Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Select,
        row_count: 1,
    }))
}

/// The `DONEINPROC` ending a statement that failed inside `EXEC` or
/// `sp_executesql`; the procedure's RETURNSTATUS and DONEPROC still follow.
pub fn done_in_proc_more_error() -> ScriptedToken {
    ScriptedToken(Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::ERROR,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }))
}

/// A `DONEPROC` closing a procedure called from a batch that goes on.
pub fn done_proc_more() -> ScriptedToken {
    ScriptedToken(Tokens::DoneProc(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    }))
}

/// A terminal `DONEPROC` token ending an RPC response.
pub fn done_proc_no_more() -> ScriptedToken {
    ScriptedToken(Tokens::DoneProc(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }))
}

/// A `DONEPROC` ending one RPC of a batched request, with another RPC to follow.
pub fn done_proc_in_batch_more() -> ScriptedToken {
    ScriptedToken(Tokens::DoneProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::RPC_IN_BATCH,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }))
}

/// An RPC output parameter returned before the terminal `DONEPROC`.
pub fn return_value(value: crate::query::result::ReturnValue) -> ScriptedToken {
    ScriptedToken(Tokens::ReturnValue(
        crate::token::tokens::ReturnValueToken {
            param_ordinal: value.param_ordinal,
            param_name: value.param_name,
            value: value.value,
            column_metadata: value.column_metadata,
            status: value.status,
        },
    ))
}

/// A stored procedure's integer return status.
pub fn return_status(value: i32) -> ScriptedToken {
    ScriptedToken(Tokens::ReturnStatus(
        crate::token::tokens::ReturnStatusToken { value },
    ))
}

/// ORDER without preceding metadata exercises an unexpected first response token.
pub fn order() -> ScriptedToken {
    ScriptedToken(Tokens::Order(crate::token::tokens::OrderToken {
        _order_columns: Vec::new(),
    }))
}

/// A terminal DONE token (no more results — end of batch).
pub fn done_no_more() -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Insert,
        row_count: 0,
    }))
}

/// A terminal DONE token tagged as a SELECT.
///
/// `done.cur_cmd != CurrentCommand::Select` is the gate `SQLRowCount` and
/// statement-wise navigation parity turn on (`tds_client.rs`), so a row-returning
/// replay must end on a SELECT-tagged DONE rather than the INSERT-tagged
/// [`done_no_more`]. Both set only `DoneStatus::FINAL`, so the distinction is
/// inert until a test sets `COUNT` — at which point starting from a mislabelled
/// stream would let it pass for the wrong reason.
pub fn done_select_no_more() -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }))
}

/// A transaction descriptor observed before the server's terminal DONE.
pub fn env_change_begin_transaction(descriptor: u64) -> ScriptedToken {
    ScriptedToken(Tokens::EnvChange(EnvChangeToken {
        sub_type: EnvChangeTokenSubType::BeginTransaction,
        change_type: EnvChangeContainer::from((0u64, descriptor)),
    }))
}

/// A `CommitTransaction` ENVCHANGE token — the acknowledgement the server
/// emits for a Transaction Manager commit request, clearing the client's
/// transaction descriptor.
pub fn env_change_commit_transaction() -> ScriptedToken {
    ScriptedToken(Tokens::EnvChange(EnvChangeToken {
        sub_type: EnvChangeTokenSubType::CommitTransaction,
        change_type: EnvChangeContainer::from((0u64, 0u64)),
    }))
}

/// A `RollbackTransaction` ENVCHANGE token — the acknowledgement the server
/// emits for a Transaction Manager rollback request, clearing the client's
/// transaction descriptor.
pub fn env_change_rollback_transaction() -> ScriptedToken {
    ScriptedToken(Tokens::EnvChange(EnvChangeToken {
        sub_type: EnvChangeTokenSubType::RollbackTransaction,
        change_type: EnvChangeContainer::from((0u64, 0u64)),
    }))
}

/// A `ResetConnection` ENVCHANGE token — the acknowledgement the server emits
/// when it processes a RESETCONNECTION request. Script it ahead of a terminal
/// DONE to complete a reset requested with
/// [`TdsClient::prepare_reset_connection`](crate::connection::tds_client::TdsClient::prepare_reset_connection)
/// in a consumer test.
pub fn env_change_reset_connection() -> ScriptedToken {
    ScriptedToken(Tokens::EnvChange(EnvChangeToken {
        sub_type: EnvChangeTokenSubType::ResetConnection,
        change_type: EnvChangeContainer::from((0u32, 0u32)),
    }))
}

/// A terminal DONE token carrying a row count, as a single DML statement ends.
pub fn done_with_count(row_count: u64) -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::FINAL | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Update,
        row_count,
    }))
}

/// A DONE token carrying a row count and the MORE flag (e.g. a DML statement
/// followed by more statements in the batch).
pub fn done_more_with_count(row_count: u64) -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Insert,
        row_count,
    }))
}

/// A SQLSELECT DONE token carrying COUNT and MORE, as emitted for a DECLARE
/// before a later statement result.
pub fn done_more_select_with_count(row_count: u64) -> ScriptedToken {
    ScriptedToken(Tokens::Done(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Select,
        row_count,
    }))
}

/// An INFO token (surfaces as a diagnostic message, e.g. from PRINT / low
/// severity RAISERROR).
pub fn info(number: u32, severity: u8, message: &str) -> ScriptedToken {
    ScriptedToken(Tokens::Info(InfoToken {
        number,
        state: 1,
        severity,
        message: message.to_string(),
        server_name: "test-server".to_string(),
        proc_name: String::new(),
        line_number: 1,
    }))
}

/// A terminal SQL Server ERROR token (e.g. a constraint violation) — reading
/// it ends the batch: the client drains any remaining tokens, marks the batch
/// closed, and surfaces the error to the caller instead of a row.
pub fn sql_error(number: u32, severity: u8, message: &str) -> ScriptedToken {
    ScriptedToken(Tokens::Error(ErrorToken {
        number,
        state: 1,
        severity,
        message: message.to_string(),
        server_name: "test-server".to_string(),
        proc_name: String::new(),
        line_number: 1,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_rows_require_column_metadata_context() {
        let metadata = Tokens::from(ColMetadataToken::default());
        let mut transport = TokenReplayTransport::with_int_rows(metadata, vec![vec![1]], None);

        assert!(
            transport
                .position_int_row(&ParserContext::None(()))
                .is_err()
        );
    }
}

// ── Byte-level replay harness (test-only) ──────────────────────────────────
//
// Unlike [`TokenReplayTransport`], which replays pre-parsed [`Tokens`], this
// transport runs raw TDS bytes through the real token parsers so `drain_stream`
// exercises actual ROW decoding. It depends on the `cfg(test)`-only
// `MockReader`, so it is gated behind `cfg(test)` and is unavailable to the
// downstream `test-util` feature build.
#[cfg(test)]
pub(crate) mod byte_stream {
    use super::*;
    use crate::token::parsers::common::test_utils::MockReader;

    struct ByteStreamTransport {
        reader: MockReader,
        registry: crate::io::token_stream::GenericTokenParserRegistry,
        nbc_bitmap_scratch: Option<std::sync::Arc<[u8]>>,
        known_dead: bool,
    }

    impl ByteStreamTransport {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                reader: MockReader::new(bytes),
                registry: crate::io::token_stream::GenericTokenParserRegistry::default(),
                nbc_bitmap_scratch: None,
                known_dead: false,
            }
        }
    }

    impl std::fmt::Debug for ByteStreamTransport {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ByteStreamTransport").finish()
        }
    }

    #[async_trait]
    impl TdsTokenStreamReader for ByteStreamTransport {
        async fn receive_token(
            &mut self,
            context: &ParserContext,
            _remaining_request_timeout: Option<Duration>,
            _cancel_handle: Option<&CancelHandle>,
        ) -> TdsResult<Tokens> {
            crate::io::token_stream::receive_token_internal(
                &mut self.reader,
                &self.registry,
                context,
            )
            .await
        }

        async fn receive_row_into(
            &mut self,
            context: &ParserContext,
            _remaining_request_timeout: Option<Duration>,
            _cancel_handle: Option<&CancelHandle>,
            plan: ColumnPolicy,
            writer: &mut (dyn RowWriter + Send),
        ) -> TdsResult<RowReadResult> {
            crate::io::token_stream::receive_row_into_internal(
                &mut self.reader,
                &self.registry,
                context,
                plan,
                writer,
                &mut self.nbc_bitmap_scratch,
            )
            .await
        }

        // Scripted byte streams drive the drain path, which reads whole rows or
        // control tokens; positioning-only reads are unused, so this simply
        // decodes the next token and surfaces it as a control-token header.
        async fn receive_row_header(
            &mut self,
            context: &ParserContext,
            _remaining_request_timeout: Option<Duration>,
            _cancel_handle: Option<&CancelHandle>,
        ) -> TdsResult<RowHeader> {
            let token = crate::io::token_stream::receive_token_internal(
                &mut self.reader,
                &self.registry,
                context,
            )
            .await?;
            Ok(RowHeader::Token(token))
        }

        async fn resume_row_into(
            &mut self,
            _pause_state: RowPauseState,
            _remaining_request_timeout: Option<Duration>,
            _cancel_handle: Option<&CancelHandle>,
            _plan: ColumnPolicy,
            _writer: &mut (dyn RowWriter + Send),
        ) -> TdsResult<RowReadResult> {
            Err(crate::error::Error::ConnectionClosed("test".to_string()))
        }

        async fn read_active_plp_bytes(
            &mut self,
            _plp_state: &mut PlpPauseState,
            _remaining_request_timeout: Option<Duration>,
            _cancel_handle: Option<&CancelHandle>,
            _out: &mut tokio::io::ReadBuf<'_>,
        ) -> TdsResult<usize> {
            Err(crate::error::Error::ConnectionClosed("test".to_string()))
        }
    }

    #[async_trait]
    impl TransportSslHandler for ByteStreamTransport {
        async fn enable_ssl(&mut self) -> TdsResult<()> {
            Ok(())
        }
        async fn disable_ssl(&mut self) -> TdsResult<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl NetworkWriter for ByteStreamTransport {
        async fn send(&mut self, _data: &[u8]) -> TdsResult<()> {
            Ok(())
        }
        fn packet_size(&self) -> u32 {
            4096
        }
        fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting {
            NegotiatedEncryptionSetting::NoEncryption
        }
        fn set_reset_mode(&mut self, _mode: ResetConnectionMode) {}
        fn take_reset_mode(&mut self) -> ResetConnectionMode {
            ResetConnectionMode::None
        }
        // This transport never carries a reset, so there is nothing to record.
        fn note_reset_dispatched(&mut self) {}
        fn take_reset_dispatched(&mut self) -> bool {
            false
        }
    }

    #[async_trait]
    impl NetworkReader for ByteStreamTransport {
        fn packet_size(&self) -> u32 {
            4096
        }
    }

    #[async_trait]
    impl TdsTransport for ByteStreamTransport {
        fn as_writer_ref(&self) -> &dyn NetworkWriter {
            self
        }

        fn as_writer(&mut self) -> &mut dyn NetworkWriter {
            self
        }
        fn reset_reader(&mut self) {}
        fn packet_size(&self) -> u32 {
            4096
        }
        async fn close_transport(&mut self) -> TdsResult<()> {
            Ok(())
        }
        fn abort_transport(&mut self) {
            self.known_dead = true;
        }
        async fn send_attention_with_timeout(
            &mut self,
            _context: &ParserContext,
            _timeout: Duration,
        ) -> TdsResult<bool> {
            Ok(false)
        }
        fn is_connection_dead(&self) -> bool {
            false
        }
        fn connection_known_dead(&self) -> bool {
            self.known_dead
        }
        fn mark_known_dead(&mut self) {
            self.known_dead = true;
        }
    }

    /// Builds a [`TdsClient`] whose transport replays raw TDS `bytes` through the
    /// real token parsers.
    pub(crate) fn tds_client_over_raw_bytes(bytes: Vec<u8>) -> TdsClient {
        let transport = AnyTransport::dynamic(ByteStreamTransport::new(bytes));
        let negotiated_settings = create_test_negotiated_settings_internal();
        let execution_context = ExecutionContext::new();
        let client_context = ClientContext::with_data_source("tcp:localhost,1433");
        TdsClient::new(
            transport,
            negotiated_settings,
            execution_context,
            client_context,
            Vec::new(),
        )
    }

    /// Same as [`tds_client_over_raw_bytes`] but with Always Encrypted negotiated,
    /// so COLMETADATA reads expect the CEK-table prefix. Used to prove the drain
    /// parses trailing result sets with the same encryption awareness as the
    /// normal read path.
    pub(crate) fn tds_client_over_raw_bytes_with_column_encryption(bytes: Vec<u8>) -> TdsClient {
        use crate::message::features::always_encrypted::AlwaysEncryptedFeature;
        use crate::message::login::Feature;

        let transport = AnyTransport::dynamic(ByteStreamTransport::new(bytes));
        let mut negotiated_settings = create_test_negotiated_settings_internal();
        let mut feature = AlwaysEncryptedFeature::default();
        feature.set_acknowledged(true);
        negotiated_settings
            .session_settings
            .supported_features
            .push(Box::new(feature));
        let execution_context = ExecutionContext::new();
        let client_context = ClientContext::with_data_source("tcp:localhost,1433");
        TdsClient::new(
            transport,
            negotiated_settings,
            execution_context,
            client_context,
            Vec::new(),
        )
    }
}

/// Parses a DATACLASSIFICATION payload, the bytes after the `0xA3` token id,
/// from memory at `version`.
///
/// With `resident`, the reader hands out runs of bytes it already holds, as
/// the network reader does inside a received packet. Without it every value is
/// read on its own, as when a string straddles two packets, which is also how
/// every string was read before the parser took resident runs whole. Lets a
/// benchmark time the two paths against each other.
pub async fn parse_data_classification(
    bytes: &[u8],
    version: crate::token::data_classification::DataClassificationVersion,
    resident: bool,
) -> TdsResult<crate::token::data_classification::DataClassificationMetadata> {
    crate::token::parsers::data_classification_parser::DataClassificationTokenParser
        .parse_with_version(
            &mut InMemoryReader {
                bytes,
                position: 0,
                resident,
            },
            version,
        )
        .await
}

struct InMemoryReader<'a> {
    bytes: &'a [u8],
    position: usize,
    resident: bool,
}

impl InMemoryReader<'_> {
    fn take<const N: usize>(&mut self) -> TdsResult<[u8; N]> {
        let end = self.position + N;
        let taken = self.bytes.get(self.position..end).ok_or_else(|| {
            crate::error::Error::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
        })?;
        let mut value = [0; N];
        value.copy_from_slice(taken);
        self.position = end;
        Ok(value)
    }

    fn unused<T>() -> TdsResult<T> {
        Err(crate::error::Error::ImplementationError(
            "not read by the DATACLASSIFICATION parser".to_string(),
        ))
    }
}

impl crate::io::packet_reader::TdsPacketReader for InMemoryReader<'_> {
    fn try_read_slice(&mut self, length: usize) -> Option<&[u8]> {
        if !self.resident {
            return None;
        }
        let end = self.position.checked_add(length)?;
        let slice = self.bytes.get(self.position..end)?;
        self.position = end;
        Some(slice)
    }

    async fn read_byte(&mut self) -> TdsResult<u8> {
        self.take::<1>().map(|[byte]| byte)
    }
    async fn read_uint16(&mut self) -> TdsResult<u16> {
        self.take().map(u16::from_le_bytes)
    }
    async fn read_int32(&mut self) -> TdsResult<i32> {
        self.take().map(i32::from_le_bytes)
    }
    async fn read_int16_big_endian(&mut self) -> TdsResult<i16> {
        Self::unused()
    }
    async fn read_int32_big_endian(&mut self) -> TdsResult<i32> {
        Self::unused()
    }
    async fn read_uint40(&mut self) -> TdsResult<u64> {
        Self::unused()
    }
    async fn read_float32(&mut self) -> TdsResult<f32> {
        Self::unused()
    }
    async fn read_float64(&mut self) -> TdsResult<f64> {
        Self::unused()
    }
    async fn read_int16(&mut self) -> TdsResult<i16> {
        Self::unused()
    }
    async fn read_uint24(&mut self) -> TdsResult<u32> {
        Self::unused()
    }
    async fn read_uint32(&mut self) -> TdsResult<u32> {
        Self::unused()
    }
    async fn read_int64(&mut self) -> TdsResult<i64> {
        Self::unused()
    }
    async fn read_uint64(&mut self) -> TdsResult<u64> {
        Self::unused()
    }
    async fn read_bytes(&mut self, _buffer: &mut [u8]) -> TdsResult<usize> {
        Self::unused()
    }
    async fn read_u8_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        Self::unused()
    }
    async fn read_u16_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        Self::unused()
    }
    async fn read_varchar_u16_length(&mut self) -> TdsResult<Option<String>> {
        Self::unused()
    }
    async fn read_varchar_u8_length(&mut self) -> TdsResult<String> {
        Self::unused()
    }
    async fn read_unicode(&mut self, _string_length: usize) -> TdsResult<String> {
        Self::unused()
    }
    async fn read_unicode_with_byte_length(&mut self, _byte_length: usize) -> TdsResult<String> {
        Self::unused()
    }
    async fn skip_bytes(&mut self, _skip_count: usize) -> TdsResult<()> {
        Self::unused()
    }
    async fn cancel_read_stream(&mut self) -> TdsResult<()> {
        Self::unused()
    }
    fn reset_reader(&mut self) {}
}
