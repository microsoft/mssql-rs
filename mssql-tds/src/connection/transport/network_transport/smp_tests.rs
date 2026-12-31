// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::smp_io::*;
use super::tests::{
    MAX_BUFFER_SIZE, cancelled_handle, create_readable_network_transport, is_known_dead,
    tabular_packet,
};
use super::*;
use crate::connection::client_context::ClientContext;
use crate::connection::transport::smp::io::MAX_INLINE_FRAMES;
use crate::connection::transport::smp::{
    INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpFlags, SmpHeader, SmpMultiplexer, SmpSessionState,
};
use crate::connection::transport::tds_transport::TdsTransport;
use crate::datatypes::sqldatatypes::{TdsDataType, TypeInfo};
use crate::message::messages::PacketType;
use crate::query::metadata::ColumnMetadata;
use futures::FutureExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{DuplexStream, duplex};

#[tokio::test(start_paused = true)]
async fn close_transport_aborts_and_drops_direct_stream_on_cancel_or_error_but_not_clean_close() {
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

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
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

    fn make_transport(mode: ShutdownMode) -> (NetworkTransport, Arc<AtomicBool>, Arc<AtomicBool>) {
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
        let res = timeout(Duration::from_millis(50), transport.close_transport()).await;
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

#[tokio::test(start_paused = true)]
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

#[tokio::test(start_paused = true)]
async fn a_smp_read_dropped_mid_packet_leaves_its_part_for_the_next_read() {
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

/// A parked MARS placeholder, built on every session release, allocates no
/// read buffer until a reader is reset on it.
#[test]
fn parked_smp_transport_defers_its_read_buffer() {
    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 4096,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };
    let mut transport = NetworkTransport::from_smp_template_parked(&template);
    assert_eq!(transport.tds_read_buffer.working_buffer.capacity(), 0);
    assert!(TdsTransport::is_connection_dead(&transport));
    assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
    assert_eq!(transport.smp_granted_growth(), 0);

    TdsTransport::reset_reader(&mut transport);
    assert_eq!(transport.tds_read_buffer.working_buffer.len(), 2 * 4096);
    assert_eq!(transport.tds_read_buffer.max_packet_size, 4096);
}

/// An SMP-backed transport whose peer has already consumed the session's SYN.
async fn create_smp_network_transport(packet_size: u32) -> (NetworkTransport, DuplexStream) {
    create_smp_network_transport_with_window(packet_size, INITIAL_SMP_WINDOW).await
}

/// As [`create_smp_network_transport`], with a session receive window of
/// `window` packets.
async fn create_smp_network_transport_with_window(
    packet_size: u32,
    window: u32,
) -> (NetworkTransport, DuplexStream) {
    let (client_side, mut server_side) = duplex(MAX_BUFFER_SIZE);
    let mux = SmpMultiplexer::start(Box::new(client_side), window);
    let session = mux.open_session().unwrap();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server_side.read_exact(&mut syn).await.unwrap();
    assert_eq!(SmpHeader::decode(&syn).unwrap(), SmpHeader::syn(0, window));
    let template = SmpTransportTemplate {
        encryption: None,
        packet_size,
        server_spid: 0,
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

fn encode_frame(header: SmpHeader, payload: &[u8]) -> Vec<u8> {
    header.encode_with_payload(payload)
}

async fn write_smp_frame(peer: &mut DuplexStream, header: SmpHeader, payload: &[u8]) {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    peer.write_all(&raw).await.unwrap();
    peer.write_all(payload).await.unwrap();
}

/// Closing a session queues its FIN behind the frames already committed and
/// returns at once, so a peer that stopped reading another session's frame
/// cannot hold the close open (MC-SMP 3.1.4.4).
#[tokio::test(start_paused = true)]
async fn closing_a_smp_session_does_not_wait_for_its_fin_to_reach_the_wire() {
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
        server_spid: 0,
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
#[tokio::test(start_paused = true)]
async fn a_smp_response_streams_until_its_eom_packet() {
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
        assert_eq!(mux.demand_mode(), seq == 16, "packet {seq}");
    }
}

/// While a response streams, the reader frames its packets straight from the
/// connection's read buffer and lets go of each payload once it has copied all
/// of it out, even one holding more packets than its own buffer takes at once,
/// so its next read reuses that buffer.
#[tokio::test(start_paused = true)]
async fn a_streaming_smp_reader_reads_into_the_same_buffer_again() {
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    let mux = transport.smp_session().unwrap().multiplexer();
    frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
    assert!(mux.demand_mode());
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
#[tokio::test(start_paused = true)]
async fn a_smp_request_on_a_session_closed_while_another_streams_fails_alone() {
    let (mut streaming, mut server) = create_smp_network_transport(512).await;
    let mux = streaming.smp_session().unwrap().multiplexer();
    let mut idle = NetworkTransport::from_smp_session(
        mux.open_session().unwrap(),
        &streaming.smp_transport_template(),
    );
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    frame_unended_packets(&mut streaming, &mut server, STREAMED_RESPONSE_PACKETS).await;
    assert!(mux.demand_mode());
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
#[tokio::test(start_paused = true)]
async fn an_abandoned_smp_read_leaves_no_read_demand() {
    for abandon in [
        "probe",
        "lookahead past its deadline",
        "cancelled lookahead",
        "dropped read",
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session().unwrap().multiplexer();
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        assert!(mux.demand_mode());
        let counted = || async {
            while !mux.has_read_waiters() {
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
                let lookahead =
                    transport.wanted_token_within(Duration::from_secs(10), Some(&cancel), |_| true);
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
        assert!(!mux.has_read_waiters(), "{abandon}");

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
#[tokio::test(start_paused = true)]
async fn waiting_for_a_wanted_token_wakes_on_a_later_smp_packet() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_fin_during_a_wanted_token_wait_closes_the_transport() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_frame_larger_than_the_read_buffer_is_read_packet_by_packet() {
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
/// too (see `SmpSession::poll_recv_data_with_budget`): the synchronous probe
/// reports "not ready" after one budget, and the waiting read wakes itself
/// past each budget without another frame arriving, while the first part of a
/// TDS packet split around the burst stays parked across the yields.
#[tokio::test(start_paused = true)]
async fn a_tds_packet_split_around_a_burst_of_empty_smp_frames_is_read_a_budget_per_poll() {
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
        let (mut transport, mut server) = create_smp_network_transport_with_window(512, 32).await;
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
#[tokio::test(start_paused = true)]
async fn fragmented_smp_reads_share_one_budget_per_outer_poll() {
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
                    write_smp_frame(&mut server, SmpHeader::data(0, 0, seq, 4).unwrap(), &[]).await;
                    seq += 1;
                }
                write_smp_frame(&mut server, SmpHeader::data(0, 1, seq, 4).unwrap(), &[byte]).await;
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
                    let (size, polls, wakes) = count_polls(transport.get_new_tds_packet()).await;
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
        let (mut transport, mut server) = create_smp_network_transport_with_window(512, 64).await;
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
        let (mut transport, mut server) = create_smp_network_transport_with_window(512, 64).await;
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
        let mut read_buf = ReadBuf::new(&mut out);
        assert_eq!(
            transport
                .try_read_buffered_plp(&mut plp_state, &mut read_buf)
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
                .read_active_plp_bytes(&mut plp_state, None, None, &mut read_buf)
                .await
                .unwrap(),
            VALUE_LEN
        );
        assert!(read_buf.filled().iter().all(|byte| *byte == 0xAB));
    }

    // Case 5: streaming (`demand_mode`) inline read over 7 empty + 1-byte
    // fragments sitting on the stream (64 frames total) must yield instead
    // of draining all 64 frames in one poll.
    {
        let (mut transport, mut server) = create_smp_network_transport_with_window(512, 64).await;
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
            server_spid: 0,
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
#[tokio::test(start_paused = true)]
async fn a_smp_read_into_a_full_buffer_does_not_look_like_a_closed_stream() {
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

/// Bytes read past the login response — either unframed (`pending_bytes > 0`)
/// or still unread in the current packet (`get_remaining_byte_count() > 0`) —
/// would be lost to the multiplexer that takes the stream over, so MARS
/// refuses to start over them.
#[tokio::test(start_paused = true)]
async fn mars_cannot_start_over_bytes_read_past_the_login_response() {
    let context = ClientContext {
        packet_size: 512,
        ..Default::default()
    };
    for (label, read_ahead, leave_unread) in [
        ("clean", false, false),
        ("pending_bytes", true, false),
        ("remaining_bytes", false, true),
    ] {
        let (mut transport, mut server) = create_readable_network_transport(&context);
        let mut bytes = tabular_packet(&[0; 8], true);
        if read_ahead {
            bytes.extend_from_slice(&tabular_packet(&[0; 8], true)[..4]);
        }
        server.write_all(&bytes).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        if !leave_unread {
            transport.tds_read_buffer.reset_to_length(0);
        }

        let taken = transport.take_raw_stream();
        let should_fail = read_ahead || leave_unread;
        assert_eq!(
            matches!(taken, Err(crate::error::Error::ProtocolError(_))),
            should_fail,
            "{label}"
        );
        assert_eq!(taken.is_ok(), !should_fail, "{label}");
    }
}

/// A request owes its session a response from the packet that ends it until
/// the response's final packet is read, whatever the statement state, and
/// the session is never clean meanwhile. A message withdrawn with
/// EOM | IGNORE is owed its DONE_ERROR the same way (MS-TDS 2.2.1.7).
#[tokio::test(start_paused = true)]
async fn a_smp_request_is_owed_its_response_until_the_final_packet() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_message_writes_its_first_packets_and_its_eom_inline() {
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    // Credit for every packet below, so none waits for it.
    write_smp_frame(&mut server, SmpHeader::ack(0, 0, 100), &[]).await;
    timeout(Duration::from_secs(5), async {
        while transport.smp_session_for_test().peer_window() < 100 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ACK dispatched");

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
            let header = SmpHeader::decode(frame[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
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
        transport.discard_unread();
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
/// (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.3.1`).
#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
async fn only_the_packet_after_a_credit_wait_follows_it_inline() {
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    let eoms = [false, false, false, false, false, false, false, true];
    let sent = send_granting_credit(&mut transport, &mut server, &eoms, 4).await;
    let on_wire: Vec<bool> = sent.iter().map(|&(inline, ..)| inline).collect();
    assert_eq!(on_wire, [true, true, true, true, true, true, false, true]);
}

/// An EOM packet that waited for credit leaves no wait behind for the next
/// message.
#[tokio::test(start_paused = true)]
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

/// A DONE-family token of the given type and status (`MS-TDS 2.2.7.6`).
fn done_of(kind: TokenType, status: u16) -> [u8; 13] {
    let mut done = [0u8; 13];
    done[0] = kind as u8;
    done[1..3].copy_from_slice(&status.to_le_bytes());
    done
}

fn done_token(status: u16) -> [u8; 13] {
    done_of(TokenType::Done, status)
}

/// Completes an SMP frame whose first header byte is already in `raw[0]`,
/// panicking on truncated headers, truncated payloads, or I/O errors so callers
/// asserting zero writes cannot swallow a partial frame.
async fn read_peer_frame_remainder(
    peer: &mut DuplexStream,
    mut raw: [u8; SMP_HEADER_SIZE],
) -> (SmpHeader, Vec<u8>) {
    timeout(Duration::from_secs(5), peer.read_exact(&mut raw[1..]))
        .await
        .expect("truncated SMP header timed out")
        .expect("truncated SMP header before EOF");
    let header = SmpHeader::decode(&raw).unwrap();
    let mut payload = vec![0u8; header.length as usize - SMP_HEADER_SIZE];
    timeout(Duration::from_secs(5), peer.read_exact(&mut payload))
        .await
        .expect("truncated SMP payload timed out")
        .expect("truncated SMP payload before EOF");
    (header, payload)
}

/// The next frame the client sent the peer, skipping ACKs; `None` only on clean
/// EOF before the first header byte. Truncated headers, truncated payloads, and
/// I/O errors panic so callers asserting `None` cannot swallow a partial write.
async fn read_peer_frame(peer: &mut DuplexStream) -> Option<(SmpHeader, Vec<u8>)> {
    loop {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        let first = timeout(Duration::from_secs(5), peer.read(&mut raw[..1]))
            .await
            .expect("the client writes or ends the stream")
            .expect("peer header read must not fail");
        if first == 0 {
            return None;
        }
        let (header, payload) = read_peer_frame_remainder(peer, raw).await;
        if header.flags != SmpFlags::Ack {
            return Some((header, payload));
        }
    }
}

/// The next non-`ACK` frame the client sent the peer, bounding only the wait
/// for each frame's first header byte to `first_byte_wait`. Returns `None` only
/// on clean 0-byte EOF or when `first_byte_wait` elapses with zero bytes read
/// for the next frame; once the first header byte arrives, completion is
/// required and partial headers or payloads panic even with the stream open.
async fn read_peer_frame_within(
    peer: &mut DuplexStream,
    first_byte_wait: Duration,
) -> Option<(SmpHeader, Vec<u8>)> {
    loop {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        let first = match timeout(first_byte_wait, peer.read(&mut raw[..1])).await {
            Ok(res) => res.expect("peer header read must not fail"),
            Err(_) => return None,
        };
        if first == 0 {
            return None;
        }
        let (header, payload) = read_peer_frame_remainder(peer, raw).await;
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
/// a DONE with ATTN and without MORE (`MS-TDS 2.2.7.6`), the acknowledgement,
/// whose 13 bytes may straddle packets.
#[tokio::test(start_paused = true)]
async fn a_smp_session_owed_a_response_is_settled_with_attention() {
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
/// withdrawal (`MS-TDS 2.2.1.7`). The session then counts as dead; a settlement
/// answered in time is not cut short.
#[tokio::test(start_paused = true)]
async fn settling_a_smp_session_ends_at_its_deadline_in_every_wait() {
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

/// A settlement whose deadline has passed sends neither its ATTENTION nor its
/// withdrawal: not when it starts, though either would be written at once, and
/// not when the credit it waited for arrives before its timeout is next polled
/// (`timeout_at` polls its future first). The request it would settle may still
/// run, so the connection is retired with nothing more on the wire.
#[tokio::test(start_paused = true)]
async fn a_settlement_past_its_deadline_writes_nothing() {
    for (packet, expired) in [
        ("attention", "awaiting credit"),
        ("withdrawal", "awaiting credit"),
        ("attention", "at its start"),
        ("withdrawal", "at its start"),
    ] {
        let case = format!("{packet} {expired}");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let requests = if expired == "awaiting credit" {
            INITIAL_SMP_WINDOW
        } else {
            1
        };
        for sent in 1..=requests {
            let request = tabular_packet(b"request", packet == "attention" && sent == requests);
            transport.send(&request).await.unwrap();
            assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
        }
        let result = if expired == "at its start" {
            let deadline = Instant::now();
            tokio::time::advance(Duration::from_millis(50)).await;
            transport.settle_smp_session(deadline).await
        } else {
            let settle = transport.settle_smp_session(Instant::now() + Duration::from_millis(50));
            tokio::pin!(settle);
            assert!(futures::poll!(&mut settle).is_pending(), "{case}: waits");
            write_smp_frame(&mut server, SmpHeader::ack(0, 0, 8), &[]).await;
            timeout(Duration::from_secs(5), async {
                while session.peer_window() < 8 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver dispatches the grant");
            tokio::time::advance(Duration::from_millis(60)).await;
            match futures::poll!(&mut settle) {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => panic!("{case}: still pending"),
            }
        };
        assert!(
            matches!(&result, Err(TimeoutError(TimeoutErrorType::String(m)))
                if *m == format!("Timed out sending the {packet} packet to settle a MARS session")),
            "{case}: {result:?}"
        );
        assert!(mux.is_dead(), "{case}");
        let next = read_peer_frame(&mut server).await;
        assert!(next.is_none(), "{case}: wrote {next:?}");
    }
}

/// Standalone cancellation (`TdsTransport::send_attention_with_timeout`)
/// enforces the same absolute commit deadline on SMP — at entry
/// (`Duration::ZERO`), when send credit arrives after expiry, end-to-end via
/// `TdsClient`, and on duplicate-ATTENTION re-entry — writing zero bytes on
/// timeout, retiring active sessions, and sparing idle siblings.
#[tokio::test(start_paused = true)]
async fn standalone_attention_past_its_deadline_writes_nothing() {
    for (state, expired) in [
        ("active", "at its start"),
        ("idle", "at its start"),
        ("active", "awaiting credit"),
    ] {
        let case = format!("standalone attention ({state}, {expired})");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid), "{case}");

        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        if state == "active" {
            let requests = if expired == "awaiting credit" {
                INITIAL_SMP_WINDOW
            } else {
                1
            };
            for sent in 1..=requests {
                let request = tabular_packet(b"request", sent == requests);
                transport.send(&request).await.unwrap();
                assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
            }
        }

        let ctx = ParserContext::None(());
        let acked = if expired == "at its start" {
            TdsTransport::send_attention_with_timeout(&mut transport, &ctx, Duration::ZERO).await
        } else {
            let cancel = TdsTransport::send_attention_with_timeout(
                &mut transport,
                &ctx,
                Duration::from_millis(50),
            );
            tokio::pin!(cancel);
            assert!(futures::poll!(&mut cancel).is_pending(), "{case}: waits");
            write_smp_frame(&mut server, SmpHeader::ack(0, 0, 8), &[]).await;
            timeout(Duration::from_secs(5), async {
                while session.peer_window() < 8 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver dispatches the grant");
            tokio::time::advance(Duration::from_millis(60)).await;
            match futures::poll!(&mut cancel) {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => panic!("{case}: still pending"),
            }
        };
        assert!(
            matches!(acked, Ok(false)),
            "{case}: expected Ok(false), got {acked:?}"
        );
        assert!(
            TdsTransport::connection_known_dead(&transport),
            "{case}: transport marked dead"
        );
        assert!(
            !session.attention_outstanding(),
            "{case}: expired attention must not commit"
        );
        if state == "active" {
            assert!(
                mux.is_dead(),
                "{case}: active request retires shared connection"
            );
            let next = read_peer_frame(&mut server).await;
            assert!(next.is_none(), "{case}: wrote {next:?}");
        } else {
            assert!(
                !mux.is_dead(),
                "{case}: idle session timeout must spare healthy siblings"
            );
            let next = read_peer_frame_within(&mut server, Duration::from_millis(50)).await;
            assert!(next.is_none(), "{case}: wrote {next:?}");
            let sib_req = tabular_packet(b"sib", true);
            sibling.send(&sib_req).await.unwrap();
            let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!(
                (hdr.flags, hdr.sid, payload),
                (SmpFlags::Data, sibling_sid, sib_req)
            );
        }
    }

    // End-to-end `TdsClient::send_attention_with_timeout(Duration::ZERO)` on a
    // fully sent request (matching `TdsClient::retract_partial_request` when
    // the cancellation budget is already exhausted).
    {
        use crate::connection::execution_context::ExecutionContext;
        use crate::connection::tds_client::TdsClient;
        use crate::connection::transport::any_transport::AnyTransport;
        use crate::handler::handler_factory::create_test_negotiated_settings_internal;

        let (transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        {
            use crate::io::packet_writer::TdsPacketWriter;
            let mut writer = PacketWriter::new(
                PacketType::RpcRequest,
                client.transport.as_writer(),
                None,
                None,
            );
            writer.write_async(&[0xABu8; 16]).await.unwrap();
            writer.finalize().await.unwrap();
        }
        let _req = read_peer_frame(&mut server).await.unwrap();
        let acked = client
            .send_attention_with_timeout(Duration::ZERO)
            .await
            .expect("zero-budget attention times out cleanly with Ok(false)");
        assert!(!acked);
        assert!(client.is_connection_dead());
        assert!(mux.is_dead());
        assert!(!session.attention_outstanding());
        let next = read_peer_frame(&mut server).await;
        assert!(
            next.is_none(),
            "zero-budget TdsClient attention wrote {next:?}"
        );
    }

    // Duplicate-ATTENTION re-entry must still reject with `ConnectionClosed`
    // and retire even when `attention_timeout` is `Duration::ZERO`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let _req = read_peer_frame(&mut server).await.unwrap();
        session.set_attention_outstanding(true);
        let err = TdsTransport::send_attention_with_timeout(
            &mut transport,
            &ParserContext::None(()),
            Duration::ZERO,
        )
        .await
        .expect_err("duplicate attention must fail closed even at Duration::ZERO");
        assert!(
            matches!(err, crate::error::Error::ConnectionClosed(_)),
            "expected ConnectionClosed, got {err:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(mux.is_dead());
        let next = read_peer_frame(&mut server).await;
        assert!(next.is_none(), "duplicate attention wrote {next:?}");
    }
}

/// Sibling `send_attention_packet` (interruptible-read path) writes nothing
/// past its deadline at entry and after waiting for send credit.
#[tokio::test(start_paused = true)]
async fn interruptible_read_attention_past_its_deadline_writes_nothing() {
    for expired in ["at its start", "awaiting credit"] {
        let case = format!("send_attention_packet ({expired})");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        if expired == "awaiting credit" {
            for sent in 1..=INITIAL_SMP_WINDOW {
                let request = tabular_packet(b"request", sent == INITIAL_SMP_WINDOW);
                transport.send(&request).await.unwrap();
                assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
            }
        }
        let sender = transport.attention_sender().unwrap();
        let result = if expired == "at its start" {
            let deadline = Instant::now();
            tokio::time::advance(Duration::from_millis(50)).await;
            send_attention_packet(sender, deadline).await
        } else {
            let fut = send_attention_packet(sender, Instant::now() + Duration::from_millis(50));
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending(), "{case}: waits");
            write_smp_frame(&mut server, SmpHeader::ack(0, 0, 8), &[]).await;
            timeout(Duration::from_secs(5), async {
                while session.peer_window() < 8 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver dispatches the grant");
            tokio::time::advance(Duration::from_millis(60)).await;
            match futures::poll!(&mut fut) {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => panic!("{case}: still pending"),
            }
        };
        assert!(
            matches!(result, Err(TimeoutError(_))),
            "{case}: expected TimeoutError, got {result:?}"
        );
        assert!(!session.attention_outstanding(), "{case}");
        let next = read_peer_frame_within(&mut server, Duration::from_millis(50)).await;
        assert!(next.is_none(), "{case}: wrote {next:?}");
    }
}

/// A settlement's drain stops at its deadline even while the server keeps
/// packets ready, as rows of a cancelled response arriving as fast as they are
/// read within the receive window: a ready read never parks, so no read timeout
/// would ever fire.
// Uses real clock because the flood + yield loop keeps tasks runnable without
// parking on timers, so paused time would never auto-advance.
#[tokio::test]
async fn a_settlement_drain_ends_at_its_deadline_while_packets_keep_coming() {
    const WINDOW: u32 = 64;
    let (mut transport, mut server) = create_smp_network_transport_with_window(512, WINDOW).await;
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
/// then a DONE with DONE_ERROR (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.1.7`).
const WITHDRAWN_BULK_LOAD_ANSWER: [u8; 106] = [
    0xab, 0x5a, 0x00, 0x25, 0x0e, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x54, 0x00, 0x68, 0x00, 0x65,
    0x00, 0x20, 0x00, 0x73, 0x00, 0x74, 0x00, 0x61, 0x00, 0x74, 0x00, 0x65, 0x00, 0x6d, 0x00, 0x65,
    0x00, 0x6e, 0x00, 0x74, 0x00, 0x20, 0x00, 0x68, 0x00, 0x61, 0x00, 0x73, 0x00, 0x20, 0x00, 0x62,
    0x00, 0x65, 0x00, 0x65, 0x00, 0x6e, 0x00, 0x20, 0x00, 0x74, 0x00, 0x65, 0x00, 0x72, 0x00, 0x6d,
    0x00, 0x69, 0x00, 0x6e, 0x00, 0x61, 0x00, 0x74, 0x00, 0x65, 0x00, 0x64, 0x00, 0x2e, 0x00, 0x04,
    0x73, 0x00, 0x71, 0x00, 0x6c, 0x00, 0x31, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xfd, 0x02, 0x00,
    0xfd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

const PARTIAL_RPC_PACKET: [u8; 12] = [0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4];

const ENVCHANGE_ROLLBACK: [u8; 14] = [
    0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

const SESSION_STATE_TOKEN: [u8; 11] = [
    0xE4, 0x06, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
];

fn rollback_withdrawal_reply() -> Vec<u8> {
    let done_err_fd: [u8; 13] = [0xFD, 0x02, 0x00, 0xFD, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
    [&ENVCHANGE_ROLLBACK[..], &SESSION_STATE_TOKEN, &done_err_fd].concat()
}

/// A message the server holds only part of is ended by a packet carrying
/// IGNORE and EOM, of the message's type and with its next PacketID, and no
/// payload (`MS-TDS 2.2.1.7`, `2.2.3.1.3`); no ATTENTION may follow an
/// incomplete request. Only an answer that ends in a DONE_ERROR after nothing
/// but INFO tokens settles it, in however many packets it arrives. Any other
/// answer — including synthetic replies modeled on SQL Server 2025's observed
/// transactional rollback token sequences (`ENVCHANGE 10 + SESSIONSTATE +
/// DONE_ERROR`, with or without `ERROR 4002`) — fails settlement and retires
/// the shared connection so sibling sessions cannot reuse invalidated
/// connection-wide state (e.g., Msg 3971).
#[tokio::test(start_paused = true)]
async fn a_smp_session_holding_part_of_a_message_is_withdrawn() {
    let partial = PARTIAL_RPC_PACKET;
    let envchange_rollback = ENVCHANGE_ROLLBACK;
    let session_state = SESSION_STATE_TOKEN;
    let error_4002: [u8; 17] = [
        0xAA, 0x0E, 0x00, 0xA2, 0x0F, 0x00, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let done_err_fd: [u8; 13] = [0xFD, 0x02, 0x00, 0xFD, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
    let answers: [(&str, Vec<u8>, bool); 16] = [
        ("DONE_ERROR", done_token(0x0002).to_vec(), true),
        (
            "SQL Server's answer to a withdrawn bulk load",
            WITHDRAWN_BULK_LOAD_ANSWER.to_vec(),
            true,
        ),
        ("DONE without ERROR", done_token(0x0000).to_vec(), false),
        ("DONE_ERROR with MORE", done_token(0x0003).to_vec(), false),
        ("DONE_ERROR with ATTN", done_token(0x0022).to_vec(), false),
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
            "an ENVCHANGE before the DONE_ERROR",
            [&[0xE3, 0, 0][..], &done_token(0x0002)].concat(),
            false,
        ),
        (
            "a SESSIONSTATE before the DONE_ERROR",
            [&[0xE4, 0, 0, 0, 0][..], &done_token(0x0002)].concat(),
            false,
        ),
        (
            "modeled batch withdrawal with XACT_ABORT ON rollback",
            [&envchange_rollback[..], &session_state, &done_err_fd].concat(),
            false,
        ),
        (
            "modeled RPC withdrawal with ERROR 4002 and rollback",
            [
                &error_4002[..],
                &envchange_rollback,
                &session_state,
                &done_err_fd,
            ]
            .concat(),
            false,
        ),
        (
            "modeled multi-packet RPC withdrawal with ERROR 4002",
            [&error_4002[..], &done_err_fd].concat(),
            false,
        ),
        (
            "an INFO longer than the answer",
            [&[0xAB, 0x20, 0][..], &done_token(0x0002)].concat(),
            false,
        ),
        ("a truncated INFO length prefix", vec![0xAB, 0x00], false),
    ];
    for (answer, payload, accepted) in answers {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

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
            let packet = tabular_packet(chunk, usize::try_from(seqnum).unwrap() == chunks.len());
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
        assert_eq!(mux.is_dead(), !accepted, "{answer}");
        assert_eq!(
            TdsTransport::connection_known_dead(&sibling),
            !accepted,
            "{answer}"
        );
        if accepted {
            let ping = tabular_packet(b"sib", true);
            sibling.send(&ping).await.expect(answer);
            loop {
                let (hdr, body) = read_peer_frame(&mut server).await.expect(answer);
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    assert_eq!(body, ping, "{answer}");
                    break;
                }
            }
        } else {
            assert!(
                sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                "{answer}: sibling must not reuse connection after unreconciled withdrawal"
            );
        }
    }
}

/// Even when peer FIN accompanies a withdrawal reply on this SID — whether
/// after EOM, after a consumed non-EOM rollback prefix (read error or dropped
/// wait), after a truncated first packet (read error or dropped wait), or with
/// zero response bytes — connection-wide state may have changed without
/// validation, so the shared connection must still retire.
#[tokio::test(start_paused = true)]
async fn withdrawn_smp_session_with_peer_fin_retires_shared_connection() {
    let partial = PARTIAL_RPC_PACKET;
    let rollback_reply = rollback_withdrawal_reply();
    for case in [
        "eom_then_fin",
        "non_eom_prefix_then_fin",
        "non_eom_prefix_fin_then_drop",
        "truncated_first_packet_then_fin",
        "half_packet_fin_then_drop",
        "empty_then_fin",
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        if matches!(
            case,
            "non_eom_prefix_fin_then_drop" | "half_packet_fin_then_drop"
        ) {
            let mut ignored = tabular_packet(b"ignored", true);
            ignored[1] |= PacketStatusFlags::Ignore as u8;
            transport.send(&ignored).await.unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();

            let pkt1 = if case == "non_eom_prefix_fin_then_drop" {
                tabular_packet(
                    &[&ENVCHANGE_ROLLBACK[..], &SESSION_STATE_TOKEN].concat(),
                    false,
                )
            } else {
                tabular_packet(&rollback_reply, true)[..4].to_vec()
            };
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, pkt1.len(), 1, 4).unwrap(),
                &pkt1,
            )
            .await;
            timeout(Duration::from_secs(5), async {
                while transport.smp_session_for_test().recv_queue_len() < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("driver queues withdrawal bytes");

            let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
                panic!("an SMP transport");
            };
            {
                let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
                tokio::pin!(settle);
                assert!(
                    futures::poll!(&mut settle).is_pending(),
                    "{case}: drain suspends"
                );
                write_smp_frame(&mut server, SmpHeader::fin(0, 1, 4), &[]).await;
                timeout(Duration::from_secs(5), async {
                    while session.state() != SmpSessionState::FinReceived {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("peer FIN observed before guard drops");
            }
        } else {
            transport.send(&partial).await.unwrap();
            let settle = settle_in_background(transport).await;
            let _ = read_peer_frame(&mut server).await.unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();
            let mut wire = Vec::new();
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            let fin_seq = if case == "empty_then_fin" {
                0
            } else {
                let packet = match case {
                    "eom_then_fin" => tabular_packet(&rollback_reply, true),
                    "non_eom_prefix_then_fin" => tabular_packet(
                        &[&ENVCHANGE_ROLLBACK[..], &SESSION_STATE_TOKEN].concat(),
                        false,
                    ),
                    "truncated_first_packet_then_fin" => {
                        let full = tabular_packet(&rollback_reply, true);
                        full[..PacketWriter::PACKET_HEADER_SIZE + ENVCHANGE_ROLLBACK.len()].to_vec()
                    }
                    _ => unreachable!(),
                };
                SmpHeader::data(0, packet.len(), 1, 4)
                    .unwrap()
                    .encode(&mut hdr);
                wire.extend_from_slice(&hdr);
                wire.extend_from_slice(&packet);
                1
            };
            SmpHeader::fin(0, fin_seq, 4).encode(&mut hdr);
            wire.extend_from_slice(&hdr);
            server.write_all(&wire).await.unwrap();
            let (returned, result) = settle.await.unwrap();
            transport = returned;
            if case == "eom_then_fin" {
                assert!(
                    matches!(result, Err(crate::error::Error::ProtocolError(_))),
                    "{case}: {result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(crate::error::Error::ConnectionClosed(_))),
                    "{case}: {result:?}"
                );
            }
        }

        assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        assert!(
            mux.is_dead(),
            "{case}: unvalidated withdrawal accompanied by peer FIN must retire shared connection"
        );
        assert!(TdsTransport::connection_known_dead(&sibling), "{case}");
        assert!(
            sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
            "{case}: sibling must not reuse connection after unvalidated withdrawal"
        );
    }
}

/// Ordering: poll pending before any packet -> drop settle future while still
/// Established (keeps withdrawal retryable) -> peer FIN arrives -> later
/// retry / close / abort / drop MUST retire the shared connection because
/// `withdrawal_owed` is still unvalidated.
#[tokio::test(start_paused = true)]
async fn withdrawn_smp_session_dropped_wait_then_peer_fin_retires_on_followup() {
    let partial = PARTIAL_RPC_PACKET;
    let rollback_reply = rollback_withdrawal_reply();
    for (prefill_bytes, follow_up) in [
        (0usize, "retry_settle"),
        (4usize, "retry_settle"),
        (0usize, "drop_transport"),
        (0usize, "close_transport"),
        (0usize, "abort_transport"),
    ] {
        let case = format!("drop_before_fin(prefill={prefill_bytes},{follow_up})");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        if prefill_bytes > 0 {
            let mut ignored = tabular_packet(b"ignored", true);
            ignored[1] |= PacketStatusFlags::Ignore as u8;
            transport.send(&ignored).await.unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();
            let half = tabular_packet(&rollback_reply, true)[..prefill_bytes].to_vec();
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, half.len(), 1, 4).unwrap(),
                &half,
            )
            .await;
            timeout(Duration::from_secs(5), async {
                while transport.smp_session_for_test().recv_queue_len() < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("driver queues partial first packet");
        } else {
            transport.send(&partial).await.unwrap();
            assert_eq!(read_peer_frame(&mut server).await.unwrap().1, partial);
        }

        // Poll `settle_smp_session` once (sends `EOM | IGNORE` when mid-message
        // and suspends before any complete packet), then drop while `Established`.
        {
            let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
            tokio::pin!(settle);
            assert!(
                futures::poll!(&mut settle).is_pending(),
                "{case}: settle suspends waiting for withdrawal answer"
            );
        }
        if prefill_bytes == 0 {
            let (_, terminator) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!(
                terminator,
                [0x03, 0x03, 0x00, 0x08, 0x00, 0x00, 0x06, 0x00],
                "{case}"
            );
        }
        // Retryable while still `Established`.
        assert!(!TdsTransport::connection_known_dead(&transport), "{case}");
        assert!(!mux.is_dead(), "{case}");
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Withdrawal,
            "{case}"
        );

        // Now peer FIN arrives after the drain future was already dropped.
        let fin_seq = u32::from(prefill_bytes > 0);
        write_smp_frame(&mut server, SmpHeader::fin(0, fin_seq, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed after settle future dropped");
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Unsettleable,
            "{case}: peer FIN with unvalidated withdrawal must classify Unsettleable"
        );

        match follow_up {
            "retry_settle" => {
                let err = transport
                    .settle_smp_session(Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, crate::error::Error::ConnectionClosed(_)),
                    "{case}: {err:?}"
                );
                assert!(TdsTransport::connection_known_dead(&transport), "{case}");
            }
            "drop_transport" => drop(transport),
            "close_transport" => {
                transport.close_transport().await.unwrap();
                assert!(TdsTransport::connection_known_dead(&transport), "{case}");
            }
            "abort_transport" => {
                transport.abort_transport();
                assert!(TdsTransport::connection_known_dead(&transport), "{case}");
            }
            _ => unreachable!(),
        }

        assert!(
            mux.is_dead(),
            "{case}: peer FIN after dropped pending withdrawal must retire shared connection"
        );
        assert!(TdsTransport::connection_known_dead(&sibling), "{case}");
        assert!(
            sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
            "{case}: sibling must not reuse connection after unvalidated withdrawal"
        );
    }
}

/// Ordering: `EOM | IGNORE` sent -> rollback answer + peer FIN queued and
/// dispatched before `settle_smp_session` is called -> both `settle_smp_session`
/// and `drop(transport)` retire the shared connection so siblings cannot reuse
/// invalidated connection-wide state.
#[tokio::test(start_paused = true)]
async fn withdrawn_smp_session_peer_fin_before_settle_retires_shared_connection() {
    let rollback_reply = rollback_withdrawal_reply();
    for follow_up in ["settle_smp_session", "drop_transport"] {
        let case = format!("ignore_answer_fin_before_{follow_up}");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        let mut ignored = tabular_packet(b"ignored", true);
        ignored[1] |= PacketStatusFlags::Ignore as u8;
        transport.send(&ignored).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let answer_pkt = tabular_packet(&rollback_reply, true);
        let mut wire = Vec::new();
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, answer_pkt.len(), 1, 4)
            .unwrap()
            .encode(&mut hdr);
        wire.extend_from_slice(&hdr);
        wire.extend_from_slice(&answer_pkt);
        SmpHeader::fin(0, 1, 4).encode(&mut hdr);
        wire.extend_from_slice(&hdr);
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("answer + peer FIN dispatched before settle");

        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Unsettleable,
            "{case}"
        );
        if follow_up == "settle_smp_session" {
            let err = transport
                .settle_smp_session(Instant::now() + Duration::from_secs(5))
                .await
                .unwrap_err();
            assert!(
                matches!(err, crate::error::Error::ConnectionClosed(_)),
                "{case}: {err:?}"
            );
            assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        } else {
            drop(transport);
        }
        assert!(
            mux.is_dead(),
            "{case}: peer FIN before settle with unvalidated withdrawal must retire connection"
        );
        assert!(TdsTransport::connection_known_dead(&sibling), "{case}");
        assert!(
            sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
            "{case}: sibling must not reuse connection after unvalidated withdrawal"
        );
    }
}

/// Sibling path: peer FIN arrives while `withdraw_unparsed`'s `EOM | IGNORE`
/// packet is still waiting for send credit (no withdrawal packet sent). Both
/// failing the send and dropping the wait leave `smp_settlement() == Close`
/// (`skips_response() == true`) without retiring sibling sessions.
#[tokio::test(start_paused = true)]
async fn withdrawn_smp_session_peer_fin_during_credit_wait_spares_siblings() {
    let partial = PARTIAL_RPC_PACKET;
    for drop_wait in [false, true] {
        let case = format!("fin_while_withdrawal_waits_for_credit(drop={drop_wait})");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        for _ in 0..INITIAL_SMP_WINDOW {
            transport.send(&partial).await.unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, 0));
        }
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Withdrawal,
            "{case}"
        );

        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        if drop_wait {
            {
                let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
                tokio::pin!(settle);
                assert!(futures::poll!(&mut settle).is_pending(), "{case}");
                write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
                timeout(Duration::from_secs(5), async {
                    while session.state() != SmpSessionState::FinReceived {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("peer FIN observed during credit wait");
            }
        } else {
            let err = {
                let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
                tokio::pin!(settle);
                assert!(futures::poll!(&mut settle).is_pending(), "{case}");
                write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
                timeout(Duration::from_secs(5), settle)
                    .await
                    .expect("FIN wakes credit-wait withdrawal")
                    .unwrap_err()
            };
            assert!(
                matches!(err, crate::error::Error::ConnectionClosed(_)),
                "{case}: {err:?}"
            );
            assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        }

        assert_eq!(transport.smp_settlement(), SmpSettlement::Close, "{case}");
        assert!(transport.smp_settlement().skips_response(), "{case}");
        assert!(!mux.is_dead(), "{case}");
        let ping = tabular_packet(b"sib", true);
        sibling.send(&ping).await.expect(&case);
        loop {
            let (hdr, body) = read_peer_frame(&mut server).await.expect(&case);
            if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                assert_eq!(body, ping, "{case}");
                break;
            }
        }
    }
}

/// A withdrawal's answer is kept whole to be checked, so one larger than a
/// few INFO tokens and a DONE ends the settlement instead of growing without
/// bound. Exactly 8,192 bytes is accepted; 8,193 bytes or larger — whether
/// crossed before end-of-message or on the EOM packet, with or without peer
/// `FIN` — fails settlement and retires the MARS connection.
#[tokio::test(start_paused = true)]
async fn an_oversized_withdrawal_answer_is_refused() {
    fn info_padded_withdrawal(total_len: usize) -> Vec<u8> {
        // Structurally valid MS-TDS 2.2.7.13 INFO token (1 byte kind + 2 byte
        // declared length + 14 fixed bytes + UTF-16LE MsgText) plus 13-byte
        // DONE_ERROR. When `total_len` is odd (e.g. 8_193 > 8_192), the 1 extra
        // byte is trailing padding that fails the size cap before token checks.
        let body_len = total_len - DONE_TOKEN_LEN - 3;
        let msg_units = (body_len - 14) / 2;
        let extra = (body_len - 14) % 2;
        let mut out = Vec::with_capacity(total_len);
        out.push(0xAB);
        out.extend_from_slice(&u16::try_from(body_len).unwrap().to_le_bytes());
        out.extend_from_slice(&3621u32.to_le_bytes()); // Number
        out.push(0); // State
        out.push(0); // Class
        out.extend_from_slice(&u16::try_from(msg_units).unwrap().to_le_bytes()); // MsgLen
        for _ in 0..msg_units {
            out.extend_from_slice(&u16::from(b' ').to_le_bytes());
        }
        out.push(0); // ServerName len
        out.push(0); // ProcName len
        out.extend_from_slice(&0u32.to_le_bytes()); // LineNumber
        out.resize(out.len() + extra, 0);
        out.extend_from_slice(&done_token(0x0002));
        assert_eq!(out.len(), total_len);
        out
    }

    let context = ClientContext {
        packet_size: 512,
        ..Default::default()
    };
    let (mut transport, mut server) = create_readable_network_transport(&context);
    let oversized = info_padded_withdrawal(9_016);
    let writer = tokio::spawn(async move {
        let chunks: Vec<&[u8]> = oversized.chunks(500).collect();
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

    for (case, total_len, packet_size, chunk_size, with_fin, accepted) in [
        (
            "exact 8192-byte bound accepted",
            8_192usize,
            16_384u32,
            16_000usize,
            false,
            true,
        ),
        (
            "8193 bytes refused on EOM",
            8_193usize,
            16_384u32,
            16_000usize,
            false,
            false,
        ),
        (
            "8193 bytes + peer FIN refused on EOM",
            8_193usize,
            16_384u32,
            16_000usize,
            true,
            false,
        ),
        (
            "crosses bound before EOM",
            9_016usize,
            512u32,
            400usize,
            false,
            false,
        ),
        (
            "crosses bound before EOM + peer FIN",
            9_016usize,
            512u32,
            400usize,
            true,
            false,
        ),
    ] {
        let (mut transport, mut server) =
            create_smp_network_transport_with_window(packet_size, 64).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&[0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4])
            .await
            .unwrap();
        let settle = settle_in_background(transport).await;
        let _partial = read_peer_frame(&mut server).await.unwrap();
        let _terminator = read_peer_frame(&mut server).await.unwrap();
        let answer = info_padded_withdrawal(total_len);
        let chunks: Vec<&[u8]> = answer.chunks(chunk_size).collect();
        let mut wire = Vec::new();
        let mut last_seq = 0u32;
        for (seqnum, chunk) in (1u32..).zip(&chunks) {
            let packet = tabular_packet(chunk, usize::try_from(seqnum).unwrap() == chunks.len());
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(0, packet.len(), seqnum, 64)
                .unwrap()
                .encode(&mut hdr);
            wire.extend_from_slice(&hdr);
            wire.extend_from_slice(&packet);
            last_seq = seqnum;
        }
        if with_fin {
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(0, last_seq, 64).encode(&mut hdr);
            wire.extend_from_slice(&hdr);
        }
        let _ = server.write_all(&wire).await;
        let (transport, result) = settle.await.unwrap();
        if accepted {
            result.expect(case);
            assert!(transport.is_smp_clean(), "{case}");
            assert!(!mux.is_dead(), "{case}");
        } else {
            assert!(
                matches!(&result, Err(crate::error::Error::ProtocolError(message)) if message.contains("more than")),
                "{case}: {result:?}"
            );
            assert!(mux.is_dead(), "{case}: shared connection must retire");
        }
    }
}

/// A session holding part of a message and response data the client has not
/// read cannot be withdrawn: the withdrawal's answer could not be told from
/// that data.
#[tokio::test(start_paused = true)]
async fn a_smp_session_holding_part_of_a_message_and_unread_data_is_unsettleable() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_response_whose_final_done_was_read_is_settled_by_its_framing() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_session_awaiting_bulk_data_is_settled_with_attention() {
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
#[tokio::test(start_paused = true)]
async fn pending_bulk_load_preamble_arms_awaiting_bulk_load_at_eom_commit() {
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
/// would put the server session in the kill state (`docs/protocols/spec-ambiguities.md`,
/// `MC-SMP 3.1.4.4`): dropping it ends the connection instead. Settled or idle
/// sessions still close with a FIN.
#[tokio::test(start_paused = true)]
async fn dropping_a_smp_session_whose_request_may_run_retires_the_connection() {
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
                SmpHeader::data(0, done.len(), 1, 4).unwrap(),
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

/// The failure hook can still consider recovery after EOF. A failed I/O must
/// retire an active request's connection immediately, not wait for owner drop.
#[tokio::test(start_paused = true)]
async fn smp_retirement_after_eof_depends_on_active_work_at_drop_read_or_send() {
    for entry in ["drop", "read", "send"] {
        for active in [false, true] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            if active {
                // Leave the message open for a continuation send after EOF.
                let request = tabular_packet(b"request", entry != "send");
                transport.send(&request).await.unwrap();
                assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
            }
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
            assert!(transport.connection_known_dead());
            assert!(!session.connection_retired());
            match entry {
                "drop" => drop(transport),
                "read" => assert!(matches!(
                    transport.read_tds_packet().await,
                    Err(crate::error::Error::ConnectionClosed(_))
                )),
                "send" => assert!(matches!(
                    transport.send(&tabular_packet(b"rest", true)).await,
                    Err(crate::error::Error::ConnectionClosed(_))
                )),
                _ => unreachable!(),
            }
            assert_eq!(
                session.connection_retired(),
                active,
                "{entry}, active={active}"
            );
        }
    }
}

/// Only a DONE or DONEPROC with neither MORE nor DONE_RPCINBATCH, which marks
/// an RPC that is not its batch's last (`MS-TDS 2.2.7.8`), ends a response.
/// After any other DONE-family token the request may still be running, so the
/// session is cancelled, not settled by its framing.
#[tokio::test(start_paused = true)]
async fn a_smp_response_does_not_end_before_its_final_done() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_response_framed_within_its_last_frame_is_settled_by_its_framing() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_session_reads_the_previous_responses_framing_before_a_new_message() {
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
/// ATTENTION carries no data (`MS-TDS 2.2.3.1.1`). The previous request asks for
/// RESETCONNECTION, recorded as dispatched only once its packet commits
/// (`MS-TDS 2.2.3.1.2`); re-arming a reset whose message was withdrawn is the
/// client's. While its own response is owed the next request may still run, so
/// a session dropped then is cancelled with an ATTENTION, neither closed with a
/// FIN nor cached (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.4.4`).
#[tokio::test(start_paused = true)]
async fn a_smp_request_starts_from_none_of_the_previous_requests_facts() {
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
                assert!(transport.has_unapplied_attention_settlement());
                assert_eq!(transport.smp_settlement(), SmpSettlement::Discard);
                assert_eq!(
                    transport
                        .take_attention_settlement()
                        .map(|settlement| settlement.tokens.len()),
                    Some(1),
                    "only DONE_ATTN is kept"
                );
                assert!(!transport.has_unapplied_attention_settlement());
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
/// to come (`MS-TDS 2.2.1.7`) would be taken for a second ATTENTION's or for
/// the next request's response.
#[tokio::test(start_paused = true)]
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
#[tokio::test(start_paused = true)]
async fn each_smp_response_streams_from_its_own_sixteenth_unended_packet() {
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
                if mux.demand_mode() {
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
#[tokio::test(start_paused = true)]
async fn a_smp_attention_acknowledgement_is_read_to_its_last_packet() {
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

/// An ATTENTION's acknowledgement of each kind an ATTENTION drain accepts, with
/// and without RPC_IN_BATCH: the drains take any DONE-family token with ATTN and
/// without MORE, though `MS-TDS 2.2.7.6` defines ATTN on DONE only and
/// `2.2.7.8` RPC_IN_BATCH on DONEPROC only. The parser records a response's end
/// only for a DONE or DONEPROC without MORE or RPC_IN_BATCH, so these cross it.
fn attention_acks() -> [(&'static str, [u8; 13]); 6] {
    [
        ("DONE", done_of(TokenType::Done, 0x0020)),
        ("DONEPROC", done_of(TokenType::DoneProc, 0x0020)),
        ("DONEINPROC", done_of(TokenType::DoneInProc, 0x0020)),
        (
            "DONE in an RPC batch",
            done_of(TokenType::Done, 0x0020 | 0x0080),
        ),
        (
            "DONEPROC in an RPC batch",
            done_of(TokenType::DoneProc, 0x0020 | 0x0080),
        ),
        (
            "DONEINPROC in an RPC batch",
            done_of(TokenType::DoneInProc, 0x0020 | 0x0080),
        ),
    ]
}

/// The acknowledgement ends the cancelled request even when the packets
/// framing it never come or carry more data: the transport fails, but the
/// connection its sibling sessions share stays up.
#[tokio::test(start_paused = true)]
async fn an_attention_acknowledgement_whose_framing_tail_fails_keeps_the_connection() {
    for (kind, ack_token) in attention_acks() {
        for entry in ["send_attention_with_timeout", "interrupted_receive_token"] {
            for tail in ["missing", "invalid"] {
                let case = format!("{kind}, {entry}, {tail} tail");
                let (mut transport, mut server) = create_smp_network_transport(512).await;
                let mux = transport.smp_session_for_test().multiplexer();
                transport
                    .send(&tabular_packet(b"request", true))
                    .await
                    .unwrap();
                let peer = tokio::spawn(async move {
                    read_peer_frame(&mut server).await.unwrap();
                    let (_, attention) = read_peer_frame(&mut server).await.unwrap();
                    assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
                    let ack = tabular_packet(&ack_token, false);
                    let header = SmpHeader::data(0, ack.len(), 1, 4).unwrap();
                    write_smp_frame(&mut server, header, &ack).await;
                    if tail == "invalid" {
                        let more = tabular_packet(b"more", true);
                        let header = SmpHeader::data(0, more.len(), 2, 4).unwrap();
                        write_smp_frame(&mut server, header, &more).await;
                    }
                    server
                });
                let result = if entry == "send_attention_with_timeout" {
                    TdsTransport::send_attention_with_timeout(
                        &mut transport,
                        &ParserContext::None(()),
                        Duration::from_secs(5),
                    )
                    .await
                    .map(|_| ())
                } else {
                    transport
                        .receive_token(&ParserContext::None(()), None, Some(&cancelled_handle()))
                        .await
                        .map(|_| ())
                };
                let err = result.unwrap_err();
                let expected = match (entry, tail) {
                    ("send_attention_with_timeout", "missing") => {
                        matches!(&err, TimeoutError(_))
                    }
                    ("send_attention_with_timeout", _) => matches!(
                        &err,
                        crate::error::Error::ProtocolError(m) if m.contains("final DONE")
                    ),
                    _ => matches!(&err, OperationCancelledError(_)),
                };
                assert!(expected, "{case}: {err:?}");
                let _server = peer.await.unwrap();
                assert!(TdsTransport::connection_known_dead(&transport), "{case}");
                assert_eq!(transport.smp_settlement(), SmpSettlement::Close, "{case}");
                assert!(transport.smp_settlement().skips_response(), "{case}");
                assert!(!transport.has_unapplied_attention_settlement(), "{case}");
                assert!(!transport.attention_outstanding(), "{case}");
                assert!(!mux.is_dead(), "{case}");
            }
        }
    }
}

/// Until an acknowledgement's framing tail is read, only the waiting future holds
/// what it settled, such as a rollback. A wait dropped there ends the session, so
/// no later request goes out without it, and leaves the shared connection up.
#[tokio::test(start_paused = true)]
async fn a_wait_dropped_in_an_acknowledgements_framing_tail_ends_only_the_session() {
    for (kind, ack_token) in attention_acks() {
        // ENVCHANGE 10 (transaction rolled back), then the acknowledgement,
        // without EOM.
        let mut ack = vec![0xE3, 0x0B, 0, 0x0A, 0, 8, 1, 2, 3, 4, 5, 6, 7, 8];
        ack.extend_from_slice(&ack_token);
        let ack = tabular_packet(&ack, false);
        for entry in ["send_attention_with_timeout", "interrupted_receive_token"] {
            let case = format!("{kind}, {entry}");
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();
            read_peer_frame(&mut server).await.unwrap();
            {
                let cancel = cancelled_handle();
                let wait = async {
                    let context = ParserContext::None(());
                    if entry == "send_attention_with_timeout" {
                        TdsTransport::send_attention_with_timeout(
                            &mut transport,
                            &context,
                            Duration::from_secs(5),
                        )
                        .await
                        .map(|_| ())
                    } else {
                        transport
                            .receive_token(&context, None, Some(&cancel))
                            .await
                            .map(|_| ())
                    }
                };
                tokio::pin!(wait);
                assert!(futures::poll!(&mut wait).is_pending(), "{case}");
                let (_, attention) = read_peer_frame(&mut server).await.unwrap();
                assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
                let header = SmpHeader::data(0, ack.len(), 1, 4).unwrap();
                write_smp_frame(&mut server, header, &ack).await;
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                    assert!(futures::poll!(&mut wait).is_pending(), "{case}");
                }
            }
            let tail = tabular_packet(&[], true);
            let header = SmpHeader::data(0, tail.len(), 2, 4).unwrap();
            write_smp_frame(&mut server, header, &tail).await;

            let next = transport.send(&tabular_packet(b"next", true)).await;
            assert!(
                matches!(&next, Err(crate::error::Error::ConnectionClosed(_))),
                "{case}: {next:?}"
            );
            assert_eq!(transport.smp_settlement(), SmpSettlement::Close, "{case}");
            assert!(transport.smp_settlement().skips_response(), "{case}");
            assert!(!mux.is_dead(), "{case}");
        }
    }
}

/// `consume_buffered_token(..., ends_response)` marks `response_done` only
/// when `ends_response == true`, turning an unended SMP response from
/// `Attention` into `Tail`.
#[tokio::test(start_paused = true)]
async fn consume_buffered_token_tracks_ends_response_on_smp() {
    for (ends_response, expected) in [
        (false, SmpSettlement::Attention),
        (true, SmpSettlement::Tail),
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let pkt = tabular_packet(&done_token(0x0000), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, pkt.len(), 1, 4).unwrap(),
            &pkt,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        let (_, len) = transport.peek_buffered_tail_token(0).unwrap();
        transport
            .consume_buffered_token(len, ends_response)
            .unwrap();
        assert_eq!(
            transport.smp_settlement(),
            expected,
            "ends_response={ends_response}"
        );
    }
}

/// Pins `SmpSettlement::skips_response`, `settle_smp_session` across every
/// settlement variant (`Clean`, `Discard`, `Close`, `Ended`, `Unsettleable`),
/// `read_response_tail`, and peer `FinReceived` state combinations.
#[tokio::test(start_paused = true)]
async fn smp_settlement_matrix_and_fin_received_transitions() {
    assert!(!SmpSettlement::Clean.skips_response());
    assert!(SmpSettlement::Discard.skips_response());
    assert!(SmpSettlement::Close.skips_response());
    assert!(!SmpSettlement::Ended.skips_response());
    assert!(!SmpSettlement::Tail.skips_response());
    assert!(!SmpSettlement::Withdrawal.skips_response());
    assert!(SmpSettlement::Attention.skips_response());
    assert!(!SmpSettlement::Unsettleable.skips_response());

    // Clean -> settle_smp_session succeeds as a no-op.
    {
        let (mut transport, _server) = create_smp_network_transport(512).await;
        assert_eq!(transport.smp_settlement(), SmpSettlement::Clean);
        assert_eq!(transport.smp_granted_growth(), 0);
        transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        // Non-Tail read_response_tail is a no-op.
        transport.read_response_tail().await.unwrap();
        assert!(transport.is_smp_clean());
    }

    // Local FinSent -> `SmpSettlement::Close`.
    {
        let (transport, mut server) = create_smp_network_transport(512).await;
        transport.smp_session_for_test().close().await.unwrap();
        let (hdr, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(hdr.flags, SmpFlags::Fin);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
    }

    // Physical transport death during an SMP read propagates the error and marks
    // the transport known-dead.
    {
        let (mut transport, server) = create_smp_network_transport(512).await;
        drop(server);
        let err = timeout(Duration::from_secs(5), transport.get_new_tds_packet())
            .await
            .expect("dead physical stream fails the read")
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(is_known_dead(&transport));
    }
}

/// Unread framed bytes and unapplied `attention_settlement` tokens (`Discard`)
/// block starting a new request without writing bytes or killing the transport
/// until consumed or discarded.
#[tokio::test(start_paused = true)]
async fn smp_discard_and_unapplied_attention_settlement_block_new_requests() {
    for clear_via in ["settle_smp_session", "receive_token"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let first = tabular_packet(b"request", true);
        transport.send(&first).await.unwrap();
        assert_eq!(read_peer_frame(&mut server).await.unwrap().1, first);
        let reply = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, reply.len(), 1, 4).unwrap(),
            &reply,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert_eq!(transport.tds_read_buffer_remaining_for_test(), 13);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Discard);

        let second = tabular_packet(b"second", true);
        let err = transport.send(&second).await.unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ImplementationError(_)),
            "{clear_via}: starting over unread framed reply must return ImplementationError, got {err:?}"
        );
        assert!(
            read_peer_frame_within(&mut server, Duration::from_millis(100))
                .await
                .is_none(),
            "{clear_via}: refused start must write nothing to the wire"
        );
        assert!(!is_known_dead(&transport), "{clear_via}");
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Discard,
            "{clear_via}"
        );

        if clear_via == "settle_smp_session" {
            transport
                .settle_smp_session(Instant::now() + Duration::from_secs(5))
                .await
                .unwrap();
        } else {
            assert!(matches!(
                transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap(),
                Tokens::Done(_)
            ));
        }
        assert_eq!(
            transport.tds_read_buffer_remaining_for_test(),
            0,
            "{clear_via}"
        );
        assert!(transport.is_smp_clean(), "{clear_via}");

        // Now that the buffered reply was consumed or discarded, the next send works.
        transport.send(&second).await.expect(clear_via);
        assert_eq!(
            read_peer_frame(&mut server).await.unwrap().1,
            second,
            "{clear_via}"
        );
    }

    // Discard via unapplied `attention_settlement` likewise blocks starting a
    // new request until taken or discarded, without killing the transport.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let first = tabular_packet(b"request", true);
        transport.send(&first).await.unwrap();
        assert_eq!(read_peer_frame(&mut server).await.unwrap().1, first);
        let peer = tokio::spawn(async move {
            let (_, attn) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET);
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, ack.len(), 1, 4).unwrap(),
                &ack,
            )
            .await;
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
        let mut server = peer.await.unwrap();
        assert!(transport.has_unapplied_attention_settlement());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Discard);

        let second = tabular_packet(b"after_attn", true);
        let err = transport.send(&second).await.unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ImplementationError(_)),
            "unapplied attention_settlement must block new request: {err:?}"
        );
        assert!(
            read_peer_frame_within(&mut server, Duration::from_millis(100))
                .await
                .is_none()
        );
        assert!(!is_known_dead(&transport));
        let _ = transport.take_attention_settlement().unwrap();
        assert!(transport.is_smp_clean());
        transport.send(&second).await.unwrap();
        assert_eq!(read_peer_frame(&mut server).await.unwrap().1, second);
    }
}

/// Unsolicited unframed trailing bytes after EOM (`pending_bytes` or
/// `smp.pending`) classify as `Close` and take precedence over local `Discard`.
#[tokio::test(start_paused = true)]
async fn smp_unframed_trailing_bytes_classify_as_close_over_discard() {
    // Precedence: when both unread framed bytes AND unsolicited unframed trailing
    // bytes exist after EOM (`Close`), `send` reports `ProtocolError` and marks
    // the transport dead rather than treating it as local `Discard`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let combined = [
            tabular_packet(&done_token(0x0000), true),
            tabular_packet(b"extra", true),
        ]
        .concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, combined.len(), 1, 4).unwrap(),
            &combined,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(transport.tds_read_buffer_remaining_for_test() > 0);
        assert!(transport.tds_read_buffer.pending_bytes > 0);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        let err = transport
            .send(&tabular_packet(b"next", true))
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProtocolError(_)),
            "unframed trailing bytes must take precedence over local unread bytes: {err:?}"
        );
        assert!(is_known_dead(&transport));
    }

    // Unframed bytes after EOM (`!active && !owed && unframed`) -> `Close`,
    // both for `tds_read_buffer.pending_bytes > 0` and for `smp.pending`
    // leftover bytes when `tds_read_buffer.pending_bytes == 0`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let combined = [
            tabular_packet(b"done", true),
            tabular_packet(b"extra", true),
        ]
        .concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, combined.len(), 1, 4).unwrap(),
            &combined,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.tds_read_buffer.reset_to_length(0);
        assert!(transport.tds_read_buffer.pending_bytes > 0);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(is_known_dead(&transport));
    }
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        // 3 full 512-byte packets exceed the 1024-byte working_buffer so the
        // third packet stays in `smp.pending` after reading the first two.
        let p1 = tabular_packet(&[0x11; 504], false);
        let p2 = tabular_packet(&[0x22; 504], true);
        let p3 = tabular_packet(&[0x33; 504], true);
        let frame = [p1, p2, p3].concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, frame.len(), 1, 4).unwrap(),
            &frame,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.tds_read_buffer.reset_to_length(0);
        transport.read_tds_packet().await.unwrap();
        transport.tds_read_buffer.reset_to_length(0);
        assert_eq!(transport.tds_read_buffer.pending_bytes, 0);
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Close,
            "unread bytes still in smp.pending must classify as Close"
        );
    }
}

/// Peer FIN transitions on `FinReceived`: clean response -> `Ended`, unread
/// queued DATA or 0-byte DATA -> `Close`, `Tail` -> `Tail` then `Ended`, and
/// only an active request retires the shared connection on peer FIN.
#[tokio::test(start_paused = true)]
async fn smp_fin_received_settlement_transitions() {
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        write_smp_frame(&mut server, SmpHeader::fin(0, 0, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);
        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(is_known_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);
        assert!(!transport.smp_settlement().skips_response());
        assert!(matches!(
            transport.send(&tabular_packet(b"nope", true)).await,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
    }
    {
        let (transport, mut server) = create_smp_network_transport(512).await;
        let queued = tabular_packet(b"unread", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, queued.len(), 1, 4).unwrap(),
            &queued,
        )
        .await;
        write_smp_frame(&mut server, SmpHeader::fin(0, 1, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Close,
            "FinReceived with unread queued DATA must be Close, not Ended"
        );
    }
    // Zero-byte DATA + FIN has `has_queued_recv_bytes() == false`, so
    // `ended_by_peer()` alone keeps `FinReceived` classified as `Close` until
    // the zero-byte frame is retrieved.
    {
        let (transport, mut server) = create_smp_network_transport(512).await;
        write_smp_frame(&mut server, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(&mut server, SmpHeader::fin(0, 1, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        assert!(!transport.smp_session_for_test().has_queued_recv_bytes());
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Close,
            "FinReceived with queued 0-byte DATA must stay Close until drained"
        );
    }
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_pkt = tabular_packet(&[], true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(),
            &done_pkt,
        )
        .await;
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, tail_pkt.len(), 2, 4).unwrap(),
            &tail_pkt,
        )
        .await;
        write_smp_frame(&mut server, SmpHeader::fin(0, 2, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);
        transport.read_response_tail().await.unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);
    }

    // Both sessions become unusable, but only an active request retires the connection.
    {
        let (mut transport, _server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        TdsTransport::mark_known_dead(&mut transport);
        assert!(
            !mux.is_dead(),
            "marking an idle session must spare siblings"
        );
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(TdsTransport::is_connection_dead(&transport));
        assert!(matches!(
            transport.send(&tabular_packet(b"nope", true)).await,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
    }
    {
        let (mut transport, _server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let session = transport.smp_session_for_test().multiplexer();
        assert!(!session.is_dead());
        TdsTransport::mark_known_dead(&mut transport);
        assert!(
            session.is_dead(),
            "mark_known_dead on an active SMP request must retire the connection immediately"
        );
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
    }
}

/// Pins `set_on_reset_enqueued`, `clear_reset_arm`, `atomic_packet_sends`,
/// `begin_packet_send`, `take_last_send_committed`, `channel_binding_token`,
/// `release_smp_recv_arena`, `take_raw_stream` error branches, and
/// `enable_ssl_internal`/`disable_ssl_internal` non-direct rejection.
#[tokio::test(start_paused = true)]
async fn smp_transport_helpers_and_error_guards() {
    // Packets large enough for a reply that is copied into a receive arena.
    let (mut transport, mut server) = create_smp_network_transport(2048).await;
    assert!(transport.atomic_packet_sends());
    assert_eq!(transport.channel_binding_token(), None);

    // `take_raw_stream` rejects SMP and closed transports.
    assert!(matches!(
        transport.take_raw_stream(),
        Err(crate::error::Error::ImplementationError(_))
    ));
    let mut parked =
        NetworkTransport::from_smp_template_parked(&transport.smp_transport_template());
    assert!(matches!(
        parked.take_raw_stream(),
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        parked.enable_ssl_internal().await,
        Err(crate::error::Error::ImplementationError(_))
    ));
    assert!(matches!(
        parked.disable_ssl_internal().await,
        Err(crate::error::Error::ImplementationError(_))
    ));
    assert!(matches!(
        transport.disable_ssl_internal().await,
        Err(crate::error::Error::ImplementationError(_))
    ));
    assert!(transport.smp_session().is_some());

    // `set_on_reset_enqueued` fires on ResetConnection and ResetConnectionSkipTran,
    // not on plain packets, and stops after being cleared.
    let hook_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hook_hits);
    transport.set_on_reset_enqueued(Some(Arc::new(move |_| {
        hits_clone.fetch_add(1, Ordering::SeqCst);
    })));
    transport.begin_packet_send();
    assert!(!transport.take_last_send_committed());

    let mut reset_pkt = tabular_packet(b"a", false);
    reset_pkt[1] |= PacketStatusFlags::ResetConnection as u8;
    transport.send(&reset_pkt).await.unwrap();
    assert!(transport.take_last_send_committed());
    assert!(!transport.take_last_send_committed());
    assert_eq!(hook_hits.load(Ordering::SeqCst), 1);

    let mut skip_tran_pkt = tabular_packet(b"b", false);
    skip_tran_pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;
    transport.send(&skip_tran_pkt).await.unwrap();
    assert_eq!(hook_hits.load(Ordering::SeqCst), 2);
    // `begin_packet_send` clears an unconsumed `send_committed` flag.
    transport.begin_packet_send();
    assert!(!transport.take_last_send_committed());

    // Plain packet does not fire the hook.
    transport.send(&tabular_packet(b"c", false)).await.unwrap();
    assert_eq!(hook_hits.load(Ordering::SeqCst), 2);

    // Clearing the hook stops it from firing.
    transport.set_on_reset_enqueued(None);
    transport.send(&reset_pkt).await.unwrap();
    assert_eq!(hook_hits.load(Ordering::SeqCst), 2);

    // `clear_reset_arm` clears both pending_reset and reset_dispatched.
    transport.set_reset_mode(ResetConnectionMode::Reset);
    transport.note_reset_dispatched();
    transport.clear_reset_arm();
    assert_eq!(transport.take_reset_mode(), ResetConnectionMode::None);
    assert!(!transport.take_reset_dispatched());

    // Finish the partial message cleanly so we can verify `release_smp_recv_arena`.
    write_smp_frame(&mut server, SmpHeader::ack(0, 0, 16), &[]).await;
    transport.send(&tabular_packet(b"d", true)).await.unwrap();
    let reply = tabular_packet(&[0x5A; 1024], true);
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, reply.len(), 1, 16).unwrap(),
        &reply,
    )
    .await;
    transport.read_tds_packet().await.unwrap();
    transport.discard_unread();
    assert!(transport.smp_recv_arena_capacity().unwrap() > 0);
    transport.release_smp_recv_arena();
    assert_eq!(transport.smp_recv_arena_capacity(), Some(0));

    // Direct transport control: `atomic_packet_sends()` is false.
    let (direct, _peer) = create_readable_network_transport(&ClientContext::default());
    assert!(!direct.atomic_packet_sends());

    // `drain_unparsed` refuses pre-existing unread bytes for FramingTail/Withdrawal.
    let (mut t2, mut s2) = create_smp_network_transport(512).await;
    let pkt = tabular_packet(b"leftover", true);
    write_smp_frame(&mut s2, SmpHeader::data(0, pkt.len(), 1, 4).unwrap(), &pkt).await;
    t2.read_tds_packet().await.unwrap();
    assert!(matches!(
        t2.drain_unparsed(
            Instant::now() + Duration::from_secs(5),
            UnparsedEnd::FramingTail,
        )
        .await,
        Err(crate::error::Error::ProtocolError(_))
    ));
}

/// Both paths must decide whether to retire before detaching the session:
/// marking the transport dead afterwards can no longer reach the multiplexer.
#[tokio::test(start_paused = true)]
async fn close_and_abort_retire_smp_connection_only_when_request_may_be_active() {
    for abort in [false, true] {
        for state in ["idle", "active", "peer_closed"] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            if state != "idle" {
                let request = tabular_packet(b"request", true);
                transport.send(&request).await.unwrap();
                assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
            }
            if state == "peer_closed" {
                write_smp_frame(&mut server, SmpHeader::fin(0, 0, 4), &[]).await;
                let session = transport.smp_session_for_test();
                let end = timeout(Duration::from_secs(5), session.recv_data())
                    .await
                    .expect("peer FIN observed")
                    .unwrap();
                assert!(end.is_none());
                assert!(transport.smp_closed_by_server());
            }
            let mux = transport.smp_session_for_test().multiplexer();
            assert!(!mux.is_dead());
            if abort {
                transport.abort_transport();
            } else {
                transport.close_transport().await.unwrap();
            }
            assert!(transport.stream.is_none(), "abort={abort}, {state}");
            assert!(
                transport.extractable_stream_handle.is_none(),
                "abort={abort}, {state}"
            );
            assert!(transport.connection_known_dead());
            assert!(
                matches!(
                    transport.send(&tabular_packet(b"after-close", true)).await,
                    Err(crate::error::Error::ConnectionClosed(_))
                ),
                "abort={abort}, {state}: closed SMP transport must reject later sends"
            );
            assert_eq!(mux.is_dead(), state == "active", "abort={abort}, {state}");
            let next = read_peer_frame(&mut server).await;
            if state == "active" {
                assert!(next.is_none(), "abort={abort}: expected EOF, got {next:?}");
            } else {
                assert_eq!(next.unwrap().0.flags, SmpFlags::Fin, "abort={abort}");
            }
        }
    }
}

/// Each fact saying a request may still run (`smp_request_may_be_active`)
/// keeps a FIN off the wire on its own, through every teardown: the connection
/// is retired instead (`docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.4.4`).
/// Only the first two were measured against SQL Server; the last two are
/// treated alike, so a wrong guess costs a connection, never the kill state.
#[tokio::test(start_paused = true)]
async fn each_active_request_fact_alone_retires_the_connection_instead_of_a_fin() {
    for fact in [
        "mid_message",
        "response_owed",
        "awaiting_bulk_load",
        "attention_outstanding",
    ] {
        for teardown in ["drop", "close", "abort"] {
            let case = format!("{fact} then {teardown}");
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            match fact {
                "mid_message" | "response_owed" => {
                    let request = tabular_packet(b"request", fact == "response_owed");
                    transport.send(&request).await.unwrap();
                }
                "awaiting_bulk_load" => transport.note_awaiting_bulk_load(),
                _ => {
                    // The response ends before the server sees the ATTENTION,
                    // whose acknowledgement is still to come.
                    transport
                        .send(&tabular_packet(b"request", true))
                        .await
                        .unwrap();
                    transport
                        .send(&crate::test_packet_support::ATTENTION_PACKET)
                        .await
                        .unwrap();
                    let done = tabular_packet(&done_token(0x0000), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, done.len(), 1, 4).unwrap(),
                        &done,
                    )
                    .await;
                    transport.read_tds_packet().await.unwrap();
                    transport.discard_unread();
                }
            }
            assert_eq!(
                [
                    transport.smp_request.mid_message,
                    transport.smp_response_owed() && !transport.smp_request.response_done,
                    transport.awaiting_bulk_load(),
                    transport.attention_outstanding(),
                ],
                [
                    fact == "mid_message",
                    fact == "response_owed",
                    fact == "awaiting_bulk_load",
                    fact == "attention_outstanding",
                ],
                "{case}: only this fact holds"
            );
            match teardown {
                "drop" => drop(transport),
                "close" => transport.close_transport().await.unwrap(),
                _ => transport.abort_transport(),
            }
            assert!(mux.is_dead(), "{case}");
            let mut flags = Vec::new();
            while let Some((header, _)) = read_peer_frame(&mut server).await {
                flags.push(header.flags);
            }
            assert!(!flags.contains(&SmpFlags::Fin), "{case}: {flags:?}");
        }
    }
}

/// Dropping an EOM send future after the frame committed to `SmpDriver` but
/// while awaiting wire flush must still leave every per-message fact reconciled
/// (including clearing `window_bound` and `sent_packets`, marking
/// `smp_request.send_committed`, `smp_request.response_owed`,
/// `!smp_request.mid_message`, and `reset_dispatched`). An ATTENTION packet
/// must never promote `pending_bulk_load_preamble` into `awaiting_bulk_load`.
#[tokio::test(start_paused = true)]
async fn dropped_eom_send_reconciles_facts_and_attention_never_arms_bulk_load() {
    // 1. Attention packet with `pending_bulk_load_preamble` armed.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport.set_pending_bulk_load_preamble(true);
        transport
            .send(&crate::test_packet_support::ATTENTION_PACKET)
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();
        assert!(
            !transport.awaiting_bulk_load(),
            "ATTENTION must not promote pending_bulk_load_preamble"
        );
        assert!(transport.attention_outstanding());
        // Acknowledge so Drop doesn't retire.
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), 1, 4).unwrap(),
            &ack,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.note_attention_acknowledged();
    }

    // 2. Post-commit drop of an EOM send while `window_bound == true`.
    {
        // Small duplex pipe so an oversized EOM packet commits to SmpDriver
        // (inline handover) and yields `Pending` awaiting wire flush.
        let (client_side, mut server_side) = duplex(64);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server_side.read_exact(&mut syn).await.unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(session, &template);

        // Spend initial 4 credits (non-EOM), then wait for credit on packet 5
        // so `window_bound` becomes `true`.
        for seq in 1..=4u8 {
            let pkt = tabular_packet(&[seq], false);
            transport.send(&pkt).await.unwrap();
            let _ = read_peer_frame(&mut server_side).await.unwrap();
        }
        let pkt5 = tabular_packet(&[5], false);
        {
            let send5 = transport.send(&pkt5);
            tokio::pin!(send5);
            assert!(futures::poll!(&mut send5).is_pending());
            write_smp_frame(&mut server_side, SmpHeader::ack(0, 0, 8), &[]).await;
            send5.await.unwrap();
            let _ = read_peer_frame(&mut server_side).await.unwrap();
        }
        assert!(transport.smp_request.window_bound);

        // Now send a 256-byte EOM packet carrying ResetConnection: larger than
        // the 64-byte duplex buffer, so `send` commits via `HandedOver` and
        // yields `Pending` awaiting wire flush. Drop the future immediately!
        let mut eom_pkt = tabular_packet(&[0xEE; 248], true);
        eom_pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.begin_packet_send();
        {
            let send_eom = transport.send(&eom_pkt);
            tokio::pin!(send_eom);
            assert!(
                futures::poll!(&mut send_eom).is_pending(),
                "oversized EOM frame must yield Pending while driver flushes"
            );
        }
        assert!(transport.take_last_send_committed());
        assert!(transport.take_reset_dispatched());
        assert!(!transport.smp_request.mid_message);
        assert!(transport.smp_response_owed());
        assert_eq!(transport.smp_request.sent_packets, 0);
        assert!(
            !transport.smp_request.window_bound,
            "committed EOM must clear window_bound even if the send future is dropped before flush completes"
        );

        // Drain the committed EOM frame from the server side and clean up.
        let (_, received) = read_peer_frame(&mut server_side).await.unwrap();
        assert_eq!(received, eom_pkt);
        let done = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server_side,
            SmpHeader::data(0, done.len(), 1, 8).unwrap(),
            &done,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();
        assert!(transport.is_smp_clean());
    }
}

/// Dropping a cancellation future (either an interruptible read via
/// `send_attention_packet` or `send_attention_with_timeout` via
/// `NetworkWriter::send`) after its ATTENTION commits leaves an unacknowledged
/// ATTENTION on the SMP session. Re-entering either cancellation path,
/// `NetworkWriter::send`, or `settle_smp_session` must reject without emitting
/// a second ATTENTION (or request) frame, mark the transport dead, and retire
/// the connection.
#[tokio::test(start_paused = true)]
async fn reentering_cancellation_after_dropped_attention_rejects_and_retires() {
    for first_path in ["interruptible_read", "send_attention_with_timeout"] {
        for reentry in [
            "interruptible_read",
            "attention_sender",
            "send_attention_with_timeout",
            "direct_send",
            "settle_smp_session",
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();
            let _req = read_peer_frame(&mut server).await.unwrap();

            let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
                panic!("an SMP transport");
            };
            let _mux = session.multiplexer();

            // 1. Poll the first cancellation path until its ATTENTION reaches the wire,
            // then drop the future before the server sends DONE_ATTN.
            match first_path {
                "interruptible_read" => {
                    let cancel = cancelled_handle();
                    let context = ParserContext::None(());
                    let mut read =
                        std::pin::pin!(transport.receive_token(&context, None, Some(&cancel)));
                    tokio::select! {
                        res = &mut read => panic!("no ACK sent yet: {res:?}"),
                        frame = read_peer_frame(&mut server) => {
                            assert_eq!(
                                frame.unwrap().1,
                                crate::test_packet_support::ATTENTION_PACKET,
                                "{first_path} -> {reentry}"
                            );
                        }
                    }
                }
                _ => {
                    let context = ParserContext::None(());
                    let mut attn = std::pin::pin!(TdsTransport::send_attention_with_timeout(
                        &mut transport,
                        &context,
                        Duration::from_secs(5),
                    ));
                    tokio::select! {
                        res = &mut attn => panic!("no ACK sent yet: {res:?}"),
                        frame = read_peer_frame(&mut server) => {
                            assert_eq!(
                                frame.unwrap().1,
                                crate::test_packet_support::ATTENTION_PACKET,
                                "{first_path} -> {reentry}"
                            );
                        }
                    }
                }
            }

            assert!(
                session.attention_outstanding(),
                "{first_path} -> {reentry}: first ATTENTION must be recorded outstanding"
            );
            assert!(
                !transport.known_dead,
                "{first_path} -> {reentry}: dropped future has not yet marked local known_dead"
            );
            assert!(
                !session.connection_retired(),
                "{first_path} -> {reentry}: connection not yet retired before re-entry"
            );

            // Queue the first ATTENTION's acknowledgement BEFORE re-entering:
            // without the re-entry guard, the second cancellation would send a
            // duplicate ATTENTION and wrongly accept this first DONE_ATTN as
            // settling it, leaving the session alive and unretired.
            let first_ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, first_ack.len(), 1, 4).unwrap(),
                &first_ack,
            )
            .await;

            // 2. Re-enter the second path and assert immediate rejection,
            // known-dead state, connection retirement, and ZERO second wire frame.
            match reentry {
                "attention_sender" => {
                    // Isolate the cloned sender from the interrupted reader's
                    // fallback, which would also retire on a send error.
                    let res = send_attention_packet(
                        transport.attention_sender().unwrap(),
                        Instant::now() + Duration::from_secs(5),
                    )
                    .await;
                    assert!(
                        matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                        "{first_path} -> {reentry}: {res:?}"
                    );
                }
                "interruptible_read" => {
                    let cancel = cancelled_handle();
                    let res = transport
                        .receive_token(&ParserContext::None(()), None, Some(&cancel))
                        .await;
                    assert!(
                        matches!(res, Err(OperationCancelledError(_))),
                        "{first_path} -> {reentry}: {res:?}"
                    );
                }
                "send_attention_with_timeout" => {
                    let res = TdsTransport::send_attention_with_timeout(
                        &mut transport,
                        &ParserContext::None(()),
                        Duration::from_secs(5),
                    )
                    .await;
                    assert!(
                        matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                        "{first_path} -> {reentry}: {res:?}"
                    );
                }
                "direct_send" => {
                    let res = transport.send(&tabular_packet(b"second", true)).await;
                    assert!(
                        matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                        "{first_path} -> {reentry}: {res:?}"
                    );
                }
                _ => {
                    let res = transport
                        .settle_smp_session(Instant::now() + Duration::from_secs(5))
                        .await;
                    assert!(
                        matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                        "{first_path} -> {reentry}: {res:?}"
                    );
                }
            }

            assert!(
                TdsTransport::connection_known_dead(&transport),
                "{first_path} -> {reentry}: transport must be known-dead"
            );
            assert!(
                session.connection_retired(),
                "{first_path} -> {reentry}: duplicate send/re-entry must retire the connection"
            );
            assert!(
                session.is_dead(),
                "{first_path} -> {reentry}: multiplexer must be dead"
            );
            // Peer must see EOF (driver aborted), never a second DATA/ATTENTION frame.
            let next_frame = read_peer_frame(&mut server).await;
            assert!(
                next_frame.is_none(),
                "{first_path} -> {reentry}: unexpected second wire frame: {next_frame:?}"
            );
        }
    }
}

/// `TdsTransport::connection_known_dead` (and therefore
/// `AnyTransport::connection_known_dead` and `TdsClient::is_connection_dead`)
/// must immediately reflect `SmpSession::is_dead()` when the SMP driver sees
/// EOF or a sibling session retires the connection, before this transport
/// attempts any I/O, while staying `false` for a healthy or parked transport.
#[tokio::test(start_paused = true)]
async fn connection_known_dead_reflects_smp_driver_eof_and_sibling_retirement() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;

    let wrap_client = |transport: NetworkTransport| {
        TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        )
    };

    // 1. Driver EOF on an untouched SMP transport.
    {
        let (transport, server) = create_smp_network_transport(512).await;
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let client = wrap_client(transport);
        assert!(!client.is_connection_dead());
        assert!(!client.transport.connection_known_dead());
        assert!(!client.transport.is_connection_dead());
        assert!(client.transport.as_network().unwrap().is_smp_clean());

        drop(server);
        timeout(Duration::from_secs(5), async {
            while !session.is_dead() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("driver observes peer EOF");

        // Zero I/O performed on this transport/client since EOF.
        assert!(
            !client.transport.as_network().unwrap().known_dead,
            "local known_dead flag is still false before I/O"
        );
        assert!(
            client.transport.connection_known_dead(),
            "AnyTransport::connection_known_dead must see SmpSession::is_dead()"
        );
        assert!(
            client.is_connection_dead(),
            "TdsClient::is_connection_dead must see SmpSession::is_dead()"
        );
        assert!(client.transport.is_connection_dead());
        assert!(!client.transport.as_network().unwrap().is_smp_clean());
    }

    // 2. Sibling session retires the shared multiplexer while this transport is idle.
    {
        let (mut active_sibling, _server) = create_smp_network_transport(512).await;
        let mux = active_sibling.smp_session_for_test().multiplexer();
        let template = active_sibling.smp_transport_template();
        let untouched = NetworkTransport::from_smp_session(mux.open_session().unwrap(), &template);
        let client = wrap_client(untouched);
        assert!(!client.is_connection_dead());

        active_sibling
            .send(&tabular_packet(b"in-flight", true))
            .await
            .unwrap();
        drop(active_sibling);

        assert!(mux.is_dead());
        assert!(!client.transport.as_network().unwrap().known_dead);
        assert!(
            client.transport.connection_known_dead(),
            "sibling retirement must surface via connection_known_dead()"
        );
        assert!(
            client.is_connection_dead(),
            "sibling retirement must surface via TdsClient::is_connection_dead()"
        );
        assert!(client.transport.is_connection_dead());
        assert!(!client.transport.as_network().unwrap().is_smp_clean());
    }

    // 3. A cancelled read on an SMP session whose multiplexer already died
    // finishes immediately without waiting out ATTENTION_TIMEOUT_SECONDS and
    // syncs local `known_dead`.
    {
        let (mut transport, server) = create_smp_network_transport(512).await;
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
        .expect("driver observes peer EOF");
        assert!(!transport.known_dead);

        let started = Instant::now();
        let cancel = cancelled_handle();
        let res = transport
            .receive_token(&ParserContext::None(()), None, Some(&cancel))
            .await;
        assert!(matches!(res, Err(OperationCancelledError(_))), "{res:?}");
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "already-dead SMP session must not wait for ATTENTION"
        );
        assert!(transport.known_dead);
    }

    // 4. Control: parked placeholder has `connection_known_dead() == false`.
    {
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 4096,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let parked = NetworkTransport::from_smp_template_parked(&template);
        assert!(!TdsTransport::connection_known_dead(&parked));
        assert!(TdsTransport::is_connection_dead(&parked));
    }
}

/// When an EOM packet ends the last streaming session during a budgeted read
/// poll, the catch-up triggered by `set_streaming_with_budget(false, budget)`
/// must draw from the caller's remaining outer-poll `budget` (deferring to the
/// driver task via `wake_driver` once `budget == 0`), never minting a fresh
/// `MAX_INLINE_FRAMES` budget to dispatch sibling frames behind the EOM.
#[tokio::test(start_paused = true)]
async fn streaming_eom_catchup_respects_remaining_outer_poll_budget() {
    for wait in [false, true] {
        for (label, leading_sibling, trailing_sibling, expected_inline_trailing) in [
            (
                "budget exhausted at EOM (0 remaining)",
                MAX_INLINE_FRAMES - 1,
                4usize,
                0usize,
            ),
            (
                "partial remaining budget at EOM (2 remaining)",
                MAX_INLINE_FRAMES - 3,
                5usize,
                2usize,
            ),
        ] {
            let (mut streaming, mut server) =
                create_smp_network_transport_with_window(512, 32).await;
            let mux = streaming.smp_session_for_test().multiplexer();
            let sibling = mux.open_session().unwrap();
            let mut sibling_syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut sibling_syn).await.unwrap();
            assert_eq!(
                SmpHeader::decode(&sibling_syn).unwrap(),
                SmpHeader::syn(1, 32)
            );

            // Put session 0 into streaming (demand) mode.
            streaming.smp_session_for_test().set_streaming(true);
            assert!(mux.demand_mode(), "{label} (wait={wait})");

            // Queue `leading_sibling` frames on sibling session 1, then one EOM
            // TDS packet on session 0 (leaving `MAX_INLINE_FRAMES - leading_sibling
            // - 1` units of budget at EOM framing), followed by `trailing_sibling`
            // frames on sibling session 1 ready behind the EOM.
            let mut seq1 = 0u32;
            for _ in 0..leading_sibling {
                seq1 += 1;
                let sib_pkt = tabular_packet(&[seq1 as u8], true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(1, sib_pkt.len(), seq1, 32).unwrap(),
                    &sib_pkt,
                )
                .await;
            }
            let eom_pkt = tabular_packet(b"done", true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, eom_pkt.len(), 1, 32).unwrap(),
                &eom_pkt,
            )
            .await;
            for _ in 0..trailing_sibling {
                seq1 += 1;
                let sib_pkt = tabular_packet(&[seq1 as u8], true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(1, sib_pkt.len(), seq1, 32).unwrap(),
                    &sib_pkt,
                )
                .await;
            }

            // Let the driver park cleanly in demand mode with zero read waiters,
            // so on the `wait = false` leg nothing wakes it before EOM catch-up.
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(
                sibling.recv_queue_len(),
                0,
                "{label} (wait={wait}): pre-poll"
            );

            // Run ONE synchronous outer poll with a fresh `MAX_INLINE_FRAMES`
            // budget before yielding to the background driver task.
            let mut budget = MAX_INLINE_FRAMES;
            let size = streaming
                .poll_new_tds_packet_with_budget(
                    &mut Context::from_waker(Waker::noop()),
                    wait,
                    &mut budget,
                )
                .unwrap()
                .expect("EOM packet fits within one budget");
            assert_eq!(size, eom_pkt.len(), "{label} (wait={wait})");
            assert!(
                !mux.demand_mode(),
                "{label} (wait={wait}): EOM ended streaming mode"
            );
            assert_eq!(
                budget, 0,
                "{label} (wait={wait}): budget exhausted across EOM + catch-up"
            );
            assert_eq!(
                sibling.recv_queue_len(),
                leading_sibling + expected_inline_trailing,
                "{label} (wait={wait}): EOM catch-up must not exceed caller's remaining budget"
            );

            // The driver task must have been woken to drain the remaining trailing
            // sibling frames and clear idle catch-up pending.
            let total_sibling = leading_sibling + trailing_sibling;
            timeout(Duration::from_secs(5), async {
                while sibling.recv_queue_len() < total_sibling || mux.idle_catch_up_pending() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("driver task wakes to finish sibling catch-up");
            assert_eq!(
                sibling.recv_queue_len(),
                total_sibling,
                "{label} (wait={wait})"
            );
        }
    }

    // Leg 3: exact budget exhaustion with empty `rx` (`backlog == false`) under
    // `wait = false`: `read_inline` neither saw a backlog nor registered
    // `driver_waker` on `Pending`, so ONLY `read_available_with_budget`'s
    // zero-budget `wake_driver()` wakes the driver to finish catch-up and read
    // subsequent sibling frames.
    {
        let (mut streaming, mut server) = create_smp_network_transport_with_window(512, 32).await;
        let mux = streaming.smp_session_for_test().multiplexer();
        let sibling = mux.open_session().unwrap();
        let mut sibling_syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_syn).await.unwrap();
        streaming.smp_session_for_test().set_streaming(true);
        assert!(mux.demand_mode());

        let leading = MAX_INLINE_FRAMES - 1;
        for seq1 in 1..=(leading as u32) {
            let sib_pkt = tabular_packet(&[seq1 as u8], true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(1, sib_pkt.len(), seq1, 32).unwrap(),
                &sib_pkt,
            )
            .await;
        }
        let eom_pkt = tabular_packet(b"done", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, eom_pkt.len(), 1, 32).unwrap(),
            &eom_pkt,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(sibling.recv_queue_len(), 0);

        let mut budget = MAX_INLINE_FRAMES;
        let size = streaming
            .poll_new_tds_packet_with_budget(
                &mut Context::from_waker(Waker::noop()),
                false,
                &mut budget,
            )
            .unwrap()
            .expect("EOM packet fits within one budget");
        assert_eq!(size, eom_pkt.len());
        assert_eq!(budget, 0);
        assert!(!mux.demand_mode());
        assert!(mux.idle_catch_up_pending());

        // Write one more sibling frame AFTER the poll and verify the woken
        // driver finishes catch-up and delivers it.
        let later_pkt = tabular_packet(b"after", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(1, later_pkt.len(), leading as u32 + 1, 32).unwrap(),
            &later_pkt,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while sibling.recv_queue_len() < leading + 1 || mux.idle_catch_up_pending() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("zero-budget EOM catch-up must wake the driver when rx is empty");
    }
}

/// `read_peer_frame` returns `None` only on clean 0-byte EOF at a frame
/// boundary and panics on truncated SMP headers or payloads so zero-wire-frame
/// assertions cannot swallow partial writes.
#[tokio::test(start_paused = true)]
async fn read_peer_frame_rejects_truncated_header_and_payload() {
    // 1. Clean 0-byte EOF -> None.
    {
        let (writer, mut reader) = duplex(64);
        drop(writer);
        assert!(read_peer_frame(&mut reader).await.is_none());
    }

    // 2. Complete ACK followed by clean 0-byte EOF -> None.
    {
        let (mut writer, mut reader) = duplex(64);
        write_smp_frame(&mut writer, SmpHeader::ack(0, 0, 4), &[]).await;
        drop(writer);
        assert!(read_peer_frame(&mut reader).await.is_none());
    }

    // 3. Truncated SMP header (5 bytes before EOF) -> panics.
    {
        let (mut writer, mut reader) = duplex(64);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 8, 1, 4).unwrap().encode(&mut raw);
        writer.write_all(&raw[..5]).await.unwrap();
        drop(writer);
        let handle = tokio::spawn(async move { read_peer_frame(&mut reader).await });
        let err = handle.await.unwrap_err();
        assert!(
            err.is_panic(),
            "truncated SMP header must panic, not return None"
        );
    }

    // 4. Complete SMP header with truncated payload (3 of 8 bytes before EOF) -> panics.
    {
        let (mut writer, mut reader) = duplex(64);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 8, 1, 4).unwrap().encode(&mut raw);
        writer.write_all(&raw).await.unwrap();
        writer.write_all(&[0x06, 0x01, 0x00]).await.unwrap();
        drop(writer);
        let handle = tokio::spawn(async move { read_peer_frame(&mut reader).await });
        let err = handle.await.unwrap_err();
        assert!(
            err.is_panic(),
            "truncated SMP payload must panic, not return None"
        );
    }

    // 5. `read_peer_frame_within`: open stream with 0 bytes -> None.
    {
        let (writer, mut reader) = duplex(64);
        assert!(
            read_peer_frame_within(&mut reader, Duration::from_millis(100))
                .await
                .is_none()
        );
        drop(writer);
    }

    // 6. `read_peer_frame_within`: open stream with complete ACK then silence -> None.
    {
        let (mut writer, mut reader) = duplex(64);
        write_smp_frame(&mut writer, SmpHeader::ack(0, 0, 4), &[]).await;
        assert!(
            read_peer_frame_within(&mut reader, Duration::from_millis(100))
                .await
                .is_none()
        );
        drop(writer);
    }

    // 7. `read_peer_frame_within`: partial SMP header (5 bytes) with stream kept open -> panics.
    {
        let (mut writer, mut reader) = duplex(64);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 8, 1, 4).unwrap().encode(&mut raw);
        writer.write_all(&raw[..5]).await.unwrap();
        let handle = tokio::spawn(async move {
            read_peer_frame_within(&mut reader, Duration::from_millis(100)).await
        });
        let err = handle.await.unwrap_err();
        drop(writer);
        assert!(
            err.is_panic(),
            "partial SMP header with stream kept open must panic, not return None"
        );
    }

    // 8. `read_peer_frame_within`: complete header + partial payload (3 of 8 bytes)
    // with stream kept open -> panics.
    {
        let (mut writer, mut reader) = duplex(64);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 8, 1, 4).unwrap().encode(&mut raw);
        writer.write_all(&raw).await.unwrap();
        writer.write_all(&[0x06, 0x01, 0x00]).await.unwrap();
        let handle = tokio::spawn(async move {
            read_peer_frame_within(&mut reader, Duration::from_millis(100)).await
        });
        let err = handle.await.unwrap_err();
        drop(writer);
        assert!(
            err.is_panic(),
            "partial SMP payload with stream kept open must panic, not return None"
        );
    }

    // 9. `read_peer_frame_within`: complete ACK followed by partial header with
    // stream kept open -> panics.
    {
        let (mut writer, mut reader) = duplex(64);
        write_smp_frame(&mut writer, SmpHeader::ack(0, 0, 4), &[]).await;
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 8, 1, 4).unwrap().encode(&mut raw);
        writer.write_all(&raw[..5]).await.unwrap();
        let handle = tokio::spawn(async move {
            read_peer_frame_within(&mut reader, Duration::from_millis(100)).await
        });
        let err = handle.await.unwrap_err();
        drop(writer);
        assert!(
            err.is_panic(),
            "partial SMP header after ACK with stream kept open must panic, not return None"
        );
    }

    // 10. `read_peer_frame_within`: complete DATA frame on open stream -> Some.
    {
        let (mut writer, mut reader) = duplex(64);
        let payload = [0x01, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];
        write_smp_frame(
            &mut writer,
            SmpHeader::data(0, payload.len(), 1, 4).unwrap(),
            &payload,
        )
        .await;
        let (header, got) = read_peer_frame_within(&mut reader, Duration::from_millis(100))
            .await
            .expect("complete DATA frame must be returned");
        assert_eq!(header.flags, SmpFlags::Data);
        assert_eq!(got, payload);
        drop(writer);
    }
}

/// The `known_dead` early return in `NetworkWriter::send` is scoped strictly to
/// `[MC-SMP]`: a known-dead SMP transport fails fast with `ConnectionClosed`
/// and writes zero bytes to the peer, while a non-MARS `Direct` transport whose
/// stream is still open preserves `main`'s write-through behavior.
#[tokio::test(start_paused = true)]
async fn known_dead_send_early_return_is_scoped_to_smp_not_direct() {
    let payload = tabular_packet(b"probe", true);

    // 1. SMP: rejects with `ConnectionClosed` and emits zero peer bytes.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        TdsTransport::mark_known_dead(&mut transport);
        let err = transport.send(&payload).await.unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ConnectionClosed(_)),
            "known-dead SMP send must fail fast: {err:?}"
        );
        // Drop the transport (queuing FIN on the idle session) and confirm only
        // FIN — never the rejected DATA payload — reaches the peer.
        let mut saw_data = false;
        drop(transport);
        while let Some((hdr, _)) = read_peer_frame(&mut server).await {
            if hdr.flags == SmpFlags::Data {
                saw_data = true;
            }
            if hdr.flags == SmpFlags::Fin {
                break;
            }
        }
        assert!(!saw_data, "known-dead SMP send must write zero DATA frames");
    }

    // 2. Direct: preserves `origin/main` behavior when stream is still open.
    {
        let (mut transport, mut server) =
            create_readable_network_transport(&ClientContext::default());
        TdsTransport::mark_known_dead(&mut transport);
        transport
            .send(&payload)
            .await
            .expect("known-dead Direct transport with open stream preserves main send path");
        let mut received = vec![0u8; payload.len()];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(received, payload);
    }
}

/// The framing-tail drain in `wait_for_attention_ack` runs only on `[MC-SMP]`:
/// on a non-MARS `Direct` transport, a `DONE(ATTN)` arriving in a non-EOM
/// packet completes `send_attention_with_timeout` immediately without waiting
/// for a trailing empty EOM packet (preserving `origin/main` behavior).
#[tokio::test(start_paused = true)]
async fn direct_attention_ack_does_not_wait_for_smp_framing_tail() {
    let context = ClientContext {
        packet_size: 512,
        ..Default::default()
    };
    let (mut transport, mut server) = create_readable_network_transport(&context);
    let peer = tokio::spawn(async move {
        let mut attention = [0u8; PacketWriter::PACKET_HEADER_SIZE];
        server.read_exact(&mut attention).await.unwrap();
        assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
        // Send DONE(ATTN) in a non-EOM packet and intentionally send NO
        // trailing empty EOM packet while keeping the stream open.
        let ack = tabular_packet(&done_token(0x0020), false);
        server.write_all(&ack).await.unwrap();
        server
    });

    let started = Instant::now();
    let acked = TdsTransport::send_attention_with_timeout(
        &mut transport,
        &ParserContext::None(()),
        Duration::from_secs(5),
    )
    .await
    .expect("Direct DONE(ATTN) without EOM must not fail");
    assert!(acked, "Direct DONE(ATTN) must be acknowledged");
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "Direct attention ACK must not block waiting for an SMP framing tail"
    );
    assert!(!TdsTransport::response_fully_received(&transport));
    assert!(!TdsTransport::connection_known_dead(&transport));
    let _server = peer.await.unwrap();
}

