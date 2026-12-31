// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test-only plumbing for feeding hand-built TDS packets to a real
//! [`NetworkTransport`].
//!
//! This lives outside both `io` and `connection::transport` on purpose: it
//! spans the two layers (it builds `io`-shaped packets and hands them to a
//! `connection::transport` reader), so parking it in either one makes that
//! module's tests depend on the other. Reader tests, transport tests, and the
//! token parser tests all pull from here instead.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use byteorder::{BigEndian, ByteOrder, LittleEndian};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, duplex,
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::connection::client_context::ClientContext;
use crate::connection::transport::network_transport::{NetworkTransport, Stream};
use crate::connection::transport::ssl_handler::SslHandler;
use crate::message::messages::{PacketStatusFlags, PacketType};

/// An ATTENTION, which carries no data (MS-TDS 2.2.3.1.1): its 8-byte packet
/// header alone, with Type 6, Status EOM, Length 8 (big-endian), SPID 0,
/// PacketID 1 and Window 0.
pub(crate) const ATTENTION_PACKET: [u8; 8] = [0x06, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];

/// Reads one whole TDS message from a test peer: its packets through the one
/// whose status has EOM (MS-TDS 2.2.3.1.2), headers included. A peer compares
/// a message exactly with this, because a suffix of everything received can
/// match the payload of some other packet.
pub(crate) async fn read_tds_message<R: AsyncRead + Unpin>(peer: &mut R) -> Vec<u8> {
    let mut message = Vec::new();
    loop {
        let mut header = [0u8; 8];
        peer.read_exact(&mut header)
            .await
            .expect("the stream ended before a packet header");
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        assert!(
            length >= 8,
            "packet length {length} is shorter than its header"
        );
        message.extend_from_slice(&header);
        let body = message.len();
        message.resize(body + length - 8, 0);
        peer.read_exact(&mut message[body..])
            .await
            .expect("the stream ended mid-packet");
        if header[1] & PacketStatusFlags::Eom as u8 != 0 {
            return message;
        }
    }
}

/// Reads one transaction-manager message and returns its request body after
/// ALL_HEADERS (MS-TDS 2.2.6.9): RequestType, then RequestPayload. A peer that
/// answers a follow-up checks it with this, so a stray message cannot receive
/// the follow-up's reply. Every packet must be a transaction-manager packet
/// without IGNORE, which the server discards (MS-TDS 2.2.3.1.2); their payloads
/// are joined without headers. ALL_HEADERS must lie wholly in the first packet
/// and be exactly one transaction descriptor header (MS-TDS 2.2.5.3, 2.2.5.3.2).
pub(crate) async fn read_transaction_manager_request<R: AsyncRead + Unpin>(
    peer: &mut R,
) -> Vec<u8> {
    const ALL_HEADERS_LENGTH: usize = 22;
    let mut payload = Vec::new();
    loop {
        let mut header = [0u8; 8];
        peer.read_exact(&mut header)
            .await
            .expect("the stream ended before a packet header");
        assert_eq!(
            header[0],
            PacketType::TransactionManager as u8,
            "expected a transaction-manager packet, got header {header:?}"
        );
        assert_eq!(
            header[1] & PacketStatusFlags::Ignore as u8,
            0,
            "the server discards a packet marked IGNORE: header {header:?}"
        );
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        assert!(
            length >= 8,
            "packet length {length} is shorter than its header"
        );
        let first_packet = payload.is_empty();
        let body = payload.len();
        payload.resize(body + length - 8, 0);
        peer.read_exact(&mut payload[body..])
            .await
            .expect("the stream ended mid-packet");
        if first_packet {
            assert!(
                payload.len() >= ALL_HEADERS_LENGTH,
                "the first packet does not carry ALL_HEADERS: {payload:?}"
            );
        }
        if header[1] & PacketStatusFlags::Eom as u8 != 0 {
            break;
        }
    }
    assert_eq!(
        (
            LittleEndian::read_u32(&payload[0..4]),
            LittleEndian::read_u32(&payload[4..8]),
            LittleEndian::read_u16(&payload[8..10]),
        ),
        (ALL_HEADERS_LENGTH as u32, 18, 2),
        "ALL_HEADERS is not one transaction descriptor header: {payload:?}"
    );
    payload.split_off(ALL_HEADERS_LENGTH)
}

/// TM_SAVE_XACT (RequestType 9) with its savepoint name as a UTF-16 byte
/// length and the name (MS-TDS 2.2.6.9).
pub(crate) fn save_transaction_request(name: &str) -> Vec<u8> {
    let name = encode_utf16_le(name);
    [&[9, 0, name.len() as u8][..], &name].concat()
}

