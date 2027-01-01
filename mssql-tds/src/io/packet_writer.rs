// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::reader_writer::NetworkWriter;
use crate::core::{CancelHandle, TdsResult};
use crate::error::Error::{OperationCancelledError, TimeoutError};
use crate::error::TimeoutErrorType;
use crate::message::messages::{PacketStatusFlags, PacketType, ResetConnectionMode};
use byteorder::{BigEndian, WriteBytesExt};
use std::io::Cursor;
use std::time::Duration;
use tokio::time::Instant;
use tracing::event;

/// Optimized batch write operations with manual overflow control.
/// Use this for performance-critical code paths where you can batch multiple writes.
pub(crate) trait TdsPacketWriterUnchecked {
    /// Writes an i16 without checking overflow (caller must ensure space)
    fn write_i16_unchecked(&mut self, value: i16);

    /// Writes a byte without checking overflow (caller must ensure space)
    fn write_byte_unchecked(&mut self, value: u8);

    /// Writes an i32 without checking overflow (caller must ensure space)
    fn write_i32_unchecked(&mut self, value: i32);

    /// Writes a u16 without checking overflow (caller must ensure space)
    fn write_u16_unchecked(&mut self, value: u16);

    /// Writes an i64 without checking overflow (caller must ensure space)
    fn write_i64_unchecked(&mut self, value: i64);

    /// Writes a f64 without checking overflow (caller must ensure space)
    fn write_f64_unchecked(&mut self, value: f64);

    /// Checks if there's enough space for n bytes in the current packet.
    /// Returns true if space is available, false otherwise.
    ///
    /// If true: caller can use write_*_unchecked methods
    /// If false: caller should use async write APIs
    fn has_space(&self, bytes: usize) -> bool;

    /// Manually check and handle overflow after a batch of unchecked writes
    async fn check_overflow(&mut self) -> TdsResult<()>;
}

// This trait is statically dispatched: native async methods avoid allocating a
// boxed future for every primitive written to a packet.
pub(crate) trait TdsPacketWriter {
    /// Writes a byte to the buffer.
    async fn write_byte_async(&mut self, value: u8) -> TdsResult<()>;

    /// Writes an i16 value in little-endian format.
    async fn write_i16_async(&mut self, value: i16) -> TdsResult<()>;

    /// Writes a u16 value in little-endian format.
    async fn write_u16_async(&mut self, value: u16) -> TdsResult<()>;

    /// Writes an i32 value in little-endian format.
    async fn write_i32_async(&mut self, value: i32) -> TdsResult<()>;

    /// Writes a u32 value in little-endian format.
    async fn write_u32_async(&mut self, value: u32) -> TdsResult<()>;

    /// Writes an i64 value in little-endian format.
    async fn write_i64_async(&mut self, value: i64) -> TdsResult<()>;

    /// Writes a u64 value in little-endian format.
    async fn write_u64_async(&mut self, value: u64) -> TdsResult<()>;

    /// Writes an i16 value in big-endian format.
    async fn write_i16_be_async(&mut self, value: i16) -> TdsResult<()>;

    /// Writes an i32 value in big-endian format.
    async fn write_i32_be_async(&mut self, value: i32) -> TdsResult<()>;

    /// Writes a string in Unicode (UTF-16LE) format.
    async fn write_string_unicode_async(&mut self, value: &str) -> TdsResult<()>;

    /// Writes raw bytes to the buffer.
    async fn write_async(&mut self, content: &[u8]) -> TdsResult<()>;

    /// Writes an i32 value at a specific index in the buffer.
    #[allow(dead_code)] // used in tests
    fn write_i32_at_index(&mut self, index: usize, value: i32);

    /// Finalizes the packet writer, sending any remaining data in the buffer.
    async fn finalize(&mut self) -> TdsResult<()>;
}

/// A packet writer that writes data to a buffer and if needed flushes it to the network as needed.
///
pub struct PacketWriter<'a> {
    packet_type: PacketType,
    network_writer: &'a mut dyn NetworkWriter,
    max_payload_size: usize,
    packet_id: u8,
    payload_cursor: Cursor<Vec<u8>>,
    packet_size: usize,
    is_first_packet: bool, // Note: Cannot just use packet_id because its value can rollover.
    /// A send was polled but has not completed successfully. Further writes
    /// would append to a potentially partial packet or TLS record.
    send_incomplete: bool,
    send_attempted: bool,
    /// Whether the final packet of this message reached the network. Set with
    /// the flush rather than after the checks that
    /// follow it, so a budget expiry on the last packet cannot make a message the
    /// server holds in full look incomplete.
    message_complete: bool,
    start_time: Instant,
    max_timeout_sec: Option<u32>,
    operation_deadline: Option<Instant>,
    cancel_handle: Option<CancelHandle>,
    /// Connection-reset request to set on the first packet of this message.
    /// Only honored for SQL Batch, RPC, and Transaction Manager messages.
    reset_mode: ResetConnectionMode,
    /// Whether the server is still owed an End-Of-Message packet for the
    /// current message. A non-final flush sets it; sending the final packet
    /// clears it. This lets `finalize` emit a trailing EOM packet even when the
    /// payload ended exactly on a packet boundary, leaving the buffer empty
    /// (issue #73).
    eom_pending: bool,
    /// Whether any value written into this message lost a character to the
    /// target collation's code page. Set by the narrow string serializers and
    /// read by the send site once the message is built, so `mssql-odbc` can
    /// report SQLSTATE `01000` under `SQL_COPT_SS_WARN_ON_CP_ERROR`. Carried
    /// across [`PacketWriter::suspend`] so a data-at-execution message that
    /// spans several calls does not forget a loss from an earlier one.
    code_page_conversion_loss: bool,
}

/// Owned, detached state of an in-progress outgoing message, produced by
/// [`PacketWriter::suspend`] and consumed by [`PacketWriter::resume`]. Holds
/// every field of [`PacketWriter`] except the borrowed network writer and
/// `start_time`, allowing a partially-written message to be parked as owned
/// state between calls. `start_time` is intentionally not preserved:
/// [`resume`](PacketWriter::resume) always starts a fresh wall-clock write
/// timeout budget rather than restoring the suspended one — see `resume`'s
/// doc comment.
#[derive(Debug)]
pub(crate) struct SuspendedMessage {
    packet_type: PacketType,
    max_payload_size: usize,
    packet_id: u8,
    payload_cursor: Cursor<Vec<u8>>,
    packet_size: usize,
    is_first_packet: bool,
    send_incomplete: bool,
    send_attempted: bool,
    message_complete: bool,
    max_timeout_sec: Option<u32>,
    cancel_handle: Option<CancelHandle>,
    reset_mode: ResetConnectionMode,
    eom_pending: bool,
    code_page_conversion_loss: bool,
}

impl SuspendedMessage {
    pub(crate) fn check_cancellation(&self) -> TdsResult<()> {
        if self.cancel_handle.as_ref().is_some_and(|handle| {
            handle.has_settlement_budget() && handle.cancel_token.is_cancelled()
        }) {
            Err(OperationCancelledError("Request was cancelled".to_string()))
        } else {
            Ok(())
        }
    }

    pub(crate) fn cancellation_deadline(&self) -> Option<tokio::time::Instant> {
        self.cancel_handle
            .as_ref()
            .and_then(CancelHandle::configured_settlement_deadline)
    }

    /// A polled send may have written bytes even if cancellation prevented it
    /// from completing. False proves the server never saw this message.
    pub(crate) fn send_attempted(&self) -> bool {
        self.send_attempted
    }

    /// An interrupted send may have written only part of a packet, even when
    /// earlier packets completed. Neither IGNORE nor attention can repair it.
    pub(crate) fn send_incomplete(&self) -> bool {
        self.send_incomplete
    }

    /// No send was polled, so abandoning locally cannot strand server bytes.
    pub(crate) fn nothing_sent(&self) -> bool {
        !self.send_attempted
    }

    /// `true` when the final packet reached the network, so the server holds the
    /// whole request and will answer it. Such a message cannot be withdrawn: an
    /// `EOM | IGNORE` would open a second one rather than retract this one.
    pub(crate) fn message_complete(&self) -> bool {
        self.message_complete
    }

    /// Replaces the write timeout this message inherited from the request that
    /// opened it.
    ///
    /// Withdrawing a request must be bounded even when the request itself was
    /// not, so the retraction paths swap in their own budget rather than
    /// resuming under `None`.
    pub(crate) fn with_write_timeout(mut self, max_timeout_sec: Option<u32>) -> Self {
        self.max_timeout_sec = max_timeout_sec;
        self
    }

    /// Detaches the request's cancellation from this message.
    ///
    /// A retraction runs *because* the request is already over. Letting the
    /// caller's cancel abort it too would strand the half-sent message the
    /// retraction exists to withdraw.
    pub(crate) fn without_cancellation(mut self) -> Self {
        self.cancel_handle = None;
        self
    }

    /// The RESETCONNECTION mode this message took from the connection.
    pub(crate) fn reset_mode(&self) -> ResetConnectionMode {
        self.reset_mode
    }

    /// Whether any value written into this message was written with a
    /// substituted character. See
    /// [`PacketWriter::note_code_page_conversion_loss`].
    pub(crate) fn code_page_conversion_loss(&self) -> bool {
        self.code_page_conversion_loss
    }

    /// Discards an unsent message, returning any RESETCONNECTION request it was
    /// carrying to `network_writer`.
    ///
    /// [`PacketWriter::new`] consumes the connection's pending reset bit so it
    /// applies to exactly one message. Dropping a message that never reached the
    /// network would therefore swallow the reset: the transport no longer holds
    /// it, the request that would have carried it is gone, and the pool's
    /// `reset_pending` would stay true forever. Re-arming puts the bit back on
    /// the connection so the next request carries it instead.
    pub(crate) fn abandon(self, network_writer: &mut dyn NetworkWriter) {
        if self.reset_mode != ResetConnectionMode::None {
            network_writer.set_reset_mode(self.reset_mode);
        }
    }
}

const TDS_PACKET_HEADER_SIZE: usize = 8;