/// `settle_smp_session` must reclassify `smp_settlement()` after every async
/// drain (`Tail`, `Withdrawal`, `Attention`) and return `Ok(())` strictly when
/// the post-drain state is `SmpSettlement::Clean`. When a peer `FIN` is queued
/// behind the final response packet (transitioning the session to `Ended`), or
/// when unsolicited trailing bytes remain unframed in the same SMP frame
/// (`Close`), `settle_smp_session` must return `Err(ConnectionClosed)` and mark
/// the transport known-dead without retiring a healthy physical multiplexer.
#[tokio::test(start_paused = true)]
async fn settle_smp_session_rejects_post_drain_ended_and_unframed_across_arms() {
    // 1. `Tail` + queued peer `FIN`: draining the empty EOM transitions the
    // session from `Tail` to `Ended`, so `settle_smp_session` must fail and
    // mark the transport known-dead (matching pre-drain `Ended`) without
    // retiring the shared multiplexer.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_pkt = tabular_packet(&[], true);
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, tail_pkt.len(), 2, 4).unwrap(),
            &tail_pkt,
        ));
        wire.extend(encode_frame(SmpHeader::fin(0, 2, 4), &[]));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");

        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ConnectionClosed(_)),
            "Tail + peer FIN must not return Ok(()): {err:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert!(transport.smp_session_for_test().ended_by_peer());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);
        assert!(!transport.smp_settlement().skips_response());
        assert!(matches!(
            transport.send(&tabular_packet(b"nope", true)).await,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
        assert!(
            !mux.is_dead(),
            "clean peer FIN after Tail must not retire the physical connection"
        );
        // An explicit caller-level `mark_known_dead` overrides the clean-`Ended`
        // disposition to `Close` (`skips_response() == true`) without retiring.
        TdsTransport::mark_known_dead(&mut transport);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        assert!(!mux.is_dead());
    }

    // 2. `Withdrawal` + peer `FIN` bundled right behind `DONE_ERROR`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&[0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4])
            .await
            .unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);
        let settle = settle_in_background(transport).await;

        let _partial = read_peer_frame(&mut server).await.unwrap();
        let (_, terminator) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(terminator, [0x03, 0x03, 0x00, 0x08, 0x00, 0x00, 0x06, 0x00]);
        let answer = tabular_packet(&done_token(0x0002), true);
        let mut wire = encode_frame(SmpHeader::data(0, answer.len(), 1, 4).unwrap(), &answer);
        wire.extend(encode_frame(SmpHeader::fin(0, 1, 4), &[]));
        server.write_all(&wire).await.unwrap();

        let (mut transport, result) = settle.await.unwrap();
        assert!(
            matches!(result, Err(crate::error::Error::ConnectionClosed(_))),
            "Withdrawal + peer FIN must not return Ok(()): {result:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert!(transport.smp_session_for_test().ended_by_peer());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);
        assert!(!transport.smp_settlement().skips_response());
        assert!(matches!(
            transport.send(&tabular_packet(b"nope", true)).await,
            Err(crate::error::Error::ConnectionClosed(_))
        ));
        assert!(
            !mux.is_dead(),
            "clean peer FIN after Withdrawal must not retire the physical connection"
        );
    }

    // 3. `Attention` + peer `FIN` bundled right behind `DONE(ATTN)` — skipped
    // unread response tokens, so it stays `Close` (`skips_response() == true`).
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Attention);
        let settle = settle_in_background(transport).await;

        let _req = read_peer_frame(&mut server).await.unwrap();
        let (_, attention) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(attention, crate::test_packet_support::ATTENTION_PACKET);
        let ack = tabular_packet(&done_token(0x0020), true);
        let mut wire = encode_frame(SmpHeader::data(0, ack.len(), 1, 4).unwrap(), &ack);
        wire.extend(encode_frame(SmpHeader::fin(0, 1, 4), &[]));
        server.write_all(&wire).await.unwrap();

        let (transport, result) = settle.await.unwrap();
        assert!(
            matches!(result, Err(crate::error::Error::ConnectionClosed(_))),
            "Attention + peer FIN must not return Ok(()): {result:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert!(transport.smp_session_for_test().ended_by_peer());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        assert!(
            !mux.is_dead(),
            "clean peer FIN after Attention must not retire the physical connection"
        );
    }

    // 3b. `Tail` + illegal non-empty EOM + peer `FIN`: illegal bytes were
    // skipped, so `smp_settlement()` must report `Close` (`skips_response()`),
    // never `Ended`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let illegal_tail = tabular_packet(b"extra", true);
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, illegal_tail.len(), 2, 4).unwrap(),
            &illegal_tail,
        ));
        wire.extend(encode_frame(SmpHeader::fin(0, 2, 4), &[]));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");

        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ProtocolError(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        assert!(!mux.is_dead());
    }

    // 3c. `Tail` + empty EOM + unsolicited trailing packet + peer `FIN`:
    // trailing bytes remain unframed, so `smp_settlement()` must report `Close`
    // (`skips_response()`), never `Ended`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_with_extra = [tabular_packet(&[], true), tabular_packet(b"extra", true)].concat();
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, tail_with_extra.len(), 2, 4).unwrap(),
            &tail_with_extra,
        ));
        wire.extend(encode_frame(SmpHeader::fin(0, 2, 4), &[]));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");

        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        assert!(!mux.is_dead());
    }

    // 4. `Tail` + unsolicited trailing packet in the same SMP DATA frame:
    // draining the empty EOM leaves unframed bytes (`Close`), not `Clean`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_with_extra = [tabular_packet(&[], true), tabular_packet(b"extra", true)].concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(),
            &done_pkt,
        )
        .await;
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, tail_with_extra.len(), 2, 4).unwrap(),
            &tail_with_extra,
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

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ConnectionClosed(_)),
            "Tail with trailing unframed packet must not return Ok(()): {err:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
    }

    // 5. `Tail` + extra packet queued in a SEPARATE SMP DATA frame (sitting in
    // `SmpSessionCore.recv_queue`, outside both `tds_read_buffer.pending_bytes`
    // and `smp.pending`).
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_pkt = tabular_packet(&[], true);
        let extra_pkt = tabular_packet(b"stale", true);
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, tail_pkt.len(), 2, 4).unwrap(),
            &tail_pkt,
        ));
        wire.extend(encode_frame(
            SmpHeader::data(0, extra_pkt.len(), 3, 4).unwrap(),
            &extra_pkt,
        ));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues DONE, empty EOM, and extra DATA as 3 separate frames");

        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ConnectionClosed(_)),
            "Tail with separate queued extra DATA frame must not return Ok(()): {err:?}"
        );
        assert_eq!(transport.tds_read_buffer.pending_bytes, 0);
        assert!(transport.smp_session_for_test().has_queued_recv_bytes());
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
    }

    // 6. `Withdrawal` and `Attention` with an extra packet queued in a separate
    // SMP DATA frame immediately behind `DONE_ERROR` / `DONE(ATTN)`.
    for is_withdrawal in [true, false] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        if is_withdrawal {
            transport
                .send(&[0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4])
                .await
                .unwrap();
            assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);
        } else {
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();
            assert_eq!(transport.smp_settlement(), SmpSettlement::Attention);
        }
        let settle = settle_in_background(transport).await;
        let _first = read_peer_frame(&mut server).await.unwrap();
        let _second = read_peer_frame(&mut server).await.unwrap();
        let answer = tabular_packet(
            &done_token(if is_withdrawal { 0x0002 } else { 0x0020 }),
            true,
        );
        let extra = tabular_packet(b"stale", true);
        let mut wire = encode_frame(SmpHeader::data(0, answer.len(), 1, 4).unwrap(), &answer);
        wire.extend(encode_frame(
            SmpHeader::data(0, extra.len(), 2, 4).unwrap(),
            &extra,
        ));
        server.write_all(&wire).await.unwrap();

        let (transport, result) = settle.await.unwrap();
        assert!(
            matches!(result, Err(crate::error::Error::ConnectionClosed(_))),
            "is_withdrawal={is_withdrawal}: separate queued extra DATA must fail settlement: {result:?}"
        );
        assert!(transport.smp_session_for_test().has_queued_recv_bytes());
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!transport.is_smp_clean());
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
    }

    // 7. Pre-drain `Discard` and `smp_request.mid_message` with a separate queued DATA
    // frame: must classify as `Close` (not `Discard`) and `Unsettleable` (not
    // `Withdrawal`), respectively.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let reply = tabular_packet(&done_token(0x0000), true);
        let extra = tabular_packet(b"stale", true);
        let mut wire = encode_frame(SmpHeader::data(0, reply.len(), 1, 4).unwrap(), &reply);
        wire.extend(encode_frame(
            SmpHeader::data(0, extra.len(), 2, 4).unwrap(),
            &extra,
        ));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues both frames");
        transport.read_tds_packet().await.unwrap();
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Close,
            "unread EOM + separate queued DATA frame must be Close, not Discard"
        );
    }
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&[0x03, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x05, 0x00, 1, 2, 3, 4])
            .await
            .unwrap();
        let extra = tabular_packet(b"unsolicited", true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, extra.len(), 1, 4).unwrap(),
            &extra,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_session_for_test().has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues unsolicited frame");
        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Unsettleable,
            "mid-message + separate queued DATA frame must be Unsettleable, not Withdrawal"
        );
    }

    // 8. Control: a 0-byte SMP DATA frame (`MC-SMP 2.2.5`) queued behind an
    // EOM tail on an Established session carries no payload bytes and does not
    // falsely reject settlement.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let done_pkt = tabular_packet(&done_token(0x0000), false);
        let tail_pkt = tabular_packet(&[], true);
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, tail_pkt.len(), 2, 4).unwrap(),
            &tail_pkt,
        ));
        wire.extend(encode_frame(SmpHeader::data(0, 0, 3, 4).unwrap(), &[]));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues DONE, empty EOM, and 0-byte DATA");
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

    // 10. Untaken `attention_settlement` tokens + peer `FIN`: settling discards
    // unapplied tokens, so `smp_settlement()` must classify `Close`
    // (`skips_response() == true`) both before and after `settle_smp_session`,
    // never `Ended`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport.attention_settlement = Some(Box::new(AttentionSettlement::default()));
        write_smp_frame(&mut server, SmpHeader::fin(0, 0, 4), &[]).await;
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(transport.smp_settlement().skips_response());
        assert!(!mux.is_dead());
    }
}

