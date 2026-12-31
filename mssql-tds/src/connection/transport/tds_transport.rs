// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! TdsTransport trait provides an abstraction over the transport layer for TDS communication.
//! This allows for different implementations (real network, mock for testing/fuzzing, etc.)

use crate::core::{CancelHandle, TdsResult};
use crate::io::reader_writer::NetworkWriter;
use crate::io::token_stream::{ParserContext, TdsTokenStreamReader};
use async_trait::async_trait;
use std::time::Duration;

/// TdsTransport abstracts the transport layer for TDS communication.
/// It combines token stream reading capabilities with writer access and reader management.
///
/// This trait is implemented by:
/// - `NetworkTransport` for real network communication
/// - `MockTransport` (in fuzzing mode) for testing without network I/O
#[async_trait]
pub(crate) trait TdsTransport: TdsTokenStreamReader + Send + Sync + std::fmt::Debug {
    /// Get a shared reference to the network writer.
    fn as_writer_ref(&self) -> &dyn NetworkWriter;

    /// Get a mutable reference to the network writer.
    /// Used to create packet writers for sending messages to the server.
    fn as_writer(&mut self) -> &mut dyn NetworkWriter;

    /// Reset the internal reader state.
    /// This should clear any buffered data and reset the reader position.
    fn reset_reader(&mut self);

    /// Get the configured packet size for this transport.
    #[allow(dead_code)]
    fn packet_size(&self) -> u32;

    /// Close the transport connection.
    /// This should cleanly shut down any underlying network connections and
    /// release every owner of them. If that shutdown fails, or this future is
    /// dropped before it finishes, the connection must still be released as by
    /// [`Self::abort_transport`].
    async fn close_transport(&mut self) -> TdsResult<()>;

    /// Drop the connection without a protocol or TLS shutdown.
    fn abort_transport(&mut self);

    /// Send an attention packet and drain the response to its acknowledgment
    /// with a timeout.
    ///
    /// This method implements the attention sending flow:
    /// 1. Send MT_ATTN (0x06) packet to the server
    /// 2. Wait for DONE token with ATTN (0x0020) status flag
    /// 3. If no acknowledgment within timeout, return error
    ///
    /// # Arguments
    ///
    /// * `context` - Parser state needed to decode row tokens left in the
    ///   cancelled response. Rows do not carry their own metadata, so the drain
    ///   cannot safely reach DONE_ATTN without it.
    /// * `timeout` - Maximum time for the whole flow, covering the send as well
    ///   as the wait. Writing the packet can itself stall on a peer that has
    ///   stopped reading, so implementations must not leave the send unbounded.
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - Attention acknowledged by server
    /// * `Ok(false)` - Timeout expired before the acknowledgement, either while
    ///   sending the attention or while waiting for the ACK
    /// * `Err(_)` - Error sending attention or reading response
    ///
    /// Only `Ok(true)` settles the cancellation: the response ended at
    /// DONE_ATTN and the stream is at a message boundary. Any other outcome
    /// leaves the request unsettled, whether the ATTENTION was never written,
    /// was never acknowledged, or (on `[MC-SMP]`) was acknowledged but its
    /// framing tail failed, so a later read could treat leftover bytes as the
    /// answer to a different request. Implementations must drop this
    /// transport's stream, not only mark it dead, because some requests send
    /// without checking liveness; that is why callers may ignore the return
    /// value. On `[MC-SMP]` the session is released, and the shared connection
    /// is retired too when the request may still run, its withdrawal was not
    /// validated, or unread state holds a fatal ERROR or DONE_SRVERROR
    /// (`retire_if_request_may_be_active`). DONE_ATTN alone therefore does not
    /// promise that sibling sessions survive.
    async fn send_attention_with_timeout(
        &mut self,
        context: &ParserContext,
        timeout: Duration,
    ) -> TdsResult<bool>;

    /// Probe whether the underlying connection is dead via a non-blocking socket
    /// poll. Returns `true` if dead, `false` if alive or unknown.
    ///
    /// Must not consume bytes or clear readiness that a pending read relies on:
    /// a forced liveness probe can run while results are still unread.
    /// Callers that only need the cached state must use [`connection_known_dead`].
    ///
    /// [`connection_known_dead`]: TdsTransport::connection_known_dead
    fn is_connection_dead(&self) -> bool;

    /// Returns the connection's last-known liveness status **without touching the
    /// socket**.
    ///
    /// Returns `true` once the connection has been explicitly closed or an I/O
    /// operation has observed it broken. Unlike [`is_connection_dead`], this is a
    /// cached read: it never reads from the socket, so it cannot consume
    /// in-flight data and is always safe to call regardless of connection state.
    ///
    /// A `false` result means the connection has not been observed dead; it may
    /// still have failed silently while idle, which idle connection resiliency
    /// detects and recovers on the next operation.
    ///
    /// [`is_connection_dead`]: TdsTransport::is_connection_dead
    fn connection_known_dead(&self) -> bool {
        false
    }

    /// Whether the current response's final packet has been framed, so the
    /// server will send nothing further for it.
    fn response_fully_received(&self) -> bool {
        false
    }

    /// Waits at most `wait` for the next token of the current response to be
    /// buffered whole, reading none of it, and returns whether it is one
    /// `wanted` accepts. The wait ending, or a cancellation, is not a failure
    /// and interrupts nothing. A transport that cannot tell returns `true`, so
    /// the caller reads on.
    #[cfg_attr(not(any(test, feature = "test-util", fuzzing)), allow(dead_code))]
    async fn wanted_token_within(
        &mut self,
        _wait: Duration,
        _cancel_handle: Option<&CancelHandle>,
        _wanted: fn(u8) -> bool,
    ) -> TdsResult<bool> {
        Ok(true)
    }

    /// Marks this session/transport as known-dead so [`connection_known_dead`]
    /// reports `true` without touching the socket, preventing reuse on a later
    /// pool checkout.
    ///
    /// [`connection_known_dead`]: TdsTransport::connection_known_dead
    fn mark_known_dead(&mut self) {}

    /// Marks the physical connection broken without touching the socket, as
    /// when a fatal server error (severity/class ≥ 20) or `DONE_SRVERROR` is
    /// observed on a still-open socket.
    ///
    /// On a direct transport this matches [`mark_known_dead`]; on a multiplexed
    /// `[MC-SMP]` transport it also retires the shared physical connection so
    /// sibling sessions cannot keep sending while SQL Server closes the socket.
    ///
    /// [`mark_known_dead`]: TdsTransport::mark_known_dead
    fn mark_connection_broken(&mut self) {
        self.mark_known_dead();
    }

    /// When the end-of-message packet of the last complete server response was
    /// read, or `None` while this transport is not recording it.
    fn last_response_at(&self) -> Option<std::time::Instant> {
        None
    }

    /// Sets [`last_response_at`] to `at` and keeps it at the latest complete
    /// response from then on. Off until called, so a client that never
    /// consults it reads no clock per response.
    ///
    /// [`last_response_at`]: TdsTransport::last_response_at
    fn restart_response_clock(&mut self, _at: std::time::Instant) {}
}