impl<'a> PacketWriter<'a> {
    pub(crate) fn set_operation_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.operation_deadline = deadline.map(Instant::from_std);
    }

    pub(crate) fn set_tokio_operation_deadline(&mut self, deadline: Option<Instant>) {
        self.operation_deadline = deadline;
    }

    pub(crate) const PACKET_HEADER_SIZE: usize = TDS_PACKET_HEADER_SIZE;

    pub(crate) fn new(
        packet_type: PacketType,
        network_writer: &'a mut dyn NetworkWriter,
        timeout: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> PacketWriter<'a> {
        let packet_size: usize = network_writer.packet_size() as usize;
        // Add additional space for the numeric types.
        let buffer: Vec<u8> = Vec::with_capacity(packet_size + size_of::<u64>());
        let mut buffer_cursor = Cursor::new(buffer);

        // Position the cursor at the end of the header. The header will be populated later.
        buffer_cursor.set_position(Self::PACKET_HEADER_SIZE as u64);

        // Normalise 0 → None (infinite timeout)
        let effective_timeout = timeout.filter(|&t| t > 0);

        // A connection reset may only be requested on the first packet of a
        // SQL Batch, RPC, or Transaction Manager message (MS-TDS 2.2.3.1.2).
        // Consume (and clear) any pending request from the connection so that
        // it applies to exactly one message.
        let reset_mode = match packet_type {
            PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager => {
                network_writer.take_reset_mode()
            }
            _ => ResetConnectionMode::None,
        };

        PacketWriter {
            packet_type,
            network_writer,
            max_payload_size: packet_size - (Self::PACKET_HEADER_SIZE),
            packet_id: 1,
            payload_cursor: buffer_cursor,
            packet_size,
            is_first_packet: true,
            send_incomplete: false,
            send_attempted: false,
            message_complete: false,
            start_time: Instant::now(),
            max_timeout_sec: effective_timeout,
            operation_deadline: None,
            cancel_handle: cancel_handle.map(|handle| handle.child_handle()),
            reset_mode,
            eom_pending: false,
            code_page_conversion_loss: false,
        }
    }

    /// Records that a value written into this message lost at least one
    /// character to the target collation's code page.
    ///
    /// Sticky for the life of the message: one substituted character is enough
    /// to warrant the diagnostic, and the send site reads the flag once, after
    /// the whole message is built.
    pub(crate) fn note_code_page_conversion_loss(&mut self) {
        self.code_page_conversion_loss = true;
    }

    /// Whether any value in this message was written with a substituted
    /// character. See [`Self::note_code_page_conversion_loss`].
    pub(crate) fn code_page_conversion_loss(&self) -> bool {
        self.code_page_conversion_loss
    }

    /// Detaches this writer's in-progress message state from the borrowed
    /// network writer so it can be parked as owned state (e.g. on the TDS
    /// client) across `await` points and multiple public calls, then later
    /// reattached with [`resume`](Self::resume).
    ///
    /// This is the enabling primitive for incremental (streamed) PLP parameter
    /// writes: the RPC header and any fully-materialized parameters are written
    /// eagerly, then the message is suspended while the caller streams parameter
    /// chunks one call at a time, resuming for each chunk and the final
    /// terminator + `finalize`.
    ///
    /// The timeout budget (`start_time`) and packet accounting (`packet_id`,
    /// `is_first_packet`, `eom_pending`, buffered payload) are preserved so the
    /// resumed message behaves as one continuous send, except `start_time`
    /// itself: [`resume`](Self::resume) always takes a fresh timestamp instead
    /// of restoring the suspended one (see its doc comment), so it is not
    /// carried in [`SuspendedMessage`].
    pub(crate) fn suspend(mut self) -> SuspendedMessage {
        self.take_message()
    }

    /// [`suspend`](Self::suspend) for a writer reachable only by reference.
    /// Leaves the writer without a message; it must not be used again.
    pub(crate) fn take_message(&mut self) -> SuspendedMessage {
        SuspendedMessage {
            packet_type: self.packet_type,
            max_payload_size: self.max_payload_size,
            packet_id: self.packet_id,
            payload_cursor: std::mem::take(&mut self.payload_cursor),
            packet_size: self.packet_size,
            is_first_packet: self.is_first_packet,
            send_incomplete: self.send_incomplete,
            send_attempted: self.send_attempted,
            message_complete: self.message_complete,
            max_timeout_sec: self.max_timeout_sec,
            cancel_handle: self.cancel_handle.take(),
            reset_mode: self.reset_mode,
            eom_pending: self.eom_pending,
            code_page_conversion_loss: self.code_page_conversion_loss,
        }
    }

    /// Reattaches a previously [`suspend`](Self::suspend)ed message to a network
    /// writer, restoring all packet/timeout accounting so writing can continue
    /// exactly where it left off. `start_time` is refreshed to the moment of
    /// resumption (it is not part of [`SuspendedMessage`]): each call that
    /// resumes a message is a fresh write operation with its own budget for the
    /// hard wall-clock write timeout, mirroring msodbcsql's per-`SQLPutData`
    /// timeout refresh — application think-time between chunks must not count
    /// against a single deadline set when the message was first opened.
    pub(crate) fn resume(
        state: SuspendedMessage,
        network_writer: &'a mut dyn NetworkWriter,
    ) -> PacketWriter<'a> {
        PacketWriter {
            packet_type: state.packet_type,
            network_writer,
            max_payload_size: state.max_payload_size,
            packet_id: state.packet_id,
            payload_cursor: state.payload_cursor,
            packet_size: state.packet_size,
            is_first_packet: state.is_first_packet,
            send_incomplete: state.send_incomplete,
            send_attempted: state.send_attempted,
            message_complete: state.message_complete,
            start_time: Instant::now(),
            max_timeout_sec: state.max_timeout_sec,
            operation_deadline: None,
            cancel_handle: state.cancel_handle,
            reset_mode: state.reset_mode,
            eom_pending: state.eom_pending,
            code_page_conversion_loss: state.code_page_conversion_loss,
        }
    }

    /// Terminates the current message with an EOM | IGNORE packet, telling the
    /// server to discard everything it has received for it (MS-TDS 2.2.3.1.2).
    ///
    /// Only meaningful once at least one packet of the message has been sent —
    /// an unsent message is abandoned by dropping the writer. The server still
    /// answers an ignored message with a DONE token, which the caller must
    /// consume before reusing the connection.
    pub(crate) async fn cancel_current_message(&mut self) -> TdsResult<()> {
        // The server discards an ignored message whole, so the caller re-arms the
        // reset instead. Cleared explicitly because a message that failed before
        // its first packet was accounted for still reports `is_first_packet`, and
        // the header builder would then hand the bit to the ignore packet.
        self.reset_mode = ResetConnectionMode::None;
        self.populate_header_and_send(true, true).await
    }

    /// Sends the message as one header-only packet, for a message type that
    /// carries no data, such as ATTENTION (MS-TDS 2.2.3.1.1).
    /// [`TdsPacketWriter::finalize`] sends nothing for a message without data.
    pub(crate) async fn finalize_without_data(&mut self) -> TdsResult<()> {
        debug_assert!(self.is_first_packet && self.position() == 0);
        self.populate_header_and_send(true, false).await
    }

    pub(crate) fn position(&self) -> i32 {
        (self.payload_cursor.position() - Self::PACKET_HEADER_SIZE as u64) as i32
    }

    /// Appends bytes the caller has proven end strictly before the packet
    /// boundary (`has_space(len + 1)` for the whole run). Under that bound
    /// every async writer would also have skipped its flush, so not awaiting
    /// here cannot drop a send, cancellation check or EOM transition.
    pub(crate) fn write_bytes_within_packet(&mut self, bytes: &[u8]) {
        debug_assert!(self.has_space(bytes.len() + 1));
        let _ = std::io::Write::write_all(&mut self.payload_cursor, bytes);
    }

    /// Discards what [`Self::write_bytes_within_packet`] appended since
    /// `position`. Those writes cannot flush, so the buffer is the only state
    /// they changed.
    pub(crate) fn rewind_within_packet(&mut self, position: i32) {
        debug_assert!((0..=self.position()).contains(&position));
        let at = Self::PACKET_HEADER_SIZE + position as usize;
        self.payload_cursor.get_mut().truncate(at);
        self.payload_cursor.set_position(at as u64);
    }

    pub(crate) async fn write_fixed_bytes(&mut self, bytes: &[u8]) -> TdsResult<()> {
        // Keep exact-boundary sends on the ordinary overflow/cancellation path.
        if self.has_space(bytes.len() + 1) {
            std::io::Write::write_all(&mut self.payload_cursor, bytes)?;
        } else {
            for &byte in bytes {
                self.write_byte_async(byte).await?;
            }
        }
        Ok(())
    }

    async fn handle_overflow_if_needed(&mut self) -> TdsResult<()> {
        // If the payload size is greater than the max payload size, send the packet.
        if self.position() >= (self.max_payload_size as i32) {
            self.populate_header_and_send(false, false).await?;

            let current_position = self.payload_cursor.position();
            let overflow_length = current_position as usize - self.packet_size;

            // Copy from the overflow buffer to the beginning of the buffer and reset the cursor.
            let original_buffer = self.payload_cursor.get_mut();

            // We have written beyond the packet size, so we need to copy the overflow data to the beginning of the buffer to the packet start.
            original_buffer.copy_within(
                self.packet_size..self.packet_size + overflow_length,
                Self::PACKET_HEADER_SIZE,
            );
            // Position cursor at the end of the copied overflow data
            self.payload_cursor
                .set_position((Self::PACKET_HEADER_SIZE + overflow_length) as u64);
        }
        Ok(())
    }

    /// Records wire-visible accounting for a packet that has been sent or
    /// atomically committed (MC-SMP 3.1.4.3). Shared between normal completion,
    /// expiry/cancellation after commit, and drop reconciliation so every exit
    /// leaves `PacketWriter` and `NetworkWriter` consistent.
    fn account_committed_packet(
        &mut self,
        is_last_packet: bool,
        is_ignore_packet: bool,
        reset_mode: ResetConnectionMode,
    ) {
        self.send_attempted = true;
        self.send_incomplete = false;
        // Set before anything that can fail later: once these bytes are on the
        // wire the server is mid-message, whatever the caller returns.
        self.message_complete = is_last_packet && !is_ignore_packet;

        // The header just written reached the wire, so any reset bit it carried
        // is now the server's to acknowledge. An ignore packet asks the server
        // to discard the message, so it is deliberately not recorded — treating
        // it as carrying the reset could condemn a healthy session.
        //
        // Not recording is not enough on its own for a multi-packet message:
        // packet #1 already recorded the dispatch, a later ignore packet does not
        // undo it, and the server discards the whole message with the reset in
        // it. Callers of `cancel_current_message` must hand the bit back —
        // `TdsClient::rearm_withdrawn_reset` does so for both withdrawal paths.
        if reset_mode != ResetConnectionMode::None && !is_ignore_packet {
            self.network_writer.note_reset_dispatched();
        }

        self.is_first_packet = false;
        self.packet_id = self.packet_id.wrapping_add(1);
        // A non-final flush leaves the message unterminated; a final packet
        // terminates it. `finalize` uses this to know whether it still needs to
        // send a trailing EOM packet when the buffer ends empty.
        self.eom_pending = !is_last_packet;
    }

    /// Builds and sends a packet based on the current payload and the state of the message.
    ///
    /// # Arguments
    ///
    /// * `is_last_packet` - Flag indicating that this is the last packet of the current message.
    /// * `is_ignore_packet` - Flag indicating that the current message should be ignored by the
    ///   server. If this flag is set to true, the `is_last_packet` flag also must be set to true
    ///   as specified by the TDS protocol.
    async fn populate_header_and_send(
        &mut self,
        is_last_packet: bool,
        is_ignore_packet: bool,
    ) -> TdsResult<()> {
        struct AtomicSendGuard<'w, 'a> {
            writer: &'w mut PacketWriter<'a>,
            is_last_packet: bool,
            is_ignore_packet: bool,
            reset_mode: ResetConnectionMode,
            saved_position: u64,
            active: bool,
        }

        impl Drop for AtomicSendGuard<'_, '_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                if self.writer.network_writer.take_last_send_committed() {
                    self.writer.account_committed_packet(
                        self.is_last_packet,
                        self.is_ignore_packet,
                        self.reset_mode,
                    );
                } else {
                    self.writer.payload_cursor.set_position(self.saved_position);
                }
            }
        }

        // If the ignore bit is set, it must be the end of the message per the protocol.
        assert!(is_last_packet || !is_ignore_packet);

        // Record the position of the packet payload. An ignore packet carries no
        // payload at all — whatever was buffered is discarded rather than
        // flushed — but it is still a packet, and the header's Length field
        // counts the header itself (MS-TDS 2.2.3.1), so it measures
        // PACKET_HEADER_SIZE rather than zero.
        let saved_position = match is_ignore_packet {
            true => Self::PACKET_HEADER_SIZE as u64,
            false => self.payload_cursor.position(),
        };

        let packet_length = match saved_position as usize > self.packet_size {
            true => self.packet_size,
            false => saved_position as usize,
        };

        // Position at the header start and start writing the header.
        self.payload_cursor.set_position(0);
        // The connection-reset bit (if any) is only valid on the first packet
        // of the message.
        let reset_mode = match self.is_first_packet {
            true => self.reset_mode,
            false => ResetConnectionMode::None,
        };
        let _ = Self::build_header(
            &mut self.payload_cursor,
            packet_length,
            self.packet_type,
            self.packet_id,
            is_last_packet,
            is_ignore_packet,
            reset_mode,
        );

        let handle = self.cancel_handle.as_ref();
        if handle.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            self.payload_cursor.set_position(saved_position);
            return Err(OperationCancelledError("Request was cancelled".to_string()));
        }
        let deadline = self
            .max_timeout_sec
            .map(|seconds| self.start_time + Duration::from_secs(u64::from(seconds)));
        let deadline = match (deadline, self.operation_deadline) {
            (Some(write), Some(operation)) => Some(write.min(operation)),
            (write, operation) => write.or(operation),
        };
        // The timer driver may not have observed expiry during synchronous work.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.payload_cursor.set_position(saved_position);
            return Err(TimeoutError(TimeoutErrorType::String(
                "Timeout expired".to_string(),
            )));
        }
        // MC-SMP 3.1.4.3: the multiplexer writes a committed DATA frame whole, so
        // a dropped send leaves the packet either fully committed or never sent.
        let atomic = self.network_writer.atomic_packet_sends();
        let elapsed = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        let mut cancelled = false;
        if atomic {
            self.network_writer.begin_packet_send();
            let mut guard = AtomicSendGuard {
                writer: self,
                is_last_packet,
                is_ignore_packet,
                reset_mode,
                saved_position,
                active: true,
            };
            let (outcome, local) = {
                let writer = &mut *guard.writer;
                let data_slice = &writer.payload_cursor.get_ref().as_slice()[..packet_length];
                let handle = writer.cancel_handle.as_ref();
                let send_data_fut = writer.network_writer.send_bounded(
                    data_slice,
                    deadline,
                    is_ignore_packet.then_some(deadline).flatten(),
                    handle,
                );
                // Neither expiry nor cancellation waits for the packet: a committed
                // frame goes out regardless, and an uncommitted one must not. A
                // cancellation seen before the send is polled again wins, even if the
                // credit it waited for came with it.
                let sent = async {
                    match handle {
                        Some(handle) => tokio::select! {
                            biased;
                            () = handle.cancel_token.cancelled() => None,
                            sent = send_data_fut => Some(sent),
                        },
                        None => Some(send_data_fut.await),
                    }
                };
                // `local` marks this writer's own expiry or cancellation. A failure the
                // send reports, such as the timeout an aborted driver gives every frame it
                // still holds, means the packet may never be written.
                tokio::select! {
                    biased;
                    () = elapsed => (Err(TimeoutError(TimeoutErrorType::String(
                        "Timeout expired".to_string(),
                    ))), true),
                    sent = sent => match sent {
                        Some(result) => (result, false),
                        None => (
                            Err(OperationCancelledError("Request was cancelled".to_string())),
                            true,
                        ),
                    },
                }
            };
            guard.active = false;
            drop(guard);
            let committed = self.network_writer.take_last_send_committed() || outcome.is_ok();
            match outcome {
                Ok(()) => {}
                // Accounted below, where the expiry check reports it.
                Err(TimeoutError(_)) if committed && local => {}
                Err(OperationCancelledError(_)) if committed && local => cancelled = true,
                Err(error) => {
                    self.send_attempted |= committed;
                    if !committed {
                        self.payload_cursor.set_position(saved_position);
                    }
                    return Err(error);
                }
            }
        } else {
            let data_slice = &self.payload_cursor.get_ref().as_slice()[..packet_length];
            let send_data_fut = async {
                self.send_attempted = true;
                self.send_incomplete = true;
                self.network_writer.send(data_slice).await
            };
            if let Some(handle) = handle
                && handle.has_settlement_budget()
            {
                tokio::pin!(send_data_fut);
                tokio::select! {
                    biased;
                    () = elapsed => {
                        // The write may have stopped inside a packet or TLS record.
                        // Keep send_incomplete set so the caller retires the stream.
                        return Err(TimeoutError(TimeoutErrorType::String(
                            "Timeout expired".to_string(),
                        )));
                    }
                    result = &mut send_data_fut => result?,
                    () = handle.cancel_token.cancelled() => {
                        cancelled = true;
                        // Finish the same packet/TLS record within both deadlines.
                        // On expiry send_incomplete stays set: no further write is safe.
                        let cancellation_deadline =
                            handle.settlement_deadline(std::time::Duration::ZERO);
                        let completion_deadline = deadline
                            .map_or(cancellation_deadline, |request| request.min(cancellation_deadline));
                        tokio::time::timeout_at(
                            completion_deadline,
                            &mut send_data_fut,
                        ).await.map_err(|_| OperationCancelledError(
                            "Cancellation timed out completing the current packet".to_string(),
                        ))??;
                    }
                }
            } else if deadline.is_some() {
                tokio::select! {
                    biased;
                    () = elapsed => return Err(TimeoutError(TimeoutErrorType::String(
                        "Timeout expired".to_string(),
                    ))),
                    result = CancelHandle::run_until_cancelled(handle, send_data_fut) => result?,
                }
            } else {
                CancelHandle::run_until_cancelled(handle, send_data_fut).await?;
            }
        }
        let was_first_packet = self.is_first_packet;
        self.account_committed_packet(is_last_packet, is_ignore_packet, reset_mode);

        // A ready send wins the race; account for its bytes before reporting expiry.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(TimeoutError(TimeoutErrorType::String(
                "Timeout expired".to_string(),
            )));
        }

        event!(
            tracing::Level::DEBUG,
            "Sending packet of size: {:?}",
            packet_length
        );
        use pretty_hex::PrettyHex;
        let data_slice = &self.payload_cursor.get_ref().as_slice()[..packet_length];
        event!(
            tracing::Level::DEBUG,
            "Packet content: {:?}",
            data_slice.hex_dump()
        );

        // Invoke the first-packet callback if needed.
        if was_first_packet {
            self.packet_type
                .first_packet_callback(self.network_writer)
                .await?;
        }

        // Restore the cursor position.
        self.payload_cursor.set_position(saved_position);
        // On atomic packet sends where `send_bounded` keeps cancellation
        // precommit-only (`Round-20 #2`), a cancellation triggered during
        // `poll_flush` returns `Ok(())` so `account_committed_packet` above
        // records EOM/packet_id first; surface cancellation right here.
        if cancelled
            || (atomic
                && self
                    .cancel_handle
                    .as_ref()
                    .is_some_and(|h| h.cancel_token.is_cancelled()))
        {
            return Err(OperationCancelledError("Request was cancelled".to_string()));
        }
        Ok(())
    }

    /// Encodes an 8-byte TDS packet header (`MS-TDS 2.2.3.1`) onto the stack.
    pub(crate) fn header_bytes(
        packet_type: u8,
        packet_length: usize,
        packet_id: u8,
        is_last_packet: bool,
        is_ignore_packet: bool,
        reset_mode: ResetConnectionMode,
    ) -> [u8; TDS_PACKET_HEADER_SIZE] {
        let mut status = match is_last_packet {
            true => match is_ignore_packet {
                true => PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
                false => PacketStatusFlags::Eom as u8,
            },
            false => PacketStatusFlags::Normal as u8,
        };

        // RESETCONNECTION (0x08) and RESETCONNECTIONSKIPTRAN (0x10) are mutually
        // exclusive (MS-TDS 2.2.3.1.2); the caller guarantees this is only set
        // on the first packet of a Batch/RPC/Transaction Manager message.
        status |= u8::from(reset_mode);

        let len = (packet_length as u16).to_be_bytes();
        [packet_type, status, len[0], len[1], 0, 0, packet_id, 0]
    }

    /// Encodes the header-only TDS `ATTENTION` packet (`MS-TDS 2.2.1.7`).
    pub(crate) fn attention_header() -> [u8; TDS_PACKET_HEADER_SIZE] {
        Self::header_bytes(
            PacketType::Attention as u8,
            Self::PACKET_HEADER_SIZE,
            1,
            true,
            false,
            ResetConnectionMode::None,
        )
    }

    pub(crate) fn build_header<W: WriteBytesExt>(
        writer: &mut W,
        packet_length: usize,
        packet_type: PacketType,
        packet_id: u8,
        is_last_packet: bool,
        is_ignore_packet: bool,
        reset_mode: ResetConnectionMode,
    ) -> TdsResult<()> {
        let header = Self::header_bytes(
            packet_type as u8,
            packet_length,
            packet_id,
            is_last_packet,
            is_ignore_packet,
            reset_mode,
        );
        Ok(writer.write_all(&header)?)
    }

    #[cfg(test)]
    pub(crate) fn get_cursor(&self) -> &Cursor<Vec<u8>> {
        &self.payload_cursor
    }
}