/// `read_framing_tail` and `frame_previous_response` (reached via
/// `NetworkWriter::send` and `read_response_tail`) must reject stale unframed
/// bytes remaining after an EOM across all three SMP inbound tiers —
/// coalesced in the same SMP frame (`pending_bytes` / `smp.pending`) or queued
/// in a separate SMP `DATA` frame (`SmpSessionCore.recv_queue`) — marking the
/// transport dead and writing zero bytes of the next request.
#[tokio::test(start_paused = true)]
async fn send_and_read_response_tail_reject_trailing_unframed_smp_bytes() {
    // 1. `Tail` + trailing packet in same SMP frame (`pending_bytes`) or in a
    // separate queued `DATA` frame (`recv_queue`), tested through BOTH `send()`
    // and `read_response_tail()`.
    for caller in ["send", "read_response_tail"] {
        for separate_frame in [false, true] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            let first_req = tabular_packet(b"first", true);
            transport.send(&first_req).await.unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();

            let done_pkt = tabular_packet(&done_token(0x0000), false);
            let tail_pkt = tabular_packet(&[], true);
            let extra_pkt = tabular_packet(b"stale", true);
            let mut wire =
                encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
            let expected_frames = if separate_frame {
                wire.extend(encode_frame(
                    SmpHeader::data(0, tail_pkt.len(), 2, 4).unwrap(),
                    &tail_pkt,
                ));
                wire.extend(encode_frame(
                    SmpHeader::data(0, extra_pkt.len(), 3, 4).unwrap(),
                    &extra_pkt,
                ));
                3
            } else {
                let coalesced = [tail_pkt, extra_pkt].concat();
                wire.extend(encode_frame(
                    SmpHeader::data(0, coalesced.len(), 2, 4).unwrap(),
                    &coalesced,
                ));
                2
            };
            server.write_all(&wire).await.unwrap();
            timeout(Duration::from_secs(5), async {
                while transport.smp_session_for_test().recv_queue_len() < expected_frames {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("driver queues DONE, EOM, and trailing packet");

            transport.read_tds_packet().await.unwrap();
            assert!(matches!(
                transport
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap(),
                Tokens::Done(_)
            ));
            assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

            let err = if caller == "send" {
                transport
                    .send(&tabular_packet(b"second", true))
                    .await
                    .unwrap_err()
            } else {
                transport.read_response_tail().await.unwrap_err()
            };
            assert!(
                matches!(err, crate::error::Error::ProtocolError(_)),
                "{caller} separate_frame={separate_frame}: expected ProtocolError, got {err:?}"
            );
            assert!(TdsTransport::connection_known_dead(&transport));
            assert!(!transport.is_smp_clean());
            assert!(!mux.is_dead());

            // Dropping the transport queues only FIN, proving `send()` never
            // committed the second request onto the wire.
            drop(transport);
            let mut saw_data = false;
            while let Some((hdr, _)) = read_peer_frame(&mut server).await {
                if hdr.flags == SmpFlags::Data {
                    saw_data = true;
                }
                if hdr.flags == SmpFlags::Fin {
                    break;
                }
            }
            assert!(
                !saw_data,
                "{caller} separate_frame={separate_frame}: must not write next request"
            );
        }
    }

    // 2. Non-`Tail` (single-packet EOM already framed, `smp_response_owed ==
    // false`) + unsolicited extra packet in a separate queued `DATA` frame:
    // `send()` must reject before writing the next request.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"first", true))
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let done_pkt = tabular_packet(&done_token(0x0000), true);
        let extra_pkt = tabular_packet(b"unsolicited", true);
        let mut wire = encode_frame(SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(), &done_pkt);
        wire.extend(encode_frame(
            SmpHeader::data(0, extra_pkt.len(), 2, 4).unwrap(),
            &extra_pkt,
        ));
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues EOM and unsolicited frame");

        transport.read_tds_packet().await.unwrap();
        assert!(matches!(
            transport
                .receive_token(&ParserContext::None(()), None, None)
                .await
                .unwrap(),
            Tokens::Done(_)
        ));
        assert!(!transport.smp_response_owed());

        let err = transport
            .send(&tabular_packet(b"second", true))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ProtocolError(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(!mux.is_dead());
        drop(transport);
        let mut saw_data = false;
        while let Some((hdr, _)) = read_peer_frame(&mut server).await {
            if hdr.flags == SmpFlags::Data {
                saw_data = true;
            }
            if hdr.flags == SmpFlags::Fin {
                break;
            }
        }
        assert!(
            !saw_data,
            "send must not emit second request over stale bytes"
        );
    }
}

/// Response data the peer queues on a session while a request's first packet
/// waits for send credit, in the very `DATA` frame that may grant it, would be
/// read as that request's response; `frame_previous_response` checked before
/// the wait. Both commit paths check again under the session's lock: an inline
/// write, and a queued one when another holder has the stream. Only the
/// transport dies, with nothing written and no credit spent; an `ACK` granting
/// the same credit sends the request, unless it arrives after the send's
/// deadline, which only fails the send.
#[tokio::test(start_paused = true)]
async fn a_request_start_is_refused_over_response_data_queued_while_it_waits_for_credit() {
    for (grant, path) in [
        ("ack", "inline"),
        ("late ack", "inline"),
        ("data", "queued"),
        ("data", "inline"),
    ] {
        let case = format!("{grant} via {path}");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        for packet in 1..=INITIAL_SMP_WINDOW {
            let request = tabular_packet(b"r", packet == INITIAL_SMP_WINDOW);
            transport.send(&request).await.unwrap();
            read_peer_frame(&mut server).await.unwrap();
        }
        let done = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done.len(), 1, 4).unwrap(),
            &done,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();
        assert!(transport.is_smp_clean(), "{case}");

        let request = tabular_packet(b"second", true);
        let deadline = (grant == "late ack").then(|| Instant::now() + Duration::from_millis(50));
        let result = {
            let send = transport.send_smp_until(&request, deadline);
            tokio::pin!(send);
            assert!(futures::poll!(&mut send).is_pending(), "{case}: waits");
            if grant != "data" {
                write_smp_frame(&mut server, SmpHeader::ack(0, 1, 8), &[]).await;
            } else {
                let stale = tabular_packet(b"stale", true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, stale.len(), 2, 8).unwrap(),
                    &stale,
                )
                .await;
            }
            timeout(Duration::from_secs(5), async {
                while session.peer_window() < 8 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver dispatches the grant");
            assert_eq!(session.recv_queue_len(), usize::from(grant == "data"));
            if grant == "late ack" {
                tokio::time::advance(Duration::from_millis(60)).await;
            }
            if path == "queued" {
                let cell = mux.read_cell().expect("the stream");
                let _held = cell.try_lock_io().expect("nothing else holds the stream");
                send.as_mut().now_or_never()
            } else {
                timeout(Duration::from_secs(5), &mut send).await.ok()
            }
        };
        if grant == "ack" {
            result.expect("sent").unwrap();
            assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
            let response = tabular_packet(b"response", true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, response.len(), 2, 8).unwrap(),
                &response,
            )
            .await;
            transport.read_tds_packet().await.unwrap();
            assert_eq!(transport.tds_read_buffer.get_buffered_slice(), b"response");
            continue;
        }
        let refused = if grant == "late ack" {
            matches!(result, Some(Err(TimeoutError(_))))
        } else {
            matches!(result, Some(Err(crate::error::Error::ProtocolError(_))))
        };
        assert!(refused, "{case}: {result:?}");
        assert_eq!(
            TdsTransport::connection_known_dead(&transport),
            grant == "data",
            "{case}"
        );
        assert!(!mux.is_dead(), "{case}: siblings keep the connection");
        let spare = (0..=4)
            .take_while(|_| {
                session
                    .send_data_with_hook(b"x", None, None, false, false, || {})
                    .now_or_never()
                    .is_some_and(|sent| sent.is_ok())
            })
            .count();
        assert_eq!(spare, 4, "{case}: the refused packet spent no credit");
        let (_, first) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(first, b"x", "{case}: nothing of the request was written");
    }
}

/// A request waiting for credit is not sent when its cancellation comes with
/// the credit before its next poll, nor once its deadline's timer has fired. A
/// deadline that has passed before its timer, which tokio rounds up to the next
/// millisecond, fires loses that race, as a socket write does: the request is
/// sent and reported as timed out. Whatever is sent is recorded, so the
/// request's response stays owed and the session is settled by what reached
/// the wire.
#[tokio::test(start_paused = true)]
async fn a_request_send_racing_its_cancellation_or_deadline_records_what_it_sends() {
    for case in ["cancel", "deadline unfired", "deadline fired"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        for packet in 1..=INITIAL_SMP_WINDOW {
            let request = tabular_packet(b"r", packet == INITIAL_SMP_WINDOW);
            transport.send(&request).await.unwrap();
            read_peer_frame(&mut server).await.unwrap();
        }
        let done = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done.len(), 1, 4).unwrap(),
            &done,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();
        assert!(transport.is_smp_clean(), "{case}");
        // Off a millisecond boundary, a deadline can pass before its timer, which
        // tokio rounds up to the next millisecond, fires.
        loop {
            let probe = tokio::time::sleep(Duration::from_millis(1));
            tokio::pin!(probe);
            assert!(futures::poll!(&mut probe).is_pending());
            tokio::time::advance(Duration::from_millis(1)).await;
            if futures::poll!(&mut probe).is_pending() {
                break;
            }
            tokio::time::advance(Duration::from_micros(250)).await;
        }

        let canceller = CancelHandle::new();
        let result = {
            use crate::io::packet_writer::TdsPacketWriter;
            let (seconds, cancel) = match case {
                "cancel" => (None, Some(&canceller)),
                _ => (Some(1), None),
            };
            let mut writer =
                PacketWriter::new(PacketType::SqlBatch, &mut transport, seconds, cancel);
            writer.write_async(b"second").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(futures::poll!(&mut finalize).is_pending(), "{case}: waits");
            if case == "cancel" {
                canceller.cancel();
            }
            write_smp_frame(&mut server, SmpHeader::ack(0, 1, 8), &[]).await;
            timeout(Duration::from_secs(5), async {
                while session.peer_window() < 8 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the driver dispatches the grant");
            match case {
                "deadline unfired" => tokio::time::advance(Duration::from_secs(1)).await,
                "deadline fired" => tokio::time::advance(Duration::from_millis(1_060)).await,
                _ => {}
            }
            match futures::poll!(&mut finalize) {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => panic!("{case}: still pending"),
            }
        };
        match case {
            "cancel" => assert!(
                matches!(result, Err(OperationCancelledError(_))),
                "{case}: {result:?}"
            ),
            _ => assert!(matches!(result, Err(TimeoutError(_))), "{case}: {result:?}"),
        }
        let sent = case == "deadline unfired";
        let written = read_peer_frame_within(&mut server, Duration::from_millis(100)).await;
        match &written {
            Some((_, packet)) => {
                assert!(sent, "{case}: wrote {packet:?}");
                assert_eq!(&packet[PacketWriter::PACKET_HEADER_SIZE..], b"second");
                assert_eq!(packet[1] & PacketStatusFlags::Eom as u8, 1, "{case}");
            }
            None => assert!(!sent, "{case}: nothing written"),
        }
        assert_eq!(transport.smp_response_owed(), sent, "{case}");
        assert_eq!(transport.is_smp_clean(), !sent, "{case}");
    }
}

/// Only a request start needs an empty receive queue: a peer reply arriving
/// before the request's last packet (not seen on LocalDB 17.0.4025.3; kept as
/// a defensive case) must not refuse a continuation, and unread response data
/// is what an ATTENTION cuts short.
#[tokio::test(start_paused = true)]
async fn queued_response_data_refuses_neither_a_continuation_nor_an_attention() {
    let attention = crate::test_packet_support::ATTENTION_PACKET.to_vec();
    for (case, eom, next) in [
        ("continuation", false, tabular_packet(b"rest", true)),
        ("attention", true, attention.clone()),
        ("attention_sender", true, attention),
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let request = tabular_packet(b"request", eom);
        transport.send(&request).await.unwrap();
        assert_eq!(read_peer_frame(&mut server).await.unwrap().1, request);
        let early = tabular_packet(&done_token(0x0002), true);
        let header = SmpHeader::data(0, early.len(), 1, 4).unwrap();
        write_smp_frame(&mut server, header, &early).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_session_for_test().has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(case);

        let sent = if case == "attention_sender" {
            let sender = transport.attention_sender().unwrap();
            send_attention_packet(sender, Instant::now() + Duration::from_secs(5)).await
        } else {
            transport.send(&next).await
        };
        assert!(sent.is_ok(), "{case}: {sent:?}");
        assert_eq!(
            read_peer_frame(&mut server).await.unwrap().1,
            next,
            "{case}"
        );
        transport.read_tds_packet().await.unwrap();
        assert_eq!(
            transport.tds_read_buffer.get_buffered_slice(),
            done_token(0x0002),
            "{case}: the early answer is still read as the response"
        );
    }
}

/// Typed SMP cancellation (`wait_for_attention_ack`, reached via both
/// `send_attention_with_timeout` and interruptible reads like `receive_token`)
/// must reject trailing bytes after `DONE(ATTN)` — whether in the same EOM
/// packet, coalesced into the same SMP frame (`pending_bytes` / `smp.pending`),
/// or queued in a separate SMP `DATA` frame (`SmpSessionCore.recv_queue`) —
/// marking the transport dead without publishing `attention_settlement` or
/// retiring a healthy physical multiplexer. Clean `FIN` and 0-byte `DATA`
/// controls still succeed.
#[tokio::test(start_paused = true)]
async fn wait_for_attention_ack_rejects_trailing_smp_bytes_across_all_tiers() {
    for entry in ["send_attention_with_timeout", "interrupted_receive_token"] {
        for layout in [
            "same_eom_frame_coalesced",
            "separate_queued_data_frame",
            "non_eom_plus_tail_and_separate_data",
            "same_packet_trailing_bytes",
        ] {
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            transport
                .send(&tabular_packet(b"request", true))
                .await
                .unwrap();

            let peer = tokio::spawn(async move {
                let _req = read_peer_frame(&mut server).await.unwrap();
                let (_, attn) = read_peer_frame(&mut server).await.unwrap();
                assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET);
                let extra = tabular_packet(b"stale", true);
                let wire = match layout {
                    "same_eom_frame_coalesced" => {
                        let coalesced = [tabular_packet(&done_token(0x0020), true), extra].concat();
                        encode_frame(
                            SmpHeader::data(0, coalesced.len(), 1, 4).unwrap(),
                            &coalesced,
                        )
                    }
                    "separate_queued_data_frame" => {
                        let ack = tabular_packet(&done_token(0x0020), true);
                        let mut w =
                            encode_frame(SmpHeader::data(0, ack.len(), 1, 4).unwrap(), &ack);
                        w.extend(encode_frame(
                            SmpHeader::data(0, extra.len(), 2, 4).unwrap(),
                            &extra,
                        ));
                        w
                    }
                    "non_eom_plus_tail_and_separate_data" => {
                        let ack = tabular_packet(&done_token(0x0020), false);
                        let tail = tabular_packet(&[], true);
                        let mut w =
                            encode_frame(SmpHeader::data(0, ack.len(), 1, 4).unwrap(), &ack);
                        w.extend(encode_frame(
                            SmpHeader::data(0, tail.len(), 2, 4).unwrap(),
                            &tail,
                        ));
                        w.extend(encode_frame(
                            SmpHeader::data(0, extra.len(), 3, 4).unwrap(),
                            &extra,
                        ));
                        w
                    }
                    _ => {
                        let mut payload = done_token(0x0020).to_vec();
                        payload.extend_from_slice(&done_token(0x0000));
                        let pkt = tabular_packet(&payload, true);
                        encode_frame(SmpHeader::data(0, pkt.len(), 1, 4).unwrap(), &pkt)
                    }
                };
                server.write_all(&wire).await.unwrap();
                server
            });

            if entry == "send_attention_with_timeout" {
                let err = TdsTransport::send_attention_with_timeout(
                    &mut transport,
                    &ParserContext::None(()),
                    Duration::from_secs(5),
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(err, crate::error::Error::ProtocolError(_)),
                    "{entry} ({layout}): expected ProtocolError, got {err:?}"
                );
            } else {
                let cancel = cancelled_handle();
                let err = transport
                    .receive_token(&ParserContext::None(()), None, Some(&cancel))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, OperationCancelledError(_)),
                    "{entry} ({layout}): expected OperationCancelledError, got {err:?}"
                );
            }

            let _server = peer.await.unwrap();
            assert!(
                TdsTransport::connection_known_dead(&transport),
                "{entry} ({layout}): transport must be marked dead"
            );
            assert!(
                !transport.has_unapplied_attention_settlement(),
                "{entry} ({layout}): rejected ACK must not publish attention_settlement"
            );
            assert!(
                !transport.attention_outstanding(),
                "{entry} ({layout}): ACK was observed so physical mux stays alive"
            );
            assert!(
                !mux.is_dead(),
                "{entry} ({layout}): sibling sessions on healthy mux must not be retired"
            );
        }
    }

    // Controls: clean peer `FIN`, 0-byte `DATA` frame, and peer socket EOF
    // right after `DONE(ATTN)` all acknowledge and publish `attention_settlement`
    // rather than fabricating a `ProtocolError` for missing trailing data.
    for control in ["clean_fin", "zero_byte_data", "peer_eof_after_ack"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"request", true))
            .await
            .unwrap();
        let peer = tokio::spawn(async move {
            let _req = read_peer_frame(&mut server).await.unwrap();
            let (_, attn) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET);
            let ack = tabular_packet(&done_token(0x0020), true);
            let mut wire = encode_frame(SmpHeader::data(0, ack.len(), 1, 4).unwrap(), &ack);
            match control {
                "clean_fin" => {
                    wire.extend(encode_frame(SmpHeader::fin(0, 1, 4), &[]));
                    server.write_all(&wire).await.unwrap();
                    Some(server)
                }
                "zero_byte_data" => {
                    wire.extend(encode_frame(SmpHeader::data(0, 0, 2, 4).unwrap(), &[]));
                    server.write_all(&wire).await.unwrap();
                    Some(server)
                }
                _ => {
                    // Close the physical stream right after `DONE(ATTN)` so the
                    // SMP driver observes EOF and marks the multiplexer dead
                    // before `wait_for_attention_ack` finishes.
                    server.write_all(&wire).await.unwrap();
                    drop(server);
                    None
                }
            }
        });
        assert!(
            TdsTransport::send_attention_with_timeout(
                &mut transport,
                &ParserContext::None(()),
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
            "{control}: must acknowledge without fabricating ProtocolError"
        );
        let _server = peer.await.unwrap();
        assert!(transport.has_unapplied_attention_settlement(), "{control}");
        let _ = transport.take_attention_settlement().unwrap();
        if control == "peer_eof_after_ack" {
            assert!(mux.is_dead(), "{control}: driver must have observed EOF");
            assert!(
                TdsTransport::connection_known_dead(&transport),
                "{control}: shared multiplexer EOF surfaces via connection_known_dead"
            );
            assert_eq!(
                transport.smp_settlement(),
                SmpSettlement::Close,
                "{control}"
            );
        } else {
            assert!(
                !TdsTransport::connection_known_dead(&transport),
                "{control}"
            );
            assert_eq!(
                transport.smp_settlement(),
                if control == "clean_fin" {
                    SmpSettlement::Ended
                } else {
                    SmpSettlement::Clean
                },
                "{control}"
            );
        }
    }
}

