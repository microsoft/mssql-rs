// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::connection::client_context::ClientContext;
use crate::connection::cursor_ops::CursorClient;
use crate::connection::transport::network_transport::{SmpTransportTemplate, TransportSslHandler};
use crate::connection::transport::smp::INITIAL_SMP_WINDOW;
use crate::connection::transport::tds_transport::TdsTransport;
use crate::core::{CancelHandle, EncryptionSetting, TdsResult};
use crate::datatypes::row_writer::RowWriter;
use crate::error::Error;
use crate::io::packet_reader::TdsPacketReader;
use crate::io::reader_writer::{NetworkReader, NetworkWriter};
use crate::io::token_stream::{
    ColumnPolicy, ParserContext, RowHeader, RowPauseState, RowReadResult, TdsTokenStreamReader,
};
use crate::message::parameters::rpc_parameters::StreamedSqlType;
use crate::test_client_support::byte_stream::tds_client_over_raw_bytes as client_over_bytes;
use crate::test_client_support::byte_stream::tds_client_over_raw_bytes_with_column_encryption as client_over_bytes_with_ae;
use crate::test_packet_support::{
    TestPacketBuilder, create_network_transport_with_data,
    create_network_transport_with_live_peer,
    create_network_transport_with_live_peer_capturing_writes,
};
use crate::token::tokens::{
    ColMetadataToken, CurrentCommand, DoneStatus, DoneToken, InfoToken, ReturnStatusToken,
    TokenType, Tokens,
};
use async_trait::async_trait;
use std::collections::VecDeque;

#[tokio::test]
async fn cancel_query_without_an_open_batch_does_not_touch_transport() {
    let mut client = crate::test_client_support::tds_client_from_tokens(vec![]);
    client.cancel_query(1).await.unwrap();
    assert!(!client.has_open_batch());
    assert!(client.cancel_handle.is_none());
}

// ── Minimal mock transport for reconnect() unit tests ──

#[derive(Debug)]
struct TestTransport {
    closed: bool,
    close_calls: Arc<std::sync::atomic::AtomicUsize>,
    close_should_hang: bool,
    pending_tokens: VecDeque<Tokens>,
    reset_mode: ResetConnectionMode,
    /// Mirrors the production writer's dispatch record so client tests can
    /// drive acknowledgement verification without a real socket.
    reset_dispatched: bool,
    /// Every byte handed to `send` (request framing + payload), so tests can
    /// assert what was actually written to the wire.
    sent: Arc<std::sync::Mutex<Vec<u8>>>,
    packet_data: Vec<u8>,
    packet_pos: usize,
    /// Results the mock replays from `resume_row_into`, so tests can drive
    /// `read_row_column` down a specific arm (e.g. a `PlpPaused` result that
    /// makes the cursor emit `CursorColumn::PlpStreaming`).
    resume_results: VecDeque<RowReadResult>,
    /// Byte counts the mock replays from `read_active_plp_bytes` before it
    /// fails as a closed connection.
    plp_read_results: VecDeque<usize>,
    /// When set, the next (and every subsequent) `send` fails, simulating a
    /// mid-message wire failure. Shared so a test can flip it after setup.
    send_should_fail: Arc<std::sync::atomic::AtomicBool>,
    /// When set, `send` never returns, so a test can drive a write deadline
    /// without a real stalled peer.
    send_should_hang: Arc<std::sync::atomic::AtomicBool>,
    send_prefix_before_hang: bool,
    stall_packet_type: Option<PacketType>,
    /// Fires after the first successful send, allowing a multi-packet
    /// request to be cancelled while the server holds its first packet.
    cancel_after_send: Option<tokio_util::sync::CancellationToken>,
    cancel_on_writer_creation: Option<tokio_util::sync::CancellationToken>,
    cancel_during_send: Option<tokio_util::sync::CancellationToken>,
    sends_before_cancel: usize,
    send_delay: Option<Duration>,
    send_completion_delay: Option<Duration>,
    /// Attentions requested, so a test can tell the cancel-a-sent-request
    /// path from the withdraw-a-partial-one path.
    attentions: Arc<std::sync::atomic::AtomicUsize>,
    /// Cached liveness flag toggled by `mark_known_dead`, surfaced through
    /// `connection_known_dead` so tests can assert the fatal-error path.
    known_dead: bool,
    /// Reported by `response_fully_received`, as if the response's final
    /// packet had been framed.
    response_complete: bool,
    receive_error: Option<crate::error::Error>,
    receive_delay: Option<Duration>,
    receive_should_hang: bool,
    sync_header_available: bool,
    /// Returned by the next `try_receive_row_header`, as if the buffered
    /// bytes it read were rejected.
    sync_header_error: Option<crate::error::Error>,
    sync_columns: VecDeque<ColumnValues>,
    encryption_setting: NegotiatedEncryptionSetting,
    /// The `remaining_request_timeout` handed to each `receive_token`, so a
    /// test can assert which budget a read ran under without waiting for one
    /// to elapse.
    receive_timeouts: Arc<std::sync::Mutex<Vec<Option<Duration>>>>,
    /// Real time each `receive_data_classification` takes, so a test can
    /// see whether the client charges it to the request budget.
    classification_delay: Option<Duration>,
    classification_calls: usize,
    /// Returned by the `receive_data_classification` call with this
    /// zero-based index instead of reading.
    classification_error: Option<(usize, crate::error::Error)>,
    /// Returned by `receive_row_into` once the queued tokens run out,
    /// instead of the default `ConnectionClosed`.
    row_read_error: Option<crate::error::Error>,
    /// Queued-token count at which the response stalls past the request's
    /// timeout: a read there times out, while a short wait for more of it
    /// finds nothing, after which the rest has arrived.
    response_pause_at: Option<usize>,
    /// Every wait `wanted_token_within` was given.
    response_waits: Arc<std::sync::Mutex<Vec<Duration>>>,
    /// Cancelled by `wanted_token_within` before it reports the next token,
    /// as when a cancellation lands while the procedure tail arrives.
    cancel_during_wait: Option<tokio_util::sync::CancellationToken>,
    /// Cancelled by `receive_token`, before it checks its handle, when this
    /// many tokens remain, as when a cancellation lands as that token is read.
    cancel_on_receive_at: Option<(usize, tokio_util::sync::CancellationToken)>,
}

impl TestTransport {
    fn new() -> Self {
        Self {
            closed: false,
            close_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            close_should_hang: false,
            pending_tokens: VecDeque::new(),
            reset_mode: ResetConnectionMode::None,
            reset_dispatched: false,
            sent: Arc::new(std::sync::Mutex::new(Vec::new())),
            packet_data: Vec::new(),
            packet_pos: 0,
            resume_results: VecDeque::new(),
            plp_read_results: VecDeque::new(),
            send_should_fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            send_should_hang: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            send_prefix_before_hang: false,
            stall_packet_type: None,
            cancel_after_send: None,
            cancel_on_writer_creation: None,
            cancel_during_send: None,
            sends_before_cancel: 0,
            send_delay: None,
            send_completion_delay: None,
            attentions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            known_dead: false,
            response_complete: false,
            receive_error: None,
            receive_delay: None,
            receive_should_hang: false,
            sync_header_available: false,
            sync_header_error: None,
            sync_columns: VecDeque::new(),
            encryption_setting: NegotiatedEncryptionSetting::NoEncryption,
            receive_timeouts: Arc::new(std::sync::Mutex::new(Vec::new())),
            classification_delay: None,
            classification_calls: 0,
            classification_error: None,
            row_read_error: None,
            response_pause_at: None,
            response_waits: Arc::new(std::sync::Mutex::new(Vec::new())),
            cancel_during_wait: None,
            cancel_on_receive_at: None,
        }
    }

    fn with_tokens(tokens: Vec<Tokens>) -> Self {
        Self {
            pending_tokens: VecDeque::from(tokens),
            ..Self::new()
        }
    }

    /// `tokens`, with the response stalling before `tokens[pause_before]`.
    fn with_tokens_pausing_before(tokens: Vec<Tokens>, pause_before: usize) -> Self {
        Self {
            response_pause_at: Some(tokens.len() - pause_before),
            ..Self::with_tokens(tokens)
        }
    }