impl TdsPacketWriter for PacketWriter<'_> {
    async fn finalize(&mut self) -> TdsResult<()> {
        // Send a final EOM packet when there is buffered payload, or when the
        // server is still owed an EOM after a non-final flush. The latter
        // happens when the payload ends exactly on a packet boundary, leaving
        // the buffer empty after the flush (issue #73). `populate_header_and_send`
        // clears `eom_pending` once the EOM packet goes out.
        if self.payload_cursor.position() > Self::PACKET_HEADER_SIZE as u64 || self.eom_pending {
            self.populate_header_and_send(true, false).await?;
            self.payload_cursor
                .set_position(Self::PACKET_HEADER_SIZE as u64);
        }
        Ok(())
    }

    /// Writes a byte to the buffer.
    async fn write_byte_async(&mut self, value: u8) -> TdsResult<()> {
        let _ = WriteBytesExt::write_u8(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_i16_async(&mut self, value: i16) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_i16::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_u16_async(&mut self, value: u16) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_u16::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_i32_async(&mut self, value: i32) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_i32::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_u32_async(&mut self, value: u32) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_u32::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_i64_async(&mut self, value: i64) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_i64::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_u64_async(&mut self, value: u64) -> TdsResult<()> {
        let _ =
            WriteBytesExt::write_u64::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_i16_be_async(&mut self, value: i16) -> TdsResult<()> {
        let _ = WriteBytesExt::write_i16::<BigEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_i32_be_async(&mut self, value: i32) -> TdsResult<()> {
        let _ = WriteBytesExt::write_i32::<BigEndian>(&mut self.payload_cursor, value);
        self.handle_overflow_if_needed().await
    }

    async fn write_string_unicode_async(&mut self, value: &str) -> TdsResult<()> {
        // A packet boundary may split a surrogate pair, or a code unit at an
        // odd boundary.
        let mut units = Utf16Units::new(value);

        loop {
            let packet_space_left = self.max_payload_size - self.position() as usize;

            // How many u16 units can we write? (each u16 = 2 bytes)
            let u16_units_available = packet_space_left / 2;

            if u16_units_available == 0 {
                // Check if we have exactly 1 byte left - we can write the low byte of next u16
                if packet_space_left == 1 {
                    if let Some(unit) = units.next_unit() {
                        let [low, high] = unit.to_le_bytes();
                        // Write the low byte of the u16
                        self.write_byte_async(low).await?;
                        // After flush, write the high byte
                        self.write_byte_async(high).await?;
                        continue;
                    } else {
                        // No more characters to write
                        return Ok(());
                    }
                }
                // No space left, flush and continue
                self.populate_header_and_send(false, false).await?;
                self.payload_cursor
                    .set_position(Self::PACKET_HEADER_SIZE as u64);
                continue;
            }

            let units_written = units.write_le(&mut self.payload_cursor, u16_units_available);
            if units_written > 0 {
                self.check_overflow().await?;
            }
            if units_written < u16_units_available {
                return Ok(());
            }
        }
    }

    async fn write_async(&mut self, content: &[u8]) -> TdsResult<()> {
        // Write in chunks of packet size using an iterative approach
        // to avoid stack overflow with large data.
        let mut remaining = content;

        while !remaining.is_empty() {
            let packet_space_left = self.max_payload_size - self.position() as usize;

            if packet_space_left < remaining.len() {
                // Fill the current packet and flush.
                let chunk = &remaining[..packet_space_left];
                let _ = std::io::Write::write_all(&mut self.payload_cursor, chunk);
                self.populate_header_and_send(false, false).await?;
                self.payload_cursor
                    .set_position(Self::PACKET_HEADER_SIZE as u64);
                remaining = &remaining[packet_space_left..];
            } else {
                // All remaining data fits in current packet
                let _ = std::io::Write::write_all(&mut self.payload_cursor, remaining);
                break;
            }
        }
        Ok(())
    }

    fn write_i32_at_index(&mut self, index: usize, value: i32) {
        let position = self.payload_cursor.position();
        self.payload_cursor
            .set_position((Self::PACKET_HEADER_SIZE + index) as u64);
        let _ =
            WriteBytesExt::write_i32::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
        self.payload_cursor.set_position(position);
    }
}

// Implement the unchecked write trait separately for optimized batch operations
impl TdsPacketWriterUnchecked for PacketWriter<'_> {
    fn write_byte_unchecked(&mut self, value: u8) {
        let _ = WriteBytesExt::write_u8(&mut self.payload_cursor, value);
    }

    fn write_i32_unchecked(&mut self, value: i32) {
        let _ =
            WriteBytesExt::write_i32::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
    }

    fn write_u16_unchecked(&mut self, value: u16) {
        let _ =
            WriteBytesExt::write_u16::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
    }

    fn write_i16_unchecked(&mut self, value: i16) {
        let _ =
            WriteBytesExt::write_i16::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
    }

    fn write_i64_unchecked(&mut self, value: i64) {
        let _ =
            WriteBytesExt::write_i64::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
    }

    fn write_f64_unchecked(&mut self, value: f64) {
        let _ =
            WriteBytesExt::write_f64::<byteorder::LittleEndian>(&mut self.payload_cursor, value);
    }

    fn has_space(&self, bytes_count: usize) -> bool {
        // Check if there's space left in the current packet
        let current_pos = self.position() as usize;
        current_pos + bytes_count <= self.max_payload_size
    }

    async fn check_overflow(&mut self) -> TdsResult<()> {
        self.handle_overflow_if_needed().await
    }
}

/// A resumable UTF-16 encoder over `&str` that writes runs of units at once,
/// widening ASCII spans without per-unit iteration. A supplementary character
/// cut by the unit limit leaves its low surrogate pending for the next write.
struct Utf16Units<'s> {
    rest: &'s str,
    pending_low: Option<u16>,
}

impl<'s> Utf16Units<'s> {
    /// Units staged per buffer write; the stack buffer never outlives a sync call.
    const STAGE_UNITS: usize = 256;
    const ASCII_BLOCK: usize = 16;

    fn new(value: &'s str) -> Self {
        Self {
            rest: value,
            pending_low: None,
        }
    }

    fn next_unit(&mut self) -> Option<u16> {
        if let Some(low) = self.pending_low.take() {
            return Some(low);
        }
        let ch = self.rest.chars().next()?;
        self.rest = &self.rest[ch.len_utf8()..];
        let mut buf = [0; 2];
        let units = ch.encode_utf16(&mut buf);
        self.pending_low = units.get(1).copied();
        units.first().copied()
    }

    /// Writes up to `max_units` UTF-16LE units at the cursor and returns how
    /// many were written; fewer than `max_units` means the text is exhausted.
    fn write_le(&mut self, out: &mut Cursor<Vec<u8>>, max_units: usize) -> usize {
        let mut stage = [0_u8; 2 * Self::STAGE_UNITS];
        let mut written = 0;
        while written < max_units {
            let room = (max_units - written).min(Self::STAGE_UNITS);
            let staged = self.stage_le(&mut stage[..2 * room]);
            if staged == 0 {
                break;
            }
            let _ = std::io::Write::write_all(out, &stage[..2 * staged]);
            written += staged;
            if staged < room {
                break;
            }
        }
        written
    }

    fn stage_le(&mut self, dst: &mut [u8]) -> usize {
        let capacity = dst.len() / 2;
        let mut staged = 0;
        if capacity > 0
            && let Some(low) = self.pending_low.take()
        {
            dst[..2].copy_from_slice(&low.to_le_bytes());
            staged = 1;
        }
        while staged < capacity {
            let bytes = self.rest.as_bytes();
            let ascii = Self::ascii_prefix_len(&bytes[..bytes.len().min(capacity - staged)]);
            for (unit, &byte) in dst[2 * staged..2 * (staged + ascii)]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&bytes[..ascii])
            {
                *unit = [byte, 0];
            }
            staged += ascii;
            self.rest = &self.rest[ascii..];
            if staged == capacity {
                break;
            }
            let Some(ch) = self.rest.chars().next() else {
                break;
            };
            self.rest = &self.rest[ch.len_utf8()..];
            let mut units = [0; 2];
            let units = ch.encode_utf16(&mut units);
            dst[2 * staged..2 * staged + 2].copy_from_slice(&units[0].to_le_bytes());
            staged += 1;
            if let Some(&low) = units.get(1) {
                if staged < capacity {
                    dst[2 * staged..2 * staged + 2].copy_from_slice(&low.to_le_bytes());
                    staged += 1;
                } else {
                    self.pending_low = Some(low);
                }
            }
        }
        staged
    }

    fn ascii_prefix_len(bytes: &[u8]) -> usize {
        let mut len = 0;
        while let Some(block) = bytes.get(len..len + Self::ASCII_BLOCK) {
            if !block.is_ascii() {
                break;
            }
            len += Self::ASCII_BLOCK;
        }
        len + bytes[len..]
            .iter()
            .take_while(|byte| byte.is_ascii())
            .count()
    }
}