/// Dropping `drain_unparsed` after it consumes a complete non-EOM packet
/// discards its local validation state (`answer`, `message_len`, `last`), so
/// `DrainUnparsedGuard` must invalidate the transport (and retire the
/// connection while a request may still run) instead of letting a retry accept
/// a subsequent valid EOM packet without the disallowed prefix.
#[tokio::test(start_paused = true)]
async fn dropping_unparsed_drain_after_consuming_packet_invalidates_transport_and_blocks_retry() {
    // 1. `Withdrawal` (both ENVCHANGE and ERROR disallowed prefixes): consume
    // packet 1 (non-EOM), park waiting for packet 2, drop the future, then
    // deliver a plain DONE_ERROR EOM and retry `settle_smp_session`.
    let envchange_prefix: &[u8] = &[0xE3, 0x03, 0x00, 0x01, 0x00, 0x00];
    let error_prefix: &[u8] = &[0xAA, 0x02, 0x00, 0x00, 0x00];
    for (label, disallowed_prefix) in [("envchange", envchange_prefix), ("error", error_prefix)] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        // Send an already-withdrawn message (`EOM | IGNORE`) so `Withdrawal`
        // enters `drain_unparsed` directly without another write.
        let mut ignored = tabular_packet(b"ignored", true);
        ignored[1] |= PacketStatusFlags::Ignore as u8;
        transport.send(&ignored).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);

        // Deliver ONLY packet 1 (non-EOM carrying the disallowed token) and wait
        // for the driver to queue it.
        let pkt1 = tabular_packet(disallowed_prefix, false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, pkt1.len(), 1, 4).unwrap(),
            &pkt1,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues disallowed non-EOM packet");

        // Poll `settle_smp_session` once so `drain_unparsed` consumes packet 1
        // and yields `Pending` awaiting packet 2, then drop the future.
        {
            let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
            tokio::pin!(settle);
            assert!(
                futures::poll!(&mut settle).is_pending(),
                "{label}: drain must suspend awaiting packet 2"
            );
        }

        // Guard must have invalidated the transport and retired the connection
        // immediately on drop.
        assert_eq!(
            transport.smp_session_for_test().recv_queue_len(),
            0,
            "{label}: packet 1 was consumed before drop"
        );
        assert!(
            TdsTransport::connection_known_dead(&transport),
            "{label}: dropped drain after consuming packet must mark transport dead"
        );
        assert!(
            mux.is_dead(),
            "{label}: dropped active Withdrawal drain must retire physical connection"
        );
        assert!(!transport.is_smp_clean(), "{label}");

        // Deliver packet 2 (a plain DONE_ERROR EOM that would alone pass
        // `answers_withdrawal`) and verify retrying `settle_smp_session` rejects.
        let pkt2 = tabular_packet(&done_token(0x0002), true);
        let _ = write_smp_frame_if_open(
            &mut server,
            SmpHeader::data(0, pkt2.len(), 2, 4).unwrap(),
            &pkt2,
        )
        .await;
        let retry = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await;
        assert!(
            matches!(retry, Err(crate::error::Error::ConnectionClosed(_))),
            "{label}: retry after dropped withdrawal drain must fail, got {retry:?}"
        );
        assert!(!transport.is_smp_clean(), "{label}");
    }

    // 2. Sibling `FramingTail` (`settle_smp_session` and `send()`): consume a
    // non-empty non-EOM packet (illegal payload after final DONE), drop the
    // future, deliver an empty EOM, and verify retry fails without accepting
    // the session as clean or committing a new request.
    for retry_via in ["settle_smp_session", "send"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport
            .send(&tabular_packet(b"first", true))
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let done_pkt = tabular_packet(&done_token(0x0000), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, done_pkt.len(), 1, 4).unwrap(),
            &done_pkt,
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

        let illegal_non_eom = tabular_packet(b"illegal", false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, illegal_non_eom.len(), 2, 4).unwrap(),
            &illegal_non_eom,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues non-empty non-EOM tail packet");

        {
            let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
            tokio::pin!(settle);
            assert!(futures::poll!(&mut settle).is_pending());
        }

        assert!(TdsTransport::connection_known_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(
            !mux.is_dead(),
            "{retry_via}: FramingTail drop does not retire sibling sessions"
        );

        let empty_eom = tabular_packet(&[], true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, empty_eom.len(), 3, 4).unwrap(),
            &empty_eom,
        )
        .await;

        let retry = if retry_via == "settle_smp_session" {
            transport
                .settle_smp_session(Instant::now() + Duration::from_secs(5))
                .await
        } else {
            transport.send(&tabular_packet(b"second", true)).await
        };
        assert!(
            matches!(retry, Err(crate::error::Error::ConnectionClosed(_))),
            "{retry_via}: retry after dropped FramingTail drain must fail, got {retry:?}"
        );
        assert!(!transport.is_smp_clean(), "{retry_via}");
    }

    // 3. Control: dropping `drain_unparsed` BEFORE any complete packet is
    // consumed (only 4 bytes of packet 1 arrived and stayed parked in
    // `pending_bytes`) does NOT falsely kill the transport, and retrying once
    // the rest arrives still sees the full valid withdrawal answer and succeeds.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mut ignored = tabular_packet(b"ignored", true);
        ignored[1] |= PacketStatusFlags::Ignore as u8;
        transport.send(&ignored).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let valid_ack = tabular_packet(&done_token(0x0002), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            &valid_ack[..4],
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver queues partial first packet");

        {
            let settle = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
            tokio::pin!(settle);
            assert!(futures::poll!(&mut settle).is_pending());
        }

        assert!(
            !TdsTransport::connection_known_dead(&transport),
            "dropping before any complete packet was consumed must not kill transport"
        );
        assert_eq!(transport.tds_read_buffer.pending_bytes, 4);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);

        write_smp_frame(
            &mut server,
            SmpHeader::data(0, valid_ack.len() - 4, 2, 4).unwrap(),
            &valid_ack[4..],
        )
        .await;
        transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        assert!(transport.is_smp_clean());
    }
}

async fn write_smp_frame_if_open(
    peer: &mut DuplexStream,
    header: SmpHeader,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    peer.write_all(&raw).await?;
    peer.write_all(payload).await
}

/// A request start queued behind another session's frame is checked again when
/// the driver stamps it, as response data dispatched while it waited would be
/// read as its response. Only the transport dies, with nothing of the request
/// written, the facts it recorded undone, a reset's dispatch included, the send
/// credit returned and the
/// connection kept for other sessions, unless the server still awaits a bulk
/// load's data, which retires it.
#[tokio::test(start_paused = true)]
async fn a_queued_request_start_is_refused_over_response_data_dispatched_before_its_stamp() {
    for (case, eom) in [
        ("single packet", true),
        ("first of several", false),
        ("bulk load preamble", true),
        ("bulk load data", true),
    ] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();
        // Larger than the pipe, so the driver holds the stream writing it.
        let busy = vec![0xAB; 16 * SMP_HEADER_SIZE];
        sibling
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        transport.smp_request.pending_bulk_load_preamble = case == "bulk load preamble";
        transport.smp_request.awaiting_bulk_load = case == "bulk load data";
        let hook_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&hook_hits);
        transport.set_on_reset_enqueued(Some(Arc::new(move |_| {
            hits.fetch_add(1, Ordering::SeqCst);
        })));
        // Stamped and being written, so the request waits behind it in the queue.
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let mut request = tabular_packet(b"request", eom);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        if case == "bulk load data" {
            request[0] = PacketType::BulkLoad as u8;
        }
        let (sent, written) = {
            let send = transport.send(&request);
            tokio::pin!(send);
            let first = futures::poll!(&mut send);
            let stale = tabular_packet(b"stale", true);
            let header = SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW).unwrap();
            write_smp_frame(&mut server, header, &stale).await;
            timeout(Duration::from_secs(5), async {
                while session.recv_queue_len() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dispatched while the request waits in the queue");
            let drain = async {
                let mut frame = vec![0u8; busy.len()];
                server.read_exact(&mut frame).await.unwrap();
                let mut written = Vec::new();
                while let Some((header, payload)) =
                    read_peer_frame_within(&mut server, Duration::from_millis(100)).await
                {
                    if header.sid == sid && !payload.is_empty() {
                        written.push(payload);
                    }
                }
                written
            };
            match first {
                std::task::Poll::Ready(sent) => (sent, drain.await),
                std::task::Poll::Pending => tokio::join!(send, drain),
            }
        };
        assert!(
            matches!(sent, Err(crate::error::Error::ProtocolError(_))),
            "{case}: {sent:?}"
        );
        assert!(written.is_empty(), "{case}: wrote {written:?}");
        assert!(
            !NetworkWriter::take_last_send_committed(&mut transport),
            "{case}"
        );
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{case}: the reset never reached the server"
        );
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            1,
            "{case}: the hook reports the reset queued"
        );
        assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        if !eom {
            let rest = transport.send(&tabular_packet(b"rest", true)).await;
            assert!(
                matches!(rest, Err(crate::error::Error::ConnectionClosed(_))),
                "{case}: the rest of the message is refused too: {rest:?}"
            );
        }
        assert!(
            !transport.smp_request.mid_message && !transport.smp_request.response_owed,
            "{case}"
        );
        assert_eq!(
            (
                transport.smp_request.pending_bulk_load_preamble,
                transport.smp_request.awaiting_bulk_load
            ),
            (case == "bulk load preamble", case == "bulk load data"),
            "{case}: as before the request"
        );
        if case == "bulk load data" {
            assert!(mux.is_dead(), "{case}: the server still awaits the data");
            continue;
        }
        assert!(!mux.is_dead(), "{case}: siblings keep the connection");
        let spare = (0..=INITIAL_SMP_WINDOW)
            .take_while(|_| {
                session
                    .send_data_with_hook(b"x", None, None, false, false, || {})
                    .now_or_never()
                    .is_some_and(|sent| sent.is_ok())
            })
            .count();
        assert_eq!(
            spare, INITIAL_SMP_WINDOW as usize,
            "{case}: credit returned"
        );
        let next = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.sid == sid && header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(next, b"x", "{case}: nothing of the request written");
    }
}

/// A shared connection that fails while a request start's frame is being
/// written reports the failure as a protocol error or connection close too,
/// but the start was stamped and may have reached the server: it is not a
/// refusal, so the facts it recorded stand, a reset's dispatch included.
#[tokio::test(start_paused = true)]
async fn a_connection_failing_while_a_request_start_is_written_keeps_its_facts() {
    for (case, proto_error) in [("protocol error", true), ("peer eof", false)] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(session, &template);
        // Larger than the pipe, so its write is still pending when the server fails.
        let mut request = tabular_packet(&[0x5A; 400], true);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        let sent = {
            let send = transport.send(&request);
            tokio::pin!(send);
            assert!(
                futures::poll!(&mut send).is_pending(),
                "{case}: write waits"
            );
            if proto_error {
                server.write_all(&[0u8; SMP_HEADER_SIZE]).await.unwrap();
            } else {
                server.shutdown().await.unwrap();
            }
            timeout(Duration::from_secs(5), send)
                .await
                .expect("the failure ends the write")
        };
        if proto_error {
            assert!(
                matches!(sent, Err(crate::error::Error::ProtocolError(_))),
                "{case}: {sent:?}"
            );
        } else {
            assert!(
                matches!(sent, Err(crate::error::Error::ConnectionClosed(_))),
                "{case}: {sent:?}"
            );
        }
        assert!(mux.is_dead(), "{case}");
        assert!(
            transport.smp_session_for_test().connection_retired(),
            "{case}: failed active send must mark connection retired"
        );
        assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        assert!(
            NetworkWriter::take_last_send_committed(&mut transport),
            "{case}"
        );
        assert!(
            transport.smp_response_owed(),
            "{case}: the request may have started"
        );
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "{case}"
        );
    }
}

/// Response data read from the connection but not yet dispatched to the
/// session, a frame still arriving or one a streamed response's catch-up read
/// left over when its frame budget ran out, is response data too: a request
/// start is refused over it, whether written inline or stamped by the driver
/// from the queue, alone or behind another session's frame, even when only the
/// first 8 bytes of its header, which name its kind, session and length, have
/// arrived. Only the transport dies, with nothing of the request written
/// and no credit spent. `ACK`s, an empty `DATA`, another session's data and a
/// shorter header prefix left the same way refuse nothing.
#[tokio::test(start_paused = true)]
async fn a_request_start_is_refused_over_response_data_read_but_not_dispatched() {
    async fn next_data(server: &mut DuplexStream) -> Vec<u8> {
        loop {
            let (header, payload) = read_peer_frame(server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                return payload;
            }
        }
    }
    let last = STREAMED_RESPONSE_PACKETS + 1;
    let stale = tabular_packet(b"stale", true);
    let stale_frame = encode_frame(
        SmpHeader::data(0, stale.len(), last + 1, 4).unwrap(),
        &stale,
    );
    let budget_fill = encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1);
    for (left, path) in [
        ("arriving", "inline"),
        ("arriving", "queued"),
        ("named header", "inline"),
        ("named header", "queued"),
        ("split header", "inline"),
        ("split header", "queued"),
        ("left over", "inline"),
        ("left over", "queued"),
        ("left over", "batched"),
        ("empty", "inline"),
        ("sibling's", "inline"),
        ("unnamed header", "inline"),
    ] {
        let case = format!("{left} via {path}");
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let sibling = mux.open_session().unwrap();
        read_peer_frame(&mut server).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        let eom = tabular_packet(&done_token(0x0000), true);
        let mut wire = encode_frame(SmpHeader::data(0, eom.len(), last, 4).unwrap(), &eom);
        let unread = match left {
            "arriving" => stale_frame[..SMP_HEADER_SIZE + 2].to_vec(),
            "named header" => stale_frame[..8].to_vec(),
            "split header" => stale_frame[..SMP_HEADER_SIZE - 1].to_vec(),
            "unnamed header" => stale_frame[..7].to_vec(),
            "left over" => stale_frame.clone(),
            "empty" => encode_frame(SmpHeader::data(0, 0, last + 1, 4).unwrap(), &[]),
            _ => encode_frame(SmpHeader::data(1, stale.len(), 1, 4).unwrap(), &stale)
                [..SMP_HEADER_SIZE + 2]
                .to_vec(),
        };
        if left == "left over" || left == "empty" {
            wire.extend_from_slice(&budget_fill);
        }
        wire.extend_from_slice(&unread);
        server.write_all(&wire).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();
        assert!(transport.is_smp_clean(), "{case}");
        let cell = mux.read_cell().expect("the stream");
        assert_eq!(cell.try_lock_io().unwrap().rx()[..], unread[..], "{case}");
        assert!(!session.has_queued_recv_bytes(), "{case}: not dispatched");

        let request = tabular_packet(b"request", true);
        let (paths, sent) = {
            let send = transport.send(&request);
            tokio::pin!(send);
            if path != "inline" {
                let _held = cell.try_lock_io().expect("nothing else holds the stream");
                if path == "batched" {
                    let queued = sibling
                        .send_data_with_hook(b"sib", None, None, false, false, || {})
                        .now_or_never();
                    assert!(queued.is_some_and(|sent| sent.is_ok()), "{case}");
                }
                assert!(send.as_mut().now_or_never().is_none(), "{case}: waits");
            }
            let paths = mux.data_frame_paths();
            let sent = timeout(Duration::from_secs(5), send).await;
            (paths, sent.expect(&case))
        };
        if path != "inline" {
            let queued = if path == "batched" { 2 } else { 1 };
            assert_eq!(
                paths,
                (0, queued),
                "{case}: queued while the stream was held"
            );
        }
        if left == "empty" || left == "sibling's" || left == "unnamed header" {
            sent.unwrap();
            assert_eq!(next_data(&mut server).await, request, "{case}");
            assert!(!TdsTransport::connection_known_dead(&transport), "{case}");
            continue;
        }
        assert!(
            matches!(sent, Err(crate::error::Error::ProtocolError(_))),
            "{case}: {sent:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport), "{case}");
        assert!(!mux.is_dead(), "{case}: siblings keep the connection");
        let spare = (0..=INITIAL_SMP_WINDOW)
            .take_while(|_| {
                session
                    .send_data_with_hook(b"x", None, None, false, false, || {})
                    .now_or_never()
                    .is_some_and(|sent| sent.is_ok())
            })
            .count();
        assert_eq!(
            spare, INITIAL_SMP_WINDOW as usize,
            "{case}: the refused packet spent no credit"
        );
        assert_eq!(
            next_data(&mut server).await,
            b"x",
            "{case}: nothing written"
        );
    }
}

