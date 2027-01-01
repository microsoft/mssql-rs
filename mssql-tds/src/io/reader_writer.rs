// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::transport::network_transport::TransportSslHandler;
use crate::core::{NegotiatedEncryptionSetting, TdsResult};
use crate::handler::handler_factory::SessionSettings;
use crate::message::messages::ResetConnectionMode;
use async_trait::async_trait;

#[async_trait]
pub(crate) trait NetworkWriter: Send + Sync + TransportSslHandler {
    async fn send(&mut self, data: &[u8]) -> TdsResult<()>;

    /// Sends one packet bounded by an optional exact deadline for transports
    /// whose commit path enforces under-lock deadlines (e.g. `[MC-SMP]`).
    async fn send_until(
        &mut self,
        data: &[u8],
        deadline: Option<tokio::time::Instant>,
    ) -> TdsResult<()> {
        self.send_bounded(data, deadline, deadline, None).await
    }

    /// Sends one packet with separate precommit gating (`precommit_deadline`,
    /// `cancel`, checked before committing to the stream/command queue) and
    /// postcommit driver stall watchdog (`watchdog_deadline`, strictly `None`
    /// for ordinary query timeouts so they never abort a shared physical
    /// connection, `#9`).
    async fn send_bounded(
        &mut self,
        data: &[u8],
        _precommit_deadline: Option<tokio::time::Instant>,
        _watchdog_deadline: Option<tokio::time::Instant>,
        _cancel: Option<&crate::core::CancelHandle>,
    ) -> TdsResult<()> {
        self.send(data).await
    }

    fn packet_size(&self) -> u32;
    fn get_encryption_setting(&self) -> NegotiatedEncryptionSetting;

    /// Records that the next SQL Batch, RPC, or Transaction Manager request
    /// sent on this connection should carry a connection-reset request in its
    /// packet header. Connection-level state, consumed by the packet writer.
    ///
    /// The default implementation is a no-op so that transports which do not
    /// support connection pooling (e.g. test mocks) need not implement it.
    fn set_reset_mode(&mut self, _mode: ResetConnectionMode) {}

    /// Atomically reads and clears any pending connection-reset request set via
    /// [`set_reset_mode`](Self::set_reset_mode). Returns
    /// [`ResetConnectionMode::None`] when no reset is pending.
    fn take_reset_mode(&mut self) -> ResetConnectionMode {
        ResetConnectionMode::None
    }

    /// Records that a packet header carrying the reset request taken by
    /// [`take_reset_mode`](Self::take_reset_mode) reached the wire, so the
    /// server now owes a `ResetConnection` ENVCHANGE for it.
    ///
    /// The packet writer, not the client, consumes the armed mode, so this is
    /// how `TdsClient` learns that the bit was actually sent and that the
    /// acknowledgement is now verifiable.
    ///
    /// Deliberately has no default body, unlike the reset-mode accessors above:
    /// this pair backs a safety check, and a transport that silently forgot it
    /// would disable acknowledgement verification with no compile error.
    fn note_reset_dispatched(&mut self);

    /// Atomically reads and clears the record left by
    /// [`note_reset_dispatched`](Self::note_reset_dispatched).
    fn take_reset_dispatched(&mut self) -> bool;

    /// As [`take_reset_dispatched`](Self::take_reset_dispatched), but returns
    /// `None` without consuming the record or its refusal handle while a queued
    /// `[MC-SMP]` reset packet is still pending wire stamping in `SmpDriver`.
    ///
    /// Request-boundary and response-token verification paths use this instead
    /// of [`take_reset_dispatched`](Self::take_reset_dispatched) so an early
    /// re-entry before stamping neither discards the reset arm (if the queued
    /// start is later refused) nor re-arms a duplicate reset (if it is stamped).
    fn take_settled_reset_dispatched(&mut self) -> Option<bool> {
        Some(self.take_reset_dispatched())
    }

    /// True when the TDS packet most recently framed on this transport contained
    /// inbound `[MC-SMP]` bytes dequeued while an outbound `DATA` frame was still
    /// queued unstamped in `SmpDriver`, so tokens parsed from it cannot belong to
    /// that queued request's response.
    fn is_pre_stamp_response(&self) -> bool {
        false
    }

    /// Whether this transport commits each packet whole or not at all, so a
    /// dropped [`send`](Self::send) can never leave a partial packet on the wire.
    /// True for `[MC-SMP]` sessions, whose `DATA` frames the multiplexer writes
    /// whole once committed (MC-SMP 3.1.4.3); false for a byte stream.
    fn atomic_packet_sends(&self) -> bool {
        false
    }

    /// Forgets the commit record of an earlier send. Called before every send
    /// on a transport with [`atomic_packet_sends`](Self::atomic_packet_sends).
    fn begin_packet_send(&mut self) {}

    /// Reads and clears whether the packet passed to the last
    /// [`send`](Self::send) was committed, even if that send was dropped or
    /// failed afterwards.
    fn take_last_send_committed(&mut self) -> bool {
        false
    }

    /// Returns the TLS channel binding token (`tls-unique`, RFC 5929 §3) for
    /// the active connection, if one is available.
    ///
    /// Used to populate channel bindings for integrated-auth Extended
    /// Protection. The default implementation returns `None` so transports
    /// that do not support TLS (e.g. test mocks) need not implement it.
    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        None
    }
}

#[async_trait]
pub(crate) trait NetworkReader: Send {
    fn packet_size(&self) -> u32;
}

#[async_trait]
pub(crate) trait NetworkReaderWriter: NetworkReader + NetworkWriter {
    fn notify_encryption_setting_change(&mut self, setting: NegotiatedEncryptionSetting);
    fn notify_session_setting_change(&mut self, settings: &SessionSettings);
    fn as_writer(&mut self) -> &mut dyn NetworkWriter;
}

#[cfg(test)]
mod tests {
    use crate::connection::client_context::ClientContext;
    use crate::connection::transport::network_transport::tests::MAX_BUFFER_SIZE;
    use crate::connection::transport::network_transport::tests::create_readable_network_transport;
    use crate::io::reader_writer::NetworkWriter;
    use futures::StreamExt;
    use rand::Rng;
    use tokio_util::codec::{BytesCodec, FramedRead};

    #[tokio::test]
    async fn test_send_data() {
        let context = ClientContext::default();
        let (transport, server_side) = create_readable_network_transport(&context);

        let mut network_writer = transport;

        // Fill data_to_send with random values
        let mut rng = rand::rng();
        let data_vector: Vec<u8> = (0..MAX_BUFFER_SIZE).map(|_| rng.random()).collect();

        // Setup the reader to read the data.
        let mut framed_reader = FramedRead::new(server_side, BytesCodec::new());

        // Send the data and read it from the other end of the pipe.
        let result = network_writer.send(&data_vector[..]).await;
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
}