/// TM_GET_DTC_ADDRESS (RequestType 0) with an empty US_VARBYTE payload
/// (MS-TDS 2.2.6.9).
pub(crate) const GET_DTC_ADDRESS_REQUEST: [u8; 4] = [0, 0, 0, 0];

macro_rules! append_method {
    ($name:ident, $type:ty, $size:expr_2021, $write_fn:ident) => {
        pub(crate) fn $name(&mut self, number: $type) -> &mut TestPacketBuilder {
            let mut buffer = [0u8; $size];
            LittleEndian::$write_fn(&mut buffer, number);
            self.data.extend_from_slice(&buffer);
            self
        }
    };
}

/// Builds a single well-formed TDS packet: an 8-byte header (EOM status,
/// big-endian length) followed by the appended payload bytes.
pub(crate) struct TestPacketBuilder {
    data: Vec<u8>,
}

impl TestPacketBuilder {
    pub(crate) fn new(packet_type: PacketType) -> TestPacketBuilder {
        let mut data: Vec<u8> = vec![0; 8];
        // Set status to EOM by default
        data[1] = 0x1;
        data[0] = packet_type as u8;

        TestPacketBuilder { data }
    }

    pub(crate) fn append_byte(&mut self, byte: u8) -> &mut TestPacketBuilder {
        self.data.push(byte);
        self
    }

    pub(crate) fn append_bytes(&mut self, bytes: &[u8]) -> &mut TestPacketBuilder {
        self.data.extend_from_slice(bytes);
        self
    }

    /// Clears the end-of-message flag so this packet is framed as a
    /// continuation of a multi-packet message.
    ///
    /// [`new`](Self::new) sets EOM by default, which is right for a
    /// single-packet message but wrong for every packet of a message except the
    /// last one.
    pub(crate) fn continuation(&mut self) -> &mut TestPacketBuilder {
        self.data[1] &= !(PacketStatusFlags::Eom as u8);
        self
    }

    append_method!(append_u16, u16, 2, write_u16);
    append_method!(append_i16, i16, 2, write_i16);
    append_method!(append_f32, f32, 4, write_f32);
    append_method!(append_f64, f64, 8, write_f64);
    append_method!(append_i64, i64, 8, write_i64);
    append_method!(append_u32, u32, 4, write_u32);
    append_method!(append_i32, i32, 4, write_i32);
    append_method!(append_u64, u64, 8, write_u64);

    /// Writes the total packet length (header + payload) into the header's
    /// big-endian length field, per TDS.
    pub(crate) fn build(&mut self) -> Vec<u8> {
        let total = u16::try_from(self.data.len()).expect("test packet exceeds u16 length");
        BigEndian::write_u16(&mut self.data[2..4], total);
        self.data.clone()
    }
}

/// Encodes `value` as little-endian UTF-16 bytes, the on-the-wire form of
/// TDS unicode strings.
pub(crate) fn encode_utf16_le(value: &str) -> Vec<u8> {
    value
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

pub(crate) fn build_duplex_transport(client_side: DuplexStream) -> NetworkTransport {
    build_transport_over(Box::new(client_side))
}

/// A duplex stream whose graceful shutdown fails, as on a socket whose last
/// write just failed, or never completes. `aborted` records whether the stream
/// was aborted.
pub(crate) struct FailingShutdownStream {
    inner: DuplexStream,
    shutdown_hangs: bool,
    pub(crate) aborted: Arc<AtomicBool>,
}

impl FailingShutdownStream {
    pub(crate) fn new(inner: DuplexStream) -> Self {
        Self {
            inner,
            shutdown_hangs: false,
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn hanging(inner: DuplexStream) -> Self {
        Self {
            shutdown_hangs: true,
            ..Self::new(inner)
        }
    }
}

impl AsyncRead for FailingShutdownStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for FailingShutdownStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.shutdown_hangs {
            return Poll::Pending;
        }
        Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "synthetic shutdown failure",
        )))
    }
}

impl Stream for FailingShutdownStream {
    fn tls_handshake_starting(&mut self) {}
    fn tls_handshake_completed(&mut self) {}
    fn abort(&mut self) {
        self.aborted.store(true, Ordering::SeqCst);
    }
    fn delimits_writes(&self) -> bool {
        false
    }
}

pub(crate) fn build_transport_over(stream: Box<dyn Stream>) -> NetworkTransport {
    let context = ClientContext::default();
    NetworkTransport::new(
        stream,
        SslHandler {
            server_host_name: context.transport_context.get_server_name().clone(),
            encryption_options: context.encryption_options.clone(),
        },
        context.packet_size as u32,
        context.encryption_options.mode,
        false,
    )
}