/// A request start whose send is dropped once queued was recorded as sent, so
/// when the driver refuses it at its stamp nobody hears of it: the session gets
/// the settlement of a start that was written. A single packet's ATTENTION, the
/// first packet written, drains the response data the start was refused over;
/// a partly sent message over unread response data cannot be withdrawn, so the
/// connection retires, as it would had the start gone out.
#[tokio::test(start_paused = true)]
async fn a_dropped_request_start_refused_at_its_stamp_is_settled_as_if_written() {
    for (case, eom) in [("single packet", true), ("first of several", false)] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        let last = STREAMED_RESPONSE_PACKETS + 1;
        let end = tabular_packet(&done_token(0x0000), true);
        let stale = tabular_packet(&done_token(0x0000), true);
        let wire = [
            encode_frame(SmpHeader::data(0, end.len(), last, 4).unwrap(), &end),
            encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1),
            encode_frame(
                SmpHeader::data(0, stale.len(), last + 1, 4).unwrap(),
                &stale,
            ),
        ]
        .concat();
        server.write_all(&wire).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();
        let cell = mux.read_cell().expect("the stream");
        let request = tabular_packet(b"request", eom);
        {
            let send = transport.send(&request);
            tokio::pin!(send);
            let _held = cell.try_lock_io().expect("nothing else holds the stream");
            assert!(send.as_mut().now_or_never().is_none(), "{case}: queued");
        }
        assert_eq!(mux.data_frame_paths(), (0, 1), "{case}");
        timeout(Duration::from_secs(5), async {
            while !session.has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver stamps, then dispatches");
        assert_eq!(
            (
                transport.smp_response_owed(),
                transport.smp_request.mid_message
            ),
            (eom, !eom),
            "{case}: recorded as sent"
        );
        assert!(!TdsTransport::connection_known_dead(&transport), "{case}");

        let settle = settle_in_background(transport).await;
        if !eom {
            let (_, result) = settle.await.unwrap();
            assert!(result.is_err(), "{case}");
            assert!(mux.is_dead(), "{case}: retired");
            while let Some((header, payload)) =
                read_peer_frame_within(&mut server, Duration::from_millis(100)).await
            {
                assert!(
                    header.flags != SmpFlags::Data || payload.is_empty(),
                    "{case}: wrote {payload:?}"
                );
            }
            continue;
        }
        let written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(written, crate::test_packet_support::ATTENTION_PACKET);
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), last + 2, 4).unwrap(),
            &ack,
        )
        .await;
        let (transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean());
        assert!(!mux.is_dead());
    }
}

/// A dropped single-packet request start carrying `RESETCONNECTION` or
/// `RESETCONNECTIONSKIPTRAN` whose queued frame is refused at stamp time never
/// reached the wire, so settlement (and direct `take_reset_dispatched` /
/// teardown) must report `!take_reset_dispatched()`, while a dropped start that
/// *is* stamped and written still reports `true` — and reusing a settled
/// session for a later reset still records dispatch accurately.
#[tokio::test(start_paused = true)]
async fn a_dropped_reset_request_start_reconciles_stamp_refusal_vs_dispatch() {
    // 1. Refused at stamp (unread stale response data): RESETCONNECTION and
    //    RESETCONNECTIONSKIPTRAN both settle cleanly and report !reset_dispatched,
    //    and a subsequent reset on the same cleaned session (inline and queued)
    //    still reports reset_dispatched == true.
    for (case, flag, followup_queued) in [
        (
            "reset refused then inline reuse",
            PacketStatusFlags::ResetConnection as u8,
            false,
        ),
        (
            "reset-skip-tran refused then queued reuse",
            PacketStatusFlags::ResetConnectionSkipTran as u8,
            true,
        ),
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        let last = STREAMED_RESPONSE_PACKETS + 1;
        let end = tabular_packet(&done_token(0x0000), true);
        let stale = tabular_packet(&done_token(0x0000), true);
        let wire = [
            encode_frame(SmpHeader::data(0, end.len(), last, 4).unwrap(), &end),
            encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1),
            encode_frame(
                SmpHeader::data(0, stale.len(), last + 1, 4).unwrap(),
                &stale,
            ),
        ]
        .concat();
        server.write_all(&wire).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();

        let cell = mux.read_cell().expect("the stream");
        let mut request = tabular_packet(b"reset-refused", true);
        request[1] |= flag;
        {
            let send = transport.send(&request);
            tokio::pin!(send);
            let _held = cell.try_lock_io().expect("nothing else holds the stream");
            assert!(send.as_mut().now_or_never().is_none(), "{case}: queued");
        }
        assert_eq!(mux.data_frame_paths(), (0, 1), "{case}");
        timeout(Duration::from_secs(5), async {
            while !session.has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver refuses the start, then dispatches stale data");

        let settle = settle_in_background(transport).await;
        let written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(
            written,
            crate::test_packet_support::ATTENTION_PACKET,
            "{case}: refused reset never reached the wire"
        );
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), last + 2, 4).unwrap(),
            &ack,
        )
        .await;
        let (mut transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean(), "{case}");
        assert!(!mux.is_dead(), "{case}");
        assert!(
            !transport.reset_dispatched,
            "{case}: settle_smp_session must reconcile reset_dispatched before returning"
        );
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{case}: refused dropped reset start must not report reset_dispatched"
        );

        // Reuse the settled session for a real reset start: old refusal must not poison it.
        let mut next = tabular_packet(b"reset-real", true);
        next[1] |= flag;
        {
            let next_send = transport.send(&next);
            tokio::pin!(next_send);
            if followup_queued {
                let _held = cell.try_lock_io().expect("stream idle");
                assert!(
                    next_send.as_mut().now_or_never().is_none(),
                    "{case}: queued reuse"
                );
            }
            next_send.await.unwrap();
        }
        let next_written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(next_written, next, "{case}");
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "{case}: subsequent real reset must report reset_dispatched"
        );
    }

    // 2. Positive control: a dropped queued RESETCONNECTION start that IS stamped
    //    and written still reports reset_dispatched == true after settlement.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let cell = mux.read_cell().expect("the stream");
        let mut request = tabular_packet(b"reset-written", true);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send = transport.send(&request);
            tokio::pin!(send);
            let _held = cell.try_lock_io().expect("stream idle");
            assert!(send.as_mut().now_or_never().is_none(), "queued");
        }
        assert_eq!(mux.data_frame_paths(), (0, 1));
        let first_written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(first_written, request, "dropped reset start was written");

        let settle = settle_in_background(transport).await;
        let attn = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data {
                break payload;
            }
        };
        assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET);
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
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "written dropped reset start must still report reset_dispatched"
        );
    }

    // 3. Refused dropped RESETCONNECTION start observed via abort_transport,
    //    close_transport (stream released before take_reset_dispatched), and
    //    direct take_reset_dispatched after peer FIN at stamp.
    for (case, teardown) in [
        ("abort before take", "abort"),
        ("close before take", "close"),
        ("direct take after peer FIN", "none"),
    ] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xAB; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let mut request = tabular_packet(b"fin-refused", true);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send = transport.send(&request);
            tokio::pin!(send);
            assert!(futures::poll!(&mut send).is_pending(), "{case}: queued");
        }
        write_smp_frame(&mut server, SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN dispatched");
        let mut frame = vec![0u8; busy.len()];
        server.read_exact(&mut frame).await.unwrap();
        // Queue and await a sibling frame behind our dropped start: FIFO command
        // processing guarantees the driver has already stamped (and refused) our
        // start once the sibling frame reaches the peer.
        sibling_session
            .send_data(b"sync", None, None)
            .await
            .unwrap();
        loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == sibling_session.sid() {
                assert_eq!(payload, b"sync", "{case}");
                break;
            }
            assert!(
                header.sid != sid || header.flags != SmpFlags::Data,
                "{case}: refused reset reached the wire"
            );
        }
        match teardown {
            "abort" => transport.abort_transport(),
            "close" => transport.close_transport().await.unwrap(),
            _ => assert!(
                transport.reset_dispatched,
                "{case}: pre-take flag still set until take_reset_dispatched reconciles"
            ),
        }
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{case}: peer-FIN refused dropped reset must not report reset_dispatched"
        );
        assert!(!mux.is_dead(), "{case}: sibling survives");
    }

    // 4. Refused dropped RESETCONNECTION start settled through the `unread_fatal`
    //    early-return path of `settle_smp_session` still reconciles `reset_dispatched`.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        let last = STREAMED_RESPONSE_PACKETS + 1;
        let end = tabular_packet(&done_token(0x0000), true);
        // Unread fatal reply queued behind the budget filler.
        let fatal = tabular_packet(&done_token(DoneStatus::SERVER_ERROR.bits()), true);
        let wire = [
            encode_frame(SmpHeader::data(0, end.len(), last, 4).unwrap(), &end),
            encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1),
            encode_frame(
                SmpHeader::data(0, fatal.len(), last + 1, 4).unwrap(),
                &fatal,
            ),
            encode_frame(SmpHeader::fin(0, last + 1, 4), &[]),
        ]
        .concat();
        server.write_all(&wire).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();

        let cell = mux.read_cell().expect("the stream");
        let mut request = tabular_packet(b"reset-fatal", true);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send = transport.send(&request);
            tokio::pin!(send);
            let _held = cell.try_lock_io().expect("stream idle");
            assert!(send.as_mut().now_or_never().is_none());
        }
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver refused start and dispatched fatal + FIN");
        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(mux.is_dead(), "unread DONE_SRVERROR retires connection");
        assert!(
            !transport.reset_dispatched,
            "unread_fatal settle_smp_session must reconcile reset_dispatched before returning"
        );
        assert!(!NetworkWriter::take_reset_dispatched(&mut transport));
    }
}

/// Drives a reset-armed `PacketWriter` across external drop (`AtomicSendGuard`),
/// local `CancelHandle`, and local timeout while queued (`Pending`), verifying
/// `note_reset_dispatched()` never clears the refusal-tracking handle: a frame
/// refused at stamp settles cleanly with `!take_reset_dispatched()` (and later
/// reuse via `PacketWriter` still reports `true`), while a frame stamped and
/// written reports `true`.
#[tokio::test(start_paused = true)]
async fn packet_writer_refused_reset_reconciles_across_drop_cancel_and_timeout() {
    use crate::io::packet_writer::TdsPacketWriter;

    // 1. Single-packet `PacketWriter::finalize` queued behind stale response data:
    //    external drop, local cancel, and local timeout all run `note_reset_dispatched()`,
    //    yet stamp refusal must still reconcile to `take_reset_dispatched() == false`.
    for (exit_kind, reset_mode) in [
        ("external drop", ResetConnectionMode::Reset),
        ("local cancel", ResetConnectionMode::Reset),
        ("local timeout", ResetConnectionMode::ResetSkipTran),
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let last = if exit_kind == "local timeout" {
            // Queue the reset start behind a backpressured sibling write first,
            // then deliver `stale` while queued so `try_enqueue_data` succeeds
            // and `SmpDriver::stamp_cmd` refuses it after `local timeout` fires.
            0
        } else {
            frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
            let last = STREAMED_RESPONSE_PACKETS + 1;
            let end = tabular_packet(&done_token(0x0000), true);
            let stale = tabular_packet(&done_token(0x0000), true);
            let wire = [
                encode_frame(SmpHeader::data(0, end.len(), last, 4).unwrap(), &end),
                encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1),
                encode_frame(
                    SmpHeader::data(0, stale.len(), last + 1, 4).unwrap(),
                    &stale,
                ),
            ]
            .concat();
            server.write_all(&wire).await.unwrap();
            transport.read_tds_packet().await.unwrap();
            transport.discard_unread();
            last
        };

        transport.set_reset_mode(reset_mode);
        let cell = mux.read_cell().expect("the stream");
        let canceller = CancelHandle::new();
        {
            let (timeout_sec, cancel) = match exit_kind {
                "local cancel" => (None, Some(&canceller)),
                "local timeout" => (Some(1), None),
                _ => (None, None),
            };
            // For `local timeout`, backpressure `SmpDriver` before creating
            // `PacketWriter` so `start_time` is fresh and `finalize` queues cleanly.
            let sibling_backpressure = if exit_kind == "local timeout" {
                let sibling = mux.open_session().unwrap();
                let (syn, _) = read_peer_frame(&mut server).await.unwrap();
                assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling.sid()));
                let big = vec![0x55u8; MAX_BUFFER_SIZE + 512];
                sibling
                    .send_data_with_hook(&big, None, None, false, false, || {})
                    .await
                    .unwrap();
                let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut sib_hdr).await.unwrap();
                Some((sibling, big.len()))
            } else {
                None
            };
            let mut writer =
                PacketWriter::new(PacketType::SqlBatch, &mut transport, timeout_sec, cancel);
            writer.write_async(b"SELECT 1").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            match exit_kind {
                "external drop" => {
                    let _held = cell.try_lock_io().expect("stream idle");
                    assert!(
                        finalize.as_mut().now_or_never().is_none(),
                        "{exit_kind}: queued"
                    );
                }
                "local cancel" => {
                    let _held = cell.try_lock_io().expect("stream idle");
                    assert!(
                        finalize.as_mut().now_or_never().is_none(),
                        "{exit_kind}: queued"
                    );
                    canceller.cancel();
                    let err = finalize
                        .as_mut()
                        .now_or_never()
                        .expect("cancel resolves synchronously")
                        .unwrap_err();
                    assert!(
                        matches!(err, crate::error::Error::OperationCancelledError(_)),
                        "{exit_kind}: {err:?}"
                    );
                }
                "local timeout" => {
                    let (_sibling, big_len) = sibling_backpressure.expect("sibling");
                    assert!(
                        futures::poll!(&mut finalize).is_pending(),
                        "{exit_kind}: queued behind sibling write"
                    );
                    // Deliver stale inbound DATA while our reset start sits queued.
                    let stale = tabular_packet(&done_token(0x0000), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, stale.len(), 1, 4).unwrap(),
                        &stale,
                    )
                    .await;
                    timeout(Duration::from_secs(5), async {
                        while !session.has_queued_recv_bytes() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("stale DATA dispatched while reset start queued");
                    tokio::time::advance(Duration::from_secs(1)).await;
                    let err = finalize.await.unwrap_err();
                    assert!(
                        matches!(err, crate::error::Error::TimeoutError(_)),
                        "{exit_kind}: {err:?}"
                    );
                    let mut drain = vec![0u8; big_len];
                    server.read_exact(&mut drain).await.unwrap();
                }
                _ => unreachable!(),
            }
        }
        timeout(Duration::from_secs(5), async {
            while !session.has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver refuses start and dispatches stale data");

        let settle = settle_in_background(transport).await;
        let written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                break payload;
            }
        };
        assert_eq!(
            written,
            crate::test_packet_support::ATTENTION_PACKET,
            "{exit_kind}: refused reset never hit the wire"
        );
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), last + 2, 4).unwrap(),
            &ack,
        )
        .await;
        let (mut transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean(), "{exit_kind}");
        assert!(!mux.is_dead(), "{exit_kind}");
        assert!(
            !transport.reset_dispatched,
            "{exit_kind}: settle_smp_session must reconcile refused reset"
        );
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{exit_kind}: PacketWriter refused reset must report false"
        );

        // Reuse the settled session through PacketWriter with a real reset:
        // must write to the wire and report take_reset_dispatched() == true.
        transport.set_reset_mode(reset_mode);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"SELECT 2").await.unwrap();
            writer.finalize().await.unwrap();
        }
        let reused_payload = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                break payload;
            }
        };
        assert_ne!(
            reused_payload[1]
                & (PacketStatusFlags::ResetConnection as u8
                    | PacketStatusFlags::ResetConnectionSkipTran as u8),
            0,
            "{exit_kind}: reused request carried reset bit"
        );
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "{exit_kind}: reused real reset must report true"
        );
    }

    // 2. Positive control through real PacketWriter: queued reset frame that IS
    //    stamped and written still reports `take_reset_dispatched() == true` across
    //    external drop, local cancel, and local timeout.
    for exit_kind in ["external drop", "local cancel", "local timeout"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        transport.set_reset_mode(ResetConnectionMode::Reset);
        let cell = mux.read_cell().expect("the stream");
        let canceller = CancelHandle::new();
        {
            let (timeout_sec, cancel) = match exit_kind {
                "local cancel" => (None, Some(&canceller)),
                "local timeout" => (Some(1), None),
                _ => (None, None),
            };
            let sibling_backpressure = if exit_kind == "local timeout" {
                let sibling = mux.open_session().unwrap();
                let (syn, _) = read_peer_frame(&mut server).await.unwrap();
                assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling.sid()));
                let big = vec![0x66u8; MAX_BUFFER_SIZE + 512];
                sibling
                    .send_data_with_hook(&big, None, None, false, false, || {})
                    .await
                    .unwrap();
                let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut sib_hdr).await.unwrap();
                Some((sibling, big.len()))
            } else {
                None
            };
            let mut writer =
                PacketWriter::new(PacketType::SqlBatch, &mut transport, timeout_sec, cancel);
            writer.write_async(b"SELECT 1").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            match exit_kind {
                "external drop" => {
                    let _held = cell.try_lock_io().expect("stream idle");
                    assert!(
                        finalize.as_mut().now_or_never().is_none(),
                        "{exit_kind}: queued"
                    );
                }
                "local cancel" => {
                    let _held = cell.try_lock_io().expect("stream idle");
                    assert!(
                        finalize.as_mut().now_or_never().is_none(),
                        "{exit_kind}: queued"
                    );
                    canceller.cancel();
                    assert!(matches!(
                        finalize.as_mut().now_or_never(),
                        Some(Err(crate::error::Error::OperationCancelledError(_)))
                    ));
                }
                "local timeout" => {
                    let (_sibling, big_len) = sibling_backpressure.expect("sibling");
                    assert!(futures::poll!(&mut finalize).is_pending());
                    tokio::time::advance(Duration::from_secs(1)).await;
                    assert!(matches!(
                        finalize.await,
                        Err(crate::error::Error::TimeoutError(_))
                    ));
                    let mut drain = vec![0u8; big_len];
                    server.read_exact(&mut drain).await.unwrap();
                }
                _ => unreachable!(),
            }
        }
        let first_written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                break payload;
            }
        };
        assert_ne!(
            first_written[1] & PacketStatusFlags::ResetConnection as u8,
            0,
            "{exit_kind}: reset frame was written"
        );
        let settle = settle_in_background(transport).await;
        let attn = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                break payload;
            }
        };
        assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET);
        let ack = tabular_packet(&done_token(0x0020), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, ack.len(), 1, 4).unwrap(),
            &ack,
        )
        .await;
        let (mut transport, result) = settle.await.unwrap();
        result.unwrap();
        assert!(transport.is_smp_clean(), "{exit_kind}");
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "{exit_kind}: written reset must report true"
        );
    }

    // 3. Multi-packet `PacketWriter::write_async` first packet refused at stamp on external drop.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        frame_unended_packets(&mut transport, &mut server, STREAMED_RESPONSE_PACKETS).await;
        let last = STREAMED_RESPONSE_PACKETS + 1;
        let end = tabular_packet(&done_token(0x0000), true);
        let stale = tabular_packet(&done_token(0x0000), true);
        let wire = [
            encode_frame(SmpHeader::data(0, end.len(), last, 4).unwrap(), &end),
            encode_frame(SmpHeader::ack(0, last, 4), &[]).repeat(MAX_INLINE_FRAMES - 1),
            encode_frame(
                SmpHeader::data(0, stale.len(), last + 1, 4).unwrap(),
                &stale,
            ),
        ]
        .concat();
        server.write_all(&wire).await.unwrap();
        transport.read_tds_packet().await.unwrap();
        transport.discard_unread();

        transport.set_reset_mode(ResetConnectionMode::Reset);
        let cell = mux.read_cell().expect("the stream");
        let big_payload = vec![0x41u8; 600];
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            let write = writer.write_async(&big_payload);
            tokio::pin!(write);
            let _held = cell.try_lock_io().expect("stream idle");
            assert!(write.as_mut().now_or_never().is_none(), "packet 1 queued");
        }
        timeout(Duration::from_secs(5), async {
            while !session.has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver refuses packet 1 and dispatches stale data");
        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(mux.is_dead());
        assert!(!transport.reset_dispatched);
        assert!(!NetworkWriter::take_reset_dispatched(&mut transport));
    }
}

/// When peer `FIN` arrives while a sibling write still blocks `SmpDriver`,
/// `on_recv_fin` linearizes pending tracked-send refusal under `entry.core`
/// lock so `abort_transport`, `close_transport`, `settle_smp_session`, and
/// direct `take_reset_dispatched` all observe `false` *before* the sibling
/// drains; detaching before refusal also reconciles once stamped; a frame
/// already stamped before peer `FIN` keeps `true`; and fatal+`FIN` still
/// retires the shared connection while reporting `false`.
#[tokio::test(start_paused = true)]
async fn peer_fin_and_post_detach_reconcile_pending_refused_reset_before_sibling_drain() {
    use crate::io::packet_writer::TdsPacketWriter;

    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 512,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };

    // 1. Peer FIN dispatched while sibling `busy` still blocks `SmpDriver`:
    //    act BEFORE draining `busy` across abort, close, settle, and direct take.
    for action in ["abort", "close", "settle", "direct_take"] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xAB; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };

        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"queued-reset").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(
                futures::poll!(&mut finalize).is_pending(),
                "{action}: queued"
            );
        }
        write_smp_frame(&mut server, SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN dispatched while sibling write still blocked");

        // Act BEFORE draining `busy` (driver has not reached stamp_cmd yet!).
        match action {
            "abort" => {
                transport.abort_transport();
                assert!(!transport.reset_dispatched, "{action}");
            }
            "close" => {
                transport.close_transport().await.unwrap();
                assert!(!transport.reset_dispatched, "{action}");
            }
            "settle" => {
                let err = transport
                    .settle_smp_session(Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap_err();
                assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
                assert!(!transport.reset_dispatched, "{action}");
            }
            "direct_take" => {
                assert!(transport.reset_dispatched, "{action}: flag before take");
            }
            _ => unreachable!(),
        }
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{action}: peer-FIN pre-drain refusal must report false"
        );

        // Now drain sibling `busy` and verify zero DATA for `sid` and sibling survival.
        let mut frame = vec![0u8; busy.len()];
        server.read_exact(&mut frame).await.unwrap();
        sibling_session
            .send_data(b"sync", None, None)
            .await
            .unwrap();
        loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == sibling_session.sid() {
                assert_eq!(payload, b"sync", "{action}");
                break;
            }
            assert!(
                header.sid != sid || header.flags != SmpFlags::Data,
                "{action}: refused reset reached the wire"
            );
        }
        assert!(!mux.is_dead(), "{action}: sibling survives");
    }

    // 2. Post-detach reconciliation: detaching via `abort_transport` / `close_transport`
    //    after peer FIN (before sibling drains) and inspecting `take_reset_dispatched()`
    //    only AFTER the sibling drains and `stamp_cmd` completes still observes `false`
    //    — and `TrackedSendHandle` itself survives stream detachment even when refusal
    //    arrives strictly after `self.stream = None`.
    for detach in ["abort", "close"] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xCD; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };

        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"detach-first").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(
                futures::poll!(&mut finalize).is_pending(),
                "{detach}: queued"
            );
        }
        write_smp_frame(&mut server, SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN dispatched");

        // Detach stream BEFORE sibling drains (before driver reaches stamp_cmd).
        match detach {
            "abort" => transport.abort_transport(),
            "close" => transport.close_transport().await.unwrap(),
            _ => unreachable!(),
        }
        assert!(
            transport.smp_session().is_none(),
            "{detach}: stream detached"
        );

        let mut frame = vec![0u8; busy.len()];
        server.read_exact(&mut frame).await.unwrap();
        sibling_session
            .send_data(b"sync", None, None)
            .await
            .unwrap();
        loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == sibling_session.sid() {
                assert_eq!(payload, b"sync", "{detach}");
                break;
            }
            assert!(
                header.sid != sid || header.flags != SmpFlags::Data,
                "{detach}: refused reset reached the wire"
            );
        }
        assert!(
            !NetworkWriter::take_reset_dispatched(&mut transport),
            "{detach}: post-detach take_reset_dispatched must observe refusal"
        );
        assert!(!mux.is_dead(), "{detach}: sibling survives");
    }

    // 2b. Live post-detach driver refusal: detach (`abort_transport` /
    //     `close_transport`) while the queued reset is still `Pending` (no peer FIN),
    //     so teardown retires the shared connection and detaches `self.stream = None`
    //     before the driver drains `cmd_rx`; `SmpDriver::drain_remaining_cmds` then
    //     marks the unstamped frame refused strictly AFTER detach, and
    //     `take_settled_reset_dispatched()` / `take_reset_dispatched()` still
    //     observes `false` through `TrackedSendHandle`.
    for detach in ["abort", "close"] {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xDE; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();

        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"live-post-detach").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(
                futures::poll!(&mut finalize).is_pending(),
                "{detach}: queued"
            );
        }
        assert_eq!(
            NetworkWriter::take_settled_reset_dispatched(&mut transport),
            None,
            "{detach}: still Pending before detach"
        );
        match detach {
            "abort" => transport.abort_transport(),
            "close" => transport.close_transport().await.unwrap(),
            _ => unreachable!(),
        }
        assert!(transport.smp_session().is_none(), "{detach}: detached");
        assert!(mux.is_dead(), "{detach}: active detach retires connection");
        // Wait for SmpDriver to finish `drain_remaining_cmds()` strictly after detach.
        timeout(Duration::from_secs(5), async {
            while mux.read_cell().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver ended and drained unstamped reset");
        assert_eq!(
            NetworkWriter::take_settled_reset_dispatched(&mut transport),
            Some(false),
            "{detach}: post-detach take_settled_reset_dispatched must observe live driver drain refusal"
        );
    }

    // 2c. Graceful teardown (`poll_teardown_cmds` in `SmpDriver`): a dropped
    //     queued RESETCONNECTION start enqueued behind `shutdown(true)` is
    //     drained unstamped by `poll_teardown_cmds` *while graceful teardown is
    //     still parked on a backpressured FIN* (before `drain_remaining_cmds`
    //     runs), marking it refused without writing any DATA bytes to the wire.
    {
        // Duplex fits one 16-byte FIN header so the second session's FIN parks
        // `SmpDriver` in `in_graceful_teardown` (`WriteState::Writing`).
        let (client_side, mut server) = duplex(SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xBC; 4 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let mut transport = NetworkTransport::from_smp_session(ours, &template);

        // Queue `Shutdown { graceful: true }` while SmpDriver is blocked in `Writing`.
        let shutdown_fut = mux.shutdown(true);
        tokio::pin!(shutdown_fut);
        assert!(
            futures::poll!(&mut shutdown_fut).is_pending(),
            "graceful shutdown queued behind sibling write"
        );

        // Queue a dropped RESETCONNECTION start behind graceful shutdown.
        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"behind-graceful").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(
                futures::poll!(&mut finalize).is_pending(),
                "reset start queued behind graceful shutdown"
            );
        }
        assert_eq!(
            NetworkWriter::take_settled_reset_dispatched(&mut transport),
            None,
            "still Pending while driver blocked on sibling"
        );

        // Drain ONLY sibling's blocked write; SmpDriver now pops Shutdown, writes
        // FIN #1 into the 16-byte duplex, parks on FIN #2 (`in_graceful_teardown`),
        // and runs `poll_teardown_cmds` on our queued reset start while teardown
        // is still active (`mux.read_cell().is_some()`).
        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while transport.reset_stamp_track.as_ref().is_some_and(
                crate::connection::transport::smp::shared::TrackedSendHandle::is_pending,
            ) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("poll_teardown_cmds settled queued reset while teardown still parked");
        assert!(
            mux.read_cell().is_some(),
            "driver must still be in graceful teardown (drain_remaining_cmds has not run)"
        );
        assert!(
            futures::poll!(&mut shutdown_fut).is_pending(),
            "graceful shutdown still parked on backpressured FIN"
        );
        assert_eq!(
            NetworkWriter::take_settled_reset_dispatched(&mut transport),
            Some(false),
            "poll_teardown_cmds must mark unstamped reset refused"
        );

        // Now drain the FINs so graceful shutdown completes cleanly with zero DATA for `sid`.
        let (shutdown_res, ()) = tokio::join!(shutdown_fut, async {
            while let Some((header, payload)) = read_peer_frame(&mut server).await {
                assert!(
                    header.sid != sid || header.flags != SmpFlags::Data,
                    "gracefully drained reset start must never write DATA: {payload:?}"
                );
            }
        });
        shutdown_res.unwrap();
    }

    // 3. Stamped-then-FIN positive control: queued reset frame IS stamped and written
    //    before peer FIN arrives -> `take_reset_dispatched()` MUST stay `true`.
    for action in ["abort", "close", "settle", "direct_take"] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let sibling_session = mux.open_session().unwrap();
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_session.sid()));
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let cell = mux.read_cell().expect("the stream");
        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"stamped-then-fin").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            let _held = cell.try_lock_io().expect("stream idle");
            assert!(
                finalize.as_mut().now_or_never().is_none(),
                "{action}: queued"
            );
        }
        let written = loop {
            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
            if header.flags == SmpFlags::Data && header.sid == 0 {
                break payload;
            }
        };
        assert_ne!(
            written[1] & PacketStatusFlags::ResetConnection as u8,
            0,
            "{action}: reset stamped and written"
        );

        write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN arrived after stamp");

        match action {
            "abort" => transport.abort_transport(),
            "close" => transport.close_transport().await.unwrap(),
            "settle" => {
                let err = transport
                    .settle_smp_session(Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap_err();
                assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
            }
            "direct_take" => {}
            _ => unreachable!(),
        }
        assert!(
            NetworkWriter::take_reset_dispatched(&mut transport),
            "{action}: stamped-then-FIN must keep reset_dispatched == true"
        );
        assert!(!mux.is_dead(), "{action}: sibling survives");
    }

    // 4. Fatal DONE_SRVERROR + peer FIN arriving before sibling `busy` drains:
    //    shared connection retires AND reset_dispatched reconciles to `false`.
    {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xEF; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };

        transport.set_reset_mode(ResetConnectionMode::Reset);
        {
            let mut writer = PacketWriter::new(PacketType::SqlBatch, &mut transport, None, None);
            writer.write_async(b"fatal-fin").await.unwrap();
            let finalize = writer.finalize();
            tokio::pin!(finalize);
            assert!(futures::poll!(&mut finalize).is_pending());
        }
        let fatal = tabular_packet(&done_token(DoneStatus::SERVER_ERROR.bits()), true);
        let wire = [
            encode_frame(SmpHeader::data(sid, fatal.len(), 1, 4).unwrap(), &fatal),
            encode_frame(SmpHeader::fin(sid, 1, 4), &[]),
        ]
        .concat();
        server.write_all(&wire).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while session.state() != SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fatal DATA + FIN dispatched before sibling drains");

        let err = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(
            mux.is_dead(),
            "fatal DONE_SRVERROR retires shared connection"
        );
        assert!(!transport.reset_dispatched);
        assert!(!NetworkWriter::take_reset_dispatched(&mut transport));
    }
}

/// End-to-end public `TdsClient` regression for a queued SMP `RESETCONNECTION` /
/// `RESETCONNECTIONSKIPTRAN` start dropped behind a blocked sibling write,
/// driving the exact public sequence
/// `prepare_reset_connection` → dropped `execute` → (early `execute`) →
/// `send_attention_with_timeout` → retry `execute` across all 8 combinations:
/// - `{ResetConnection (0x09), ResetConnectionSkipTran (0x11)}`
/// - `{early re-entry while Pending, no early re-entry}`
/// - `{refused over stale DATA without FIN, stamped-and-written positive control}`
/// plus `observe_response_token` (via `close_query`) seeing a stale token while
/// `Pending`.
#[tokio::test(start_paused = true)]
async fn tds_client_reentry_while_queued_reset_is_pending_preserves_arm_until_settled() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use crate::token::tokens::TokenType;

    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 512,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };

    // ENVCHANGE type 18 (ResetConnection: len=3, sub_type=18, new_len=0, old_len=0) + DONE(0x0000).
    let mut reset_ack_tokens = vec![TokenType::EnvChange as u8, 3, 0, 18, 0, 0];
    reset_ack_tokens.extend_from_slice(&done_token(0x0000));

    for (mode_label, preserve_tran, expected_reset_status) in [
        ("ResetConnection", false, 0x09u8),
        ("ResetConnectionSkipTran", true, 0x11u8),
    ] {
        for early_reentry in [true, false] {
            for stale_refusal in [true, false] {
                let case = format!(
                    "{mode_label} early_reentry={early_reentry} stale_refusal={stale_refusal}"
                );
                let (client_side, mut server) = duplex(256);
                let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
                let sibling_session = mux.open_session().unwrap();
                let ours = mux.open_session().unwrap();
                let sid = ours.sid();
                let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
                server.read_exact(&mut syns).await.unwrap();

                let busy = vec![0xAA; 1024];
                sibling_session
                    .send_data_with_hook(&busy, None, None, false, false, || {})
                    .await
                    .unwrap();
                let mut sibling_header = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut sibling_header).await.unwrap();

                let transport = NetworkTransport::from_smp_session(ours, &template);
                let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
                    panic!("an SMP transport");
                };
                let mut client = TdsClient::new(
                    AnyTransport::network(transport),
                    create_test_negotiated_settings_internal(),
                    ExecutionContext::new(),
                    ClientContext::with_data_source("tcp:localhost,1433"),
                    Vec::new(),
                );
                client.prepare_reset_connection(preserve_tran);
                assert!(client.reset_pending(), "{case}: armed");

                // Drop a reset-armed `TdsClient::execute` after its packet queues behind `busy`.
                {
                    let exec = client.execute("SELECT 1".to_string(), ());
                    tokio::pin!(exec);
                    assert!(
                        futures::poll!(&mut exec).is_pending(),
                        "{case}: queued behind sibling"
                    );
                }
                assert!(client.reset_pending(), "{case}: still armed after drop");

                if stale_refusal {
                    // Dispatch stale server DATA on `sid` WITHOUT peer FIN.
                    let stale = tabular_packet(&done_token(0x0000), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
                        &stale,
                    )
                    .await;
                    timeout(Duration::from_secs(5), async {
                        while !session.has_queued_recv_bytes() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("stale DATA dispatched while reset still Pending");
                }

                if early_reentry {
                    // Re-enter `TdsClient::execute` BEFORE `SmpDriver::stamp_cmd` runs!
                    let err = client
                        .execute("SELECT 2".to_string(), ())
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(err, crate::error::Error::ImplementationError(_)),
                        "{case}: re-entry fails on owed response, got {err:?}"
                    );
                    assert!(
                        client.reset_pending(),
                        "{case}: Pending reset must not be consumed on early re-entry"
                    );
                    assert_eq!(
                        client.transport.as_writer().take_settled_reset_dispatched(),
                        None,
                        "{case}: handle stays Pending and intact after early re-entry"
                    );
                }

                // Unblock sibling and wait for a sibling sync frame proving `stamp_cmd` ran.
                let mut drain = vec![0u8; busy.len()];
                server.read_exact(&mut drain).await.unwrap();
                let (sync_res, sid_payloads) =
                    tokio::join!(sibling_session.send_data(b"sync1", None, None), async {
                        let mut payloads = Vec::new();
                        loop {
                            let (header, payload) = read_peer_frame(&mut server).await.unwrap();
                            if header.flags == SmpFlags::Data && header.sid == sibling_session.sid()
                            {
                                assert_eq!(payload, b"sync1", "{case}");
                                break payloads;
                            }
                            if header.flags == SmpFlags::Data && header.sid == sid {
                                payloads.push(payload);
                            }
                        }
                    });
                sync_res.unwrap();
                if stale_refusal {
                    assert!(
                        sid_payloads.is_empty(),
                        "{case}: refused start must not write DATA, wrote {sid_payloads:?}"
                    );
                } else {
                    assert_eq!(
                        sid_payloads.len(),
                        1,
                        "{case}: written control must emit exactly one DATA packet"
                    );
                    assert_eq!(
                        sid_payloads[0][1], expected_reset_status,
                        "{case}: written control carried exact reset status byte"
                    );
                }

                // Public `send_attention_with_timeout` settles the abandoned request.
                let next_srv_seq = if stale_refusal { 2 } else { 1 };
                let attn_fut = client.send_attention_with_timeout(Duration::from_secs(5));
                let server_ack = async {
                    let attn = loop {
                        let (header, payload) = read_peer_frame(&mut server).await.unwrap();
                        if header.flags == SmpFlags::Data && header.sid == sid {
                            break payload;
                        }
                    };
                    assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
                    let ack = tabular_packet(&done_token(0x0020), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(sid, ack.len(), next_srv_seq, INITIAL_SMP_WINDOW).unwrap(),
                        &ack,
                    )
                    .await;
                };
                let (attn_res, ()) = tokio::join!(attn_fut, server_ack);
                assert!(attn_res.unwrap(), "{case}: ATTENTION acknowledged");

                // Retry `TdsClient::execute`: refused cases MUST carry 0x09 / 0x11;
                // written positive controls MUST carry 0x01 (no duplicate reset).
                let expected_retry_status = if stale_refusal {
                    expected_reset_status
                } else {
                    PacketStatusFlags::Eom as u8
                };
                let reply_tokens = if stale_refusal {
                    reset_ack_tokens.as_slice()
                } else {
                    &done_token(0x0000)
                };
                let reply_pkt = tabular_packet(reply_tokens, true);
                let retry_fut = client.execute("SELECT 3".to_string(), ());
                let server_retry = async {
                    let retry_payload = loop {
                        let (header, payload) = read_peer_frame(&mut server).await.unwrap();
                        if header.flags == SmpFlags::Data && header.sid == sid {
                            break payload;
                        }
                    };
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(sid, reply_pkt.len(), next_srv_seq + 1, INITIAL_SMP_WINDOW)
                            .unwrap(),
                        &reply_pkt,
                    )
                    .await;
                    retry_payload
                };
                let (exec_res, retry_payload) = tokio::join!(retry_fut, server_retry);
                exec_res.unwrap();
                assert_eq!(
                    retry_payload[1], expected_retry_status,
                    "{case}: retry TDS status byte mismatch"
                );
                assert!(
                    !client.reset_pending(),
                    "{case}: reset state settled after retry"
                );
                assert!(!mux.is_dead(), "{case}: mux alive");
                sibling_session
                    .send_data(b"sync2", None, None)
                    .await
                    .unwrap();
                loop {
                    let (header, payload) = read_peer_frame(&mut server).await.unwrap();
                    if header.flags == SmpFlags::Data && header.sid == sibling_session.sid() {
                        assert_eq!(payload, b"sync2", "{case}");
                        break;
                    }
                }
            }
        }
    }

    // 4. `observe_response_token` (via `close_query`) seeing a stale token while
    //    the queued reset start is still `Pending` neither consumes tracking nor
    //    condemns the connection with `ConnectionResetNotAcknowledged`.
    {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xBB; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();

        let transport = NetworkTransport::from_smp_session(ours, &template);
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        {
            let exec = client.execute("SELECT 1".to_string(), ());
            tokio::pin!(exec);
            assert!(futures::poll!(&mut exec).is_pending());
        }
        // Stale DONE arrives without ENVCHANGE(18) while queued reset is still Pending.
        let stale = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &stale,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !session.has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale DONE queued");

        // `close_query` reads the stale DONE through `observe_response_token`:
        // place the client in open-batch between-result-sets state so
        // `close_query` actually drains the queued stale DONE, and assert it
        // succeeds without ConnectionResetNotAcknowledged while keeping the
        // reset arm and Pending tracking handle intact.
        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(
            !session.has_queued_recv_bytes(),
            "close_query must have actually read the stale DONE through observe_response_token"
        );
        assert!(
            client.reset_pending(),
            "stale token while Pending must keep reset armed"
        );
        assert_eq!(
            client.transport.as_writer().take_settled_reset_dispatched(),
            None,
            "observe_response_token must not consume Pending tracking handle"
        );
        let net = client.transport.as_network().expect("SMP");
        assert!(
            net.smp_response_owed(),
            "stale EOM read while outbound send is still queued must preserve response_owed"
        );
        assert!(
            !net.is_smp_clean(),
            "session with queued outbound send must not report clean after stale EOM"
        );
        assert_eq!(net.smp_settlement(), SmpSettlement::Attention);
        assert!(!TdsTransport::connection_known_dead(net));
    }
}