    fn with_tokens_then_error(tokens: Vec<Tokens>, error: crate::error::Error) -> Self {
        Self {
            receive_error: Some(error),
            ..Self::with_tokens(tokens)
        }
    }

    fn with_packet_data(packet_data: Vec<u8>) -> Self {
        Self {
            packet_data,
            ..Self::new()
        }
    }

    fn take_packet_bytes(&mut self, count: usize) -> TdsResult<&[u8]> {
        if self.packet_pos + count > self.packet_data.len() {
            return Err(crate::error::Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "End of data",
            )));
        }
        let slice = &self.packet_data[self.packet_pos..self.packet_pos + count];
        self.packet_pos += count;
        Ok(slice)
    }
}

#[async_trait]
impl TdsTokenStreamReader for TestTransport {
    fn try_receive_row_header(
        &mut self,
        context: &ParserContext,
    ) -> TdsResult<Option<RowPauseState>> {
        if let Some(error) = self.sync_header_error.take() {
            return Err(error);
        }
        if !self.sync_header_available {
            return Ok(None);
        }
        self.sync_header_available = false;
        let ParserContext::ColumnMetadata(metadata, decryptor) = context else {
            return Ok(None);
        };
        Ok(Some(RowPauseState {
            next_column_index: 0,
            metadata: Arc::clone(metadata),
            nbc_null_bitmap: None,
            decryptor: decryptor.clone(),
        }))
    }

    fn try_read_buffered_column(
        &mut self,
        _pause_state: &RowPauseState,
        _target: usize,
    ) -> TdsResult<Option<ColumnValues>> {
        Ok(self.sync_columns.pop_front())
    }