/// Waits for the client side of `peer` to be released and asserts that no
/// bytes were written before it was.
pub(crate) async fn assert_peer_released_without_bytes(peer: &mut DuplexStream, context: &str) {
    let mut received = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        peer.read_to_end(&mut received),
    )
    .await
    .unwrap_or_else(|_| panic!("{context}: the stream was not released"))
    .unwrap();
    assert!(received.is_empty(), "{context}: {received:?}");
}

/// Builds a `NetworkTransport` whose read side is pre-loaded with `data`.
/// The writer half is dropped once `data` is written, so reads observe EOF
/// after it is drained.
///
/// The duplex buffer holds all of `data`, so it arrives in as few reads as the
/// reader asks for — use [`create_network_transport_with_chunked_data`] to
/// force fragmented reads. Every TDS packet in `data` must be at most 8000
/// bytes in total (the default negotiated packet size), or `get_new_tds_packet`
/// rejects it.
pub(crate) fn create_network_transport_with_data(data: &[u8]) -> NetworkTransport {
    create_network_transport_with_chunked_data(data, data.len().max(1))
}

/// Builds a `NetworkTransport` fed `data` in `chunk_size` pieces, so reads
/// observe the header and payload splits a real socket can produce.
///
/// The duplex buffer is sized to one chunk, so the writer blocks until the
/// reader drains each piece. Supplying fewer bytes than a packet header
/// advertises leaves the reader at EOF mid-packet.
pub(crate) fn create_network_transport_with_chunked_data(
    data: &[u8],
    chunk_size: usize,
) -> NetworkTransport {
    let chunk_size = chunk_size.max(1);
    let (client_side, mut server_side) = duplex(chunk_size);
    let owned = data.to_vec();
    tokio::spawn(async move {
        for chunk in owned.chunks(chunk_size) {
            if server_side.write_all(chunk).await.is_err() {
                return;
            }
        }
    });

    build_duplex_transport(client_side)
}

/// Builds a `NetworkTransport` fed `data` whose peer stays **connected** after
/// the data is drained.
///
/// [`create_network_transport_with_data`] drops its writer, so a starved reader
/// observes EOF and errors out. That masks no-progress bugs: a loop that fails
/// to advance is rescued by the EOF rather than spinning. Holding the peer open
/// reproduces real server behavior — the socket simply goes quiet — so a reader
/// that cannot make progress blocks forever instead of erroring. Tests using
/// this helper must therefore bound themselves with `tokio::time::timeout`.
pub(crate) fn create_network_transport_with_live_peer(data: &[u8]) -> NetworkTransport {
    let (client_side, mut server_side) = duplex(data.len().max(1));
    let owned = data.to_vec();
    tokio::spawn(async move {
        let _ = server_side.write_all(&owned).await;
        // Parks forever, keeping `server_side` alive so the reader never sees EOF.
        std::future::pending::<()>().await;
    });

    build_duplex_transport(client_side)
}