/// Pins pre-stamp inbound classification across the two exact stamping race
/// windows when a queued outbound EOM (`require_drained: false` continuation of
/// a multi-packet reset-armed request) is stamped & written to the wire mid-read:
/// 1. **Stamp between dequeue and framing** (`dequeue -> stamp -> frame -> consume`):
///    a stale EOM is dequeued into `smp.pending` while packet #2 is still queued,
///    then the blocked sibling drains and `SmpDriver` stamps & writes packet #2
///    before `read_tds_packet` frames the stale EOM — `response_owed`, `!response_done`,
///    `!is_smp_clean()`, and `observe_response_token` (no false
///    `ConnectionResetNotAcknowledged`) must all hold!
/// 2. **Stamp between framing and token consumption** (`frame -> stamp -> consume`):
///    `read_tds_packet` frames the stale EOM while packet #2 is still queued,
///    then the sibling drains and `SmpDriver` stamps & writes packet #2 BEFORE
///    token consumption (`close_query` / `consume_buffered_token`) — `response_done`
///    must stay `false`, `!is_smp_clean()` must hold, and `observe_response_token`
///    must NOT condemn the connection with `ConnectionResetNotAcknowledged`!
#[tokio::test(start_paused = true)]
async fn pre_stamp_classification_survives_stamping_between_dequeue_framing_and_token_consumption()
{
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::connection::transport::smp::SmpSession;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use std::task::{Context, Poll, Waker};

    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 512,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };

    // Helper: set up a multi-packet reset-armed request whose packet #1 (carrying
    // RESETCONNECTION, non-EOM) is already stamped & written, while packet #2 (EOM,
    // `require_drained = false`) is queued behind a blocked sibling write, and a
    // stale EOM DONE(0x0000) has arrived into `recv_queue`.
    async fn setup_queued_continuation() -> (
        TdsClient,
        Arc<SmpMultiplexer>,
        SmpSession,
        u16,
        DuplexStream,
        Vec<u8>,
        Vec<u8>,
    ) {
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        // Packet #1: non-EOM carrying RESETCONNECTION — stamped and written now.
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        p1[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&p1).await.unwrap();
        let (h1, b1) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((h1.flags, h1.sid), (SmpFlags::Data, sid));
        assert_eq!(b1, p1);

        // Block SmpDriver with a sibling write.
        let busy = vec![0xAA; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        // Queue packet #2 (EOM continuation, `message_start = false` -> `require_drained = false`)
        // behind `busy` and drop its send future.
        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "p2 queued");
        }

        // Deliver a stale EOM DONE(0x0000) into `recv_queue` while p2 is still queued.
        let stale = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &stale,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_session_for_test().has_queued_recv_bytes() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale EOM queued");

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        // Mirror Armed(Reset) with packet #1 already dispatched on the transport.
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        (client, mux, sibling_session, sid, server, busy, p2)
    }

    fn template_512() -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        }
    }

    async fn drain_sibling_and_verify_p2(
        server: &mut DuplexStream,
        sibling_session: &SmpSession,
        sid: u16,
        busy: &[u8],
        expected_p2: &[u8],
        case: &str,
    ) {
        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, p2_payloads) =
            tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                let mut payloads = Vec::new();
                loop {
                    let (hdr, payload) = read_peer_frame(server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                        assert_eq!(payload, b"sync", "{case}");
                        break payloads;
                    }
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        payloads.push(payload);
                    }
                }
            });
        sync_res.unwrap();
        assert_eq!(
            p2_payloads,
            vec![expected_p2.to_vec()],
            "{case}: p2 actually stamped & written"
        );
    }

    // 1. Stamp between dequeue and framing (`dequeue -> stamp -> frame -> consume`).
    {
        let case = "stamp between dequeue and framing";
        let (mut client, _mux, sibling_session, sid, mut server, busy, p2) =
            setup_queued_continuation().await;

        // Dequeue stale EOM from `recv_queue` into `smp.pending` (reading 4 bytes
        // into `working_buffer` so the 21-byte packet is NOT framed yet!).
        let mut head = [0u8; 4];
        {
            let net = client.transport.as_network_mut().unwrap();
            let Some(TransportIo::Smp(smp)) = net.stream.as_mut() else {
                panic!("SMP");
            };
            let mut budget = MAX_INLINE_FRAMES;
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                smp.poll_read(&mut cx, &mut head, false, &mut budget),
                Poll::Ready(Ok(4))
            ));
            assert!(
                !smp.session.has_queued_recv_bytes(),
                "{case}: recv_queue emptied into smp.pending"
            );
            // Copy those 4 already-read bytes into working_buffer as `pending_bytes`
            // so `read_tds_packet` resumes from them + `smp.pending` (17 remaining bytes).
            net.tds_read_buffer.working_buffer[..4].copy_from_slice(&head);
            net.tds_read_buffer.pending_bytes = 4;
            net.tds_read_buffer.pending_bytes_offset = 0;
        }

        // NOW stamp & write packet #2 BETWEEN dequeue and framing!
        drain_sibling_and_verify_p2(&mut server, &sibling_session, sid, &busy, &p2, case).await;

        // Frame & consume the pre-stamp stale DONE via `close_query`:
        // - `set_end_of_message` MUST NOT clear `response_owed` (`:2448`)
        // - `note_response_done` MUST NOT set `response_done` (`:3141`)
        // - `observe_response_token` MUST NOT fail with ConnectionResetNotAcknowledged (`tds_client.rs:1335`)
        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(
            client.reset_pending(),
            "{case}: stale pre-stamp DONE must not trigger false reset failure or consume arm"
        );
        {
            let net = client.transport.as_network().unwrap();
            assert!(net.smp_response_owed(), "{case}: response_owed preserved");
            assert!(
                !net.smp_request.response_done,
                "{case}: response_done preserved"
            );
            assert!(!net.is_smp_clean(), "{case}: session not clean");
            assert_eq!(net.smp_settlement(), SmpSettlement::Attention, "{case}");
        }

        // Settle via ATTENTION + DONE_ATTN -> clean, reset still reported dispatched.
        let settle_fut = client
            .transport
            .as_network_mut()
            .unwrap()
            .settle_smp_session(Instant::now() + Duration::from_secs(5));
        let server_ack = async {
            let attn = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, ack.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                &ack,
            )
            .await;
        };
        let (res, ()) = tokio::join!(settle_fut, server_ack);
        res.unwrap();
        assert!(client.transport.as_network().unwrap().is_smp_clean());
        assert_eq!(
            client.transport.as_writer().take_settled_reset_dispatched(),
            Some(true),
            "{case}: p1 carried reset on the wire"
        );
    }

    // 2. Stamp between framing and token consumption (`frame -> stamp -> consume`),
    //    exercising BOTH `close_query` (buffered-control `receive_token` + `observe_response_token`)
    //    and direct `consume_buffered_token(13, true)`.
    for consume_via in ["close_query", "consume_buffered_token"] {
        let case = format!("stamp between framing and {consume_via}");
        let (mut client, _mux, sibling_session, sid, mut server, busy, p2) =
            setup_queued_continuation().await;

        // Frame stale EOM while packet #2 is still queued, WITHOUT consuming DONE yet.
        client
            .transport
            .as_network_mut()
            .unwrap()
            .read_tds_packet()
            .await
            .unwrap();
        {
            let net = client.transport.as_network().unwrap();
            assert!(
                net.smp_response_owed(),
                "{case}: framed pre-stamp kept owed"
            );
            assert!(net.smp_framed_pre_stamp(), "{case}: framed_pre_stamp set");
        }

        // NOW stamp & write packet #2 BETWEEN framing and token consumption!
        drain_sibling_and_verify_p2(&mut server, &sibling_session, sid, &busy, &p2, &case).await;

        // NOW consume the buffered stale DONE token while `reserved_sends == 0`!
        if consume_via == "close_query" {
            client.execution_context.set_has_open_batch(true);
            client.current_result_set_has_been_read_till_end = true;
            client.close_query().await.unwrap();
            assert!(
                client.reset_pending(),
                "{case}: observe_response_token must skip pre-stamp DONE"
            );
        } else {
            client
                .transport
                .as_network_mut()
                .unwrap()
                .consume_buffered_token(13, true)
                .unwrap();
        }
        {
            let net = client.transport.as_network().unwrap();
            assert!(net.smp_response_owed(), "{case}: response_owed preserved");
            assert!(
                !net.smp_request.response_done,
                "{case}: note_response_done must skip pre-stamp DONE"
            );
            assert!(!net.is_smp_clean(), "{case}: session not clean");
            assert_eq!(net.smp_settlement(), SmpSettlement::Attention, "{case}");
        }

        // Settle via ATTENTION + DONE_ATTN -> clean.
        let settle_fut = client
            .transport
            .as_network_mut()
            .unwrap()
            .settle_smp_session(Instant::now() + Duration::from_secs(5));
        let server_ack = async {
            let attn = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, ack.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                &ack,
            )
            .await;
        };
        let (res, ()) = tokio::join!(settle_fut, server_ack);
        res.unwrap();
        assert!(client.transport.as_network().unwrap().is_smp_clean());
        assert_eq!(
            client.transport.as_writer().take_settled_reset_dispatched(),
            Some(true),
            "{case}: p1 carried reset on the wire"
        );
    }

    // 3. `require_drained: true` start framed before sibling drains, refused at stamp
    //    between framing and token consumption -> zero wire bytes, `!response_done`,
    //    `!is_smp_clean()`, and after settlement `Some(false)`.
    {
        let case = "require_drained start refused between framing and token consumption";
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xBB; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let transport = NetworkTransport::from_smp_session(ours, &template);
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        {
            let exec = client.execute("SELECT 1".to_string(), ());
            tokio::pin!(exec);
            assert!(futures::poll!(&mut exec).is_pending());
        }
        let stale = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &stale,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale EOM queued");

        // Frame stale EOM (emptying recv_queue & bumping recv_payload_epoch) BEFORE sibling drains.
        client
            .transport
            .as_network_mut()
            .unwrap()
            .read_tds_packet()
            .await
            .unwrap();

        // Drain sibling: `stamp_cmd` MUST refuse the queued start via `recv_payload_epoch`.
        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, sid_payloads) =
            tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                let mut payloads = Vec::new();
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                        assert_eq!(payload, b"sync", "{case}");
                        break payloads;
                    }
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        payloads.push(payload);
                    }
                }
            });
        sync_res.unwrap();
        assert!(sid_payloads.is_empty(), "{case}: zero wire bytes written");

        // Consume buffered stale DONE after stamp refusal.
        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(client.reset_pending(), "{case}: arm preserved");
        {
            let net = client.transport.as_network().unwrap();
            assert!(net.smp_response_owed(), "{case}");
            assert!(!net.smp_request.response_done, "{case}");
            assert!(!net.is_smp_clean(), "{case}");
        }
        let settle_fut = client
            .transport
            .as_network_mut()
            .unwrap()
            .settle_smp_session(Instant::now() + Duration::from_secs(5));
        let server_ack = async {
            let attn = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, ack.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                &ack,
            )
            .await;
        };
        let (res, ()) = tokio::join!(settle_fut, server_ack);
        res.unwrap();
        assert!(client.transport.as_network().unwrap().is_smp_clean());
        assert_eq!(
            client.transport.as_writer().take_settled_reset_dispatched(),
            Some(false),
            "{case}: refused start reports Some(false)"
        );
    }
}

/// Pins every pre-stamp reset-verification phase, multi-packet/coalesced carry,
/// `ATTENTION` clearing, and defensive early continuation reply behavior:
/// 1. `INFO` → pre-stamp `DONE` (and `COLMETADATA` + `ROW` + `DONE`) after
///    `reset_state` already entered `AwaitingAck` (`thread:5102739101`).
/// 2. Stale `ENVCHANGE 18` + `DONE` while a `require_drained` reset start
///    (`0x09` / `0x11`) is queued and then refused must keep `reset_pending()`
///    and carry the reset bit on retry.
/// 3. Two-TDS-packet stale reply across `reset_reader()` (`message_pre_stamp`).
/// 4. Two TDS packets coalesced into one SMP `DATA` frame (`has_extra_bytes`).
/// 5. Pre-stamp non-EOM message ended by `ATTENTION` + `DONE_ATTN` clearing
///    (`note_attention_acknowledged`).
/// 6. Defensive early reply (not seen on LocalDB 17.0.4025.3; kept as a
///    defensive case) dispatched while a continuation EOM is queued, then read
///    *after* `send(&p2).await` finishes, settles cleanly (`is_smp_clean`).
#[tokio::test(start_paused = true)]
async fn pre_stamp_reset_phases_multi_packet_coalesced_and_early_continuation_reply() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::connection::transport::smp::SmpSession;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use crate::io::packet_reader::TdsPacketReader;
    use crate::token::tokens::TokenType;

    fn template_512() -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        }
    }

    fn info_token_bytes() -> Vec<u8> {
        // INFO token (0xAB): length=14 (4 + 1 + 1 + 2 + 1 + 1 + 4),
        // number=0, state=1, class=0, msg_len=0, srv_len=0, proc_len=0,
        // line_number=1u32.
        let mut t = vec![TokenType::Info as u8, 14, 0];
        t.extend_from_slice(&0i32.to_le_bytes()); // number (4)
        t.push(1); // state (1)
        t.push(0); // class (1)
        t.extend_from_slice(&0u16.to_le_bytes()); // msg len (2)
        t.push(0); // server len (1)
        t.push(0); // proc len (1)
        t.extend_from_slice(&1u32.to_le_bytes()); // line (4)
        debug_assert_eq!(t.len(), 3 + 14);
        t
    }

    fn envchange_reset_bytes() -> Vec<u8> {
        vec![TokenType::EnvChange as u8, 3, 0, 18, 0, 0]
    }

    fn colmetadata_and_int_row_bytes() -> Vec<u8> {
        // COLMETADATA (0x81): 1 column, INT4TYPE (0x38), empty name, followed by
        // ROW (0xD1) with i32 = 42.
        let mut t = vec![TokenType::ColMetadata as u8];
        t.extend_from_slice(&1u16.to_le_bytes()); // count = 1
        t.extend_from_slice(&0u32.to_le_bytes()); // user_type
        t.extend_from_slice(&0u16.to_le_bytes()); // flags
        t.push(0x38); // Int4Type
        t.push(0); // name len = 0
        t.push(TokenType::Row as u8);
        t.extend_from_slice(&42i32.to_le_bytes());
        t
    }

    async fn drain_sibling(
        server: &mut DuplexStream,
        sibling_session: &SmpSession,
        sid: u16,
        busy: &[u8],
        case: &str,
    ) -> Vec<Vec<u8>> {
        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, payloads) =
            tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                let mut out = Vec::new();
                loop {
                    let (hdr, payload) = read_peer_frame(server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                        assert_eq!(payload, b"sync", "{case}");
                        break out;
                    }
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        out.push(payload);
                    }
                }
            });
        sync_res.unwrap();
        payloads
    }

    // 1. `INFO` advances `Armed -> AwaitingAck`, then a continuation is queued and
    //    pre-stamp `DONE`, `COLMETADATA + ROW + DONE`, or `ENVCHANGE 18 + DONE`
    //    arrives — must NOT trigger `ConnectionResetNotAcknowledged` or clear
    //    `AwaitingAck`!
    for (case, leading_kind) in [
        ("INFO -> pre-stamp DONE in AwaitingAck", 0u8),
        ("INFO -> pre-stamp ROW+DONE in AwaitingAck", 1u8),
        ("INFO -> pre-stamp ENVCHANGE18+DONE in AwaitingAck", 2u8),
    ] {
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        p1[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        // Non-pre-stamp packet #1 carries INFO (non-EOM); reading it advances
        // `Armed -> AwaitingAck` (INFO does not prove request ran).
        let stale_p1 = tabular_packet(&info_token_bytes(), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale_p1.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &stale_p1,
        )
        .await;
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        // Poll `close_query` until it consumes the non-EOM INFO packet (advancing
        // `Armed -> AwaitingAck`) and parks waiting for packet #2, then drop it.
        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("INFO packet queued");
        {
            let close_info = client.close_query();
            tokio::pin!(close_info);
            assert!(
                futures::poll!(&mut close_info).is_pending(),
                "{case}: consumed INFO and parked waiting for packet #2"
            );
        }
        assert_eq!(client.info_messages().len(), 1, "{case}: INFO consumed");
        // Verify `Armed -> AwaitingAck` actually happened (dispatch record was consumed).
        assert!(client.reset_pending(), "{case}: now AwaitingAck");
        assert!(
            !client.transport.as_writer().take_reset_dispatched(),
            "{case}: dispatch record already consumed by INFO"
        );

        // Now block sibling and queue continuation EOM packet #2 (`require_drained = false`).
        let busy = vec![0xAA; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();
        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = client.transport.as_network_mut().unwrap().send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        // Deliver pre-stamp packet #2 (`DONE`, `COLMETADATA + ROW + DONE`, or
        // `ENVCHANGE 18 + DONE`, EOM).
        let mut p2_tokens = match leading_kind {
            1 => colmetadata_and_int_row_bytes(),
            2 => envchange_reset_bytes(),
            _ => Vec::new(),
        };
        p2_tokens.extend_from_slice(&done_token(0x0000));
        let stale_p2 = tabular_packet(&p2_tokens, true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale_p2.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
            &stale_p2,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale p2 queued");

        // Frame stale_p2 while p2 is still queued (`framed_pre_stamp = true`),
        // then let p2 stamp & write, then consume stale_p2 via `close_query`.
        client
            .transport
            .as_network_mut()
            .unwrap()
            .read_tds_packet()
            .await
            .unwrap();
        let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
        assert_eq!(written, vec![p2], "{case}");

        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(
            client.reset_pending(),
            "{case}: AwaitingAck must not fail or clear on pre-stamp tokens"
        );
        let net = client.transport.as_network().unwrap();
        assert!(!TdsTransport::connection_known_dead(net), "{case}");
        assert!(net.smp_response_owed(), "{case}");
        assert!(!net.smp_request.response_done, "{case}");
        assert!(!net.is_smp_clean(), "{case}");
    }

    // 2. Stale `ENVCHANGE 18` + `DONE` before a refused `require_drained` reset
    //    start (`0x09` and `0x11`): `on_reset_connection_ack` must NOT clear
    //    `Armed`, and retry after `send_attention_with_timeout` MUST carry the reset bit!
    for (mode_label, preserve_tran, expected_status, drain_before_read) in [
        ("ResetConnection read-while-pending", false, 0x09u8, false),
        (
            "ResetConnectionSkipTran read-after-refusal",
            true,
            0x11u8,
            true,
        ),
    ] {
        let case = mode_label;
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xBB; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(preserve_tran);
        {
            let exec = client.execute("SELECT 1".to_string(), ());
            tokio::pin!(exec);
            assert!(futures::poll!(&mut exec).is_pending(), "{case}: queued");
        }

        // Stale reply carries ENVCHANGE 18 (ResetConnection) + DONE(0x0000).
        let mut stale_tokens = envchange_reset_bytes();
        stale_tokens.extend_from_slice(&done_token(0x0000));
        let stale_pkt = tabular_packet(&stale_tokens, true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale_pkt.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &stale_pkt,
        )
        .await;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stale ENVCHANGE 18 queued");

        if drain_before_read {
            // Driver refuses queued start over queued stale DATA BEFORE client reads it.
            let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
            assert!(written.is_empty(), "{case}: refused before read");
        }

        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(
            client.reset_pending(),
            "{case}: stale ENVCHANGE 18 must NOT clear Armed reset_state"
        );

        if !drain_before_read {
            let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
            assert!(written.is_empty(), "{case}: refused after dequeue");
        }

        // Settle via ATTENTION + DONE_ATTN, then retry `execute` and verify reset bit.
        let attn_fut = client.send_attention_with_timeout(Duration::from_secs(5));
        let server_ack = async {
            let attn = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, ack.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                &ack,
            )
            .await;
        };
        let (attn_res, ()) = tokio::join!(attn_fut, server_ack);
        assert!(attn_res.unwrap(), "{case}: ATTENTION acknowledged");

        let mut ack_tokens = envchange_reset_bytes();
        ack_tokens.extend_from_slice(&done_token(0x0000));
        let reply_pkt = tabular_packet(&ack_tokens, true);
        let retry_fut = client.execute("SELECT 3".to_string(), ());
        let server_retry = async {
            let payload = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, reply_pkt.len(), 3, INITIAL_SMP_WINDOW).unwrap(),
                &reply_pkt,
            )
            .await;
            payload
        };
        let (exec_res, retry_payload) = tokio::join!(retry_fut, server_retry);
        exec_res.unwrap();
        assert_eq!(
            retry_payload[1], expected_status,
            "{case}: retry must still carry reset status byte"
        );
        assert!(!client.reset_pending(), "{case}: settled after real ack");
    }

    // 3. Two-TDS-packet stale reply across `reset_reader()` (`message_pre_stamp` pin).
    {
        let case = "two-TDS-packet stale reply across reset_reader";
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let busy = vec![0xCC; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        // Packet 1 of stale reply (INFO, non-EOM) dequeued while p2 is queued.
        let pkt1 = tabular_packet(&info_token_bytes(), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &pkt1,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        // Calling `reset_reader()` between packet 1 and packet 2 must keep `message_pre_stamp`.
        TdsPacketReader::reset_reader(&mut transport);

        // Drain sibling so p2 stamps & writes (`reserved_sends == 0`).
        let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
        assert_eq!(written, vec![p2], "{case}");

        // Packet 2 of stale reply (DONE, EOM) arrives AFTER p2 stamped (`pre_stamp = false`),
        // yet `message_pre_stamp` must still protect `response_owed` and `response_done`!
        let pkt2 = tabular_packet(&done_token(0x0000), true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, pkt2.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
            &pkt2,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        transport.consume_buffered_token(13, true).unwrap();
        assert!(
            transport.smp_response_owed(),
            "{case}: message_pre_stamp must preserve response_owed on packet 2"
        );
        assert!(
            !transport.smp_request.response_done,
            "{case}: message_pre_stamp must preserve !response_done on packet 2"
        );
        assert!(!transport.is_smp_clean(), "{case}");
    }

    // 4. Two TDS packets coalesced into ONE SMP DATA frame (`has_extra_bytes`
    //    and `clear_pre_stamp_on_reset(has_pending_bytes)` carry pins).
    for clear_kind in ["discard_unread", "reset_reader"] {
        let case = format!("two coalesced TDS packets in one SMP DATA frame ({clear_kind})");
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let busy = vec![0xDD; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        // Coalesce TWO complete EOM TDS packets into one SMP DATA frame.
        let coalesced = [
            tabular_packet(&done_token(0x0000), true),
            tabular_packet(&done_token(0x0000), true),
        ]
        .concat();
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &coalesced,
        )
        .await;

        // Frame packet #1 (EOM clears `message_pre_stamp`, `has_extra_bytes` carries
        // `working_pre_stamp = last_read_pre_stamp == true` for packet #2!).
        transport.read_tds_packet().await.unwrap();
        assert_eq!(transport.tds_read_buffer.pending_bytes, 21, "{case}");
        if clear_kind == "discard_unread" {
            transport.discard_unread();
        } else {
            TdsPacketReader::reset_reader(&mut transport);
        }

        // Drain sibling so p2 stamps & writes (`reserved_sends == 0`).
        let written = drain_sibling(&mut server, &sibling_session, sid, &busy, &case).await;
        assert_eq!(written, vec![p2], "{case}");

        // Frame packet #2 purely from `pending_bytes` (no second poll_read):
        // must STILL be classified pre-stamp via `has_extra_bytes` carry!
        transport.read_tds_packet().await.unwrap();
        transport.consume_buffered_token(13, true).unwrap();
        assert!(
            transport.smp_response_owed(),
            "{case}: coalesced packet #2 must keep response_owed"
        );
        assert!(
            !transport.smp_request.response_done,
            "{case}: coalesced packet #2 must keep !response_done"
        );
        assert!(!transport.is_smp_clean(), "{case}");
    }

    // 5. Pre-stamp non-EOM message ended by `ATTENTION` + `DONE_ATTN`:
    //    (a) EOM `DONE_ATTN` via `settle_smp_session`, and
    //    (b) non-EOM `DONE_ATTN` followed by an empty final EOM packet via
    //        `send_attention_with_timeout` (pins `clear_pre_stamp_on_attention_ack`
    //        clearing `message_pre_stamp` before `drain_unparsed(AckTail)`).
    {
        let case = "pre-stamp non-EOM message settled by ATTENTION ack";
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let busy = vec![0xEE; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        // Non-EOM pre-stamp packet sets `message_pre_stamp = true` & `framed_pre_stamp = true`.
        let pkt1 = tabular_packet(&info_token_bytes(), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &pkt1,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(transport.smp_framed_pre_stamp(), "{case}");

        let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
        assert_eq!(written, vec![p2], "{case}");

        // Settle via ATTENTION + DONE_ATTN (EOM ends the flagged message):
        // `note_attention_acknowledged` MUST clear `response_owed`, `message_pre_stamp`,
        // and `framed_pre_stamp` so `settle_smp_session` succeeds with `is_smp_clean() == true`.
        let settle_fut = transport.settle_smp_session(Instant::now() + Duration::from_secs(5));
        let server_ack = async {
            let attn = loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break payload;
                }
            };
            assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
            let ack = tabular_packet(&done_token(0x0020), true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, ack.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                &ack,
            )
            .await;
        };
        let (res, ()) = tokio::join!(settle_fut, server_ack);
        res.unwrap();
        assert!(!transport.smp_response_owed(), "{case}");
        assert!(!transport.smp_framed_pre_stamp(), "{case}");
        assert!(transport.is_smp_clean(), "{case}");
    }
    {
        let case = "pre-stamp non-EOM message ended by non-EOM DONE_ATTN + empty EOM";
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let busy = vec![0xEF; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        let pkt1 = tabular_packet(&info_token_bytes(), false);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &pkt1,
        )
        .await;
        transport.read_tds_packet().await.unwrap();
        assert!(transport.smp_framed_pre_stamp(), "{case}");

        let written = drain_sibling(&mut server, &sibling_session, sid, &busy, case).await;
        assert_eq!(written, vec![p2], "{case}");

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.execution_context.set_has_open_batch(true);

        let (attn_res, ()) = tokio::join!(
            client.send_attention_with_timeout(Duration::from_secs(5)),
            async {
                let attn = loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        break payload;
                    }
                };
                assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
                // Non-EOM DONE_ATTN leaves `end_of_message = false` when
                // `note_attention_acknowledged` runs; the trailing empty EOM
                // packet then clears `response_owed` only if `message_pre_stamp`
                // was cleared by `clear_pre_stamp_on_attention_ack`.
                let ack_non_eom = tabular_packet(&done_token(DoneStatus::ATTN.bits()), false);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(sid, ack_non_eom.len(), 2, INITIAL_SMP_WINDOW).unwrap(),
                    &ack_non_eom,
                )
                .await;
                let empty_eom = tabular_packet(b"", true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(sid, empty_eom.len(), 3, INITIAL_SMP_WINDOW).unwrap(),
                    &empty_eom,
                )
                .await;
            }
        );
        assert!(matches!(attn_res, Ok(true)), "{case}: got {attn_res:?}");
        let net = client.transport.as_network().unwrap();
        assert!(!net.smp_response_owed(), "{case}");
        assert!(!net.smp_framed_pre_stamp(), "{case}");
        assert!(net.is_smp_clean(), "{case}");
    }

    // 6. Defensive early reply to packet #1 (not seen on LocalDB 17.0.4025.3;
    //    kept as a defensive case) dispatched into `recv_queue` while
    //    continuation EOM packet #2 is still queued behind a sibling, then read
    //    after `send(&p2).await` finishes — MUST acknowledge reset and leave
    //    `is_smp_clean() == true` (pins why tagging at `on_recv_data` would break
    //    the defensive early-continuation contract in
    //    `queued_response_data_refuses_neither_a_continuation_nor_an_attention`).
    {
        let case = "early reply dispatched while continuation queued settles cleanly after send";
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("{case}: expected SMP attention sender");
        };
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        p1[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let busy = vec![0xFF; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let send2 = transport.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");

            // Peer answers packet #1 early while packet #2 is still queued (`reserved_sends == 1`;
            // not seen on LocalDB 17.0.4025.3; kept as a defensive case).
            let mut early_tokens = envchange_reset_bytes();
            early_tokens.extend_from_slice(&done_token(0x0000));
            let early = tabular_packet(&early_tokens, true);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, early.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
                &early,
            )
            .await;
            // Wait until SmpDriver dispatches the early reply into `recv_queue` while p2 is still queued.
            let mut drain = vec![0u8; busy.len()];
            let (send_res, written) = tokio::join!(send2, async {
                timeout(Duration::from_secs(5), async {
                    while !session.has_queued_recv_bytes() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("early reply queued before sibling drain");
                server.read_exact(&mut drain).await.unwrap();
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        break payload;
                    }
                }
            });
            send_res.unwrap();
            assert_eq!(written, p2, "{case}");
        }

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        client.execution_context.set_has_open_batch(true);
        client.current_result_set_has_been_read_till_end = true;
        client.close_query().await.unwrap();
        assert!(
            !client.reset_pending(),
            "{case}: defensive early reply acknowledged reset"
        );
        let net = client.transport.as_network().unwrap();
        assert!(!net.smp_response_owed(), "{case}");
        assert!(net.is_smp_clean(), "{case}: session clean and cacheable");
    }
}