    async fn receive_token(
        &mut self,
        _context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Tokens> {
        self.receive_timeouts
            .lock()
            .unwrap()
            .push(remaining_request_timeout);
        if self.receive_should_hang {
            std::future::pending::<()>().await;
        }
        if let Some((remaining, cancel)) = &self.cancel_on_receive_at
            && *remaining == self.pending_tokens.len()
        {
            cancel.cancel();
        }
        // Mirrors the production readers, which run every read under the
        // handle. Without this a cancelled read looks identical to a healthy
        // one and tests cannot tell the two apart.
        if let Some(handle) = cancel_handle
            && handle.cancel_token.is_cancelled()
        {
            return Err(crate::error::Error::OperationCancelledError(
                "Request was cancelled".to_string(),
            ));
        }
        if let Some(delay) = self.receive_delay.take() {
            let response = tokio::time::sleep(delay);
            if let Some(timeout) = remaining_request_timeout {
                tokio::time::timeout(timeout, response).await.map_err(|_| {
                    crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(
                        "mock response timed out".to_string(),
                    ))
                })?;
            } else {
                response.await;
            }
        }
        if self.response_pause_at == Some(self.pending_tokens.len()) {
            return Err(crate::error::Error::TimeoutError(
                crate::error::TimeoutErrorType::String(
                    "mock response stalled past the request timeout".to_string(),
                ),
            ));
        }
        if let Some(tok) = self.pending_tokens.pop_front() {
            return Ok(tok);
        }
        if let Some(error) = self.receive_error.take() {
            return Err(error);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn receive_data_classification(
        &mut self,
        _context: &ParserContext,
        remaining_request_timeout: Option<Duration>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Option<crate::token::data_classification::DataClassificationMetadata>>
    {
        self.receive_timeouts
            .lock()
            .unwrap()
            .push(remaining_request_timeout);
        let call = self.classification_calls;
        self.classification_calls += 1;
        if let Some(delay) = self.classification_delay {
            tokio::time::sleep(delay).await;
        }
        if self
            .classification_error
            .as_ref()
            .is_some_and(|(index, _)| *index == call)
        {
            return Err(self.classification_error.take().unwrap().1);
        }
        if let Some(handle) = cancel_handle
            && handle.cancel_token.is_cancelled()
        {
            return Err(crate::error::Error::OperationCancelledError(
                "Request was cancelled".to_string(),
            ));
        }
        if !matches!(
            self.pending_tokens.front(),
            Some(Tokens::DataClassification(_))
        ) {
            return Ok(None);
        }
        match self.pending_tokens.pop_front() {
            Some(Tokens::DataClassification(metadata)) => Ok(Some(metadata)),
            _ => unreachable!("the front token was DATACLASSIFICATION"),
        }
    }

    async fn receive_row_into(
        &mut self,
        _context: &ParserContext,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _plan: ColumnPolicy,
        _writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        // The mock has no row bytes to materialize, so it replays the queued
        // tokens as control tokens (e.g. a terminal DONE). This lets drain
        // paths — which read rows until the result set's DONE — be exercised
        // without a live server. Running dry is a protocol error, mirroring a
        // closed connection.
        if let Some(tok) = self.pending_tokens.pop_front() {
            return Ok(RowReadResult::Token(tok));
        }
        if let Some(error) = self.row_read_error.take() {
            return Err(error);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn receive_row_header(
        &mut self,
        _context: &ParserContext,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<RowHeader> {
        // Mirrors `receive_row_into`: the mock replays queued control tokens
        // and has no row bytes, so a row header is only ever a `Token`.
        if let Some(tok) = self.pending_tokens.pop_front() {
            return Ok(RowHeader::Token(tok));
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn resume_row_into(
        &mut self,
        _pause_state: RowPauseState,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _plan: ColumnPolicy,
        _writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<RowReadResult> {
        if let Some(result) = self.resume_results.pop_front() {
            return Ok(result);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }

    async fn read_active_plp_bytes(
        &mut self,
        _plp_state: &mut PlpPauseState,
        _remaining_request_timeout: Option<Duration>,
        _cancel_handle: Option<&CancelHandle>,
        _out: &mut [u8],
    ) -> TdsResult<usize> {
        if let Some(read) = self.plp_read_results.pop_front() {
            return Ok(read);
        }
        Err(crate::error::Error::ConnectionClosed("test".to_string()))
    }
}

#[async_trait]
impl TransportSslHandler for TestTransport {
    async fn enable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
    async fn disable_ssl(&mut self) -> TdsResult<()> {
        Ok(())
    }
}

#[async_trait]
impl NetworkWriter for TestTransport {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()> {
        if let Some(delay) = self.send_delay.take() {
            tokio::time::sleep(delay).await;
        }
        if self.closed {
            return Err(crate::error::Error::ConnectionClosed(
                "test transport is closed".to_string(),
            ));
        }
        if self
            .send_should_fail
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // `NetworkTransport::send` retires the transport on a write
            // failure; a mock that did not would let tests treat a broken
            // socket as reusable.
            self.known_dead = true;
            return Err(crate::error::Error::ConnectionClosed(
                "injected send failure".to_string(),
            ));
        }
        if self
            .send_should_hang
            .load(std::sync::atomic::Ordering::SeqCst)
            && self
                .stall_packet_type
                .is_none_or(|packet_type| data[0] == packet_type as u8)
        {
            if self.send_prefix_before_hang {
                self.sent.lock().unwrap().extend_from_slice(&data[..8]);
            }
            std::future::pending::<()>().await;
        }
        if self.sends_before_cancel == 0
            && let Some(cancel) = self.cancel_during_send.take()
        {
            self.sent.lock().unwrap().extend_from_slice(&data[..8]);
            cancel.cancel();
            std::future::pending::<()>().await;
        }
        self.sends_before_cancel = self.sends_before_cancel.saturating_sub(1);
        self.sent.lock().unwrap().extend_from_slice(data);
        if let Some(delay) = self.send_completion_delay.take() {
            // Model a completed send winning the deadline race without yielding.
            std::thread::sleep(delay);
        }
        if let Some(cancel) = self.cancel_after_send.take() {
            cancel.cancel();
        }
        Ok(())
    }
    fn packet_size(&self) -> u32 {
        4096
    }
    fn get_encryption_setting(&self) -> crate::core::NegotiatedEncryptionSetting {
        self.encryption_setting
    }
    fn set_reset_mode(&mut self, mode: ResetConnectionMode) {
        self.reset_mode = mode;
        self.reset_dispatched = false;
    }
    fn take_reset_mode(&mut self) -> ResetConnectionMode {
        if let Some(cancel) = self.cancel_on_writer_creation.take() {
            cancel.cancel();
        }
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
impl NetworkReader for TestTransport {
    fn packet_size(&self) -> u32 {
        4096
    }
}

#[async_trait]
impl TdsTransport for TestTransport {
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
        self.close_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.close_should_hang && !self.closed {
            std::future::pending::<()>().await;
        }
        self.closed = true;
        Ok(())
    }
    fn abort_transport(&mut self) {
        self.closed = true;
        self.known_dead = true;
    }
    async fn wanted_token_within(
        &mut self,
        wait: Duration,
        cancel_handle: Option<&CancelHandle>,
        wanted: fn(u8) -> bool,
    ) -> TdsResult<bool> {
        self.response_waits.lock().unwrap().push(wait);
        if let Some(cancel) = self.cancel_during_wait.take() {
            cancel.cancel();
        }
        if self.response_pause_at != Some(self.pending_tokens.len()) {
            return Ok(self.pending_tokens.front().is_none_or(|token| {
                wanted(crate::test_client_support::scripted_token_type(token))
            }));
        }
        // Some real time passes, so a test can see whether it is charged;
        // a cancellation ends the wait at once, as on the network.
        if !cancel_handle.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            tokio::time::sleep(wait.min(Duration::from_millis(50))).await;
        }
        self.response_pause_at = None;
        Ok(false)
    }
    async fn send_attention_with_timeout(
        &mut self,
        _context: &ParserContext,
        _timeout: Duration,
    ) -> TdsResult<bool> {
        self.attentions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Acknowledged. `Ok(false)` would mean the ACK never came, and
        // `send_attention_and_wait` retires the transport on every such
        // outcome - a mock that returned it without doing so would let a test
        // read a dead connection as a surviving one.
        Ok(true)
    }
    fn is_connection_dead(&self) -> bool {
        self.closed
    }
    fn connection_known_dead(&self) -> bool {
        self.known_dead
    }
    fn response_fully_received(&self) -> bool {
        self.response_complete
    }
    fn mark_known_dead(&mut self) {
        self.known_dead = true;
    }
}

impl crate::io::packet_reader::TdsPacketReader for TestTransport {
    async fn read_byte(&mut self) -> TdsResult<u8> {
        Ok(self.take_packet_bytes(1)?[0])
    }
    async fn read_int16_big_endian(&mut self) -> TdsResult<i16> {
        unimplemented!("TestTransport")
    }
    async fn read_int32_big_endian(&mut self) -> TdsResult<i32> {
        unimplemented!("TestTransport")
    }
    async fn read_uint40(&mut self) -> TdsResult<u64> {
        unimplemented!("TestTransport")
    }
    async fn read_float32(&mut self) -> TdsResult<f32> {
        unimplemented!("TestTransport")
    }
    async fn read_float64(&mut self) -> TdsResult<f64> {
        unimplemented!("TestTransport")
    }
    async fn read_int16(&mut self) -> TdsResult<i16> {
        unimplemented!("TestTransport")
    }
    async fn read_uint16(&mut self) -> TdsResult<u16> {
        unimplemented!("TestTransport")
    }
    async fn read_uint24(&mut self) -> TdsResult<u32> {
        unimplemented!("TestTransport")
    }
    async fn read_int32(&mut self) -> TdsResult<i32> {
        unimplemented!("TestTransport")
    }
    async fn read_uint32(&mut self) -> TdsResult<u32> {
        unimplemented!("TestTransport")
    }
    async fn read_int64(&mut self) -> TdsResult<i64> {
        Ok(i64::from_le_bytes(
            self.take_packet_bytes(8)?.try_into().unwrap(),
        ))
    }
    async fn read_uint64(&mut self) -> TdsResult<u64> {
        unimplemented!("TestTransport")
    }
    async fn read_bytes(&mut self, _buf: &mut [u8]) -> TdsResult<usize> {
        unimplemented!("TestTransport")
    }
    async fn read_u8_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        unimplemented!("TestTransport")
    }
    async fn read_u16_varbyte(&mut self) -> TdsResult<Vec<u8>> {
        unimplemented!("TestTransport")
    }
    async fn read_varchar_u16_length(&mut self) -> TdsResult<Option<String>> {
        unimplemented!("TestTransport")
    }
    async fn read_varchar_u8_length(&mut self) -> TdsResult<String> {
        unimplemented!("TestTransport")
    }
    async fn read_unicode(&mut self, _len: usize) -> TdsResult<String> {
        unimplemented!("TestTransport")
    }
    async fn read_unicode_with_byte_length(&mut self, _len: usize) -> TdsResult<String> {
        unimplemented!("TestTransport")
    }
    async fn skip_bytes(&mut self, _count: usize) -> TdsResult<()> {
        unimplemented!("TestTransport")
    }
    async fn cancel_read_stream(&mut self) -> TdsResult<()> {
        unimplemented!("TestTransport")
    }
    fn reset_reader(&mut self) {
        self.packet_pos = 0;
    }
}

fn create_test_client() -> TdsClient {
    create_test_client_with_transport(TestTransport::new())
}

fn create_test_client_with_transport(transport: TestTransport) -> TdsClient {
    create_test_client_with_any_transport(AnyTransport::dynamic(transport))
}

fn create_test_client_with_any_transport(transport: AnyTransport) -> TdsClient {
    let negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let execution_context = crate::connection::execution_context::ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

#[test]
fn encrypted_state_excludes_login_only_tls() {
    for (setting, expected) in [
        (NegotiatedEncryptionSetting::NoEncryption, false),
        (NegotiatedEncryptionSetting::LoginOnly, false),
        (NegotiatedEncryptionSetting::Mandatory, true),
        (NegotiatedEncryptionSetting::Strict, true),
    ] {
        let mut transport = TestTransport::new();
        transport.encryption_setting = setting;
        assert_eq!(
            create_test_client_with_transport(transport).is_encrypted(),
            expected,
            "{setting:?}"
        );
    }
}

#[test]
fn client_connection_id_tracks_physical_sessions_not_pool_resets() {
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use crate::trace_context::ConnectionTrace;

    let trace = Arc::new(ConnectionTrace::default());
    let mut context = ClientContext::default();
    context.set_connection_trace(Arc::clone(&trace));
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    let mut settings = create_test_negotiated_settings_internal();
    settings.client_connection_id = first;
    let mut client = TdsClient::new(
        AnyTransport::dynamic(TestTransport::new()),
        settings,
        ExecutionContext::new(),
        context,
        Vec::new(),
    );
    assert_eq!(client.client_connection_id(), first);
    assert_eq!(trace.client_connection_id(), Some(first));
    client.prepare_reset_connection(false);
    assert_eq!(client.client_connection_id(), first);
    assert_eq!(trace.client_connection_id(), Some(first));
    let mut recovered = create_test_negotiated_settings_internal();
    recovered.client_connection_id = second;
    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::new()),
            recovered,
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .unwrap();
    assert_eq!(client.client_connection_id(), second);
    assert_eq!(trace.client_connection_id(), Some(second));
}

#[test]
fn json_negotiation_is_replaced_on_session_recovery() {
    use crate::message::features::jsonfeature::JsonFeature;
    use crate::message::login::Feature;

    let mut client = create_test_client();
    assert_eq!(client.negotiated_json_version(), None);
    for payload in [Some(1), None, Some(1), Some(0)] {
        let mut settings =
            crate::handler::handler_factory::create_test_negotiated_settings_internal();
        if let Some(version) = payload {
            let mut feature = JsonFeature::default();
            feature.deserialize(&[version]).unwrap();
            feature.set_acknowledged(true);
            settings
                .session_settings
                .supported_features
                .push(Box::new(feature));
        }
        client
            .adopt_recovered_session(
                AnyTransport::dynamic(TestTransport::new()),
                settings,
                ExecutionContext::new(),
                Vec::new(),
                &[],
            )
            .unwrap();
        assert_eq!(
            client.negotiated_json_version(),
            payload.filter(|version| *version != 0)
        );
        client.prepare_reset_connection(false);
        assert_eq!(
            client.negotiated_json_version(),
            payload.filter(|version| *version != 0),
            "a pool reset does not renegotiate the physical session"
        );
    }
}

#[test]
fn native_json_results_require_the_current_sessions_acknowledgement() {
    use crate::message::features::jsonfeature::JsonFeature;
    use crate::message::login::Feature;

    for version in [None, Some(0), Some(1)] {
        let mut client = create_test_client();
        if let Some(version) = version {
            let mut feature = JsonFeature::default();
            feature.deserialize(&[version]).unwrap();
            feature.set_acknowledged(true);
            client
                .negotiated_settings
                .session_settings
                .supported_features
                .push(Box::new(feature));
        }
        let mut columns = crate::test_client_support::int_columns(1);
        columns[0].data_type = TdsDataType::Json;
        let result = client.accept_response_token(
            None,
            Ok(Tokens::ColMetadata(ColMetadataToken {
                columns,
                ..Default::default()
            })),
        );
        if version == Some(1) {
            assert!(result.is_ok());
        } else {
            assert!(matches!(
                result,
                Err(crate::error::Error::ConnectionClosed(_))
            ));
        }
    }
}

#[tokio::test]
async fn unnegotiated_json_retires_the_connection_in_both_error_modes() {
    for mode in [BatchErrorMode::Abort, BatchErrorMode::Continue] {
        let mut client = create_test_client();
        client.batch_error_mode = mode;
        client.execution_context.set_has_open_batch(true);
        client.recovery_context.session_recovery_negotiated = true;
        let mut columns = crate::test_client_support::int_columns(1);
        columns[0].data_type = TdsDataType::Json;
        let error = client
            .accept_response_token(
                None,
                Ok(Tokens::ColMetadata(ColMetadataToken {
                    columns,
                    ..Default::default()
                })),
            )
            .unwrap_err();
        assert!(matches!(error, crate::error::Error::ConnectionClosed(_)));
        assert!(client.is_connection_dead(), "{mode:?}");
        assert!(!client.has_open_batch(), "{mode:?}");
        assert!(!client.is_session_recovery_enabled(), "{mode:?}");
        assert!(matches!(
            client.check_and_reconnect(None, None).await,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
    }
}

#[test]
fn session_recovery_wiring_from_negotiated_settings() {
    use crate::message::features::session_recovery::SessionRecoveryFeature;
    use crate::message::login::Feature;

    let transport = AnyTransport::dynamic(TestTransport::new());
    let mut negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let mut feature = SessionRecoveryFeature::new(1);
    feature.set_acknowledged(true);
    feature.deserialize(&[0x07, 0x02, 0x01, 0x02]).unwrap();
    negotiated_settings
        .session_settings
        .supported_features
        .push(Box::new(feature));

    let client = TdsClient::new(
        transport,
        negotiated_settings,
        crate::connection::execution_context::ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    );

    // The ack turns session_recovery_negotiated on (previously only ever set
    // in tests) and seeds the baseline state for replay on reconnect.
    assert!(client.recovery_context.session_recovery_negotiated);
    assert_eq!(
        client.recovery_context.session_state_table.initial_state[7]
            .as_ref()
            .unwrap()
            .data,
        vec![0x01, 0x02]
    );
}

/// Guards the fix for #225: a large local held across an `.await` in
/// `drain_active_plp` is stored inline in that future and propagates into
/// every caller in the await chain, costing a memcpy per row on the hot path.
///
/// Under `cfg(test)`, `AnyTransport` includes its dynamic fallback, so these
/// sizes conservatively include the larger `Either` representation. A
/// regression can therefore originate in the test-only arm even when the
/// production future remains smaller.
#[test]
fn row_fetch_futures_stay_small() {
    const MAX: usize = 4096;

    let mut client = create_test_client();
    let mut sink = DiscardRowWriter;
    let mut plp_out = [0u8; 64];

    // Constructing an async fn's future runs none of its body, so these are
    // free to build and drop unpolled. Each borrow ends with its statement.
    let next_row_cursor = std::mem::size_of_val(&client.next_row_cursor());
    let read_row_column = std::mem::size_of_val(&client.read_row_column(0));
    let read_row_column_into = std::mem::size_of_val(&client.read_row_column_into(0, &mut sink));
    let drain_rows = std::mem::size_of_val(&client.drain_rows());
    let next_row_into = std::mem::size_of_val(&client.next_row_into(&mut sink));
    let next_row_into_dyn =
        std::mem::size_of_val(&client.next_row_into(&mut sink as &mut (dyn RowWriter + Send)));
    let read_active_plp_chunk =
        std::mem::size_of_val(&client.read_active_plp_chunk(&mut plp_out));

    for (name, size) in [
        ("next_row_cursor", next_row_cursor),
        ("read_row_column", read_row_column),
        ("read_row_column_into", read_row_column_into),
        ("drain_rows", drain_rows),
        ("next_row_into", next_row_into),
        ("next_row_into (dyn writer)", next_row_into_dyn),
        ("read_active_plp_chunk", read_active_plp_chunk),
    ] {
        assert!(
            size <= MAX,
            "{name} future is {size} B, expected <= {MAX} B"
        );
    }

    let native_next_row = std::mem::size_of_val(&client.get_next_row());
    let result_set_next_row = std::mem::size_of_val(&ResultSet::next_row(&mut client));
    let native_next_row_into =
        std::mem::size_of_val(&client.next_row_into(&mut sink as &mut (dyn RowWriter + Send)));
    let result_set_next_row_into =
        std::mem::size_of_val(&ResultSet::next_row_into(&mut client, &mut sink));

    assert_eq!(
        result_set_next_row, native_next_row,
        "ResultSet::next_row must forward the native future without boxing"
    );
    assert_eq!(
        result_set_next_row_into, native_next_row_into,
        "ResultSet::next_row_into must forward the native future without boxing"
    );

    // `close` is not checked against the per-row budget because it runs only
    // once per result set; its larger future does not affect row iteration.
    for (name, size) in [
        ("ResultSet::next_row", result_set_next_row),
        ("ResultSet::next_row_into", result_set_next_row_into),
    ] {
        assert!(
            size <= MAX,
            "{name} future is {size} B, expected <= {MAX} B"
        );
    }
}

// A cold reconnect future used to inflate all command futures, overflowing
// musl's 128 KiB application-thread stack through ODBC's block_on calls.
#[test]
fn command_futures_stay_small() {
    const MAX: usize = 8192;
    let mut client = create_test_client();
    let mut prepared = PreparedStatement::new(String::new());
    let mut orphaned = None;

    let reconnect = std::mem::size_of_val(&client.check_and_reconnect(None, None));
    assert!(reconnect <= 128, "reconnect check future is {reconnect} B");
    let execute = std::mem::size_of_val(&client.execute(String::new(), ()));
    let execute_sp_executesql =
        std::mem::size_of_val(&client.execute_sp_executesql(String::new(), Vec::new(), ()));
    let begin_sp_executesql =
        std::mem::size_of_val(&client.begin_sp_executesql(String::new(), Vec::new(), ()));
    let execute_stored_procedure =
        std::mem::size_of_val(&client.execute_stored_procedure(String::new(), None, None, ()));
    let execute_prepared = std::mem::size_of_val(&client.execute_prepared(
        &mut prepared,
        Vec::new(),
        &mut orphaned,
        (),
    ));
    let begin_transaction = std::mem::size_of_val(
        &client.begin_transaction(TransactionIsolationLevel::NoChange, None),
    );

    for (name, size) in [
        ("execute", execute),
        ("execute_sp_executesql", execute_sp_executesql),
        ("begin_sp_executesql", begin_sp_executesql),
        ("execute_stored_procedure", execute_stored_procedure),
        ("execute_prepared", execute_prepared),
        ("begin_transaction", begin_transaction),
    ] {
        assert!(
            size <= MAX,
            "{name} future is {size} B, expected <= {MAX} B"
        );
    }
}

/// Only the outermost public call on a MARS client sets and clears its
/// operation-in-flight mark: a call made inside another leaves the outer call's
/// mark, so the outer call, dropped after the inner one returned, still counts
/// as interrupted.
#[test]
fn an_inner_call_leaves_the_outer_calls_in_flight_mark() {
    let mut client = create_test_client();
    client.mars_state = Some(Box::new(MarsClientState::new_primary()));
    let mut outer = client.primary_call().unwrap();
    assert!(outer.mars_operation_interrupted(), "marked while it runs");
    let inner = outer.primary_call().unwrap();
    inner.complete(());
    assert!(
        outer.mars_operation_interrupted(),
        "the outer call is still running"
    );
    outer.complete(());
    assert!(!client.mars_operation_interrupted());

    // Legitimate nested calls also work on a child MARS session, whereas
    // dropping the outermost call poisons the child session permanently.
    client.mars_state = Some(Box::new(MarsClientState::new_child()));
    let mut outer = client.primary_call().unwrap();
    let inner = outer.primary_call().unwrap();
    inner.complete(());
    outer.complete(());
    assert!(!client.mars_operation_interrupted());
    client.primary_call().unwrap().complete(());

    let dropped_outer = client.primary_call().unwrap();
    drop(dropped_outer);
    assert!(client.mars_operation_interrupted());
    assert!(matches!(client.primary_call(), Err(UsageError(_))));
    assert!(matches!(client.primary_read(), Err(UsageError(_))));
    // Sticky on child sessions: repeated calls keep failing with UsageError.
    assert!(matches!(client.primary_call(), Err(UsageError(_))));
    assert!(matches!(client.report_interrupted_call(), Err(UsageError(_))));
}

/// A read that never waits reports a MARS primary call dropped mid-operation as
/// an awaited read does: once, before it looks at the response.
#[test]
fn every_synchronous_read_reports_an_interrupted_primary_call() {
    use crate::datatypes::row_writer::DefaultRowWriter;
    type Read = fn(&mut TdsClient) -> TdsResult<()>;
    let reads: [(&str, Read); 9] = [
        ("try_read_active_plp_chunk", |c| {
            c.try_read_active_plp_chunk(&mut [0; 8]).map(drop)
        }),
        ("try_next_row_cursor", |c| c.try_next_row_cursor().map(drop)),
        ("try_next_buffered_row_into", |c| {
            c.try_next_buffered_row_into(&mut DefaultRowWriter::new(1))
                .map(drop)
        }),
        ("try_next_buffered_row_prefix_into", |c| {
            c.try_next_buffered_row_prefix_into(1, &mut DefaultRowWriter::new(1))
                .map(drop)
        }),
        ("try_read_row_column", |c| c.try_read_row_column(0).map(drop)),
        ("try_read_row_plp_complete", |c| {
            c.try_read_row_plp_complete(0, &mut [0; 8]).map(drop)
        }),
        ("try_finish_row_into", |c| {
            c.try_finish_row_into(&mut DefaultRowWriter::new(1)).map(drop)
        }),
        ("try_finish_row_prefix_into", |c| {
            c.try_finish_row_prefix_into(1, &mut DefaultRowWriter::new(1))
                .map(drop)
        }),
        ("write_streamed_null", TdsClient::write_streamed_null),
    ];
    let mut client = create_test_client();
    client.mars_state = Some(Box::new(MarsClientState::new_primary()));
    for (name, read) in reads {
        client.mars_state.as_mut().unwrap().call_interrupted = true;
        let first = read(&mut client);
        assert!(
            matches!(&first, Err(Error::UsageError(message)) if message.contains("interrupted")),
            "{name}: {first:?}"
        );
        let second = read(&mut client);
        assert!(
            !matches!(&second, Err(Error::UsageError(message)) if message.contains("interrupted")),
            "{name} reports it once: {second:?}"
        );
    }
}

/// A primary client of a MARS connection, as `activate_mars` leaves it; the
/// returned duplex end keeps the connection open.
fn mars_primary() -> (TdsClient, Arc<MarsConnection>, tokio::io::DuplexStream) {
    let mut primary = create_test_client_with_tokens(Vec::new());
    let (stream, peer) = tokio::io::duplex(64 * 1024);
    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 4096,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };
    let recovery = std::mem::replace(&mut *primary.recovery_context, RecoveryContext::new());
    let mars = MarsConnection::new(
        SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW),
        template,
        &primary.negotiated_settings,
        recovery,
    );
    primary.mars = Some(Arc::clone(&mars));
    primary.mars_state = Some(Box::new(MarsClientState::new_primary()));
    (primary, mars, peer)
}

/// A MARS request awaits the client futures above inside its own, after
/// admission, and ODBC blocks on it for every statement of a MARS connection,
/// so the same budgets apply to it.
#[tokio::test]
async fn mars_request_futures_stay_small() {
    const MAX_COMMAND: usize = 8192;
    const MAX_ROW: usize = 4096;
    let (primary, _mars, _peer) = mars_primary();
    let mut request = primary.create_request().unwrap();
    let mut prepared = PreparedStatement::new(String::new());
    let mut orphaned = None;
    let mut sink = DiscardRowWriter;
    let mut plp_out = [0u8; 64];

    // Unpolled, as above; each borrow of the request ends with its statement.
    let execute = std::mem::size_of_val(&request.execute(String::new(), ()));
    let execute_sp_executesql =
        std::mem::size_of_val(&request.execute_sp_executesql(String::new(), Vec::new(), ()));
    let begin_sp_executesql =
        std::mem::size_of_val(&request.begin_sp_executesql(String::new(), Vec::new(), ()));
    let execute_stored_procedure =
        std::mem::size_of_val(&request.execute_stored_procedure(String::new(), None, None, ()));
    let execute_prepared = std::mem::size_of_val(&request.execute_prepared(
        &mut prepared,
        Vec::new(),
        &mut orphaned,
        (),
    ));
    let begin_execute_prepared = std::mem::size_of_val(&request.begin_execute_prepared(
        &mut prepared,
        Vec::new(),
        &mut orphaned,
        (),
    ));
    let begin_transaction = std::mem::size_of_val(&request.begin_transaction_with_options(
        TransactionIsolationLevel::NoChange,
        None,
        (),
    ));
    let acquire_session_mut =
        std::mem::size_of_val(&request.acquire_session_mut(true, None, None));
    let advance = std::mem::size_of_val(&request.advance());
    let advance_to_rows = std::mem::size_of_val(&request.advance_to_rows());
    let write_streamed_chunk = std::mem::size_of_val(&request.write_streamed_chunk(&[]));
    let write_streamed_tvp_cells = std::mem::size_of_val(&request.write_streamed_tvp_cells(&[]));
    let begin_streamed_tvp_cell = std::mem::size_of_val(&request.begin_streamed_tvp_cell());
    let end_streamed_tvp_cell = std::mem::size_of_val(&request.end_streamed_tvp_cell());
    let end_streamed_param = std::mem::size_of_val(&request.end_streamed_param());
    let end_execute_prepared_param = std::mem::size_of_val(
        &request.end_execute_prepared_param(&mut prepared, &mut orphaned),
    );
    let abandon_query = std::mem::size_of_val(&request.abandon_query(0));
    let close_query = std::mem::size_of_val(&request.close_query());

    for (name, size) in [
        ("execute", execute),
        ("execute_sp_executesql", execute_sp_executesql),
        ("begin_sp_executesql", begin_sp_executesql),
        ("execute_stored_procedure", execute_stored_procedure),
        ("execute_prepared", execute_prepared),
        ("begin_execute_prepared", begin_execute_prepared),
        ("begin_transaction_with_options", begin_transaction),
        ("acquire_session_mut", acquire_session_mut),
        ("advance", advance),
        ("advance_to_rows", advance_to_rows),
        ("write_streamed_chunk", write_streamed_chunk),
        ("write_streamed_tvp_cells", write_streamed_tvp_cells),
        ("begin_streamed_tvp_cell", begin_streamed_tvp_cell),
        ("end_streamed_tvp_cell", end_streamed_tvp_cell),
        ("end_streamed_param", end_streamed_param),
        ("end_execute_prepared_param", end_execute_prepared_param),
        ("abandon_query", abandon_query),
        ("close_query", close_query),
    ] {
        assert!(
            size <= MAX_COMMAND,
            "TdsRequest::{name} future is {size} B, expected <= {MAX_COMMAND} B"
        );
    }

    let next_row_into = std::mem::size_of_val(&request.next_row_into(&mut sink));
    let next_row_into_dyn =
        std::mem::size_of_val(&request.next_row_into(&mut sink as &mut (dyn RowWriter + Send)));
    let finish_row_into = std::mem::size_of_val(&request.finish_row_into(&mut sink));
    let next_row_cursor = std::mem::size_of_val(&request.next_row_cursor());
    let read_row_column = std::mem::size_of_val(&request.read_row_column(0));
    let read_active_plp_chunk =
        std::mem::size_of_val(&request.read_active_plp_chunk(&mut plp_out));
    let result_set_next_row = std::mem::size_of_val(&ResultSet::next_row(&mut request));
    let result_set_next_row_into =
        std::mem::size_of_val(&ResultSet::next_row_into(&mut request, &mut sink));

    for (name, size) in [
        ("next_row_into", next_row_into),
        ("next_row_into (dyn writer)", next_row_into_dyn),
        ("finish_row_into", finish_row_into),
        ("next_row_cursor", next_row_cursor),
        ("read_row_column", read_row_column),
        ("read_active_plp_chunk", read_active_plp_chunk),
        ("ResultSet::next_row", result_set_next_row),
        ("ResultSet::next_row_into", result_set_next_row_into),
    ] {
        assert!(
            size <= MAX_ROW,
            "TdsRequest::{name} future is {size} B, expected <= {MAX_ROW} B"
        );
    }
}

#[test]
fn prepare_reset_connection_routes_mode_to_transport() {
    let mut client = create_test_client();

    // Default: no reset pending.
    assert_eq!(
        client.transport.as_writer().take_reset_mode(),
        ResetConnectionMode::None
    );

    // Plain reset.
    client.prepare_reset_connection(false);
    assert_eq!(
        client.transport.as_writer().take_reset_mode(),
        ResetConnectionMode::Reset
    );
    // take_reset_mode is one-shot.
    assert_eq!(
        client.transport.as_writer().take_reset_mode(),
        ResetConnectionMode::None
    );

    // Preserve transaction => SKIPTRAN.
    client.prepare_reset_connection(true);
    assert_eq!(
        client.transport.as_writer().take_reset_mode(),
        ResetConnectionMode::ResetSkipTran
    );
}

fn create_test_client_with_tokens(tokens: Vec<Tokens>) -> TdsClient {
    let transport = AnyTransport::dynamic(TestTransport::with_tokens(tokens));
    let negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let execution_context = crate::connection::execution_context::ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    )
}

/// A prepared batch carries its counts in `PreparedBatchResult`. Only
/// row-producing rows reach `handle_row_done`, so taking the count there as
/// well would both double-report and make the channel depend on whether the
/// row returned a result set. The same DONE outside a prepared batch is the
/// control: without the guard, the prepared case would report `Some(2)` too.
#[test]
fn a_prepared_batch_leaves_last_result_row_count_unset() {
    let done = || DoneToken {
        status: DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Select,
        row_count: 2,
    };

    let mut client = create_test_client();
    client.handle_row_done(done(), false).unwrap();
    assert_eq!(client.last_result_row_count(), Some(2));

    let mut client = create_test_client();
    client.prepared_batch = Some(Box::new(PreparedBatchReadState {
        current: Some(PreparedBatchReadState::next_row(0)),
        remaining: Vec::new().into_iter(),
        completed: Vec::new(),
        discarded: None,
    }));
    client.handle_row_done(done(), false).unwrap();

    assert_eq!(
        client.last_result_row_count(),
        None,
        "a prepared batch reports through PreparedBatchResult"
    );
}

/// A DONE that arrives without the error flag still closes the completion
/// chain. Otherwise a returned error whose closing DONE is unflagged would
/// leave the allowance armed, absolving a genuinely unpaired error-flagged
/// DONE later in the same request.
#[test]
fn an_unflagged_done_still_closes_the_error_completion_chain() {
    let mut client = create_test_client();
    client.statement_error_completion_pending = true;

    client
        .handle_row_done(
            DoneToken {
                status: DoneStatus::COUNT,
                cur_cmd: CurrentCommand::Select,
                row_count: 1,
            },
            false,
        )
        .unwrap();

    assert!(
        !client.statement_error_completion_pending,
        "the allowance must not survive a DONE that did not need it"
    );
}

/// Builds a client whose transport replays `tokens` and captures every byte
/// written to the wire, returning the shared capture buffer alongside it.
fn create_capturing_client(tokens: Vec<Tokens>) -> (TdsClient, Arc<std::sync::Mutex<Vec<u8>>>) {
    let transport = TestTransport::with_tokens(tokens);
    let sent = Arc::clone(&transport.sent);
    let transport = AnyTransport::dynamic(transport);
    let negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let execution_context = crate::connection::execution_context::ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    let client = TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    );
    (client, sent)
}

fn set_vector_ack(client: &mut TdsClient, acknowledgement: Option<(u8, bool)>) {
    use crate::message::features::vectorfeature::VectorFeature;
    use crate::message::login::Feature;

    client
        .negotiated_settings
        .session_settings
        .supported_features
        .clear();
    if let Some((version, acknowledged)) = acknowledgement {
        let mut feature = VectorFeature::default();
        feature.deserialize(&[version]).unwrap();
        feature.set_acknowledged(acknowledged);
        client
            .negotiated_settings
            .session_settings
            .supported_features
            .push(Box::new(feature));
    }
}

const VECTOR_RPC_ROUTES: [&str; 11] = [
    "executesql",
    "begin_atomic",
    "begin_streamed",
    "prepared_streamed_new",
    "prepared_streamed_reused",
    "stored_positional",
    "stored_named",
    "prepared_new",
    "prepared_reused",
    "execute_positional",
    "prepare",
];

async fn execute_vector_rpc(
    client: &mut TdsClient,
    route: &str,
    param: RpcParameter,
) -> TdsResult<()> {
    match route {
        "executesql" => client
            .execute_sp_executesql("SELECT @v".to_string(), vec![param], ())
            .await
            .map(|_| ()),
        "begin_atomic" => client
            .begin_sp_executesql("SELECT @v".to_string(), vec![param], ())
            .await
            .map(|_| ()),
        "begin_streamed" => {
            client
                .begin_sp_executesql(
                    "SELECT @v, @data".to_string(),
                    vec![streamed_varbinary("@data"), param],
                    (),
                )
                .await?;
            client.write_streamed_null()?;
            client.end_streamed_param().await.map(|_| ())
        }
        "prepared_streamed_new" | "prepared_streamed_reused" => {
            let mut statement = PreparedStatement::new("SELECT @v, @data");
            if route == "prepared_streamed_reused" {
                statement.id = Some(client.register_prepared_handle_for_test(7));
            }
            let mut orphaned = None;
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@data"), param],
                    &mut orphaned,
                    (),
                )
                .await?;
            client.write_streamed_null()?;
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .map(|_| ())
        }
        "stored_positional" => client
            .execute_stored_procedure("dbo.p".to_string(), Some(vec![param]), None, ())
            .await
            .map(|_| ()),
        "stored_named" => client
            .execute_stored_procedure("dbo.p".to_string(), None, Some(vec![param]), ())
            .await
            .map(|_| ()),
        "prepared_new" | "prepared_reused" => {
            let mut statement = PreparedStatement::new("SELECT @v");
            if route == "prepared_reused" {
                statement.id = Some(client.register_prepared_handle_for_test(7));
            }
            client
                .execute_prepared(&mut statement, vec![param], &mut None, ())
                .await
                .map(|_| ())
        }
        "execute_positional" => {
            let id = client.register_prepared_handle_for_test(7);
            client
                .execute_sp_execute(
                    id,
                    Some(vec![param]),
                    None,
                    ValueBinding::ByName,
                    false,
                    (),
                )
                .await
                .map(|_| ())
        }
        "prepare" => client
            .execute_sp_prepare("SELECT @v".to_string(), vec![param], false, ())
            .await
            .map(|_| ()),
        _ => unreachable!("unknown vector RPC route"),
    }
}

#[tokio::test]
async fn float16_rpc_requires_acknowledged_version_two_before_writes() {
    use crate::datatypes::sql_vector::SqlVector;
    use crate::datatypes::sqldatatypes::VectorBaseType;

    for acknowledgement in [
        None,
        Some((0, true)),
        Some((1, true)),
        Some((2, false)),
        Some((2, true)),
    ] {
        for route in VECTOR_RPC_ROUTES {
            for is_null in [false, true] {
                for flags in [StatusFlags::NONE, StatusFlags::BY_REF_VALUE] {
                    let (mut client, sent) = create_capturing_client(vec![
                        Tokens::ReturnValue(ae_return_value_token(
                            "@handle",
                            ColumnValues::Int(7),
                            None,
                        )),
                        done_no_more(),
                    ]);
                    set_vector_ack(&mut client, acknowledgement);
                    let value = if is_null {
                        None
                    } else {
                        Some(SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap())
                    };
                    let param = RpcParameter::new(
                        Some("@v".to_string()),
                        flags,
                        SqlType::Vector(value, 2, VectorBaseType::Float16),
                    );

                    let result = execute_vector_rpc(&mut client, route, param).await;
                    if acknowledgement == Some((2, true)) {
                        result.unwrap_or_else(|e| panic!("{route}: {e}"));
                        assert!(!sent.lock().unwrap().is_empty(), "{route}");
                    } else {
                        let err = result.expect_err(route);
                        assert!(
                            matches!(&err, UsageError(message) if message.contains("float16") && message.contains("version")),
                            "{route}: {err}"
                        );
                        assert!(sent.lock().unwrap().is_empty(), "{route}");
                        assert!(!client.has_open_batch(), "{route}");
                        assert!(matches!(
                            client.streamed_write_state,
                            StreamedWriteState::Idle
                        ));
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn float32_rpc_preserves_legacy_versions_and_off_behavior() {
    use crate::datatypes::sql_vector::SqlVector;
    use crate::datatypes::sqldatatypes::VectorBaseType;

    for acknowledgement in [
        None,
        Some((0, true)),
        Some((1, true)),
        Some((2, false)),
        Some((2, true)),
    ] {
        for route in VECTOR_RPC_ROUTES {
            for is_null in [false, true] {
                let (mut client, sent) = create_capturing_client(vec![
                    Tokens::ReturnValue(ae_return_value_token(
                        "@handle",
                        ColumnValues::Int(7),
                        None,
                    )),
                    done_no_more(),
                ]);
                set_vector_ack(&mut client, acknowledgement);
                let value = if is_null {
                    None
                } else {
                    Some(SqlVector::try_from_f32(vec![1.0, -2.0]).unwrap())
                };
                let param = RpcParameter::new(
                    Some("@v".to_string()),
                    StatusFlags::NONE,
                    SqlType::Vector(value, 2, VectorBaseType::Float32),
                );

                execute_vector_rpc(&mut client, route, param)
                    .await
                    .unwrap_or_else(|e| panic!("{route}: {e}"));
                assert!(!sent.lock().unwrap().is_empty(), "{route}");
            }
        }
    }
}

#[tokio::test]
async fn vector_tvp_checks_templates_and_cells_before_writes() {
    use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTableData, TvpTypeName};
    use crate::datatypes::sql_vector::SqlVector;
    use crate::datatypes::sqldatatypes::VectorBaseType;

    let float16 = SqlType::Vector(
        Some(SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap()),
        2,
        VectorBaseType::Float16,
    );
    let null16 = SqlType::Vector(None, 2, VectorBaseType::Float16);
    let null32 = SqlType::Vector(None, 2, VectorBaseType::Float32);
    let disguised16 = SqlType::Vector(
        Some(SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap()),
        2,
        VectorBaseType::Float32,
    );
    let cases = [
        ("empty", null16.clone(), Vec::new()),
        ("null_cell", null16.clone(), vec![vec![null16.clone()]]),
        ("value", null16.clone(), vec![vec![float16.clone()]]),
        ("cell_declaration", null32.clone(), vec![vec![null16]]),
        (
            "cell_payload",
            null32.clone(),
            vec![vec![disguised16.clone()]],
        ),
        ("template_payload", disguised16.clone(), Vec::new()),
        (
            "later_row",
            null32.clone(),
            vec![vec![null32], vec![disguised16]],
        ),
    ];

    for (case, template, rows) in cases {
        let param = RpcParameter::new(
            Some("@v".to_string()),
            StatusFlags::NONE,
            SqlType::Table(
                TvpTypeName::new(Some("dbo".to_string()), "VectorTable".to_string()),
                Some(TvpTableData::new(
                    vec![
                        TvpColumnDef::new(SqlType::Int(None)),
                        TvpColumnDef::new(template),
                    ],
                    rows.into_iter()
                        .map(|mut row| {
                            row.insert(0, SqlType::Int(Some(1)));
                            row
                        })
                        .collect(),
                )),
            ),
        );
        param.ensure_vector_version_supported(2).unwrap();
        for acknowledgement in [None, Some((0, true)), Some((1, true)), Some((2, false))] {
            for route in VECTOR_RPC_ROUTES {
                let (mut client, sent) = create_capturing_client(Vec::new());
                set_vector_ack(&mut client, acknowledgement);
                let err = execute_vector_rpc(&mut client, route, param.clone())
                    .await
                    .expect_err(case);
                assert!(
                    matches!(&err, UsageError(message) if message.contains("float16") && message.contains("version")),
                    "{case}/{route}: {err}"
                );
                assert!(sent.lock().unwrap().is_empty(), "{case}/{route}");
                assert!(!client.has_open_batch(), "{case}/{route}");
                assert!(matches!(
                    client.streamed_write_state,
                    StreamedWriteState::Idle
                ));
            }
        }
    }
}

#[tokio::test]
async fn vector_tvp_preserves_supported_and_null_tables() {
    use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTableData, TvpTypeName};
    use crate::datatypes::sql_vector::SqlVector;
    use crate::datatypes::sqldatatypes::VectorBaseType;

    for acknowledgement in [
        None,
        Some((0, true)),
        Some((1, true)),
        Some((2, false)),
        Some((2, true)),
    ] {
        for base_type in [VectorBaseType::Float16, VectorBaseType::Float32] {
            for row_count in [None, Some(0), Some(1), Some(2)] {
                if base_type == VectorBaseType::Float16
                    && row_count.is_some()
                    && acknowledgement != Some((2, true))
                {
                    continue;
                }
                let template = SqlType::Vector(None, 2, base_type);
                let value = match base_type {
                    VectorBaseType::Float16 => SqlVector::try_from_f16(vec![1.0, -2.0]),
                    VectorBaseType::Float32 => SqlVector::try_from_f32(vec![1.0, -2.0]),
                }
                .unwrap();
                let param = RpcParameter::new(
                    Some("@v".to_string()),
                    StatusFlags::NONE,
                    SqlType::Table(
                        TvpTypeName::new(Some("dbo".to_string()), "VectorTable".to_string()),
                        row_count.map(|count| {
                            TvpTableData::new(
                                vec![TvpColumnDef::new(template.clone())],
                                [
                                    vec![template.clone()],
                                    vec![SqlType::Vector(Some(value), 2, base_type)],
                                ]
                                .into_iter()
                                .take(count)
                                .collect(),
                            )
                        }),
                    ),
                );
                for route in VECTOR_RPC_ROUTES {
                    let (mut client, sent) = create_capturing_client(vec![
                        Tokens::ReturnValue(ae_return_value_token(
                            "@handle",
                            ColumnValues::Int(7),
                            None,
                        )),
                        done_no_more(),
                    ]);
                    set_vector_ack(&mut client, acknowledgement);
                    execute_vector_rpc(&mut client, route, param.clone())
                        .await
                        .unwrap_or_else(|e| panic!("{base_type:?}/{row_count:?}/{route}: {e}"));
                    assert!(!sent.lock().unwrap().is_empty(), "{route}");
                }
            }
        }
    }
}

#[tokio::test]
async fn vector_bulk_load_checks_negotiation_before_insert_bulk() {
    use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
    use crate::datatypes::sqldatatypes::{VECTOR_HEADER_SIZE, VectorBaseType};

    for acknowledgement in [
        None,
        Some((0, true)),
        Some((1, true)),
        Some((2, false)),
        Some((2, true)),
    ] {
        for base_type in [VectorBaseType::Float16, VectorBaseType::Float32] {
            for map_only_int in [false, true] {
                let (mut client, sent) =
                    create_capturing_client(vec![done_no_more(), done_no_more()]);
                set_vector_ack(&mut client, acknowledgement);
                let length = (VECTOR_HEADER_SIZE + base_type.element_size_bytes()) as i32;
                let columns = vec![
                    BulkCopyColumnMetadata::new(
                        "v",
                        SqlDbType::Vector,
                        TdsDataType::Vector as u8,
                    )
                    .with_length(length, TypeLength::Variable(length))
                    .with_scale(base_type as u8),
                    BulkCopyColumnMetadata::new("id", SqlDbType::Int, TdsDataType::Int4 as u8)
                        .with_length(4, TypeLength::Fixed(4)),
                ];
                let mappings = if map_only_int {
                    vec![ResolvedColumnMapping {
                        source_index: 0,
                        destination_index: 1,
                        destination_name: "id".to_string(),
                        destination_type: SqlDbType::Int,
                    }]
                } else {
                    Vec::new()
                };
                client.reconnect_elapsed_for_test = Some(Duration::ZERO);
                let result = client
                    .execute_bulk_load_streaming_zerocopy(
                        "#t".to_string(),
                        columns,
                        BulkCopyOptions::default(),
                        None,
                        None,
                        None,
                        std::iter::empty::<IntRow>(),
                        &mappings,
                    )
                    .await;
                assert!(client.reconnect_elapsed_for_test.is_none());
                if base_type == VectorBaseType::Float16
                    && !map_only_int
                    && acknowledgement != Some((2, true))
                {
                    assert!(matches!(result, Err(UsageError(message))
                        if message.contains("float16 bulk copy requires negotiated vector version 2")));
                    assert!(sent.lock().unwrap().is_empty());
                    assert!(!client.has_open_batch());
                } else {
                    assert_eq!(result.unwrap(), 0);
                    assert!(!sent.lock().unwrap().is_empty());
                }
            }
        }
    }
}

#[tokio::test]
async fn vector_validation_runs_after_recovery_check() {
    use crate::datatypes::sqldatatypes::VectorBaseType;

    for route in [
        "executesql",
        "begin_atomic",
        "begin_streamed",
        "prepared_streamed_new",
        "prepared_streamed_reused",
        "stored_named",
        "prepared_new",
        "prepared_reused",
        "prepare",
    ] {
        let (mut client, sent) = create_capturing_client(Vec::new());
        set_vector_ack(&mut client, Some((1, true)));
        client.reconnect_elapsed_for_test = Some(Duration::ZERO);
        let param = RpcParameter::new(
            Some("@v".to_string()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Vector(None, 2, VectorBaseType::Float16),
        );
        let err = execute_vector_rpc(&mut client, route, param)
            .await
            .unwrap_err();
        assert!(matches!(err, UsageError(_)), "{route}");
        assert!(client.reconnect_elapsed_for_test.is_none(), "{route}");
        assert!(sent.lock().unwrap().is_empty(), "{route}");
    }
}

#[test]
fn parameter_feature_validation_uses_current_session_settings() {
    use crate::datatypes::sqldatatypes::VectorBaseType;

    let mut client = create_test_client();
    let param = RpcParameter::new(
        Some("@v".to_string()),
        StatusFlags::BY_REF_VALUE,
        SqlType::Vector(None, 2, VectorBaseType::Float16),
    );
    set_vector_ack(&mut client, Some((2, true)));
    client
        .ensure_parameter_features_supported([&param])
        .unwrap();
    set_vector_ack(&mut client, Some((1, true)));
    assert!(
        client
            .ensure_parameter_features_supported([&param])
            .is_err()
    );
    set_vector_ack(&mut client, None);
    assert!(
        client
            .ensure_parameter_features_supported([&param])
            .is_err()
    );

    let param = RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(7)))
        .with_force_column_encryption(true);
    let err = client
        .ensure_parameter_features_supported([&param])
        .unwrap_err();
    assert!(matches!(err, UsageError(message) if message.contains("ForceColumnEncryption")));
}

/// Like [`create_capturing_client`], but shares the timeout each
/// `receive_token` was given instead of the bytes written.
fn create_timeout_observing_client(
    tokens: Vec<Tokens>,
) -> (TdsClient, Arc<std::sync::Mutex<Vec<Option<Duration>>>>) {
    let transport = TestTransport::with_tokens(tokens);
    let observed = Arc::clone(&transport.receive_timeouts);
    let transport = AnyTransport::dynamic(transport);
    let negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let execution_context = crate::connection::execution_context::ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    let client = TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    );
    (client, observed)
}

/// Like [`create_capturing_client`], but also returns a shared flag that,
/// when set, makes the transport's next `send` fail — used to exercise the
/// mid-stream abort path of the streamed PLP write.
fn create_failing_capturing_client(
    tokens: Vec<Tokens>,
) -> (TdsClient, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let transport = TestTransport::with_tokens(tokens);
    let fail = std::sync::Arc::clone(&transport.send_should_fail);
    let transport = AnyTransport::dynamic(transport);
    let negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let execution_context = crate::connection::execution_context::ExecutionContext::new();
    let client_context = ClientContext::with_data_source("tcp:localhost,1433");
    let client = TdsClient::new(
        transport,
        negotiated_settings,
        execution_context,
        client_context,
        Vec::new(),
    );
    (client, fail)
}

fn done_no_more() -> Tokens {
    Tokens::Done(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Insert,
        row_count: 0,
    })
}

/// A rowset DONE with no `DONE_COUNT` (what `SET NOCOUNT ON` produces) must
/// read as "reported nothing", which is not the same as "zero rows".
#[test]
fn last_result_row_count_distinguishes_no_count_from_zero() {
    let mut client = create_test_client();
    client
        .handle_row_done(
            DoneToken {
                status: DoneStatus::FINAL,
                cur_cmd: CurrentCommand::Select,
                row_count: 7,
            },
            false,
        )
        .unwrap();
    assert_eq!(client.last_result_row_count(), None);

    client
        .handle_row_done(
            DoneToken {
                status: DoneStatus::COUNT,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            },
            false,
        )
        .unwrap();
    assert_eq!(client.last_result_row_count(), Some(0));
}

/// A transaction request is a new command, so the last command's output
/// parameters are gone after it, with MARS as without: a MARS primary sends it
/// on a session client of its own. The mock returns no output parameters, so
/// they are seeded as an earlier RPC leaves them.
#[tokio::test]
async fn transaction_request_on_a_mars_primary_drops_the_last_commands_return_values() {
    let mut left = Vec::new();
    for mars in [false, true] {
        let server = mssql_mock_tds::MockTdsServer::new("127.0.0.1:0")
            .await
            .unwrap()
            .with_smp_config(mssql_mock_tds::SmpMockConfig::default());
        let addr = server.local_addr();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });
        let context = ClientContext {
            user_name: "sa".to_string(),
            password: "MockPassword123!".to_string(),
            database: "master".to_string(),
            encryption_options: crate::core::EncryptionOptions {
                mode: EncryptionSetting::PreferOff,
                trust_server_certificate: true,
                host_name_in_cert: None,
                server_certificate: None,
            },
            mars_enabled: mars,
            ..Default::default()
        };
        let mut client =
            crate::connection_provider::tds_connection_provider::TdsConnectionProvider {}
                .create_client(context, &format!("tcp:{},{}", addr.ip(), addr.port()), None)
                .await
                .unwrap();
        assert_eq!(client.is_mars_enabled(), mars);
        client.return_values.push(int_return_value(0, 42));
        client
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        left.push((mars, client.get_return_values().len()));
        client.rollback_transaction(None, None).await.unwrap();
        client.close_connection().await.unwrap();
        let _ = shutdown.send(());
        let _ = handle.await;
    }
    assert_eq!(
        left,
        [(false, 0), (true, 0)],
        "(MARS, return values left after BEGIN)"
    );
}