/// Builds a `NetworkTransport` fed `data` whose peer stays connected **and**
/// reads everything the client sends, handing those bytes back on the returned
/// channel.
///
/// [`create_network_transport_with_live_peer`] never reads, and sizes its
/// duplex buffer to `data` alone, so a client that writes anything fills that
/// buffer and blocks. Cancellation writes before it reads — it sends an
/// ATTENTION packet and then drains for the acknowledgement — so testing it
/// needs a peer that keeps the write direction moving. The captured bytes let a
/// test confirm the ATTENTION really went out.
///
/// The peer never closes, so a client that cannot make progress blocks forever
/// rather than being rescued by EOF. Tests using this helper must bound
/// themselves with `tokio::time::timeout`.
pub(crate) fn create_network_transport_with_live_peer_capturing_writes(
    data: &[u8],
) -> (NetworkTransport, UnboundedReceiver<Vec<u8>>) {
    let (client_side, mut server_side) = duplex(data.len().max(4096));
    let (sender, receiver) = unbounded_channel();
    let owned = data.to_vec();
    tokio::spawn(async move {
        let _ = server_side.write_all(&owned).await;
        let mut buffer = [0u8; 512];
        while let Ok(read) = server_side.read(&mut buffer).await {
            if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
        // Parks forever, keeping `server_side` alive so the client never sees EOF.
        std::future::pending::<()>().await;
    });

    (build_duplex_transport(client_side), receiver)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_packet_builder_writes_total_length_in_header() {
        let mut builder = TestPacketBuilder::new(PacketType::PreLogin);
        builder.append_bytes(&[0u8; 12]);
        let packet = builder.build();

        assert_eq!(packet.len(), 20);
        assert_eq!(
            BigEndian::read_u16(&packet[2..4]),
            20,
            "header must carry total length, not payload length"
        );
    }

    /// ALL_HEADERS with one transaction descriptor header (MS-TDS 2.2.5.3.2):
    /// TotalLength 22, HeaderLength 18, HeaderType 2, descriptor, and an
    /// outstanding request count of 1.
    fn transaction_descriptor_headers() -> Vec<u8> {
        let mut headers = Vec::new();
        headers.extend_from_slice(&22_u32.to_le_bytes());
        headers.extend_from_slice(&18_u32.to_le_bytes());
        headers.extend_from_slice(&2_u16.to_le_bytes());
        headers.extend_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
        headers.extend_from_slice(&1_u32.to_le_bytes());
        headers
    }

    async fn read_request_from(packets: &[Vec<u8>]) -> Vec<u8> {
        let (mut client, mut peer) = duplex(1024);
        client.write_all(&packets.concat()).await.unwrap();
        // Dropped so a read past the fixture fails at EOF rather than hanging.
        drop(client);
        read_transaction_manager_request(&mut peer).await
    }

    fn split_save_request(at: usize) -> [Vec<u8>; 2] {
        let message = [
            transaction_descriptor_headers(),
            save_transaction_request("point"),
        ]
        .concat();
        let (first, second) = message.split_at(at);
        [
            TestPacketBuilder::new(PacketType::TransactionManager)
                .continuation()
                .append_bytes(first)
                .build(),
            TestPacketBuilder::new(PacketType::TransactionManager)
                .append_bytes(second)
                .build(),
        ]
    }

    #[tokio::test]
    async fn transaction_manager_request_joins_split_payloads_without_headers() {
        // Split inside the request body, after ALL_HEADERS and RequestType.
        assert_eq!(
            read_request_from(&split_save_request(24)).await,
            save_transaction_request("point")
        );
    }

    #[tokio::test]
    #[should_panic(expected = "the first packet does not carry ALL_HEADERS")]
    async fn transaction_manager_request_with_split_all_headers_is_rejected() {
        read_request_from(&split_save_request(17)).await;
    }

    #[tokio::test]
    #[should_panic(expected = "the server discards a packet marked IGNORE")]
    async fn transaction_manager_request_marked_ignore_is_rejected() {
        let mut packet = TestPacketBuilder::new(PacketType::TransactionManager)
            .append_bytes(&transaction_descriptor_headers())
            .append_bytes(&save_transaction_request("point"))
            .build();
        packet[1] |= PacketStatusFlags::Ignore as u8;
        read_request_from(&[packet]).await;
    }

    #[tokio::test]
    async fn tds_message_spans_packets_through_eom() {
        // A two-packet SQL batch ("ab" as UTF-16), then a standalone ATTENTION.
        let mut bytes = vec![
            0x01, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x01, 0x00, b'a', 0x00, //
            0x01, 0x01, 0x00, 0x0a, 0x00, 0x00, 0x02, 0x00, b'b', 0x00,
        ];
        bytes.extend_from_slice(&ATTENTION_PACKET);
        let (mut client, mut peer) = duplex(1024);
        client.write_all(&bytes).await.unwrap();
        drop(client);
        assert_eq!(read_tds_message(&mut peer).await, bytes[..20]);
        assert_eq!(read_tds_message(&mut peer).await, ATTENTION_PACKET);
    }

    #[tokio::test]
    #[should_panic(expected = "the first packet does not carry ALL_HEADERS")]
    async fn transaction_manager_request_without_all_headers_is_rejected() {
        let packet = TestPacketBuilder::new(PacketType::TransactionManager)
            .append_bytes(&GET_DTC_ADDRESS_REQUEST)
            .build();
        read_request_from(&[packet]).await;
    }

    #[tokio::test]
    #[should_panic(expected = "ALL_HEADERS is not one transaction descriptor header")]
    async fn transaction_manager_request_with_a_zero_header_length_is_rejected() {
        let mut message = vec![0; 22];
        message.extend_from_slice(&GET_DTC_ADDRESS_REQUEST);
        let packet = TestPacketBuilder::new(PacketType::TransactionManager)
            .append_bytes(&message)
            .build();
        read_request_from(&[packet]).await;
    }

    #[test]
    fn test_packet_builder_empty_payload_length_is_header_only() {
        let packet = TestPacketBuilder::new(PacketType::TabularResult).build();

        assert_eq!(packet.len(), 8);
        assert_eq!(BigEndian::read_u16(&packet[2..4]), 8);
    }
}