/// Parsed `ATTENTION` drains retain control tokens before
/// `note_attention_acknowledged()` clears `framed_pre_stamp`, then replay them
/// through `apply_attention_settlement()`. Each retained token must preserve
/// its pre-stamp origin so a stale `DONE` neither trips
/// `ConnectionResetNotAcknowledged` nor kills a healthy session and a stale
/// `ENVCHANGE 18` does not clear pending reset verification, while real
/// post-stamp `DONE` / `ENVCHANGE 18` tokens in the same replay path still
/// enforce verification and acknowledge resets.
#[tokio::test(start_paused = true)]
async fn parsed_attention_drain_preserves_pre_stamp_origin_on_replay() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;

    fn template_512() -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        }
    }

    fn envchange_reset_bytes() -> Vec<u8> {
        vec![TokenType::EnvChange as u8, 3, 0, 18, 0, 0]
    }

    fn info_token_bytes() -> Vec<u8> {
        // INFO token (0xAB): length=14 (4 + 1 + 1 + 2 + 1 + 1 + 4).
        let mut t = vec![TokenType::Info as u8, 14, 0];
        t.extend_from_slice(&0i32.to_le_bytes()); // number (4)
        t.push(1); // state (1)
        t.push(0); // class (1)
        t.extend_from_slice(&0u16.to_le_bytes()); // msg len (2)
        t.push(0); // server len (1)
        t.push(0); // proc len (1)
        t.extend_from_slice(&1u32.to_le_bytes()); // line (4)
        debug_assert_eq!(t.len(), 3 + 14);
        t
    }

    // Helper: set up a multi-packet reset-armed SMP session where `p1` (with
    // RESETCONNECTION) was already written (optionally advancing `Armed ->
    // AwaitingAck` through a real post-stamp `INFO` packet), then queue `p2`
    // (continuation EOM) behind a blocked sibling write, frame `stale_tokens`
    // as a pre-stamp EOM packet BEFORE releasing `busy`, and run
    // `send_attention_with_timeout`.
    async fn run_pre_stamp_attention_case(
        case: &str,
        advance_to_awaiting_ack: bool,
        stale_tokens: &[u8],
        ack_tokens: &[u8],
        expect_reset_pending: bool,
    ) {
        let (client_side, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let mut transport = NetworkTransport::from_smp_session(ours, &template_512());
        let mut p1 = tabular_packet(b"part1", false);
        p1[0] = PacketType::SqlBatch as u8;
        p1[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&p1).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let mut next_server_seq = 1u32;
        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        client.execution_context.set_has_open_batch(true);

        if advance_to_awaiting_ack {
            let info_pkt = tabular_packet(&info_token_bytes(), false);
            write_smp_frame(
                &mut server,
                SmpHeader::data(sid, info_pkt.len(), next_server_seq, INITIAL_SMP_WINDOW).unwrap(),
                &info_pkt,
            )
            .await;
            next_server_seq += 1;
            timeout(Duration::from_secs(5), async {
                while !client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .has_queued_recv_bytes()
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("INFO packet queued");
            client.current_result_set_has_been_read_till_end = true;
            {
                let close_info = client.close_query();
                tokio::pin!(close_info);
                assert!(
                    futures::poll!(&mut close_info).is_pending(),
                    "{case}: consumed INFO and parked waiting for packet #2"
                );
            }
            assert_eq!(client.info_messages().len(), 1, "{case}: INFO consumed");
            assert!(client.reset_pending(), "{case}: now AwaitingAck");
            assert!(
                !client.transport.as_writer().take_reset_dispatched(),
                "{case}: dispatch record consumed on Armed -> AwaitingAck"
            );
        }

        let busy = vec![0xFF; 1024];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut p2 = tabular_packet(b"part2", true);
        p2[0] = PacketType::SqlBatch as u8;
        p2[6] = 2;
        {
            let net = client.transport.as_network_mut().unwrap();
            let send2 = net.send(&p2);
            tokio::pin!(send2);
            assert!(futures::poll!(&mut send2).is_pending(), "{case}: p2 queued");
        }

        // Server sends a stale pre-stamp EOM reply while `p2` is still queued.
        let stale = tabular_packet(stale_tokens, true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(sid, stale.len(), next_server_seq, INITIAL_SMP_WINDOW).unwrap(),
            &stale,
        )
        .await;
        next_server_seq += 1;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes()
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("stale reply queued");

        // Frame the stale packet while `p2` is still queued (`framed_pre_stamp = true`).
        {
            let net = client.transport.as_network_mut().unwrap();
            net.read_tds_packet().await.unwrap();
            assert!(
                net.is_pre_stamp_response(),
                "{case}: stale packet must be framed pre-stamp"
            );
        }

        // Concurrently run `send_attention_with_timeout` while the server
        // unblocks `busy`, receives `p2` and `ATTENTION`, and replies with real
        // post-stamp `DONE_ATTN`.
        let (attn_res, ()) = tokio::join!(
            client.send_attention_with_timeout(Duration::from_secs(5)),
            async {
                let mut drain = vec![0u8; busy.len()];
                server.read_exact(&mut drain).await.unwrap();
                let mut saw_p2 = false;
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        if payload == p2 {
                            saw_p2 = true;
                        } else if payload[0] == PacketType::Attention as u8 {
                            assert!(saw_p2, "{case}: p2 must flush before ATTENTION");
                            break;
                        }
                    }
                }
                let ack = tabular_packet(ack_tokens, true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(sid, ack.len(), next_server_seq, INITIAL_SMP_WINDOW).unwrap(),
                    &ack,
                )
                .await;
            }
        );

        assert!(
            matches!(attn_res, Ok(true)),
            "{case}: parsed ATTENTION drain must succeed, got {attn_res:?}"
        );
        assert!(
            !client.is_connection_dead(),
            "{case}: retained pre-stamp token must not kill a healthy session"
        );
        assert_eq!(
            client.reset_pending(),
            expect_reset_pending,
            "{case}: reset_pending mismatch after replay"
        );
        let net = client.transport.as_network().unwrap();
        assert!(net.is_smp_clean(), "{case}: session must remain clean");
    }

    // A. Retained pre-stamp DONE followed by real DONE_ATTN (both from `Armed`
    //    and from `AwaitingAck`) must NOT fail with ConnectionResetNotAcknowledged.
    let bare_attn = done_token(DoneStatus::ATTN.bits());
    run_pre_stamp_attention_case(
        "retained pre-stamp DONE + real DONE_ATTN (Armed)",
        false,
        &done_token(0x0000),
        &bare_attn,
        true,
    )
    .await;
    run_pre_stamp_attention_case(
        "retained pre-stamp DONE + real DONE_ATTN (AwaitingAck)",
        true,
        &done_token(0x0000),
        &bare_attn,
        true,
    )
    .await;

    // A2. Retained pre-stamp EOM DONE followed by real post-stamp ENVCHANGE 18
    //     + DONE_ATTN MUST acknowledge the reset (pins `note_packet_framed`
    //     clearing both `message_pre_stamp` at EOM and `working_pre_stamp` when
    //     `!has_extra_bytes` so stale classification cannot leak into the next
    //     message).
    {
        let mut ack_with_reset = envchange_reset_bytes();
        ack_with_reset.extend_from_slice(&bare_attn);
        run_pre_stamp_attention_case(
            "retained pre-stamp DONE + real ENVCHANGE 18 + DONE_ATTN (AwaitingAck)",
            true,
            &done_token(0x0000),
            &ack_with_reset,
            false,
        )
        .await;
    }

    // B. Retained pre-stamp ENVCHANGE 18 + DONE followed by real DONE_ATTN while
    //    already in `AwaitingAck` must NOT clear pending reset verification or
    //    kill the session.
    {
        let mut stale_tokens = envchange_reset_bytes();
        stale_tokens.extend_from_slice(&done_token(0x0000));
        run_pre_stamp_attention_case(
            "retained pre-stamp ENVCHANGE 18 + DONE + real DONE_ATTN (AwaitingAck)",
            true,
            &stale_tokens,
            &bare_attn,
            true,
        )
        .await;
    }

    // C. Control: a real post-stamp DONE(0x0000) retained before DONE_ATTN MUST
    //    still fail reset verification and mark the connection dead.
    {
        let case = "control: post-stamp DONE before DONE_ATTN still kills connection";
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let sid = transport.smp_session_for_test().sid();
        let mut req = tabular_packet(b"sql", true);
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        client.execution_context.set_has_open_batch(true);

        let (attn_res, ()) = tokio::join!(
            client.send_attention_with_timeout(Duration::from_secs(5)),
            async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data
                        && hdr.sid == sid
                        && payload[0] == PacketType::Attention as u8
                    {
                        break;
                    }
                }
                let mut tokens = done_token(0x0000).to_vec();
                tokens.extend_from_slice(&done_token(DoneStatus::ATTN.bits()));
                let reply = tabular_packet(&tokens, true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(sid, reply.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
                    &reply,
                )
                .await;
            }
        );

        assert!(
            matches!(attn_res, Ok(true)),
            "{case}: wire ATTENTION ACK still reports Ok(true), got {attn_res:?}"
        );
        assert!(
            client.is_connection_dead(),
            "{case}: replay of unacked post-stamp DONE must retire session"
        );
    }

    // D. Control: a real post-stamp ENVCHANGE 18 + DONE_ATTN MUST acknowledge
    //    the reset and leave the session alive and clean.
    {
        let case = "control: post-stamp ENVCHANGE 18 + DONE_ATTN acknowledges reset";
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let sid = transport.smp_session_for_test().sid();
        let mut req = tabular_packet(b"sql", true);
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        transport.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        client.prepare_reset_connection(false);
        client.transport.as_writer().note_reset_dispatched();
        client.execution_context.set_has_open_batch(true);

        let (attn_res, ()) = tokio::join!(
            client.send_attention_with_timeout(Duration::from_secs(5)),
            async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data
                        && hdr.sid == sid
                        && payload[0] == PacketType::Attention as u8
                    {
                        break;
                    }
                }
                let mut tokens = envchange_reset_bytes();
                tokens.extend_from_slice(&done_token(DoneStatus::ATTN.bits()));
                let reply = tabular_packet(&tokens, true);
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(sid, reply.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
                    &reply,
                )
                .await;
            }
        );

        assert!(
            matches!(attn_res, Ok(true)),
            "{case}: post-stamp ENVCHANGE 18 + DONE_ATTN must succeed, got {attn_res:?}"
        );
        assert!(!client.is_connection_dead(), "{case}");
        assert!(!client.reset_pending(), "{case}: reset acknowledged");
        assert!(
            client.transport.as_network().unwrap().is_smp_clean(),
            "{case}"
        );
    }
}

/// Consuming a zero-byte SMP `DATA` frame while a `require_drained: true`
/// request start is queued behind a blocked sibling must NOT advance
/// `recv_payload_epoch` or refuse that start.
#[tokio::test(start_paused = true)]
async fn empty_data_frame_dequeued_while_start_is_queued_does_not_refuse_start() {
    let (client_side, mut server) = duplex(256);
    let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
    let sibling_session = mux.open_session().unwrap();
    let ours = mux.open_session().unwrap();
    let sid = ours.sid();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();

    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 512,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };
    let mut transport = NetworkTransport::from_smp_session(ours, &template);
    let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
        panic!("expected SMP attention sender");
    };

    let busy = vec![0xAA; 1024];
    sibling_session
        .send_data_with_hook(&busy, None, None, false, false, || {})
        .await
        .unwrap();
    let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut sib_hdr).await.unwrap();

    let mut req = tabular_packet(b"select 1", true);
    req[0] = PacketType::SqlBatch as u8;
    let send_req = transport.send(&req);
    tokio::pin!(send_req);
    assert!(
        futures::poll!(&mut send_req).is_pending(),
        "request start must queue behind blocked sibling"
    );

    // Send an empty DATA frame on `ours` followed by a 1-byte fence on
    // `sibling_session` so we know SmpDriver has queued the empty frame.
    write_smp_frame(
        &mut server,
        SmpHeader::data(sid, 0, 1, INITIAL_SMP_WINDOW).unwrap(),
        &[],
    )
    .await;
    write_smp_frame(
        &mut server,
        SmpHeader::data(sibling_session.sid(), 1, 1, INITIAL_SMP_WINDOW).unwrap(),
        b"x",
    )
    .await;
    assert_eq!(
        sibling_session.recv_data().await.unwrap().as_deref(),
        Some(b"x".as_slice())
    );

    // Dequeue the zero-byte DATA frame via `consume_recv_packet`; `recv_data`
    // consumes it and returns Pending waiting for non-empty payload bytes.
    {
        let recv = session.recv_data();
        tokio::pin!(recv);
        assert!(futures::poll!(&mut recv).is_pending());
    }

    // Drain sibling: the queued start MUST stamp and write cleanly.
    let mut drain = vec![0u8; busy.len()];
    let (send_res, written) = tokio::join!(send_req, async {
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, payloads) =
            tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                let mut out = Vec::new();
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                        assert_eq!(payload, b"sync");
                        break out;
                    }
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                        out.push(payload);
                    }
                }
            });
        sync_res.unwrap();
        payloads
    });
    send_res.expect("empty DATA frame must not bump recv_payload_epoch or refuse queued start");
    assert_eq!(written.len(), 1);
    assert_eq!(written[0], req);
}

/// A send failing after the server closed only this SMP session with `FIN`
/// must mark this transport known-dead across every send path (idle, credit
/// wait, queued start refused at stamp, continuation packet, and `TdsClient`)
/// while sparing sibling sessions and the shared connection. When a queued
/// request start is refused at `stamp_data` by peer `FIN`, nothing reached the
/// wire so the facts recorded on enqueue are restored as well.
#[tokio::test(start_paused = true)]
async fn a_send_failing_after_peer_fin_marks_the_session_dead_and_spares_siblings() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;

    async fn assert_sibling_alive(
        sibling: &mut NetworkTransport,
        sibling_sid: u16,
        server: &mut DuplexStream,
        case: &str,
    ) {
        let ping = tabular_packet(b"sib", true);
        sibling.send(&ping).await.expect(case);
        loop {
            let (header, payload) = read_peer_frame(server).await.expect(case);
            if header.flags == SmpFlags::Data && header.sid == sibling_sid {
                assert_eq!(payload, ping, "{case}");
                break;
            }
        }
    }

    // 1. Idle session closed by peer FIN before the send.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");
        assert!(!TdsTransport::connection_known_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Ended);

        let err = transport
            .send(&tabular_packet(b"idle", true))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(TdsTransport::is_connection_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
        assert!(!TdsTransport::connection_known_dead(&sibling));
        assert_sibling_alive(&mut sibling, sibling_sid, &mut server, "idle").await;
    }

    // 2. Session parked waiting for send credit when peer FIN arrives.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        for _ in 0..INITIAL_SMP_WINDOW {
            transport
                .send(&tabular_packet(b"fill", false))
                .await
                .unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, 0));
        }

        let blocked = tabular_packet(b"wait", true);
        let err = {
            let send = transport.send(&blocked);
            tokio::pin!(send);
            assert!(
                futures::poll!(&mut send).is_pending(),
                "send parks on send window"
            );
            write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
            timeout(Duration::from_secs(5), send)
                .await
                .expect("FIN wakes parked send")
                .unwrap_err()
        };
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(TdsTransport::is_connection_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
        assert_sibling_alive(&mut sibling, sibling_sid, &mut server, "credit wait").await;
    }

    // 3. Queued request start carrying RESETCONNECTION refused at stamp_data by
    // peer FIN: facts recorded on enqueue are restored and retry sees ConnectionClosed.
    {
        let (client_side, mut server) = duplex(4 * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let ours = mux.open_session().unwrap();
        let sid = ours.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();

        let busy = vec![0xAB; 16 * SMP_HEADER_SIZE];
        sibling_session
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 512,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let mut transport = NetworkTransport::from_smp_session(ours, &template);
        let mut sibling_header = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sibling_header).await.unwrap();

        let Some(AttentionSender::Smp(session)) = transport.attention_sender() else {
            panic!("an SMP transport");
        };
        let mut request = tabular_packet(b"queued", true);
        request[1] |= PacketStatusFlags::ResetConnection as u8;
        let (sent, written) = {
            let send = transport.send(&request);
            tokio::pin!(send);
            let first = futures::poll!(&mut send);
            write_smp_frame(&mut server, SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW), &[]).await;
            timeout(Duration::from_secs(5), async {
                while session.state() != SmpSessionState::FinReceived {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("peer FIN dispatched before queued start is stamped");
            let drain = async {
                let mut frame = vec![0u8; busy.len()];
                server.read_exact(&mut frame).await.unwrap();
                let mut written = Vec::new();
                while let Some((header, payload)) =
                    read_peer_frame_within(&mut server, Duration::from_millis(100)).await
                {
                    if header.sid == sid && !payload.is_empty() {
                        written.push(payload);
                    }
                }
                written
            };
            match first {
                std::task::Poll::Ready(sent) => (sent, drain.await),
                std::task::Poll::Pending => tokio::join!(send, drain),
            }
        };
        assert!(
            matches!(sent, Err(crate::error::Error::ConnectionClosed(_))),
            "{sent:?}"
        );
        assert!(written.is_empty(), "wrote {written:?}");
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(TdsTransport::is_connection_dead(&transport));
        assert!(!NetworkWriter::take_last_send_committed(&mut transport));
        assert!(!NetworkWriter::take_reset_dispatched(&mut transport));
        assert!(!transport.smp_response_owed());
        assert!(!transport.smp_request.mid_message);
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        let retry = transport
            .send(&tabular_packet(b"retry", true))
            .await
            .unwrap_err();
        assert!(
            matches!(retry, crate::error::Error::ConnectionClosed(_)),
            "retry after queued-start FIN must report ConnectionClosed, got {retry:?}"
        );
        assert!(!mux.is_dead());
        assert_sibling_alive(&mut sibling, sibling_sid, &mut server, "queued start").await;
    }

    // 4. Continuation / EOM packet (!message_start) after peer FIN arrives mid-message.
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        transport
            .send(&tabular_packet(b"part1", false))
            .await
            .unwrap();
        let (hdr, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, 0));

        write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !transport.smp_closed_by_server() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");

        let err = transport
            .send(&tabular_packet(b"part2", true))
            .await
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ConnectionClosed(_)));
        assert!(TdsTransport::connection_known_dead(&transport));
        assert!(TdsTransport::is_connection_dead(&transport));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);
        assert!(!mux.is_dead());
        assert_sibling_alive(&mut sibling, sibling_sid, &mut server, "continuation").await;
    }

    // 5. TdsClient requests on an SMP session closed by peer FIN observe dead
    // state after the first failed send and stop trying to write.
    {
        let (transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid));

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        write_smp_frame(&mut server, SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]).await;
        timeout(Duration::from_secs(5), async {
            while !client
                .transport
                .as_network()
                .unwrap()
                .smp_closed_by_server()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer FIN observed");

        let first = client
            .execute("SELECT 1".to_string(), ())
            .await
            .unwrap_err();
        assert!(matches!(first, crate::error::Error::ConnectionClosed(_)));
        assert!(client.is_connection_dead());
        assert!(client.transport.connection_known_dead());
        assert!(client.transport.is_connection_dead());

        let second = client
            .execute("SELECT 2".to_string(), ())
            .await
            .unwrap_err();
        assert!(matches!(second, crate::error::Error::ConnectionClosed(_)));
        assert!(client.is_connection_dead());
        assert!(!mux.is_dead());
        assert_sibling_alive(&mut sibling, sibling_sid, &mut server, "tds client").await;
    }
}

/// Multi-packet SMP reads (`read_bytes`, `drain_to_attention_ack`, and
/// coalesced packets sitting in `tds_read_buffer.pending_bytes` or
/// `SmpTransportIo.pending`) participate in Tokio's cooperative budget rather
/// than draining an entire receive window in one task poll, so ready sibling
/// tasks, expired attention deadlines, and cancellations still get a turn.
#[tokio::test(start_paused = true)]
async fn multi_packet_smp_reads_yield_cooperatively_to_siblings_and_deadlines() {
    use crate::connection::transport::smp::session::SmpRecvWindow;

    const BASE: u32 = 64;
    const PACKETS: usize = 200;

    /// Creates an SMP transport whose receive window has grown from 64 to 256
    /// via one fast 64-packet warm-up block, returning the transport, peer
    /// stream, and next peer sequence number to send.
    async fn grown_smp_transport(packet_size: u32) -> (NetworkTransport, DuplexStream, u32) {
        let (client_side, mut server_side) = duplex(1024 * 1024);
        let mux = SmpMultiplexer::start(
            Box::new(client_side),
            SmpRecvWindow {
                base: BASE,
                max: 256,
            },
        );
        let session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server_side.read_exact(&mut syn).await.unwrap();
        assert_eq!(SmpHeader::decode(&syn).unwrap(), SmpHeader::syn(0, BASE));
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(session, &template);
        let mut seq = 1u32;
        for i in 0..BASE {
            let pkt = tabular_packet(&[0xAA], i + 1 == BASE);
            write_smp_frame(
                &mut server_side,
                SmpHeader::data(0, pkt.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
                &pkt,
            )
            .await;
            seq += 1;
        }
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < BASE as usize {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("warm-up block queued");
        let mut warm = vec![0u8; BASE as usize];
        transport.read_bytes(&mut warm).await.unwrap();
        assert_eq!(
            transport.smp_session_for_test().granted_growth(),
            192,
            "window grew from 64 to 256"
        );
        // Drain any ACK frames written by the client so the duplex stays clear.
        loop {
            match read_peer_frame_within(&mut server_side, Duration::from_millis(5)).await {
                Some((hdr, _)) if hdr.flags == SmpFlags::Ack => {}
                Some(other) => panic!("unexpected warm-up frame: {other:?}"),
                None => break,
            }
        }
        (transport, server_side, seq)
    }

    // 1. Pre-queued single-frame TDS packets in `recv_queue`: a ready sibling
    // task must run mid-read before all 200 packets complete in one poll.
    {
        let (mut transport, mut server, mut seq) = grown_smp_transport(512).await;
        let mut expected = Vec::with_capacity(PACKETS * 2);
        for i in 0..PACKETS {
            let payload = [(i & 0xFF) as u8, ((i >> 8) & 0xFF) as u8];
            expected.extend_from_slice(&payload);
            let pkt = tabular_packet(&payload, i + 1 == PACKETS);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, pkt.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
                &pkt,
            )
            .await;
            seq += 1;
        }
        let session = transport.smp_session_for_test();
        timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < PACKETS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all 200 packets queued");

        let sibling_ran = Arc::new(AtomicBool::new(false));
        let sibling_flag = Arc::clone(&sibling_ran);
        let sibling = tokio::spawn(async move {
            sibling_flag.store(true, Ordering::SeqCst);
        });

        let mut out = vec![0u8; expected.len()];
        let mut polls = 0usize;
        let mut sibling_ran_before_finish = false;
        {
            let fut = transport.read_bytes(&mut out);
            tokio::pin!(fut);
            let read_len = poll_fn(|cx| {
                polls += 1;
                if polls > 1 && sibling_ran.load(Ordering::SeqCst) {
                    sibling_ran_before_finish = true;
                }
                fut.as_mut().poll(cx)
            })
            .await
            .unwrap();
            assert_eq!(read_len, expected.len());
        }
        sibling.await.unwrap();
        assert_eq!(out, expected);
        assert!(
            polls >= 2,
            "200 queued SMP packets must yield cooperatively (got {polls} poll)"
        );
        assert!(
            sibling_ran_before_finish,
            "ready sibling task must run before a 200-packet SMP read finishes"
        );
    }

    // 2. `wait_for_attention_ack` draining 200 pre-queued non-ATTN packets
    // ahead of DONE_ATTN with an already-expired deadline must yield to
    // `timeout_at` and return `Ok(false)` instead of draining all 201 packets.
    {
        let (mut transport, mut server, mut seq) = grown_smp_transport(512).await;
        let non_attn = done_of(TokenType::Done, 0x0001); // DONE_MORE, not ATTN
        let attn = done_of(TokenType::Done, 0x0020); // DONE_ATTN
        for _ in 0..PACKETS {
            let pkt = tabular_packet(&non_attn, false);
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, pkt.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
                &pkt,
            )
            .await;
            seq += 1;
        }
        let final_pkt = tabular_packet(&attn, true);
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, final_pkt.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
            &final_pkt,
        )
        .await;
        let session = transport.smp_session_for_test();
        timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < PACKETS + 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all 201 attention-drain packets queued");

        let expired = Instant::now();
        tokio::time::advance(Duration::from_millis(1)).await;
        let ctx = ParserContext::ColumnEncryption(false);
        let acked = transport
            .wait_for_attention_ack(&ctx, None, expired)
            .await
            .unwrap();
        assert!(
            !acked,
            "expired attention deadline must fire before draining 201 queued SMP packets"
        );
    }

    // 3. Coalesced tiny TDS packets inside ONE SMP DATA frame:
    // (a) `packet_size = 2048` (`working_buffer = 4096`), 200 x 10-byte packets
    //     -> all 199 follow-up packets sit in `tds_read_buffer.pending_bytes`
    //     (`SmpTransportIo.pending` unused); exercises `from_pending` coop +
    //     `park_partial_packet` preservation.
    // (b) `packet_size = 64` (`working_buffer = 128`), 140 x 64-byte packets
    //     -> `from_pending` runs 70 times (< 128) and `SmpTransportIo.pending`
    //     runs 69 times (total 140 > 128); both guards are required to yield.
    for (label, packet_size, count, payload_len) in [
        ("pending_bytes", 2048u32, PACKETS, 2usize),
        ("smp_pending", 64u32, 140usize, 56usize),
    ] {
        let (mut transport, mut server) =
            create_smp_network_transport_with_window(packet_size, 16).await;
        let mut frame_payload = Vec::with_capacity(count * (8 + payload_len));
        let mut expected = Vec::with_capacity(count * payload_len);
        for i in 0..count {
            let payload: Vec<u8> = (0..payload_len)
                .map(|j| ((i.wrapping_mul(3).wrapping_add(j)) & 0xFF) as u8)
                .collect();
            expected.extend_from_slice(&payload);
            frame_payload.extend_from_slice(&tabular_packet(&payload, i + 1 == count));
        }
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, frame_payload.len(), 1, INITIAL_SMP_WINDOW).unwrap(),
            &frame_payload,
        )
        .await;
        let session = transport.smp_session_for_test();
        timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("coalesced SMP frame queued");

        let mut out = vec![0u8; expected.len()];
        let mut polls = 0usize;
        {
            let fut = transport.read_bytes(&mut out);
            tokio::pin!(fut);
            let read_len = timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    polls += 1;
                    fut.as_mut().poll(cx)
                }),
            )
            .await
            .expect("coalesced read finishes without losing bytes")
            .unwrap();
            assert_eq!(read_len, expected.len(), "{label}: read length");
        }
        assert_eq!(
            out, expected,
            "{label}: bytes must be preserved across cooperative yield"
        );
        assert!(
            polls >= 2,
            "{label}: {count} coalesced TDS packets must yield cooperatively (got {polls} poll)"
        );
    }

    // 4. Mid-read `CancelHandle` cancellation by a ready sibling task during a
    // 200-packet `read_active_plp_bytes` read must fire via
    // `read_to_attention_boundary` (returning `OperationCancelledError` and
    // sending ATTENTION) instead of draining all 200 packets first.
    {
        let (mut transport, mut server, mut seq) = grown_smp_transport(512).await;
        const CHUNK_BYTES: usize = 2;
        const VALUE_LEN: usize = PACKETS * CHUNK_BYTES;
        let mut plp_wire = Vec::with_capacity(4 + VALUE_LEN + 4);
        plp_wire.extend_from_slice(&(VALUE_LEN as u32).to_le_bytes());
        plp_wire.extend_from_slice(&[0xCD; VALUE_LEN]);
        plp_wire.extend_from_slice(&0u32.to_le_bytes());
        let slices: Vec<&[u8]> = plp_wire.chunks(CHUNK_BYTES).collect();
        for (i, chunk) in slices.iter().enumerate() {
            let pkt = tabular_packet(chunk, i + 1 == slices.len());
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, pkt.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
                &pkt,
            )
            .await;
            seq += 1;
        }
        let total_frames = slices.len();
        timeout(Duration::from_secs(5), async {
            while transport.smp_session_for_test().recv_queue_len() < total_frames {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all PLP packets queued");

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

        let cancel_handle = CancelHandle::new();
        let sibling_token = cancel_handle.cancel_token.clone();
        let sibling = tokio::spawn(async move {
            sibling_token.cancel();
        });

        let server_ack = tokio::spawn(async move {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await.unwrap();
                if hdr.flags == SmpFlags::Data
                    && payload.first() == Some(&(PacketType::Attention as u8))
                {
                    let ack = tabular_packet(&done_of(TokenType::Done, 0x0020), true);
                    write_smp_frame(
                        &mut server,
                        SmpHeader::data(0, ack.len(), seq, INITIAL_SMP_WINDOW).unwrap(),
                        &ack,
                    )
                    .await;
                    break;
                }
            }
        });

        let mut out = vec![0u8; VALUE_LEN];
        let mut read_buf = ReadBuf::new(&mut out);
        let err = transport
            .read_active_plp_bytes(&mut plp_state, None, Some(&cancel_handle), &mut read_buf)
            .await
            .expect_err("sibling cancellation must interrupt 200-packet PLP read");
        assert!(
            matches!(err, crate::error::Error::OperationCancelledError(_)),
            "expected OperationCancelledError, got {err:?}"
        );
        sibling.await.unwrap();
        server_ack.await.unwrap();
    }
}

/// Both live (`from_smp_session`) and parked (`from_smp_template_parked`) SMP
/// transports preserve every negotiated setting from `SmpTransportTemplate`.
#[tokio::test(start_paused = true)]
async fn a_smp_transport_keeps_every_setting_of_its_template() {
    let (client, _server) = duplex(1024);
    let mux = SmpMultiplexer::start(Box::new(client), INITIAL_SMP_WINDOW);
    let session = mux.open_session().unwrap();
    let template = SmpTransportTemplate {
        encryption: Some(NegotiatedEncryptionSetting::Mandatory),
        packet_size: 8192,
        server_spid: 0x0042,
        encryption_setting: EncryptionSetting::Strict,
        use_tds74_tls_wrapping: true,
        column_encryption_supported: true,
        data_classification_version: Some(DataClassificationVersion::Version2),
    };

    for (label, mut transport) in [
        (
            "live",
            NetworkTransport::from_smp_session(session, &template),
        ),
        (
            "parked",
            NetworkTransport::from_smp_template_parked(&template),
        ),
    ] {
        let got = transport.smp_transport_template();
        assert_eq!(got.encryption, template.encryption, "{label}: encryption");
        assert_eq!(
            got.packet_size, template.packet_size,
            "{label}: packet_size"
        );
        assert_eq!(
            got.server_spid, template.server_spid,
            "{label}: server_spid"
        );
        let shared_spid = crate::connection::tds_client::TdsServerSpid::default();
        transport.publish_session_spid(&shared_spid);
        assert_eq!(
            shared_spid.get(),
            template.server_spid,
            "{label}: immediate publish_session_spid before first packet"
        );
        assert_eq!(
            got.encryption_setting, template.encryption_setting,
            "{label}: encryption_setting"
        );
        assert_eq!(
            got.use_tds74_tls_wrapping, template.use_tds74_tls_wrapping,
            "{label}: use_tds74_tls_wrapping"
        );
        assert_eq!(
            got.column_encryption_supported, template.column_encryption_supported,
            "{label}: column_encryption_supported"
        );
        assert_eq!(
            got.data_classification_version, template.data_classification_version,
            "{label}: data_classification_version"
        );
    }
}

/// `pending_bulk_load_preamble` arms `awaiting_bulk_load` once on a non-ignored
/// non-ATTENTION EOM packet, is consumed without arming on `EOM | IGNORE`, and
/// a `BulkLoad` packet clears `awaiting_bulk_load`.
#[tokio::test(start_paused = true)]
async fn smp_bulk_load_preamble_arms_once_and_bulk_load_clears_it() {
    let (mut transport, mut server) = create_smp_network_transport(512).await;

    // 1. Non-ignored EOM packet promotes `pending_bulk_load_preamble` once.
    transport.set_pending_bulk_load_preamble(true);
    let mut preamble = tabular_packet(b"p", true);
    preamble[0] = PacketType::SqlBatch as u8;
    transport.send(&preamble).await.unwrap();
    let _ = read_peer_frame(&mut server).await.unwrap();
    assert!(transport.awaiting_bulk_load());

    // Finish the preamble's response so another request can start cleanly.
    let done = tabular_packet(&done_token(0x0000), true);
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, done.len(), 1, 8).unwrap(),
        &done,
    )
    .await;
    transport
        .receive_token(&ParserContext::None(()), None, None)
        .await
        .unwrap();

    // 2. Sending a BulkLoad packet clears `awaiting_bulk_load`.
    let mut bulk = tabular_packet(b"b", true);
    bulk[0] = PacketType::BulkLoad as u8;
    transport.send(&bulk).await.unwrap();
    let _ = read_peer_frame(&mut server).await.unwrap();
    assert!(!transport.awaiting_bulk_load());

    write_smp_frame(
        &mut server,
        SmpHeader::data(0, done.len(), 2, 12).unwrap(),
        &done,
    )
    .await;
    transport
        .receive_token(&ParserContext::None(()), None, None)
        .await
        .unwrap();

    // 3. Preamble flag was consumed once: a later EOM packet does not re-arm it.
    transport.send(&preamble).await.unwrap();
    let _ = read_peer_frame(&mut server).await.unwrap();
    assert!(!transport.awaiting_bulk_load());

    write_smp_frame(
        &mut server,
        SmpHeader::data(0, done.len(), 3, 16).unwrap(),
        &done,
    )
    .await;
    transport
        .receive_token(&ParserContext::None(()), None, None)
        .await
        .unwrap();

    // 4. An ignored EOM packet consumes `pending_bulk_load_preamble` without arming.
    transport.set_pending_bulk_load_preamble(true);
    let mut ignored = tabular_packet(b"x", true);
    ignored[0] = PacketType::SqlBatch as u8;
    ignored[1] |= PacketStatusFlags::Ignore as u8;
    transport.send(&ignored).await.unwrap();
    let _ = read_peer_frame(&mut server).await.unwrap();
    assert!(!transport.awaiting_bulk_load());
    assert!(!transport.smp_request.pending_bulk_load_preamble);
}

/// Complete TDS packets received over `[MC-SMP]` publish the big-endian SPID
/// from the TDS header (`MS-TDS 2.2.3.1.4`), while partial packets parked
/// across SMP frames leave the previous SPID intact until completed.
#[tokio::test(start_paused = true)]
async fn smp_transport_updates_server_spid_only_on_complete_packets() {
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    let shared_spid = crate::connection::tds_client::TdsServerSpid::default();
    transport.publish_session_spid(&shared_spid);
    assert_eq!(shared_spid.get(), 0);

    let mut first = tabular_packet(b"first", false);
    first[4..6].copy_from_slice(&0xABCD_u16.to_be_bytes());
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, first.len(), 1, 8).unwrap(),
        &first,
    )
    .await;
    timeout(Duration::from_secs(5), transport.read_tds_packet())
        .await
        .expect("first SMP packet")
        .unwrap();
    assert_eq!(shared_spid.get(), 0xABCD);

    let mut second = tabular_packet(b"second", true);
    second[4..6].copy_from_slice(&0x1234_u16.to_be_bytes());
    let (header, payload) = second.split_at(PacketWriter::PACKET_HEADER_SIZE);
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, header.len(), 2, 8).unwrap(),
        header,
    )
    .await;
    timeout(Duration::from_secs(5), async {
        while transport.smp_session_for_test().recv_queue_len() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("partial header queued");
    assert!(!transport.try_read_tds_packet().unwrap());
    assert_eq!(shared_spid.get(), 0xABCD);

    write_smp_frame(
        &mut server,
        SmpHeader::data(0, payload.len(), 3, 8).unwrap(),
        payload,
    )
    .await;
    timeout(Duration::from_secs(5), async {
        while transport.smp_session_for_test().recv_queue_len() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("payload queued");
    assert!(transport.try_read_tds_packet().unwrap());
    assert_eq!(shared_spid.get(), 0x1234);

    // `smp_transport_template()` carries the learned SPID so new live and
    // parked MARS session transports publish it immediately before their
    // first packet arrives.
    let learned = transport.smp_transport_template();
    assert_eq!(learned.server_spid, 0x1234);

    let mut parked = NetworkTransport::from_smp_template_parked(&learned);
    let parked_spid = crate::connection::tds_client::TdsServerSpid::default();
    parked.publish_session_spid(&parked_spid);
    assert_eq!(parked_spid.get(), 0x1234);

    let mux = transport.smp_session_for_test().multiplexer();
    let sibling_session = mux.open_session().unwrap();
    let mut sibling = NetworkTransport::from_smp_session(sibling_session, &learned);
    let sibling_spid = crate::connection::tds_client::TdsServerSpid::default();
    sibling.publish_session_spid(&sibling_spid);
    assert_eq!(sibling_spid.get(), 0x1234);
}

/// Unparsed `ATTENTION` settlement (`settle_smp_session`) retires the whole
/// shared `[MC-SMP]` connection (killing live sibling sessions too) when any
/// drained EOM message ends in `DONE_SRVERROR` (`MS-TDS 2.2.7.6`, see
/// `docs/protocols/spec-ambiguities.md`) — including when that `DONE_SRVERROR`
/// lies partly or wholly in the unread non-EOM packet tail skipped on entry —
/// while `DONE(ATTN | ERROR)` settles cleanly and spares siblings.
#[tokio::test(start_paused = true)]
async fn settle_smp_session_retires_on_attention_ack_with_server_error() {
    // Minimal severity-16 ERROR token (MS-TDS 2.2.7.10): Msg 50000, State 1, Class 16.
    let sev16_error: [u8; 17] = [
        0xAA, 0x0E, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let srverr_done = done_token(0x0100);
    let err_done = done_token(0x0002);
    let attn_done = done_token(0x0020);

    struct Case {
        label: &'static str,
        pre_read: Option<(Vec<u8>, Option<usize>)>,
        packets: Vec<Vec<u8>>,
        expect_retired: bool,
    }
    let cases = [
        Case {
            label: "sev16 ERROR + DONE(ATTN | SRVERROR)",
            pre_read: None,
            packets: vec![tabular_packet(
                &[&sev16_error[..], &done_token(0x0120)].concat(),
                true,
            )],
            expect_retired: true,
        },
        Case {
            label: "earlier EOM DONE(SRVERROR) then DONE(ATTN)",
            pre_read: None,
            packets: vec![
                tabular_packet(&srverr_done, true),
                tabular_packet(&attn_done, true),
            ],
            expect_retired: true,
        },
        Case {
            label: "earlier EOM DONE(SRVERROR) alone (peer stalls/FINs without DONE(ATTN))",
            pre_read: None,
            packets: vec![tabular_packet(&srverr_done, true)],
            expect_retired: true,
        },
        Case {
            label: "DONE(SRVERROR) split across skipped unread non-EOM packet and EOM packet",
            pre_read: Some((
                tabular_packet(&[b"row".as_slice(), &srverr_done[..5]].concat(), false),
                None,
            )),
            packets: vec![
                tabular_packet(&srverr_done[5..], true),
                tabular_packet(&attn_done, true),
            ],
            expect_retired: true,
        },
        Case {
            label: "DONE(SRVERROR) split across partially-read non-EOM packet (0xFD consumed) and EOM",
            pre_read: Some((
                tabular_packet(&[b"row".as_slice(), &srverr_done[..5]].concat(), false),
                Some(4),
            )),
            packets: vec![
                tabular_packet(&srverr_done[5..], true),
                tabular_packet(&attn_done, true),
            ],
            expect_retired: true,
        },
        Case {
            label: "DONE(SRVERROR) wholly in skipped unread non-EOM packet before empty EOM",
            pre_read: Some((
                tabular_packet(&[b"row".as_slice(), &srverr_done].concat(), false),
                None,
            )),
            packets: vec![tabular_packet(&[], true), tabular_packet(&attn_done, true)],
            expect_retired: true,
        },
        Case {
            label: "control: pre-ATTENTION DONE(ATTN)-shaped unread tail + empty EOM waits for real ack",
            pre_read: Some((
                tabular_packet(&[b"row".as_slice(), &attn_done].concat(), false),
                None,
            )),
            packets: vec![tabular_packet(&[], true), tabular_packet(&attn_done, true)],
            expect_retired: false,
        },
        Case {
            label: "control: sev16 ERROR + split DONE(ERROR) + DONE(ATTN | ERROR) spares siblings",
            pre_read: Some((
                tabular_packet(&[&sev16_error[..], &err_done[..5]].concat(), false),
                None,
            )),
            packets: vec![
                tabular_packet(&err_done[5..], true),
                tabular_packet(&done_token(0x0022), true),
            ],
            expect_retired: false,
        },
    ];

    for Case {
        label,
        pre_read,
        packets,
        expect_retired,
    } in cases
    {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(
            (syn.flags, syn.sid),
            (SmpFlags::Syn, sibling_sid),
            "{label}"
        );

        transport
            .send(&tabular_packet(b"query", true))
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let mut next_seq = 1u32;
        if let Some((first_pkt, consume_len)) = pre_read {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, first_pkt.len(), next_seq, 8).unwrap(),
                &first_pkt,
            )
            .await;
            next_seq += 1;
            timeout(Duration::from_secs(5), transport.read_tds_packet())
                .await
                .expect("pre-read packet")
                .unwrap();
            assert!(!transport.tds_read_buffer.end_of_message, "{label}");
            if let Some(n) = consume_len {
                let mut sink = vec![0u8; n];
                TdsPacketReader::read_bytes(&mut transport, &mut sink)
                    .await
                    .unwrap();
            }
            assert!(
                transport.tds_read_buffer.get_remaining_byte_count() > 0,
                "{label}"
            );
        }

        assert_eq!(
            transport.smp_settlement(),
            SmpSettlement::Attention,
            "{label}"
        );

        let settle = settle_in_background(transport).await;
        let (attn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(attn.flags, SmpFlags::Data, "{label}");
        for packet in &packets {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), next_seq, 8).unwrap(),
                packet,
            )
            .await;
            next_seq += 1;
        }
        let (transport, result) = settle.await.unwrap();
        if expect_retired {
            assert!(
                matches!(result, Err(crate::error::Error::ConnectionClosed(_))),
                "{label}: expected ConnectionClosed, got {result:?}"
            );
            assert!(
                TdsTransport::connection_known_dead(&transport),
                "{label}: DONE_SRVERROR must mark transport known-dead"
            );
            assert_eq!(transport.smp_settlement(), SmpSettlement::Close, "{label}");
            assert!(
                mux.is_dead(),
                "{label}: DONE_SRVERROR must retire the shared MARS connection"
            );
            assert!(
                TdsTransport::connection_known_dead(&sibling),
                "{label}: sibling must observe shared retirement immediately"
            );
            assert!(
                sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                "{label}: sibling send must fail after fatal DONE_SRVERROR"
            );
        } else {
            result.unwrap_or_else(|e| panic!("{label}: control must settle cleanly: {e:?}"));
            assert!(
                !TdsTransport::connection_known_dead(&transport),
                "{label}: control must stay alive"
            );
            assert_eq!(transport.smp_settlement(), SmpSettlement::Clean, "{label}");
            assert!(!mux.is_dead(), "{label}: control must spare shared mux");
            assert!(
                !TdsTransport::connection_known_dead(&sibling),
                "{label}: control must keep sibling alive"
            );
            let ping = tabular_packet(b"sib", true);
            sibling.send(&ping).await.expect(label);
            loop {
                let (hdr, body) = read_peer_frame(&mut server).await.expect(label);
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    assert_eq!(body, ping, "{label}");
                    break;
                }
            }
        }
    }

    // Spoof check: a pre-ATTENTION non-EOM packet ending in DONE(ATTN)-shaped
    // bytes followed only by an empty EOM must NOT settle as an ack; without a
    // full 13-byte post-ATTENTION DONE(ATTN) the drain must time out.
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    transport
        .send(&tabular_packet(b"query", true))
        .await
        .unwrap();
    let _ = read_peer_frame(&mut server).await.unwrap();
    let first_pkt = tabular_packet(&[b"row".as_slice(), &attn_done].concat(), false);
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, first_pkt.len(), 1, 8).unwrap(),
        &first_pkt,
    )
    .await;
    timeout(Duration::from_secs(5), transport.read_tds_packet())
        .await
        .expect("pre-read packet")
        .unwrap();
    let settle = settle_in_background(transport).await;
    let (attn, _) = read_peer_frame(&mut server).await.unwrap();
    assert_eq!(attn.flags, SmpFlags::Data);
    let empty_eom = tabular_packet(&[], true);
    write_smp_frame(
        &mut server,
        SmpHeader::data(0, empty_eom.len(), 2, 8).unwrap(),
        &empty_eom,
    )
    .await;
    let (_, result) = settle.await.unwrap();
    assert!(
        matches!(result, Err(crate::error::Error::TimeoutError(_))),
        "empty EOM after pre-ATTENTION DONE(ATTN) bytes must not spoof ack: {result:?}"
    );
}