/// Read-only access to the buffer the writer has accumulated, for tests that
/// assert on serialized bytes without a server.
///
/// Gated on `test-util` as well as `test` so integration tests and downstream
/// crates can reach it through [`crate::test_client_support`]; `io` is
/// `pub(crate)`, so this stays crate-internal either way.
#[cfg(any(test, feature = "test-util"))]
impl PacketWriter<'_> {
    pub(crate) fn get_payload(&self) -> Cursor<Vec<u8>> {
        self.payload_cursor.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::vec;

    use super::*;
    use crate::connection::transport::network_transport::TransportSslHandler;
    use crate::core::NegotiatedEncryptionSetting;
    use async_trait::async_trait;
    use futures::executor::block_on;

    /// How a [`MockNetworkWriter`] with atomic sends parks its `send`.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum CommitStall {
        /// Never commits, like an `[MC-SMP]` send waiting for window credit.
        BeforeCommit,
        /// Commits, then waits, like an `[MC-SMP]` send flushing a committed frame.
        AfterCommit,
        /// Commits, then fails with the given error, as an `[MC-SMP]` driver that
        /// aborted on another frame's deadline does every frame it still holds.
        CommitThenFail(fn() -> crate::error::Error),
    }

    pub(crate) struct MockNetworkWriter {
        pub(crate) size: u32,
        pub(crate) data: Vec<u8>,
        pub(crate) reset_mode: ResetConnectionMode,
        pub(crate) reset_dispatched: bool,
        blocking_send: Option<Duration>,
        /// When `true` on a non-atomic writer, `send` parks pending to simulate
        /// a byte-stream write cancelled mid-packet.
        pend_non_atomic_send: bool,
        /// `Some` makes sends atomic, as on an `[MC-SMP]` session.
        atomic_stall: Option<CommitStall>,
        committed: bool,
    }

    impl MockNetworkWriter {
        pub(crate) fn new(size: u32) -> Self {
            Self {
                size,
                data: vec![],
                reset_mode: ResetConnectionMode::None,
                reset_dispatched: false,
                blocking_send: None,
                pend_non_atomic_send: false,
                atomic_stall: None,
                committed: false,
            }
        }

        pub(crate) fn pending_non_atomic(size: u32) -> Self {
            Self {
                pend_non_atomic_send: true,
                ..Self::new(size)
            }
        }

        pub(crate) fn atomic(size: u32, stall: CommitStall) -> Self {
            Self {
                atomic_stall: Some(stall),
                ..Self::new(size)
            }
        }
    }

    #[async_trait]
    impl NetworkWriter for MockNetworkWriter {
        #[allow(clippy::type_complexity, clippy::type_repetition_in_bounds)]
        async fn send(&mut self, _data: &[u8]) -> TdsResult<()> {
            if let Some(stall) = self.atomic_stall {
                if matches!(stall, CommitStall::BeforeCommit) {
                    std::future::pending::<()>().await;
                }
                self.committed = true;
                self.data.extend_from_slice(_data);
                if let CommitStall::CommitThenFail(error) = stall {
                    return Err(error());
                }
                std::future::pending::<()>().await;
            }
            if self.pend_non_atomic_send {
                std::future::pending::<()>().await;
            }
            if let Some(duration) = self.blocking_send {
                std::thread::sleep(duration);
            }
            self.data.extend_from_slice(_data);
            Ok(())
        }

        fn atomic_packet_sends(&self) -> bool {
            self.atomic_stall.is_some()
        }

        fn begin_packet_send(&mut self) {
            self.committed = false;
        }

        fn take_last_send_committed(&mut self) -> bool {
            std::mem::replace(&mut self.committed, false)
        }

        fn packet_size(&self) -> u32 {
            self.size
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
    impl TransportSslHandler for MockNetworkWriter {
        async fn enable_ssl(&mut self) -> TdsResult<()> {
            unimplemented!()
        }

        async fn disable_ssl(&mut self) -> TdsResult<()> {
            unimplemented!()
        }
    }

    #[test]
    fn send_attempt_survives_suspend_and_resume() {
        let mut mock = MockNetworkWriter::new(512);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        let mut message = writer.suspend();
        for _ in 0..2 {
            assert!(!message.send_attempted());
            assert!(!message.send_incomplete());
            assert!(message.nothing_sent());
            message = PacketWriter::resume(message, &mut mock).suspend();
        }
        let mut writer = PacketWriter::resume(message, &mut mock);
        block_on(writer.finalize()).unwrap();
        let mut message = writer.suspend();
        for _ in 0..2 {
            assert!(message.send_attempted());
            assert!(!message.send_incomplete());
            assert!(!message.nothing_sent());
            message = PacketWriter::resume(message, &mut mock).suspend();
        }
        assert_eq!(mock.data.len(), 9);
    }

    /// The substitution verdict has to survive the suspend/resume cycle, and it
    /// is the one message field with no observable effect on the bytes: a
    /// data-at-execution message is suspended and resumed once per
    /// `SQLPutData`, so dropping it from either half of the round trip would
    /// silently forget a substitution made by an earlier chunk and the payload
    /// would still look correct (AB#47598).
    ///
    /// Asserted across two cycles in both states, like
    /// `send_attempt_survives_suspend_and_resume` above: once set it is sticky,
    /// and a clean message must not acquire it.
    #[test]
    fn code_page_conversion_loss_survives_suspend_and_resume() {
        let mut mock = MockNetworkWriter::new(512);

        // A message that never substituted stays clean across the round trip.
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        let mut message = writer.suspend();
        for _ in 0..2 {
            assert!(!message.code_page_conversion_loss());
            message = PacketWriter::resume(message, &mut mock).suspend();
        }

        // Once noted, it rides every later suspend and resume.
        let mut writer = PacketWriter::resume(message, &mut mock);
        writer.note_code_page_conversion_loss();
        assert!(writer.code_page_conversion_loss());
        let mut message = writer.suspend();
        for _ in 0..2 {
            assert!(
                message.code_page_conversion_loss(),
                "a substitution from an earlier chunk must not be forgotten"
            );
            message = PacketWriter::resume(message, &mut mock).suspend();
        }
        assert!(
            PacketWriter::resume(message, &mut mock).code_page_conversion_loss(),
            "the resumed writer sees it too, not just the suspended state"
        );
    }

    #[test]
    fn fixed_bytes_preserve_packet_boundaries_and_reset_flags() {
        fn serialize<const N: usize>(
            packet_size: u32,
            padding: usize,
            reset_mode: ResetConnectionMode,
            metadata: &[u8; N],
            batched: bool,
            trailing_byte: bool,
        ) -> Vec<u8> {
            let mut mock = MockNetworkWriter::new(packet_size);
            mock.set_reset_mode(reset_mode);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            block_on(async {
                writer.write_async(&vec![0x55; padding]).await.unwrap();
                if batched {
                    writer.write_fixed_bytes(metadata).await.unwrap();
                } else {
                    for &byte in metadata {
                        writer.write_byte_async(byte).await.unwrap();
                    }
                }
                if trailing_byte {
                    writer.write_byte_async(0x5a).await.unwrap();
                }
                writer.finalize().await.unwrap();
            });
            drop(writer);
            mock.data
        }

        fn check<const N: usize>(metadata: &[u8; N]) {
            for packet_size in [512, 4096, 8000, 16192] {
                let boundary = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
                for padding in (boundary - N - 1)..=(boundary + 1) {
                    for reset_mode in [
                        ResetConnectionMode::None,
                        ResetConnectionMode::Reset,
                        ResetConnectionMode::ResetSkipTran,
                    ] {
                        for trailing_byte in [false, true] {
                            assert_eq!(
                                serialize(
                                    packet_size,
                                    padding,
                                    reset_mode,
                                    metadata,
                                    true,
                                    trailing_byte
                                ),
                                serialize(
                                    packet_size,
                                    padding,
                                    reset_mode,
                                    metadata,
                                    false,
                                    trailing_byte
                                ),
                                "packet_size={packet_size}, padding={padding}, trailing={trailing_byte}"
                            );
                        }
                    }
                }
            }
        }

        check(&[0, 0]);
        check(&[0xff, 0xff, 12, 0, 0, 0]);
        check(&[0xe7, 30, 0, 9, 4, 0xd0, 0, 0x34]);
    }

    #[test]
    fn test_write_byte_async() {
        let mut mock = MockNetworkWriter::new(8);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        assert_eq!(writer.payload_cursor.into_inner()[8..], vec![0xAB]);
    }

    #[test]
    fn mock_writer_uses_default_channel_binding_token() {
        // Non-TLS transports rely on the `NetworkWriter` default, which yields
        // no channel binding token.
        let mock = MockNetworkWriter::new(8);
        assert!(mock.channel_binding_token().is_none());
    }

    #[test]
    fn test_write_i16_async() {
        let mut mock = MockNetworkWriter::new(8);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(writer.write_i16_async(0x1234)).unwrap();
        assert_eq!(
            writer.payload_cursor.into_inner()[8..],
            0x1234i16.to_le_bytes()
        );
    }

    #[test]
    fn test_write_u32_async() {
        let mut mock = MockNetworkWriter::new(8);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(TdsPacketWriter::write_u32_async(&mut writer, 0xDEADBEEF)).unwrap();
        assert_eq!(
            writer.payload_cursor.into_inner()[8..],
            0xDEADBEEFu32.to_le_bytes()
        );
    }

    #[test]
    fn test_write_i64_async() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(TdsPacketWriter::write_i64_async(
            &mut writer,
            0x1122334455667788,
        ))
        .unwrap();
        assert_eq!(
            writer.payload_cursor.into_inner()[8..],
            0x1122334455667788i64.to_le_bytes()
        );
    }

    #[test]
    fn test_write_i64_overflow_async() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(TdsPacketWriter::write_i32_async(&mut writer, 0x1234)).unwrap();
        block_on(TdsPacketWriter::write_i64_async(
            &mut writer,
            0x1122334455667788,
        ))
        .unwrap();
        assert_eq!(mock.data[8..12], 0x1234i32.to_le_bytes());
    }

    #[test]
    fn test_finalize_with_data() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.finalize()).unwrap();
        assert_eq!(
            writer.payload_cursor.position(),
            PacketWriter::PACKET_HEADER_SIZE as u64
        );
        assert_eq!(writer.packet_id, 2);
    }

    #[test]
    fn test_finalize_without_data() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        block_on(writer.finalize()).unwrap();
        assert_eq!(
            writer.payload_cursor.position(),
            PacketWriter::PACKET_HEADER_SIZE as u64
        );
        assert_eq!(writer.packet_id, 1);
    }

    #[test]
    fn test_get_cursor_returns_payload_cursor() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        block_on(writer.write_byte_async(0xAB)).unwrap();

        assert_eq!(
            writer.get_cursor().position(),
            (PacketWriter::PACKET_HEADER_SIZE + 1) as u64
        );
    }

    /// A retraction must not inherit the write timeout of the request it is
    /// withdrawing: that request may have had none, and blocking forever while
    /// giving up a connection is the failure this bound exists to prevent.
    #[test]
    fn with_write_timeout_replaces_the_inherited_budget() {
        let mut mock = MockNetworkWriter::new(16);
        let writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        let message = writer.suspend();
        assert_eq!(
            message.max_timeout_sec, None,
            "a request without a timeout suspends with none"
        );

        let message = message.with_write_timeout(Some(120));
        assert_eq!(message.max_timeout_sec, Some(120));
    }

    #[test]
    fn test_cancel_current_message_sends_ignore_packet() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.cancel_current_message()).unwrap();

        // Verify the header was written into the internal cursor with the Eom|Ignore flags.
        let buf = writer.payload_cursor.get_ref();
        assert_eq!(
            buf[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
        );

        // An ignore packet is header-only, and the length field counts the
        // header, so the packet must actually reach the wire as 8 bytes rather
        // than being truncated away to nothing.
        assert_eq!(
            mock.data.len(),
            PacketWriter::PACKET_HEADER_SIZE,
            "the ignore packet must be sent, not discarded"
        );
        assert_eq!(
            mock.data[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
        );
        assert_eq!(
            u16::from_be_bytes([mock.data[2], mock.data[3]]) as usize,
            PacketWriter::PACKET_HEADER_SIZE
        );
        // The buffered payload byte must not be part of the ignored packet.
        assert!(!mock.data.contains(&0xAB));
    }

    #[test]
    fn test_reset_connection_bit_set_on_first_packet() {
        let mut mock = MockNetworkWriter::new(16);
        mock.set_reset_mode(ResetConnectionMode::Reset);

        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
        // The pending reset must be consumed from the connection at construction.
        assert_eq!(writer.reset_mode, ResetConnectionMode::Reset);

        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.finalize()).unwrap();

        // First (and only) packet must carry EOM | RESETCONNECTION.
        assert_eq!(
            mock.data[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::ResetConnection as u8
        );
        // And the connection's pending reset has been cleared (one-shot).
        assert_eq!(mock.take_reset_mode(), ResetConnectionMode::None);
        // The bit reached the wire, so the server now owes an acknowledgement.
        assert!(
            mock.take_reset_dispatched(),
            "sending the first packet must record that the reset bit went out"
        );
    }

    /// An ignore packet asks the server to discard the whole message. Recording
    /// its header as having delivered the reset would leave `TdsClient` waiting
    /// for an acknowledgement that may never come, and condemn a healthy
    /// session for it.
    #[test]
    fn ignored_message_does_not_record_a_reset_dispatch() {
        let mut mock = MockNetworkWriter::new(16);
        mock.set_reset_mode(ResetConnectionMode::Reset);

        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.cancel_current_message()).unwrap();

        assert_eq!(
            mock.data[1] & (PacketStatusFlags::ResetConnection as u8),
            0,
            "the ignore packet must not carry the reset it asks the server to discard"
        );
        assert!(!mock.take_reset_dispatched());
    }

    /// A message type the reset bit may not ride (MS-TDS 2.2.3.1.2) must leave
    /// the armed request alone and record no dispatch.
    #[test]
    fn ineligible_message_neither_consumes_nor_dispatches_the_reset() {
        let mut mock = MockNetworkWriter::new(16);
        mock.set_reset_mode(ResetConnectionMode::Reset);

        let mut writer = PacketWriter::new(PacketType::PreLogin, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.finalize()).unwrap();

        assert!(!mock.take_reset_dispatched());
        assert_eq!(
            mock.take_reset_mode(),
            ResetConnectionMode::Reset,
            "the arm must survive for the next eligible request"
        );
    }

    /// Splits the raw network bytes into individual TDS packets, returning the
    /// status byte of each packet in order.
    fn packet_statuses(data: &[u8]) -> Vec<u8> {
        let mut statuses = Vec::new();
        let mut offset = 0;
        while offset + PacketWriter::PACKET_HEADER_SIZE <= data.len() {
            let status = data[offset + 1];
            let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
            assert!(
                length >= PacketWriter::PACKET_HEADER_SIZE,
                "invalid packet length"
            );
            statuses.push(status);
            offset += length;
        }
        assert_eq!(offset, data.len(), "packets do not cover the whole stream");
        statuses
    }

    /// Regression test for issue #73: when the payload ends exactly on a packet
    /// boundary, `handle_overflow_if_needed` flushes the buffer as a non-EOM
    /// packet and leaves it empty. `finalize` must still emit a trailing EOM
    /// packet, otherwise the server waits forever for the end of the message and
    /// the request (e.g. a bulk copy) hangs until the timeout fires.
    ///
    /// The byte-at-a-time write path used here mirrors the row encoder that
    /// surfaced the bug.
    #[test]
    fn test_finalize_sends_eom_when_payload_ends_on_packet_boundary() {
        // packet_size 16 => max_payload_size 8. Writing exactly 8 payload bytes
        // fills the packet precisely and triggers an empty flush.
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::BulkLoad, &mut mock, None, None);

        for _ in 0..8 {
            block_on(writer.write_byte_async(0xAB)).unwrap();
        }
        block_on(writer.finalize()).unwrap();

        let statuses = packet_statuses(&mock.data);
        // The boundary-filling packet is sent as Normal, followed by an empty EOM packet.
        assert_eq!(
            statuses,
            vec![
                PacketStatusFlags::Normal as u8,
                PacketStatusFlags::Eom as u8
            ]
        );
        assert_eq!(
            *statuses.last().unwrap() & PacketStatusFlags::Eom as u8,
            PacketStatusFlags::Eom as u8,
            "the final packet must carry the EOM flag"
        );
    }

    #[test]
    fn test_reset_connection_skiptran_bit() {
        let mut mock = MockNetworkWriter::new(16);
        mock.set_reset_mode(ResetConnectionMode::ResetSkipTran);

        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.finalize()).unwrap();

        assert_eq!(
            mock.data[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::ResetConnectionSkipTran as u8
        );
    }

    #[test]
    fn test_reset_connection_bit_only_on_first_of_multiple_packets() {
        // Packet size 10 => 2 payload bytes per packet. Two bytes of payload
        // plus overflow forces multiple packets.
        let packet_size = 10u32;
        let mut mock = MockNetworkWriter::new(packet_size);
        mock.set_reset_mode(ResetConnectionMode::Reset);

        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
        for _ in 0..5 {
            block_on(writer.write_byte_async(0xAB)).unwrap();
        }
        block_on(writer.finalize()).unwrap();

        let size = packet_size as usize;
        // First packet header status carries the reset bit (not EOM yet).
        assert_eq!(
            mock.data[1] & PacketStatusFlags::ResetConnection as u8,
            PacketStatusFlags::ResetConnection as u8
        );
        // Subsequent packet(s) must NOT carry the reset bit.
        let second_status = mock.data[size + 1];
        assert_eq!(second_status & PacketStatusFlags::ResetConnection as u8, 0);
    }

    #[test]
    fn test_reset_connection_not_consumed_for_non_request_packet() {
        // PreLogin (and other non Batch/RPC/Trans messages) must never carry or
        // consume a pending reset.
        let mut mock = MockNetworkWriter::new(16);
        mock.set_reset_mode(ResetConnectionMode::Reset);

        let mut writer = PacketWriter::new(PacketType::PreLogin, &mut mock, None, None);
        assert_eq!(writer.reset_mode, ResetConnectionMode::None);
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.finalize()).unwrap();

        // No reset bit in the sent header.
        assert_eq!(mock.data[1] & PacketStatusFlags::ResetConnection as u8, 0);
        assert_eq!(
            mock.data[1] & PacketStatusFlags::ResetConnectionSkipTran as u8,
            0
        );
        // The pending reset is preserved for a later request packet.
        assert_eq!(mock.take_reset_mode(), ResetConnectionMode::Reset);
    }

    #[test]
    fn test_write_at_index() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        block_on(writer.write_byte_async(0xAB)).unwrap();
        let value: i32 = 1234;
        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..12],
            [0xAB, 0xAB, 0xAB, 0xAB]
        );
        writer.write_i32_at_index(0, value);
        assert_eq!(
            writer.payload_cursor.into_inner()[8..12],
            value.to_le_bytes()
        );
    }

    #[test]
    fn test_write_string_overflow() {
        let packet_size: usize = 16;
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        let str_value = "a very very very very very very very very very very very very long string";
        block_on(writer.write_string_unicode_async(str_value)).unwrap();
        block_on(writer.finalize()).unwrap();

        let mut string_vec: Vec<u8> = Vec::new();
        let data = mock.data;
        let mut chunks = data.len() / packet_size;
        if !data.len().is_multiple_of(packet_size) {
            chunks += 1;
        }
        for i in 0..chunks {
            let start = i * packet_size;
            let mut end = start + packet_size;
            if end > data.len() {
                end = data.len();
            }
            string_vec.extend_from_slice(&data[start + 8..end]);
        }

        let utf16_units = string_vec
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect::<Vec<u16>>();

        // get the utf18 value from string_vec
        let utf16_value = String::from_utf16(&utf16_units).unwrap();

        assert_eq!(utf16_value, str_value);
    }

    #[test]
    fn test_has_space_available() {
        let mut mock = MockNetworkWriter::new(32);
        let writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // With packet size 32 and header 8, we have 24 bytes available
        // Should have space for 8 bytes
        assert!(writer.has_space(8), "Should have space for 8 bytes");
    }

    #[test]
    fn test_has_space_within_packet() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Write some data first
        block_on(writer.write_i32_async(0x1234)).unwrap();

        // Now we have 4 bytes remaining in the 8-byte payload.
        // Asking for 4 bytes should return true
        assert!(writer.has_space(4), "Should have space for 4 bytes");
    }

    #[test]
    fn test_has_space_exceeds_packet() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Fill buffer partially (packet size 16, header 8 = 8 bytes available)
        block_on(writer.write_i32_async(0x1234)).unwrap();

        // 4 bytes used, 4 remaining. Asking for 8 bytes exceeds packet boundary
        assert!(
            !writer.has_space(8),
            "Should not have space for 8 bytes (would exceed packet)"
        );
    }

    #[test]
    fn test_write_byte_unchecked() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        writer.write_byte_unchecked(0xAB);
        writer.write_byte_unchecked(0xCD);

        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..10],
            [0xAB, 0xCD]
        );
    }

    #[test]
    fn test_write_i32_unchecked() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        writer.write_i32_unchecked(0x12345678);

        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..12],
            0x12345678i32.to_le_bytes()
        );
    }

    #[test]
    fn test_write_u16_unchecked() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        writer.write_u16_unchecked(0xABCD);

        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..10],
            0xABCDu16.to_le_bytes()
        );
    }

    #[test]
    fn test_write_i64_unchecked() {
        let mut mock = MockNetworkWriter::new(24);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        writer.write_i64_unchecked(0x123456789ABCDEF0);

        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..16],
            0x123456789ABCDEF0i64.to_le_bytes()
        );
    }

    #[test]
    fn test_write_f64_unchecked() {
        let mut mock = MockNetworkWriter::new(24);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        let value = 3.12312312312312;
        writer.write_f64_unchecked(value);

        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..16],
            value.to_le_bytes()
        );
    }

    #[test]
    fn test_unchecked_batch_writes() {
        let mut mock = MockNetworkWriter::new(32);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Batch write using unchecked methods
        writer.write_byte_unchecked(0x01);
        writer.write_u16_unchecked(0x0203);
        writer.write_i32_unchecked(0x04050607);
        writer.write_i64_unchecked(0x08090A0B0C0D0E0F);

        let buffer = writer.payload_cursor.clone().into_inner();
        assert_eq!(buffer[8], 0x01);
        assert_eq!(buffer[9..11], 0x0203u16.to_le_bytes());
        assert_eq!(buffer[11..15], 0x04050607i32.to_le_bytes());
        assert_eq!(buffer[15..23], 0x08090A0B0C0D0E0Fi64.to_le_bytes());
    }

    #[test]
    fn test_check_overflow_manual() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Fill to capacity
        block_on(writer.write_i32_async(0x1234)).unwrap();
        block_on(writer.write_i32_async(0x5678)).unwrap();

        // Manual overflow check
        block_on(writer.check_overflow()).unwrap();

        // Now write more data
        writer.write_i32_unchecked(0x9ABC);

        // Verify the i32 was written correctly
        assert_eq!(
            writer.payload_cursor.clone().into_inner()[8..12],
            0x9ABCi32.to_le_bytes()
        );

        // Drop writer to release borrow of mock, then verify data was sent
        drop(writer);
        assert!(!mock.data.is_empty());
    }

    #[test]
    fn test_cursor_position_after_overflow() {
        let mut mock = MockNetworkWriter::new(20); // Header 8 + payload 12
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Write data (10 bytes) that is less than payload capacity (12 bytes)
        block_on(writer.write_i16_async(0x1234)).unwrap(); // 2 bytes

        // This i64 write (8 bytes) will cause overflow:
        // Total would be 10 bytes, which exceeds 12 byte capacity
        // After write, cursor at 18 (header 8 + 10 bytes)
        // handle_overflow triggers:
        // 1. position() = 10, which is < 12, so no overflow... wait this won't trigger!

        // Let me use a case that actually overflows
        block_on(writer.write_i32_async(0x5678)).unwrap(); // 4 more bytes, total 6
        block_on(writer.write_i32_async(0x9ABC)).unwrap(); // 4 more bytes, total 10

        // Now write i64 (8 bytes). Total would be 18 bytes.
        // position() after i64 write = 18, max_payload = 12
        // This triggers overflow
        block_on(TdsPacketWriter::write_i64_async(
            &mut writer,
            0x123456789ABCDEF0,
        ))
        .unwrap();

        // After overflow:
        // 1. First packet sent (header 8 + first 12 bytes of payload)
        // 2. Overflow = 18 - 20 = -2? No wait, cursor is at 26 (8 header + 18 payload)
        //    packet_size = 20, so overflow_length = 26 - 20 = 6
        // 3. Copies 6 bytes from position 20-26 to position 8-14
        // 4. Sets cursor to 8 + 6 = 14
        assert_eq!(
            writer.payload_cursor.position(),
            (PacketWriter::PACKET_HEADER_SIZE + 6) as u64
        );
    }

    #[test]
    fn test_streaming_utf16_write() {
        let mut mock = MockNetworkWriter::new(64);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        let test_string = "Hello";
        block_on(writer.write_string_unicode_async(test_string)).unwrap();

        // Verify UTF-16LE encoding
        let buffer = writer.payload_cursor.clone().into_inner();
        let utf16_bytes = &buffer[8..18]; // "Hello" = 5 chars * 2 bytes = 10 bytes

        let utf16_units: Vec<u16> = utf16_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();

        let decoded = String::from_utf16(&utf16_units).unwrap();
        assert_eq!(decoded, test_string);
    }

    #[test]
    fn test_streaming_utf16_odd_byte_boundary() {
        // Test case: packet with odd payload size (21 bytes available)
        // Packet size 29 = 8 (header) + 21 (payload)
        let packet_size = 29;
        let mut mock = MockNetworkWriter::new(packet_size);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // String with 12 characters = 24 bytes in UTF-16LE
        // With 21 bytes available: can fit 10 units (20 bytes) + 1 byte of next unit
        // Optimization: use the odd byte for the low byte of the 11th u16
        let test_string = "HelloWorld12";
        block_on(writer.write_string_unicode_async(test_string)).unwrap();
        block_on(writer.finalize()).unwrap();

        // Reconstruct the string from all packets
        let mut string_vec: Vec<u8> = Vec::new();
        let data = &mock.data;

        // Parse packets - each packet starts with header
        let mut offset = 0;
        let mut first_packet_payload_len = 0;
        while offset < data.len() {
            if offset + 4 > data.len() {
                break;
            }
            let packet_len = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
            if offset + packet_len > data.len() {
                break;
            }
            // Extract payload (skip 8-byte header)
            let payload_len = packet_len - 8;
            if first_packet_payload_len == 0 {
                first_packet_payload_len = payload_len;
            }
            string_vec.extend_from_slice(&data[offset + 8..offset + packet_len]);
            offset += packet_len;
        }

        let utf16_units: Vec<u16> = string_vec
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();

        let decoded = String::from_utf16(&utf16_units).unwrap();
        assert_eq!(decoded, test_string);

        // Verify we sent multiple packets (string doesn't fit in one packet)
        assert!(
            mock.data.len() > packet_size as usize,
            "Should have sent multiple packets"
        );

        // After optimization: should use all 21 bytes (10 u16 units + 1 byte)
        assert_eq!(
            first_packet_payload_len, 21,
            "Should use all 21 bytes including the odd byte"
        );
    }

    /// Test that write_async handles very large data without stack overflow.
    /// This test reproduces issue #41685 where a 50MB+ string caused a segfault
    /// due to deep recursion in write_async (943+ recursive calls).
    ///
    /// The fix converts write_async from a recursive approach to an iterative one.
    #[test]
    fn test_write_async_large_data_no_stack_overflow() {
        // Use a realistic packet size (4096 bytes, so 4088 bytes payload)
        let packet_size: usize = 4096;
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Create a large byte array that would require many packets
        // 10MB = 10485760 bytes, with 4088 byte payload = ~2565 packets/recursive calls
        // With the OLD recursive approach, this causes stack overflow
        // With the NEW iterative approach, this works fine
        let data_size = 50 * 1024 * 1024; // 10MB - definitely causes stack overflow with recursion
        let large_data: Vec<u8> = (0..data_size).map(|i| (i % 256) as u8).collect();

        block_on(writer.write_async(&large_data)).unwrap();
        block_on(writer.finalize()).unwrap();

        // Reconstruct data from packets
        let mut reconstructed: Vec<u8> = Vec::new();
        let data = &mock.data;
        let mut offset = 0;

        while offset < data.len() {
            if offset + 4 > data.len() {
                break;
            }
            let packet_len = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
            if offset + packet_len > data.len() {
                break;
            }
            // Extract payload (skip 8-byte header)
            reconstructed.extend_from_slice(&data[offset + 8..offset + packet_len]);
            offset += packet_len;
        }

        assert_eq!(reconstructed.len(), large_data.len());
        assert_eq!(reconstructed, large_data);
    }

    /// Test write_async with data that spans exactly the packet boundary
    #[test]
    fn test_write_async_exact_packet_boundary() {
        let packet_size: usize = 16; // 8 bytes payload
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Write exactly 8 bytes (fills one packet payload)
        let data = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        block_on(writer.write_async(&data)).unwrap();
        block_on(writer.finalize()).unwrap();

        // Should have sent one complete packet
        assert_eq!(mock.data.len(), packet_size);
        assert_eq!(&mock.data[8..16], &data);
    }

    /// Test write_async with data spanning multiple packets
    #[test]
    fn test_write_async_multiple_packets() {
        let packet_size: usize = 16; // 8 bytes payload
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let mut writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);

        // Write 24 bytes (needs 3 packets with 8-byte payload each)
        let data: Vec<u8> = (0..24).collect();
        block_on(writer.write_async(&data)).unwrap();
        block_on(writer.finalize()).unwrap();

        // Reconstruct and verify
        let mut reconstructed: Vec<u8> = Vec::new();
        let sent = &mock.data;
        let mut offset = 0;

        while offset < sent.len() {
            let packet_len = u16::from_be_bytes([sent[offset + 2], sent[offset + 3]]) as usize;
            reconstructed.extend_from_slice(&sent[offset + 8..offset + packet_len]);
            offset += packet_len;
        }

        assert_eq!(reconstructed, data);
    }

    #[test]
    fn test_zero_timeout_treated_as_infinite() {
        let packet_size: usize = 4096;
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let writer = PacketWriter::new(PacketType::TabularResult, &mut mock, Some(0), None);
        assert!(
            writer.max_timeout_sec.is_none(),
            "timeout=0 should be normalised to None (infinite)"
        );
    }

    #[test]
    fn test_positive_timeout_preserved() {
        let packet_size: usize = 4096;
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let writer = PacketWriter::new(PacketType::TabularResult, &mut mock, Some(30), None);
        assert_eq!(writer.max_timeout_sec, Some(30));
    }

    #[test]
    fn test_none_timeout_stays_none() {
        let packet_size: usize = 4096;
        let mut mock = MockNetworkWriter::new(packet_size as u32);
        let writer = PacketWriter::new(PacketType::TabularResult, &mut mock, None, None);
        assert!(writer.max_timeout_sec.is_none());
    }

    /// Reassembles the TDS packet stream captured by the mock into the original
    /// contiguous payload, stripping each 8-byte packet header.
    fn reassemble_payload(sent: &[u8]) -> Vec<u8> {
        let mut reconstructed: Vec<u8> = Vec::new();
        let mut offset = 0;
        while offset < sent.len() {
            let packet_len = u16::from_be_bytes([sent[offset + 2], sent[offset + 3]]) as usize;
            reconstructed.extend_from_slice(&sent[offset + 8..offset + packet_len]);
            offset += packet_len;
        }
        reconstructed
    }

    /// A message written across a suspend/resume boundary produces the same
    /// bytes as if written in one go: payload is preserved and the final packet
    /// still terminates the message.
    #[test]
    fn suspend_resume_preserves_payload_within_single_packet() {
        let packet_size = 4096u32;
        let mut mock = MockNetworkWriter::new(packet_size);

        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(writer.write_async(&[0x01, 0x02, 0x03, 0x04])).unwrap();
        let suspended = writer.suspend();

        // Nothing should have been sent yet (payload fits one packet, unflushed).
        assert!(mock.data.is_empty());

        let mut writer = PacketWriter::resume(suspended, &mut mock);
        block_on(writer.write_async(&[0x05, 0x06, 0x07, 0x08])).unwrap();
        block_on(writer.finalize()).unwrap();

        assert_eq!(
            reassemble_payload(&mock.data),
            vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]
        );
        // Single packet, EOM status bit set on the last (only) packet.
        assert_eq!(mock.data[0], PacketType::RpcRequest as u8);
        assert_eq!(mock.data[1] & 0x01, 0x01);
    }

    /// Suspending mid-message preserves packet accounting so a resumed write that
    /// overflows the packet boundary frames continuous, correctly ordered
    /// packets.
    #[test]
    fn suspend_resume_spans_packet_boundary() {
        let packet_size = 16u32; // 8-byte payload per packet
        let mut mock = MockNetworkWriter::new(packet_size);

        let first: Vec<u8> = (0..8).collect();
        let second: Vec<u8> = (8..16).collect();

        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
        block_on(writer.write_async(&first)).unwrap();
        let suspended = writer.suspend();
        let mut writer = PacketWriter::resume(suspended, &mut mock);
        block_on(writer.write_async(&second)).unwrap();
        block_on(writer.finalize()).unwrap();

        // Two packets were needed; payload reassembles to the full 16 bytes.
        assert!(mock.data.len() > packet_size as usize);
        assert_eq!(reassemble_payload(&mock.data), (0..16).collect::<Vec<u8>>());
    }

    #[tokio::test]
    async fn expired_deadline_after_synchronous_work_does_not_send() {
        for with_settlement in [false, true] {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(3);
            let mut mock = MockNetworkWriter::new(16);
            let mut writer = PacketWriter::new(
                PacketType::RpcRequest,
                &mut mock,
                Some(1),
                with_settlement.then_some(&cancel),
            );
            writer.write_async(&[0xAB; 4]).await.unwrap();
            // Keep the runtime's timer driver from observing expiry first.
            std::thread::sleep(Duration::from_millis(1100));

            let result = writer.finalize().await;
            let message = writer.suspend();
            assert!(matches!(result, Err(TimeoutError(_))), "{result:?}");
            assert!(message.nothing_sent());
            assert!(!message.send_attempted());
            assert!(!message.send_incomplete());
            assert!(!message.message_complete());
            assert!(mock.data.is_empty());
        }
    }

    #[tokio::test]
    async fn completed_send_overrun_preserves_message_accounting() {
        for (final_packet, with_settlement) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(3);
            let mut mock = MockNetworkWriter::new(16);
            mock.blocking_send = Some(Duration::from_millis(1100));
            let mut writer = PacketWriter::new(
                PacketType::RpcRequest,
                &mut mock,
                Some(1),
                with_settlement.then_some(&cancel),
            );
            let result = if final_packet {
                writer.write_async(&[0xAB; 4]).await.unwrap();
                writer.finalize().await
            } else {
                writer.write_async(&[0xAB; 9]).await
            };
            let message = writer.suspend();
            assert!(matches!(result, Err(TimeoutError(_))), "{result:?}");
            assert!(message.send_attempted());
            assert!(!message.send_incomplete());
            assert!(!message.nothing_sent());
            assert_eq!(message.message_complete(), final_packet);
            assert!(!mock.data.is_empty());
            assert_eq!(
                mock.data[1] & PacketStatusFlags::Eom as u8 != 0,
                final_packet
            );
        }
    }

    /// An expired deadline must win before the final packet is sent, leaving no
    /// partial message to withdraw.
    #[tokio::test]
    async fn an_expired_deadline_does_not_send_the_final_packet() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, Some(1), None);
        writer.write_async(&[0xABu8; 4]).await.unwrap();
        writer.start_time = Instant::now() - std::time::Duration::from_secs(30);

        let result = writer.finalize().await;
        let message = writer.suspend();

        assert!(result.is_err(), "the overrun budget must surface an error");
        assert!(
            mock.data.is_empty(),
            "the expired deadline must precede send"
        );
        assert!(!message.message_complete());
        assert!(message.nothing_sent());
    }

    /// A ready write must not be polled after its deadline has expired.
    #[tokio::test]
    async fn an_expired_deadline_is_checked_before_polling_the_transport() {
        let mut mock = MockNetworkWriter::new(16);
        let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, Some(1), None);
        writer.start_time = Instant::now() - std::time::Duration::from_secs(30);

        let result = writer.write_async(&[0xABu8; 64]).await;
        let message = writer.suspend();

        assert!(result.is_err(), "the overrun budget must surface an error");
        assert!(
            mock.data.is_empty(),
            "the expired deadline must precede send"
        );
        assert!(
            message.is_first_packet,
            "the first-packet flag is still set on this path"
        );
        assert!(message.nothing_sent());
    }

    /// An `[MC-SMP]` packet is committed whole or not at all (MC-SMP 3.1.4.3), so
    /// expiry and cancellation settle it from the commit record at once, even
    /// with a cancellation budget, and never report a torn packet.
    #[tokio::test(start_paused = true)]
    async fn atomic_sends_settle_from_the_commit_record() {
        for (stall, final_packet, cancelled) in [
            (CommitStall::BeforeCommit, true, false),
            (CommitStall::BeforeCommit, false, true),
            (CommitStall::AfterCommit, false, false),
            (CommitStall::AfterCommit, true, false),
            (CommitStall::AfterCommit, true, true),
        ] {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(30);
            let mut mock = MockNetworkWriter::atomic(16, stall);
            let mut writer =
                PacketWriter::new(PacketType::RpcRequest, &mut mock, Some(1), Some(&cancel));
            if cancelled {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    cancel.cancel();
                });
            }
            let started = Instant::now();
            let result = if final_packet {
                writer.write_async(&[0xAB; 4]).await.unwrap();
                writer.finalize().await
            } else {
                writer.write_async(&[0xAB; 9]).await
            };
            let waited = started.elapsed();
            let message = writer.suspend();
            let committed = matches!(stall, CommitStall::AfterCommit);
            if cancelled {
                assert!(
                    matches!(result, Err(OperationCancelledError(_))),
                    "{result:?}"
                );
                assert_eq!(waited, Duration::from_millis(100));
            } else {
                assert!(matches!(result, Err(TimeoutError(_))), "{result:?}");
                assert_eq!(waited, Duration::from_secs(1));
            }
            assert!(!message.send_incomplete());
            assert_eq!(message.nothing_sent(), !committed);
            assert_eq!(message.message_complete(), committed && final_packet);
            assert_eq!(message.is_first_packet, !committed);
            assert_eq!(message.packet_id, if committed { 2 } else { 1 });
            assert_eq!(message.eom_pending, committed && !final_packet);
            let sent = match (committed, final_packet) {
                (false, _) => 0,
                (true, true) => 8 + 4,
                (true, false) => 16,
            };
            assert_eq!(mock.data.len(), sent);
        }
    }

    /// Dropping a pending atomic send future externally (e.g. via outer
    /// `select!` or `timeout`) must still reconcile whether the underlying
    /// transport committed the packet — including `message_complete`,
    /// `is_first_packet`, `packet_id`, `eom_pending`, and reset-dispatch
    /// accounting — whether the caller detaches with `take_message`/`suspend`
    /// or drops the writer directly.
    #[tokio::test]
    async fn dropped_atomic_send_reconciles_committed_and_uncommitted_packets() {
        fn poll_pending_then_drop<F: std::future::Future>(fut: F) {
            let mut fut = Box::pin(fut);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            drop(fut);
        }

        // 1. First non-final packet via `write_async` (with RESETCONNECTION).
        for stall in [CommitStall::BeforeCommit, CommitStall::AfterCommit] {
            let committed = matches!(stall, CommitStall::AfterCommit);
            let mut mock = MockNetworkWriter::atomic(16, stall);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            poll_pending_then_drop(writer.write_async(&[0xAB; 9]));
            let position_after_drop = writer.position();
            let message = writer.take_message();
            drop(writer);
            assert!(!message.send_incomplete(), "{stall:?}");
            assert_eq!(message.nothing_sent(), !committed, "{stall:?}");
            assert!(!message.message_complete(), "{stall:?}");
            assert_eq!(message.is_first_packet, !committed, "{stall:?}");
            assert_eq!(
                message.packet_id,
                if committed { 2 } else { 1 },
                "{stall:?}"
            );
            assert_eq!(message.eom_pending, committed, "{stall:?}");
            assert_eq!(mock.take_reset_dispatched(), committed, "{stall:?}");
            assert_eq!(mock.data.len(), if committed { 16 } else { 0 }, "{stall:?}");
            if !committed {
                assert_eq!(position_after_drop, 8, "{stall:?}");
                message.abandon(&mut mock);
                assert_eq!(mock.take_reset_mode(), ResetConnectionMode::Reset);
            }
        }

        // 2. Single-packet EOM via `finalize` (with RESETCONNECTION).
        for stall in [CommitStall::BeforeCommit, CommitStall::AfterCommit] {
            let committed = matches!(stall, CommitStall::AfterCommit);
            let mut mock = MockNetworkWriter::atomic(16, stall);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            let mut writer = PacketWriter::new(PacketType::RpcRequest, &mut mock, None, None);
            writer.write_async(&[0xCD; 4]).await.unwrap();
            poll_pending_then_drop(writer.finalize());
            let position_after_drop = writer.position();
            let message = writer.suspend();
            assert!(!message.send_incomplete(), "{stall:?}");
            assert_eq!(message.nothing_sent(), !committed, "{stall:?}");
            assert_eq!(message.message_complete(), committed, "{stall:?}");
            assert_eq!(message.is_first_packet, !committed, "{stall:?}");
            assert_eq!(
                message.packet_id,
                if committed { 2 } else { 1 },
                "{stall:?}"
            );
            assert!(!message.eom_pending, "{stall:?}");
            assert_eq!(mock.take_reset_dispatched(), committed, "{stall:?}");
            assert_eq!(mock.data.len(), if committed { 12 } else { 0 }, "{stall:?}");
            if !committed {
                assert_eq!(position_after_drop, 4, "{stall:?}");
                message.abandon(&mut mock);
                assert_eq!(mock.take_reset_mode(), ResetConnectionMode::Reset);
            }
        }

        // 3. Multi-packet EOM via `finalize` after packet 1 already sent.
        for stall in [CommitStall::BeforeCommit, CommitStall::AfterCommit] {
            let committed = matches!(stall, CommitStall::AfterCommit);
            let mut mock = MockNetworkWriter::new(16);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            writer.write_async(&[0xEF; 9]).await.unwrap();
            let partial = writer.suspend();
            assert!(mock.take_reset_dispatched());
            assert_eq!(mock.data.len(), 16);

            mock.atomic_stall = Some(stall);
            let mut writer = PacketWriter::resume(partial, &mut mock);
            poll_pending_then_drop(writer.finalize());
            let message = writer.suspend();
            assert!(!message.send_incomplete(), "{stall:?}");
            assert!(!message.nothing_sent(), "{stall:?}");
            assert_eq!(message.message_complete(), committed, "{stall:?}");
            assert!(!message.is_first_packet, "{stall:?}");
            assert_eq!(
                message.packet_id,
                if committed { 3 } else { 2 },
                "{stall:?}"
            );
            assert_eq!(message.eom_pending, !committed, "{stall:?}");
            assert!(!mock.take_reset_dispatched(), "{stall:?}");
            assert_eq!(
                mock.data.len(),
                if committed { 16 + 9 } else { 16 },
                "{stall:?}"
            );
        }

        // 4. Header-only EOM via `finalize_without_data` (ATTENTION).
        for stall in [CommitStall::BeforeCommit, CommitStall::AfterCommit] {
            let committed = matches!(stall, CommitStall::AfterCommit);
            let mut mock = MockNetworkWriter::atomic(16, stall);
            let mut writer = PacketWriter::new(PacketType::Attention, &mut mock, None, None);
            poll_pending_then_drop(writer.finalize_without_data());
            let message = writer.suspend();
            assert!(!message.send_incomplete(), "{stall:?}");
            assert_eq!(message.nothing_sent(), !committed, "{stall:?}");
            assert_eq!(message.message_complete(), committed, "{stall:?}");
            assert_eq!(message.is_first_packet, !committed, "{stall:?}");
            assert_eq!(
                message.packet_id,
                if committed { 2 } else { 1 },
                "{stall:?}"
            );
            assert!(!message.eom_pending, "{stall:?}");
            assert!(!mock.take_reset_dispatched(), "{stall:?}");
            if committed {
                assert_eq!(mock.data, crate::test_packet_support::ATTENTION_PACKET);
            } else {
                assert!(mock.data.is_empty());
            }
        }

        // 5. EOM | IGNORE via `cancel_current_message` never marks message_complete
        //    or reset_dispatched, even when dropped after commit.
        for stall in [CommitStall::BeforeCommit, CommitStall::AfterCommit] {
            let committed = matches!(stall, CommitStall::AfterCommit);
            let mut mock = MockNetworkWriter::new(16);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            writer.write_async(&[0x11; 9]).await.unwrap();
            let partial = writer.suspend();
            assert!(mock.take_reset_dispatched());

            mock.atomic_stall = Some(stall);
            let mut writer = PacketWriter::resume(partial, &mut mock);
            poll_pending_then_drop(writer.cancel_current_message());
            let message = writer.suspend();
            assert!(!message.send_incomplete(), "{stall:?}");
            assert!(!message.nothing_sent(), "{stall:?}");
            assert!(!message.message_complete(), "{stall:?}");
            assert!(!message.is_first_packet, "{stall:?}");
            assert_eq!(
                message.packet_id,
                if committed { 3 } else { 2 },
                "{stall:?}"
            );
            assert_eq!(message.eom_pending, !committed, "{stall:?}");
            assert!(!mock.take_reset_dispatched(), "{stall:?}");
            assert_eq!(
                mock.data.len(),
                if committed { 16 + 8 } else { 16 },
                "{stall:?}"
            );
        }

        // 6. Direct drop of `PacketWriter` (without calling `take_message` or
        //    `suspend`) still reconciles reset dispatch and clears the commit flag.
        let mut mock = MockNetworkWriter::atomic(16, CommitStall::AfterCommit);
        mock.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            writer.write_async(&[0x22; 4]).await.unwrap();
            poll_pending_then_drop(writer.finalize());
        }
        assert!(mock.take_reset_dispatched());
        assert!(!mock.take_last_send_committed());
        assert_eq!(mock.data.len(), 12);
    }

    /// Control for non-atomic byte-stream transports (`atomic_packet_sends() == false`):
    /// dropping a pending send future mid-packet must still leave `send_incomplete()`
    /// set so the caller retires the stream rather than attempting IGNORE or reuse.
    #[tokio::test]
    async fn dropped_non_atomic_send_marks_packet_incomplete() {
        fn poll_pending_then_drop<F: std::future::Future>(fut: F) {
            let mut fut = Box::pin(fut);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            drop(fut);
        }

        for final_packet in [false, true] {
            let mut mock = MockNetworkWriter::pending_non_atomic(16);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            if final_packet {
                writer.write_async(&[0xAB; 4]).await.unwrap();
                poll_pending_then_drop(writer.finalize());
            } else {
                poll_pending_then_drop(writer.write_async(&[0xAB; 9]));
            }
            let message = writer.take_message();
            drop(writer);
            assert!(message.send_incomplete(), "final_packet={final_packet}");
            assert!(!message.nothing_sent(), "final_packet={final_packet}");
            assert!(!message.message_complete(), "final_packet={final_packet}");
            assert!(!mock.take_reset_dispatched(), "final_packet={final_packet}");
        }
    }

    /// On a non-atomic byte stream, returning early before `send` because the
    /// handle is already cancelled or the deadline has already expired must
    /// restore `payload_cursor` to `saved_position` and send nothing.
    #[tokio::test(start_paused = true)]
    async fn non_atomic_pre_send_cancel_and_expiry_restore_cursor_position() {
        for final_packet in [false, true] {
            // 1. Pre-cancelled CancelHandle before send.
            let cancel = CancelHandle::new();
            let mut mock = MockNetworkWriter::new(16);
            let mut writer =
                PacketWriter::new(PacketType::SqlBatch, &mut mock, None, Some(&cancel));
            let (result, expected_pos) = if final_packet {
                writer.write_async(&[0xAB; 4]).await.unwrap();
                cancel.cancel();
                (writer.finalize().await, 4)
            } else {
                cancel.cancel();
                (writer.write_async(&[0xAB; 9]).await, 8)
            };
            assert!(
                matches!(result, Err(OperationCancelledError(_))),
                "cancel final={final_packet}: {result:?}"
            );
            assert_eq!(
                writer.position(),
                expected_pos,
                "cancel final={final_packet}: payload cursor must be restored"
            );
            let message = writer.suspend();
            assert!(mock.data.is_empty(), "cancel final={final_packet}");
            assert!(message.nothing_sent(), "cancel final={final_packet}");

            // 2. Already-expired deadline before send.
            let mut mock = MockNetworkWriter::new(16);
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, Some(1), None);
            let (result, expected_pos) = if final_packet {
                writer.write_async(&[0xCD; 4]).await.unwrap();
                tokio::time::advance(Duration::from_secs(2)).await;
                (writer.finalize().await, 4)
            } else {
                tokio::time::advance(Duration::from_secs(2)).await;
                (writer.write_async(&[0xCD; 9]).await, 8)
            };
            assert!(
                matches!(result, Err(TimeoutError(_))),
                "expired final={final_packet}: {result:?}"
            );
            assert_eq!(
                writer.position(),
                expected_pos,
                "expired final={final_packet}: payload cursor must be restored"
            );
            let message = writer.suspend();
            assert!(mock.data.is_empty(), "expired final={final_packet}");
            assert!(message.nothing_sent(), "expired final={final_packet}");
        }
    }

    /// On a non-atomic byte stream, a synchronous send that finishes past the
    /// deadline must still advance `is_first_packet`, `packet_id`, `eom_pending`,
    /// and reset dispatch before returning `TimeoutError`, so a subsequent
    /// `EOM | IGNORE` withdrawal continues the message with packet ID 2 and no
    /// duplicate reset bit.
    #[tokio::test]
    async fn non_atomic_completed_send_past_deadline_advances_packet_accounting() {
        for final_packet in [false, true] {
            let mut mock = MockNetworkWriter::new(16);
            mock.set_reset_mode(ResetConnectionMode::Reset);
            mock.blocking_send = Some(Duration::from_millis(120));
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
            writer.operation_deadline = Some(Instant::now() + Duration::from_millis(50));

            let result = if final_packet {
                writer.write_async(&[0xAB; 4]).await.unwrap();
                writer.finalize().await
            } else {
                writer.write_async(&[0xAB; 9]).await
            };
            let message = writer.suspend();

            assert!(
                matches!(result, Err(TimeoutError(_))),
                "final={final_packet}: {result:?}"
            );
            assert!(message.send_attempted(), "final={final_packet}");
            assert!(!message.send_incomplete(), "final={final_packet}");
            assert!(!message.nothing_sent(), "final={final_packet}");
            assert_eq!(
                message.message_complete(),
                final_packet,
                "final={final_packet}"
            );
            assert!(
                !message.is_first_packet,
                "final={final_packet}: committed packet must clear is_first_packet"
            );
            assert_eq!(
                message.packet_id, 2,
                "final={final_packet}: committed packet must advance packet_id"
            );
            assert_eq!(
                message.eom_pending, !final_packet,
                "final={final_packet}: eom_pending must reflect packet finality"
            );
            assert!(
                mock.take_reset_dispatched(),
                "final={final_packet}: committed first packet must record reset dispatch"
            );

            if !final_packet {
                // Resuming the timed-out partial message to withdraw it (as
                // `withdraw_sent_message` does) must emit EOM | IGNORE as packet 2
                // without re-sending RESETCONNECTION.
                mock.blocking_send = None;
                let mut resumed = PacketWriter::resume(message, &mut mock);
                resumed.cancel_current_message().await.unwrap();
                assert_eq!(mock.data.len(), 16 + 8);
                let ignore_header = &mock.data[16..24];
                assert_eq!(
                    ignore_header[1],
                    PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
                    "withdrawal packet must carry EOM | IGNORE without RESETCONNECTION"
                );
                assert_eq!(
                    ignore_header[6], 2,
                    "withdrawal packet must continue with packet_id 2"
                );
            }
        }
    }

    /// A send that fails after committing its packet, as every frame an aborted
    /// `[MC-SMP]` driver still holds does, reports that failure. Only this
    /// writer's own expiry or cancellation leaves a committed packet for the
    /// multiplexer to write whole.
    #[tokio::test(start_paused = true)]
    async fn an_atomic_send_failing_after_its_commit_is_not_taken_for_sent() {
        fn driver_timeout() -> crate::error::Error {
            TimeoutError(TimeoutErrorType::String(
                "SMP physical write stalled past deadline".to_string(),
            ))
        }
        fn foreign_cancellation() -> crate::error::Error {
            OperationCancelledError("SMP send cancelled while flushing frame".to_string())
        }
        for failure in [driver_timeout as fn() -> _, foreign_cancellation] {
            for (timeout, with_cancel) in [(None, false), (Some(30), false), (None, true)] {
                let cancel = CancelHandle::new();
                let mut mock = MockNetworkWriter::atomic(16, CommitStall::CommitThenFail(failure));
                let mut writer = PacketWriter::new(
                    PacketType::SqlBatch,
                    &mut mock,
                    timeout,
                    with_cancel.then_some(&cancel),
                );
                writer.write_async(&[0xAB; 4]).await.unwrap();
                let started = Instant::now();
                let result = writer.finalize().await;
                let case = format!("{:?}, timeout {timeout:?}, cancel {with_cancel}", failure());
                assert_eq!(started.elapsed(), Duration::ZERO, "{case}");
                assert_eq!(
                    std::mem::discriminant(&result.unwrap_err()),
                    std::mem::discriminant(&failure()),
                    "{case}"
                );
                let message = writer.suspend();
                assert!(!message.message_complete(), "{case}");
                assert!(!message.nothing_sent(), "{case}: the frame was committed");
            }
        }
    }

    /// The per-unit encoder `write_string_unicode_async` replaced, kept as its
    /// differential oracle.
    async fn write_string_unicode_reference(
        writer: &mut PacketWriter<'_>,
        value: &str,
    ) -> TdsResult<()> {
        let mut utf16_iter = value.encode_utf16();
        loop {
            let packet_space_left = writer.max_payload_size - writer.position() as usize;
            let u16_units_available = packet_space_left / 2;
            if u16_units_available == 0 {
                if packet_space_left == 1 {
                    if let Some(u16_char) = utf16_iter.next() {
                        writer.write_byte_async(u16_char as u8).await?;
                        writer.write_byte_async((u16_char >> 8) as u8).await?;
                        continue;
                    } else {
                        return Ok(());
                    }
                }
                writer.populate_header_and_send(false, false).await?;
                writer
                    .payload_cursor
                    .set_position(PacketWriter::PACKET_HEADER_SIZE as u64);
                continue;
            }
            let mut units_written = 0;
            for _ in 0..u16_units_available {
                if let Some(u16_char) = utf16_iter.next() {
                    writer.write_u16_unchecked(u16_char);
                    units_written += 1;
                } else {
                    if units_written > 0 {
                        writer.check_overflow().await?;
                    }
                    return Ok(());
                }
            }
            if units_written > 0 {
                writer.check_overflow().await?;
            }
        }
    }

    /// The packet count and buffered payload after the string, and the wire
    /// bytes after `finalize`. Together they pin packet boundaries, including
    /// an eager send on an exact fill.
    fn encode_with(
        packet_size: u32,
        prefix: usize,
        value: &str,
        reference: bool,
    ) -> (u8, usize, Vec<u8>, Vec<u8>) {
        let mut mock = MockNetworkWriter::new(packet_size);
        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
        let filler: Vec<u8> = (0..prefix).map(|index| index as u8 | 0x80).collect();
        block_on(writer.write_async(&filler)).unwrap();
        if reference {
            block_on(write_string_unicode_reference(&mut writer, value)).unwrap();
        } else {
            block_on(writer.write_string_unicode_async(value)).unwrap();
        }
        let packet_id = writer.packet_id;
        let position = writer.payload_cursor.position() as usize;
        let payload = writer.payload_cursor.get_ref();
        let buffered = payload[..position.min(payload.len())].to_vec();
        block_on(writer.finalize()).unwrap();
        (packet_id, position, buffered, mock.data)
    }

    fn assert_encode_matches_reference(packet_size: u32, prefix: usize, value: &str) {
        assert_eq!(
            encode_with(packet_size, prefix, value, false),
            encode_with(packet_size, prefix, value, true),
            "packet {packet_size} prefix {prefix} value {value:?}"
        );
    }

    const ENCODE_PACKET_SIZES: [u32; 5] = [512, 513, 517, 4096, 16250];

    fn encode_prefixes(packet_size: u32) -> Vec<usize> {
        let max = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
        vec![0, 1, 2, 3, max - 3, max - 2, max - 1, max]
    }

    #[test]
    fn bulk_utf16_encode_matches_per_unit_encode_for_ascii() {
        for packet_size in ENCODE_PACKET_SIZES {
            let max = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
            let mut lengths: Vec<usize> = (0..=40).collect();
            for packets in 1..=4 {
                let units = packets * max / 2;
                lengths.extend(units.saturating_sub(3)..=units + 3);
            }
            lengths.extend([70_000, 16_384]);
            for prefix in encode_prefixes(packet_size) {
                for &len in &lengths {
                    let value: String = (0..len).map(|i| (b'!' + (i % 90) as u8) as char).collect();
                    assert_encode_matches_reference(packet_size, prefix, &value);
                }
            }
        }
    }

    #[test]
    fn bulk_utf16_encode_matches_per_unit_encode_at_every_boundary() {
        for packet_size in ENCODE_PACKET_SIZES {
            let max = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
            for prefix in [0, 1, 2, 3] {
                let edge = (max - prefix) / 2;
                let leads = (0..=40)
                    .chain(250..=260)
                    .chain(edge - 3..=edge + 3)
                    .chain(edge + max / 2 - 3..=edge + max / 2 + 3);
                for lead in leads {
                    for special in [
                        "😀",
                        "é",
                        "東",
                        "\u{7f}",
                        "\u{80}",
                        "\u{ffff}",
                        "\u{10ffff}",
                    ] {
                        let value = format!("{}{special}{}", "a".repeat(lead), "b".repeat(300));
                        assert_encode_matches_reference(packet_size, prefix, &value);
                        let value = format!("{}{special}", "a".repeat(lead));
                        assert_encode_matches_reference(packet_size, prefix, &value);
                    }
                }
            }
        }
    }

    /// Deterministic generator for randomized wire-equivalence tests.
    pub(crate) struct SplitMix64(pub(crate) u64);

    impl SplitMix64 {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        pub(crate) fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    #[test]
    fn bulk_utf16_encode_matches_per_unit_encode_for_mixed_text() {
        const ALPHABET: &[&str] = &["a", "\u{7f}", "\u{80}", "é", "東", "😀", "\u{10ffff}", "\0"];
        let mut rng = SplitMix64(0x7574_6631_362D_7772);
        for packet_size in ENCODE_PACKET_SIZES {
            let max = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
            for _ in 0..400 {
                let len = rng.below(3 * max);
                let value: String = (0..len)
                    .map(|_| match rng.below(4) {
                        0 => ALPHABET[rng.below(ALPHABET.len())],
                        _ => "x",
                    })
                    .collect();
                let prefixes = encode_prefixes(packet_size);
                let prefix = prefixes[rng.below(prefixes.len())];
                assert_encode_matches_reference(packet_size, prefix, &value);
            }
        }
    }

    #[test]
    fn empty_string_flushes_a_full_packet_like_per_unit_encode() {
        for packet_size in ENCODE_PACKET_SIZES {
            let max = packet_size as usize - PacketWriter::PACKET_HEADER_SIZE;
            for prefix in [max, max - 1] {
                let (_, position, _, _) = encode_with(packet_size, prefix, "", false);
                assert_eq!(position == PacketWriter::PACKET_HEADER_SIZE, prefix == max);
                assert_encode_matches_reference(packet_size, prefix, "");
            }
        }
    }

    #[test]
    fn bulk_utf16_encode_does_not_grow_the_future() {
        let mut mock = MockNetworkWriter::new(512);
        let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut mock, None, None);
        let bulk = size_of_val(&writer.write_string_unicode_async("x"));
        let reference = size_of_val(&write_string_unicode_reference(&mut writer, "x"));
        assert!(bulk <= reference, "bulk {bulk} > reference {reference}");
    }
}