/// Parsed `ATTENTION` cancellation drain (`wait_for_attention_ack` via
/// `receive_token`) retires the shared `[MC-SMP]` connection immediately when
/// the drain encounters `DONE_SRVERROR` or a class-20+ `ERROR` — including
/// when token retention overflows (>1024 prior tokens) or when no client
/// replays `attention_settlement` before `settle_smp_session` — while
/// `DONE(ATTN | ERROR)` with a class-16 `ERROR` settles cleanly and spares
/// sibling sessions.
#[tokio::test(start_paused = true)]
async fn smp_parsed_attention_drain_retires_connection_on_fatal_error() {
    let error_bytes = |severity: u8| -> [u8; 17] {
        [
            0xAA, 0x0E, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, severity, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ]
    };
    let info_bytes: [u8; 17] = [
        0xAB, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let mut overflow_payload = Vec::with_capacity(1025 * info_bytes.len() + 13);
    for _ in 0..1025 {
        overflow_payload.extend_from_slice(&info_bytes);
    }
    overflow_payload.extend_from_slice(&done_token(0x0120));
    let max_payload = 8192 - PacketWriter::PACKET_HEADER_SIZE;
    let overflow_packets: Vec<Vec<u8>> = overflow_payload
        .chunks(max_payload)
        .enumerate()
        .map(|(i, chunk)| {
            let is_last = (i + 1) * max_payload >= overflow_payload.len();
            tabular_packet(chunk, is_last)
        })
        .collect();
    assert!(overflow_packets.len() <= INITIAL_SMP_WINDOW as usize);

    let cases: [(&str, Vec<Vec<u8>>, bool, bool); 4] = [
        (
            "parsed drain DONE(ATTN | SRVERROR)",
            vec![tabular_packet(
                &[&error_bytes(16)[..], &done_token(0x0120)].concat(),
                true,
            )],
            true,
            false,
        ),
        (
            "parsed drain class-20 ERROR + DONE(ATTN | ERROR)",
            vec![tabular_packet(
                &[&error_bytes(20)[..], &done_token(0x0022)].concat(),
                true,
            )],
            true,
            false,
        ),
        (
            "parsed drain overflow (>1024 INFO) + DONE(ATTN | SRVERROR)",
            overflow_packets,
            true,
            true,
        ),
        (
            "control: parsed drain class-16 ERROR + DONE(ATTN | ERROR)",
            vec![tabular_packet(
                &[&error_bytes(16)[..], &done_token(0x0022)].concat(),
                true,
            )],
            false,
            false,
        ),
    ];

    for (label, packets, expect_retired, expect_overflow) in cases {
        let (mut transport, mut server) = create_smp_network_transport(8192).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(
            (syn.flags, syn.sid),
            (SmpFlags::Syn, sibling_sid),
            "{label}"
        );

        transport
            .send(&tabular_packet(b"query", true))
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let cancel = CancelHandle::new();
        let cancel_trigger = cancel.cancel_token.clone();
        let read_task = tokio::spawn(async move {
            let res = transport
                .receive_token(&ParserContext::None(()), None, Some(&cancel))
                .await;
            (transport, res)
        });
        tokio::task::yield_now().await;
        cancel_trigger.cancel();

        let (attn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((attn.flags, attn.sid), (SmpFlags::Data, 0), "{label}");
        for (i, packet) in packets.iter().enumerate() {
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, packet.len(), (i + 1) as u32, 8).unwrap(),
                packet,
            )
            .await;
        }

        let (mut transport, read_res) = read_task.await.unwrap();
        assert!(
            matches!(
                read_res,
                Err(crate::error::Error::OperationCancelledError(_))
            ),
            "{label}: expected OperationCancelledError, got {read_res:?}"
        );
        assert!(
            transport.has_unapplied_attention_settlement(),
            "{label}: attention_settlement retained"
        );
        if expect_overflow {
            assert!(
                transport.attention_settlement.as_ref().unwrap().overflowed,
                "{label}: expected overflowed settlement"
            );
        }

        assert_eq!(
            TdsTransport::connection_known_dead(&transport),
            expect_retired,
            "{label}: known_dead right after wait_for_attention_ack"
        );
        assert_eq!(mux.is_dead(), expect_retired, "{label}: mux.is_dead");
        assert_eq!(
            TdsTransport::connection_known_dead(&sibling),
            expect_retired,
            "{label}: sibling cached liveness"
        );
        assert_eq!(
            transport.smp_settlement(),
            if expect_retired {
                SmpSettlement::Close
            } else {
                SmpSettlement::Discard
            },
            "{label}: settlement before settle_smp_session"
        );

        let settle_res = transport
            .settle_smp_session(Instant::now() + Duration::from_secs(5))
            .await;
        if expect_retired {
            assert!(
                matches!(settle_res, Err(crate::error::Error::ConnectionClosed(_))),
                "{label}: settle_smp_session must fail: {settle_res:?}"
            );
            assert!(
                sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                "{label}: sibling send must fail"
            );
        } else {
            settle_res.unwrap_or_else(|e| panic!("{label}: control must settle: {e:?}"));
            assert_eq!(transport.smp_settlement(), SmpSettlement::Clean, "{label}");
            let ping = tabular_packet(b"sib", true);
            sibling.send(&ping).await.expect(label);
            loop {
                let (hdr, body) = read_peer_frame(&mut server).await.expect(label);
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    assert_eq!(body, ping, "{label}");
                    break;
                }
            }
        }
    }
}

/// Parsed cancellation drain (`drain_to_attention_ack`) must publish
/// `mark_connection_broken()` as soon as a fatal `ERROR` (`severity >= 20`) or
/// `DONE_SRVERROR` is consumed — before the next `.await` — so a stalled peer
/// (`Pending` + drop) or a peer `FIN` without `DONE_ATTN` (SQL Server's real
/// `RAISERROR(20)` sequence) immediately retires the shared `[MC-SMP]`
/// connection and marks a Direct transport known-dead.
#[tokio::test(start_paused = true)]
async fn smp_parsed_attention_drain_retires_before_next_await_on_fatal_prefix() {
    let error_bytes = |severity: u8| -> [u8; 17] {
        [
            0xAA, 0x0E, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, severity, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ]
    };

    // 1. SMP: fatal prefix -> peer FIN without DONE_ATTN (both class-20 ERROR
    //    and DONE_SRVERROR after EOM, plus class-16 + DONE_ERROR control).
    for (label, prefix, send_fin, expect_retired) in [
        (
            "SMP class-20 ERROR + DONE_ERROR (EOM) + FIN without DONE_ATTN",
            tabular_packet(&[&error_bytes(20)[..], &done_token(0x0002)].concat(), true),
            true,
            true,
        ),
        (
            "SMP class-16 ERROR + DONE_SRVERROR (EOM) + FIN without DONE_ATTN",
            tabular_packet(&[&error_bytes(16)[..], &done_token(0x0102)].concat(), true),
            true,
            true,
        ),
        (
            "SMP class-20 ERROR (non-EOM) + stalled peer (no FIN, no DONE_ATTN)",
            tabular_packet(&error_bytes(20), false),
            false,
            true,
        ),
        (
            "SMP DONE_SRVERROR (EOM) + stalled peer (no FIN, no DONE_ATTN)",
            tabular_packet(&done_token(0x0100), true),
            false,
            true,
        ),
        (
            "SMP control: class-16 ERROR + DONE_ERROR (EOM) + FIN spares siblings",
            tabular_packet(&[&error_bytes(16)[..], &done_token(0x0002)].concat(), true),
            true,
            false,
        ),
    ] {
        let (mut transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(
            (syn.flags, syn.sid),
            (SmpFlags::Syn, sibling_sid),
            "{label}"
        );

        transport
            .send(&tabular_packet(b"query", true))
            .await
            .unwrap();
        let _ = read_peer_frame(&mut server).await.unwrap();

        let cancel = CancelHandle::new();
        let cancel_trigger = cancel.cancel_token.clone();
        let read_task = tokio::spawn(async move {
            let res = transport
                .receive_token(&ParserContext::None(()), None, Some(&cancel))
                .await;
            (transport, res)
        });
        tokio::task::yield_now().await;
        cancel_trigger.cancel();

        let (attn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!((attn.flags, attn.sid), (SmpFlags::Data, 0), "{label}");
        write_smp_frame(
            &mut server,
            SmpHeader::data(0, prefix.len(), 1, 8).unwrap(),
            &prefix,
        )
        .await;
        if send_fin {
            write_smp_frame(&mut server, SmpHeader::fin(0, 1, 8), &[]).await;
        }

        // For stalled SMP cases, retiring immediately on the fatal token wakes
        // the drain well before the 5 s attention timeout without needing time
        // to advance.
        let (transport, read_res) = timeout(Duration::from_secs(1), read_task)
            .await
            .expect(label)
            .unwrap();
        assert!(
            matches!(
                read_res,
                Err(crate::error::Error::OperationCancelledError(_))
            ),
            "{label}: expected OperationCancelledError, got {read_res:?}"
        );
        assert!(TdsTransport::connection_known_dead(&transport), "{label}");
        assert_eq!(mux.is_dead(), expect_retired, "{label}: mux.is_dead");
        assert_eq!(
            TdsTransport::connection_known_dead(&sibling),
            expect_retired,
            "{label}: sibling cached liveness"
        );
        if expect_retired {
            assert!(
                sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                "{label}: sibling send must fail immediately"
            );
        } else {
            let ping = tabular_packet(b"sib", true);
            sibling.send(&ping).await.expect(label);
            loop {
                let (hdr, body) = read_peer_frame(&mut server).await.expect(label);
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    assert_eq!(body, ping, "{label}");
                    break;
                }
            }
        }
    }

    // 2. Direct (non-MARS) fatal prefix -> Pending + dropped drain future:
    //    `mark_connection_broken()` must already have set `known_dead` before
    //    the drain parks on the next `.await`, whereas a non-fatal prefix
    //    leaves `known_dead` false when dropped while parked.
    for (label, prefix, expect_dead) in [
        (
            "Direct class-20 ERROR + Pending/drop sets known_dead immediately",
            tabular_packet(&error_bytes(20), false),
            true,
        ),
        (
            "Direct DONE_SRVERROR + Pending/drop sets known_dead immediately",
            tabular_packet(&done_token(0x0100), true),
            true,
        ),
        (
            "Direct DONEPROC(SRVERROR) + Pending/drop sets known_dead immediately",
            tabular_packet(&done_of(TokenType::DoneProc, 0x0100), true),
            true,
        ),
        (
            "Direct DONEINPROC(SRVERROR) + Pending/drop sets known_dead immediately",
            tabular_packet(&done_of(TokenType::DoneInProc, 0x0100), true),
            true,
        ),
        (
            "Direct control: class-16 ERROR + Pending/drop leaves known_dead false",
            tabular_packet(&error_bytes(16), false),
            false,
        ),
    ] {
        let (client, mut server) = duplex(4096);
        let context = ClientContext::default();
        let ssl_handler = SslHandler {
            server_host_name: context.transport_context.get_server_name().clone(),
            encryption_options: context.encryption_options.clone(),
        };
        let mut transport = NetworkTransport::new(
            Box::new(client),
            ssl_handler,
            512,
            EncryptionSetting::PreferOff,
            false,
        );
        server.write_all(&prefix).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let drain = transport.wait_for_attention_ack(&ParserContext::None(()), None, deadline);
            tokio::pin!(drain);
            // Poll once: consumes the buffered prefix packet, then parks at
            // `Pending` waiting for DONE_ATTN from the silent peer.
            let poll = futures::poll!(&mut drain);
            assert!(
                poll.is_pending(),
                "{label}: drain must park waiting for DONE_ATTN"
            );
            // Drop `drain` while parked at `Pending` without advancing time.
        }
        assert_eq!(
            TdsTransport::connection_known_dead(&transport),
            expect_dead,
            "{label}: known_dead after Pending/drop"
        );
    }

    // 3. SMP `first_token` fatal prefix handed directly into `wait_for_attention_ack`
    //    followed by Pending + drop retires the shared connection before the
    //    loop's first `.await`.
    let (mut transport, mut server) = create_smp_network_transport(512).await;
    let mux = transport.smp_session_for_test().multiplexer();
    let template = transport.smp_transport_template();
    let sibling_session = mux.open_session().unwrap();
    let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
    let _ = read_peer_frame(&mut server).await.unwrap();
    let first_fatal = Tokens::Error(crate::token::tokens::ErrorToken {
        number: 50000,
        state: 1,
        severity: 20,
        message: "fatal".to_string(),
        server_name: String::new(),
        proc_name: String::new(),
        line_number: 1,
    });
    {
        let drain = transport.wait_for_attention_ack(
            &ParserContext::None(()),
            Some(first_fatal),
            Instant::now() + Duration::from_secs(5),
        );
        tokio::pin!(drain);
        let _ = futures::poll!(&mut drain);
    }
    assert!(TdsTransport::connection_known_dead(&transport));
    assert!(mux.is_dead());
    assert!(TdsTransport::connection_known_dead(&sibling));
    assert!(sibling.send(&tabular_packet(b"sib", true)).await.is_err());
}

/// Unread complete responses ending in `DONE_SRVERROR` (`SmpSettlement::Discard`
/// or `Close` after `FinReceived`) and unapplied `attention_settlement` tokens
/// holding `DONE_SRVERROR` or a class-20+ `ERROR` must retire the shared
/// `[MC-SMP]` connection across `settle_smp_session`, `discard_unread`, `Drop`,
/// `close_transport`, and `abort_transport`, while `DONE_ERROR` / class-16
/// controls keep siblings alive.
#[tokio::test(start_paused = true)]
async fn smp_discard_and_drop_retire_connection_on_unread_fatal_error() {
    use crate::token::tokens::{CurrentCommand, DoneToken, ErrorToken};

    let make_error_token = |severity: u8| ErrorToken {
        number: 50000,
        state: 1,
        severity,
        message: "probe".to_string(),
        server_name: String::new(),
        proc_name: String::new(),
        line_number: 1,
    };

    // 1. Unread EOM response in `tds_read_buffer`: Discard vs FinReceived +
    //    settle_smp_session / discard_unread / drop / close / abort.
    for action in [
        "settle_discard",
        "settle_fin_received",
        "direct_discard_unread",
        "drop_transport",
        "close_transport",
        "abort_transport",
    ] {
        for (label, status_bits, expect_retired) in [
            ("DONE_SRVERROR", 0x0102u16, true),
            ("control: DONE_ERROR", 0x0002u16, false),
        ] {
            let case = format!("{action} / {label}");
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            let template = transport.smp_transport_template();
            let sibling_session = mux.open_session().unwrap();
            let sibling_sid = sibling_session.sid();
            let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
            let (syn, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid), "{case}");

            transport
                .send(&tabular_packet(b"SELECT 5; RAISERROR", true))
                .await
                .unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();

            let reply = tabular_packet(
                &[b"first-result", &done_token(status_bits)[..]].concat(),
                true,
            );
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, reply.len(), 1, 8).unwrap(),
                &reply,
            )
            .await;
            timeout(Duration::from_secs(5), transport.read_tds_packet())
                .await
                .expect("complete EOM reply")
                .unwrap();
            assert!(transport.tds_read_buffer.end_of_message, "{case}");
            assert!(!transport.smp_response_owed(), "{case}");

            if action == "settle_fin_received" {
                write_smp_frame(&mut server, SmpHeader::fin(0, 1, 8), &[]).await;
                timeout(Duration::from_secs(5), async {
                    while !transport.smp_closed_by_server() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("peer FIN observed");
                assert_eq!(transport.smp_settlement(), SmpSettlement::Close, "{case}");
            } else {
                assert_eq!(transport.smp_settlement(), SmpSettlement::Discard, "{case}");
            }

            match action {
                "settle_discard" | "settle_fin_received" => {
                    let res = transport
                        .settle_smp_session(Instant::now() + Duration::from_secs(5))
                        .await;
                    if expect_retired || action == "settle_fin_received" {
                        assert!(
                            matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                            "{case}: {res:?}"
                        );
                        assert!(TdsTransport::connection_known_dead(&transport), "{case}");
                    } else {
                        res.unwrap_or_else(|e| panic!("{case}: {e:?}"));
                        assert_eq!(transport.smp_settlement(), SmpSettlement::Clean, "{case}");
                    }
                }
                "direct_discard_unread" => {
                    transport.discard_unread();
                    assert_eq!(
                        TdsTransport::connection_known_dead(&transport),
                        expect_retired,
                        "{case}"
                    );
                    assert_eq!(
                        transport.smp_settlement(),
                        if expect_retired {
                            SmpSettlement::Close
                        } else {
                            SmpSettlement::Clean
                        },
                        "{case}"
                    );
                }
                "drop_transport" => drop(transport),
                "close_transport" => {
                    let _ = transport.close_transport().await;
                }
                "abort_transport" => transport.abort_transport(),
                _ => unreachable!(),
            }

            assert_eq!(mux.is_dead(), expect_retired, "{case}: mux.is_dead");
            assert_eq!(
                TdsTransport::connection_known_dead(&sibling),
                expect_retired,
                "{case}: sibling cached liveness"
            );
            if expect_retired {
                assert!(
                    sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                    "{case}: sibling send must fail"
                );
            } else {
                let ping = tabular_packet(b"sib", true);
                sibling.send(&ping).await.expect(&case);
                loop {
                    let (hdr, body) = read_peer_frame(&mut server).await.expect(&case);
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                        assert_eq!(body, ping, "{case}");
                        break;
                    }
                }
            }
        }
    }

    // 2. Unapplied `attention_settlement` holding DONE(SRVERROR) or class-20 ERROR
    //    (vs class-16 + DONE(ERROR) control) across settle_smp_session,
    //    discard_unread, and drop.
    for action in [
        "settle_smp_session",
        "direct_discard_unread",
        "drop_transport",
    ] {
        for (label, tokens, expect_retired) in [
            (
                "attention_settlement DONE(ATTN | SRVERROR)",
                vec![Tokens::Done(DoneToken {
                    status: DoneStatus::ATTN | DoneStatus::SERVER_ERROR,
                    cur_cmd: CurrentCommand::None,
                    row_count: 0,
                })],
                true,
            ),
            (
                "attention_settlement fatal ERROR (class 20)",
                vec![
                    Tokens::Error(make_error_token(20)),
                    Tokens::Done(DoneToken {
                        status: DoneStatus::ATTN | DoneStatus::ERROR,
                        cur_cmd: CurrentCommand::None,
                        row_count: 0,
                    }),
                ],
                true,
            ),
            (
                "control: attention_settlement class 16 + DONE(ATTN | ERROR)",
                vec![
                    Tokens::Error(make_error_token(16)),
                    Tokens::Done(DoneToken {
                        status: DoneStatus::ATTN | DoneStatus::ERROR,
                        cur_cmd: CurrentCommand::None,
                        row_count: 0,
                    }),
                ],
                false,
            ),
        ] {
            let case = format!("{action} / {label}");
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            let template = transport.smp_transport_template();
            let sibling_session = mux.open_session().unwrap();
            let sibling_sid = sibling_session.sid();
            let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
            let (syn, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid), "{case}");

            transport.attention_settlement = Some(Box::new(AttentionSettlement {
                tokens,
                overflowed: false,
                ..Default::default()
            }));
            assert_eq!(transport.smp_settlement(), SmpSettlement::Discard, "{case}");

            match action {
                "settle_smp_session" => {
                    let res = transport
                        .settle_smp_session(Instant::now() + Duration::from_secs(5))
                        .await;
                    assert_eq!(res.is_err(), expect_retired, "{case}: {res:?}");
                }
                "direct_discard_unread" => transport.discard_unread(),
                "drop_transport" => drop(transport),
                _ => unreachable!(),
            }

            assert_eq!(mux.is_dead(), expect_retired, "{case}: mux.is_dead");
            assert_eq!(
                TdsTransport::connection_known_dead(&sibling),
                expect_retired,
                "{case}: sibling cached liveness"
            );
            if expect_retired {
                assert!(
                    sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                    "{case}: sibling send must fail"
                );
            } else {
                let ping = tabular_packet(b"sib", true);
                sibling.send(&ping).await.expect(&case);
                loop {
                    let (hdr, body) = read_peer_frame(&mut server).await.expect(&case);
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                        assert_eq!(body, ping, "{case}");
                        break;
                    }
                }
            }
        }
    }

    // 3. Unframed fatal response sitting in the `[MC-SMP]` receive queue
    //    behind `SMUX_FIN` (`FinReceived`, before `read_tds_packet` copies it
    //    into `tds_read_buffer`) across settle, discard, drop, close, abort,
    //    and interrupted read cancellation.
    let srverr_done = done_token(0x0102);
    let err_done = done_token(0x0002);
    struct FinQueueCase {
        label: &'static str,
        pre_read: Option<Vec<u8>>,
        frames: Vec<Vec<u8>>,
        expect_retired: bool,
    }
    let split_pkt = tabular_packet(&[b"err-body", &srverr_done[..]].concat(), true);
    let (split_a, split_b) = split_pkt.split_at(12);
    // Single oversized SMP DATA frame carrying three TDS packets on a 512-byte
    // transport (`working_buffer` = 1024 B): after framing packet 1 (512 B),
    // packet 2 (500 B) and the first 12 bytes of packet 3 (25 B, EOM
    // `DONE_SRVERROR`) fill `tds_read_buffer.pending_bytes`, while packet 3's
    // remaining 13 bytes spill into `smp.pending`.
    let big_p1 = tabular_packet(&[0x55u8; 504], false);
    let big_p2 = tabular_packet(&[0x66u8; 492], false);
    let big_p3 = tabular_packet(&[b"tail", &srverr_done[..]].concat(), true);
    let combined_three_packets = [&big_p1[..], &big_p2[..], &big_p3[..]].concat();
    assert!(combined_three_packets.len() > 1024);
    // Same layout with packet 2 sized to 509 B (512 + 509 = 1021 B) so the
    // first 3 bytes of packet 3's 8-byte TDS header sit in `pending_bytes` and
    // the remaining 5 header bytes + payload spill into `smp.pending`.
    let big_p2_hdr_split = tabular_packet(&[0x66u8; 501], false);
    let combined_header_split = [&big_p1[..], &big_p2_hdr_split[..], &big_p3[..]].concat();
    assert_eq!(big_p1.len() + big_p2_hdr_split.len(), 1021);
    let malformed_pkt = vec![0x01, 0x01, 0x00, 0x08, 0, 0, 0, 0];
    let fin_cases = [
        FinQueueCase {
            label: "single queued EOM DONE_SRVERROR + FIN",
            pre_read: None,
            frames: vec![tabular_packet(&[b"fatal", &srverr_done[..]].concat(), true)],
            expect_retired: true,
        },
        FinQueueCase {
            label: "queued EOM DONE_SRVERROR followed by trailing frame + FIN",
            pre_read: None,
            frames: vec![
                tabular_packet(&[b"fatal", &srverr_done[..]].concat(), true),
                tabular_packet(&err_done, true),
            ],
            expect_retired: true,
        },
        FinQueueCase {
            label: "DONE_SRVERROR split across two SMP DATA frames + FIN",
            pre_read: None,
            frames: vec![split_a.to_vec(), split_b.to_vec()],
            expect_retired: true,
        },
        FinQueueCase {
            label: "DONE_SRVERROR split across framed non-EOM buffer and queued EOM + FIN",
            pre_read: Some(tabular_packet(
                &[b"row".as_slice(), &srverr_done[..5]].concat(),
                false,
            )),
            frames: vec![tabular_packet(&srverr_done[5..], true)],
            expect_retired: true,
        },
        FinQueueCase {
            label: "DONE_SRVERROR across pending_bytes + smp.pending + FIN",
            pre_read: Some(combined_three_packets),
            frames: vec![],
            expect_retired: true,
        },
        FinQueueCase {
            label: "DONE_SRVERROR TDS header split across pending_bytes + smp.pending + FIN",
            pre_read: Some(combined_header_split),
            frames: vec![],
            expect_retired: true,
        },
        FinQueueCase {
            label: "DONE_SRVERROR in non-EOM packet followed by empty EOM + FIN",
            pre_read: None,
            frames: vec![
                tabular_packet(&[b"row".as_slice(), &srverr_done[..]].concat(), false),
                tabular_packet(&[], true),
            ],
            expect_retired: true,
        },
        FinQueueCase {
            label: "control: queued EOM DONE_ERROR + FIN spares siblings",
            pre_read: None,
            frames: vec![tabular_packet(&[b"nonfatal", &err_done[..]].concat(), true)],
            expect_retired: false,
        },
        FinQueueCase {
            label: "control: truncated queued packet + FIN spares siblings",
            pre_read: None,
            frames: vec![split_a.to_vec()],
            expect_retired: false,
        },
        FinQueueCase {
            label: "control: malformed non-tabular packet stops scan before trailing frame + FIN",
            pre_read: None,
            frames: vec![
                malformed_pkt,
                tabular_packet(&[b"after-malformed", &srverr_done[..]].concat(), true),
            ],
            expect_retired: false,
        },
    ];

    for action in [
        "settle_smp_session",
        "direct_discard_unread",
        "drop_transport",
        "close_transport",
        "abort_transport",
        "cancel_read",
    ] {
        for FinQueueCase {
            label,
            pre_read,
            frames,
            expect_retired,
        } in &fin_cases
        {
            let case = format!("fin_queue/{action} / {label}");
            let (mut transport, mut server) = create_smp_network_transport(512).await;
            let mux = transport.smp_session_for_test().multiplexer();
            let template = transport.smp_transport_template();
            let sibling_session = mux.open_session().unwrap();
            let sibling_sid = sibling_session.sid();
            let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
            let (syn, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, sibling_sid), "{case}");

            transport
                .send(&tabular_packet(b"SELECT 5; RAISERROR", true))
                .await
                .unwrap();
            let _ = read_peer_frame(&mut server).await.unwrap();

            let mut seq = 1u32;
            if let Some(first_pkt) = pre_read {
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, first_pkt.len(), seq, 8).unwrap(),
                    first_pkt,
                )
                .await;
                seq += 1;
                timeout(Duration::from_secs(5), transport.read_tds_packet())
                    .await
                    .expect("pre-read non-EOM")
                    .unwrap();
            }

            for frame in frames {
                write_smp_frame(
                    &mut server,
                    SmpHeader::data(0, frame.len(), seq, 8).unwrap(),
                    frame,
                )
                .await;
                seq += 1;
            }
            write_smp_frame(&mut server, SmpHeader::fin(0, seq - 1, 8), &[]).await;
            timeout(Duration::from_secs(5), async {
                while !transport.smp_closed_by_server() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("peer FIN observed");

            match action {
                "settle_smp_session" => {
                    let res = transport
                        .settle_smp_session(Instant::now() + Duration::from_secs(5))
                        .await;
                    assert!(
                        matches!(res, Err(crate::error::Error::ConnectionClosed(_))),
                        "{case}: {res:?}"
                    );
                }
                "direct_discard_unread" => transport.discard_unread(),
                "drop_transport" => drop(transport),
                "close_transport" => {
                    let _ = transport.close_transport().await;
                }
                "abort_transport" => transport.abort_transport(),
                "cancel_read" => {
                    let cancel = CancelHandle::new();
                    cancel.cancel();
                    let res = transport
                        .receive_token(&ParserContext::None(()), None, Some(&cancel))
                        .await;
                    assert!(
                        matches!(res, Err(crate::error::Error::OperationCancelledError(_))),
                        "{case}: {res:?}"
                    );
                }
                _ => unreachable!(),
            }

            assert_eq!(mux.is_dead(), *expect_retired, "{case}: mux.is_dead");
            assert_eq!(
                TdsTransport::connection_known_dead(&sibling),
                *expect_retired,
                "{case}: sibling cached liveness"
            );
            if *expect_retired {
                assert!(
                    sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                    "{case}: sibling send must fail"
                );
            } else {
                let ping = tabular_packet(b"sib", true);
                sibling.send(&ping).await.expect(&case);
                loop {
                    let (hdr, body) = read_peer_frame(&mut server).await.expect(&case);
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                        assert_eq!(body, ping, "{case}");
                        break;
                    }
                }
            }
        }
    }
}

/// On `[MC-SMP]`, both a class-20+ `ERROR` token (`record_error_token`) and a
/// `DONE_SRVERROR` token (`retire_on_server_error_done`) must retire the shared
/// physical connection immediately via `mark_connection_broken()` even when EOM
/// has already been framed, whereas a class-16 `ERROR` + `DONE_ERROR` leaves
/// the shared connection and sibling sessions alive.
#[tokio::test(start_paused = true)]
async fn tds_client_fatal_error_and_server_error_done_retire_shared_smp_connection() {
    use crate::connection::execution_context::ExecutionContext;
    use crate::connection::tds_client::TdsClient;
    use crate::connection::transport::any_transport::AnyTransport;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;

    // Minimal ERROR token (MS-TDS 2.2.7.10): Msg 50000, State 1, given severity.
    let error_bytes = |severity: u8| -> [u8; 17] {
        [
            0xAA, 0x0E, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, severity, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ]
    };

    for (label, tokens_payload, expect_retired) in [
        (
            "class-20 ERROR + DONE_ERROR (after EOM)",
            [&error_bytes(20)[..], &done_token(0x0002)].concat(),
            true,
        ),
        (
            "class-16 ERROR + DONE_SRVERROR (after EOM)",
            [&error_bytes(16)[..], &done_token(0x0100)].concat(),
            true,
        ),
        (
            "class-16 ERROR + DONEINPROC(ERROR) + DONEPROC(ERROR | SRVERROR) (after EOM)",
            [
                &error_bytes(16)[..],
                &done_of(TokenType::DoneInProc, 0x0002),
                &done_of(TokenType::DoneProc, 0x0102),
            ]
            .concat(),
            true,
        ),
        (
            "control: class-16 ERROR + DONE_ERROR",
            [&error_bytes(16)[..], &done_token(0x0002)].concat(),
            false,
        ),
        (
            "control: class-16 ERROR + DONEINPROC(ERROR) + DONEPROC(FINAL) drains cleanly",
            [
                &error_bytes(16)[..],
                &done_of(TokenType::DoneInProc, 0x0002),
                &done_of(TokenType::DoneProc, 0x0000),
            ]
            .concat(),
            false,
        ),
    ] {
        let (transport, mut server) = create_smp_network_transport(512).await;
        let mux = transport.smp_session_for_test().multiplexer();
        let template = transport.smp_transport_template();
        let sibling_session = mux.open_session().unwrap();
        let sibling_sid = sibling_session.sid();
        let mut sibling = NetworkTransport::from_smp_session(sibling_session, &template);
        let (syn, _) = read_peer_frame(&mut server).await.unwrap();
        assert_eq!(
            (syn.flags, syn.sid),
            (SmpFlags::Syn, sibling_sid),
            "{label}"
        );

        let mut client = TdsClient::new(
            AnyTransport::network(transport),
            create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            ClientContext::default(),
            Vec::new(),
        );

        let reply = tabular_packet(&tokens_payload, true);
        let server_task = tokio::spawn(async move {
            let (req_hdr, _) = read_peer_frame(&mut server).await.unwrap();
            assert_eq!((req_hdr.flags, req_hdr.sid), (SmpFlags::Data, 0));
            write_smp_frame(
                &mut server,
                SmpHeader::data(0, reply.len(), 1, 8).unwrap(),
                &reply,
            )
            .await;
            server
        });

        let err = client
            .execute("SELECT 1".to_string(), ())
            .await
            .expect_err(label);
        assert!(
            matches!(err, crate::error::Error::SqlServerError { .. }),
            "{label}: expected SqlServerError, got {err:?}"
        );
        let mut server = server_task.await.unwrap();

        assert_eq!(client.is_connection_dead(), expect_retired, "{label}");
        assert_eq!(mux.is_dead(), expect_retired, "{label}: mux.is_dead");
        assert_eq!(
            TdsTransport::connection_known_dead(&sibling),
            expect_retired,
            "{label}: sibling cached liveness"
        );
        if expect_retired {
            assert!(
                sibling.send(&tabular_packet(b"sib", true)).await.is_err(),
                "{label}: sibling send must fail immediately"
            );
        } else {
            assert_eq!(
                client.transport.as_network().unwrap().smp_settlement(),
                SmpSettlement::Clean,
                "{label}: non-fatal statement error must drain to ending DONE and leave SMP Clean"
            );
            let ping = tabular_packet(b"sib", true);
            sibling.send(&ping).await.expect(label);
            loop {
                let (hdr, body) = read_peer_frame(&mut server).await.expect(label);
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    assert_eq!(body, ping, "{label}");
                    break;
                }
            }
        }
    }
}
