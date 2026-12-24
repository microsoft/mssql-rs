// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::protocol::{
    MAX_PACKET_SIZE, PACKET_HEADER_SIZE, PacketHeader, PacketType, ProtocolError, TM_BEGIN_XACT,
    TM_COMMIT_XACT, TM_ROLLBACK_XACT, TM_SAVE_XACT, build_query_results,
};
use crate::query_response::{ATTENTION_DELAY_KEY, QueryRegistry};

use super::codec::*;
use super::dispatch::requires_full_packets;
use super::engine::*;
use crate::protocol::test_oracle::{message_payload, token_names};
use crate::query_response::{
    ColumnDefinition, ColumnValue, InfoMessage, QueryResponse, Row, SqlDataType,
    TM_BEGIN_COMPLETION_DELAY_KEY, TM_BEGIN_DELAY_KEY, TM_COMMIT_DELAY_KEY, TM_INFO_KEY,
    TM_ROLLBACK_DELAY_KEY,
};

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, hdr: SmpHeader, payload: &[u8]) {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    hdr.encode(&mut raw);
    w.write_all(&raw).await.unwrap();
    if !payload.is_empty() {
        w.write_all(payload).await.unwrap();
    }
    w.flush().await.unwrap();
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> (SmpHeader, Vec<u8>) {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    r.read_exact(&mut raw).await.unwrap();
    let hdr = SmpHeader::decode(&raw).unwrap();
    let mut body = vec![0u8; hdr.payload_len()];
    if !body.is_empty() {
        r.read_exact(&mut body).await.unwrap();
    }
    (hdr, body)
}

fn build_sql_batch_packet(sql: &str) -> BytesMut {
    let mut body = BytesMut::new();
    // ALL_HEADERS: total_len=22, hdr_len=18, hdr_type=2, tx_desc=0, outstanding=1
    body.extend_from_slice(&22u32.to_le_bytes());
    body.extend_from_slice(&18u32.to_le_bytes());
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    for ch in sql.encode_utf16() {
        body.extend_from_slice(&ch.to_le_bytes());
    }
    let total = (PACKET_HEADER_SIZE + body.len()) as u16;
    let mut pkt = BytesMut::with_capacity(total as usize);
    PacketHeader::new(PacketType::SqlBatch, total, 1).write(&mut pkt);
    pkt.extend_from_slice(&body);
    pkt
}

#[tokio::test]
async fn syn_establishes_session_and_fin_handshake_recycles_sid() {
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails {
            mars_negotiated: true,
            ..Default::default()
        };
        let mut tx = Vec::new();
        let mut tm = Vec::new();
        run_smp_connection(
            server_io,
            registry,
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await
        .unwrap();
        details
    });

    // Open SID 0, send FIN, expect server FIN echo, then reuse SID 0!
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    write_frame(&mut client_io, SmpHeader::fin(0, 0, 4), &[]).await;
    let (fin_reply, _) = read_frame(&mut client_io).await;
    assert_eq!(fin_reply, SmpHeader::fin(0, 0, 4));

    // Reuse recycled SID 0
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    write_frame(&mut client_io, SmpHeader::fin(0, 0, 4), &[]).await;
    let (fin_reply2, _) = read_frame(&mut client_io).await;
    assert_eq!(fin_reply2, SmpHeader::fin(0, 0, 4));

    drop(client_io);
    let details = server_task.await.unwrap();
    assert_eq!(details.smp_syn_count, 2);
    assert_eq!(details.smp_fin_count, 2);
    assert_eq!(details.opened_sids, vec![0, 0]);
}

#[tokio::test]
async fn concurrent_sids_interleave_multi_packet_responses() {
    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    {
        let mut reg = registry.lock().await;
        let cols = vec![ColumnDefinition::new("id", SqlDataType::Int)];
        let rows: Vec<Row> = (0..40)
            .map(|i| Row::new(vec![ColumnValue::Int(i)]))
            .collect();
        reg.register("SELECT A", QueryResponse::new(cols.clone(), rows.clone()));
        reg.register("SELECT B", QueryResponse::new(cols, rows));
    }

    // Force small 32-byte SMP DATA chunks so each response spans > 4 SMP frames!
    let cfg = SmpMockConfig {
        split_smp_data_chunk_size: Some(32),
        ..Default::default()
    };
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails {
            mars_negotiated: true,
            ..Default::default()
        };
        let mut tx = Vec::new();
        let mut tm = Vec::new();
        run_smp_connection(
            server_io,
            registry,
            cfg,
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await
        .unwrap();
        details
    });

    // Open SID 0 and SID 1 simultaneously and send both batches.
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
    let batch_a = build_sql_batch_packet("SELECT A");
    let batch_b = build_sql_batch_packet("SELECT B");
    write_frame(
        &mut client_io,
        SmpHeader::data(0, batch_a.len(), 1, 4),
        &batch_a,
    )
    .await;
    write_frame(
        &mut client_io,
        SmpHeader::data(1, batch_b.len(), 1, 4),
        &batch_b,
    )
    .await;

    // Read frames interleaved from both SIDs, sending ACKs to advance windows past 4.
    let mut s0_frames = 0u32;
    let mut s1_frames = 0u32;
    let mut s0_bytes = Vec::new();
    let mut s1_bytes = Vec::new();

    // Read until both SIDs deliver a complete TDS packet (header length satisfied).
    let is_complete_tds = |buf: &[u8]| -> bool {
        if buf.len() < PACKET_HEADER_SIZE {
            return false;
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        buf.len() >= len
    };

    while !is_complete_tds(&s0_bytes) || !is_complete_tds(&s1_bytes) {
        let (hdr, body) = read_frame(&mut client_io).await;
        assert_eq!(hdr.flags, SmpFlags::Data);
        if hdr.sid == 0 {
            s0_frames += 1;
            assert_eq!(hdr.seqnum, s0_frames);
            s0_bytes.extend_from_slice(&body);
            if s0_frames.is_multiple_of(2) {
                write_frame(&mut client_io, SmpHeader::ack(0, 1, s0_frames + 4), &[]).await;
            }
        } else {
            assert_eq!(hdr.sid, 1);
            s1_frames += 1;
            assert_eq!(hdr.seqnum, s1_frames);
            s1_bytes.extend_from_slice(&body);
            if s1_frames.is_multiple_of(2) {
                write_frame(&mut client_io, SmpHeader::ack(1, 1, s1_frames + 4), &[]).await;
            }
        }
    }
    assert!(
        s0_frames > 4,
        "expected >4 SMP frames on SID 0, got {s0_frames}"
    );
    assert!(
        s1_frames > 4,
        "expected >4 SMP frames on SID 1, got {s1_frames}"
    );

    drop(client_io);
    let details = server_task.await.unwrap();
    assert_eq!(details.smp_syn_count, 2);
}

#[tokio::test]
async fn rejects_unknown_sid_and_bad_seq() {
    let (mut client_io, server_io) = tokio::io::duplex(16 * 1024);
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let mut tx = Vec::new();
        let mut tm = Vec::new();
        run_smp_connection(
            server_io,
            registry,
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await
    });

    write_frame(&mut client_io, SmpHeader::data(99, 1, 1, 4), b"x").await;
    assert!(matches!(
        server_task.await.unwrap(),
        Err(ProtocolError::Protocol(_))
    ));
}

type MockOutcome = (Result<(), ProtocolError>, SmpConnectionDetails);

fn spawn_mock(
    config: SmpMockConfig,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<MockOutcome>,
) {
    spawn_mock_with(config, Arc::new(Mutex::new(QueryRegistry::new())))
}

fn spawn_mock_with(
    config: SmpMockConfig,
    registry: Arc<Mutex<QueryRegistry>>,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<MockOutcome>,
) {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let mut tx = Vec::new();
        let mut tm = Vec::new();
        let result = run_smp_connection(
            server_io,
            registry,
            config,
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await;
        (result, details)
    });
    (client_io, server_task)
}

fn tds_packet(packet_type: u8, status: u8, body: &[u8]) -> Vec<u8> {
    let length = (PACKET_HEADER_SIZE + body.len()) as u16;
    let mut packet = vec![packet_type, status];
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 1, 0]);
    packet.extend_from_slice(body);
    packet
}

/// Next non-ACK frame; the mock ACKs every second `DATA` frame it receives.
async fn read_frame_within<R: AsyncRead + Unpin>(r: &mut R) -> (SmpHeader, Vec<u8>) {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), read_frame(r))
            .await
            .expect("mock answered within 5 s");
        if frame.0.flags != SmpFlags::Ack {
            return frame;
        }
    }
}

/// The client stays open, so the mock's own writes cannot fail first.
async fn single_violation(
    client_io: tokio::io::DuplexStream,
    server_task: tokio::task::JoinHandle<MockOutcome>,
) -> String {
    let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("mock closed the connection")
        .unwrap();
    drop(client_io);
    assert!(
        matches!(result, Err(ProtocolError::Protocol(_))),
        "{result:?}"
    );
    assert_eq!(details.protocol_violations.len(), 1, "{details:?}");
    details.protocol_violations[0].clone()
}

#[tokio::test]
async fn syn_skipping_ahead_of_the_next_new_sid_is_rejected() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    for sid in [0, 1, 3] {
        write_frame(&mut client_io, SmpHeader::syn(sid, 4), &[]).await;
    }
    let violation = single_violation(client_io, server_task).await;
    assert!(
        violation.contains("SID 3 skips ahead of the next new SID 2"),
        "{violation}"
    );
}

#[tokio::test]
async fn attention_in_the_middle_of_a_request_is_rejected() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let partial = tds_packet(0x01, 0x00, &[0; MAX_PACKET_SIZE - PACKET_HEADER_SIZE]);
    let attention = tds_packet(0x06, 0x01, &[]);
    write_frame(
        &mut client_io,
        SmpHeader::data(0, partial.len(), 1, 4),
        &partial,
    )
    .await;
    write_frame(
        &mut client_io,
        SmpHeader::data(0, attention.len(), 2, 4),
        &attention,
    )
    .await;
    let violation = single_violation(client_io, server_task).await;
    assert!(violation.contains("MS-TDS 2.2.1.7"), "{violation}");
}

#[tokio::test]
async fn unknown_packet_type_is_rejected_instead_of_stalling_the_sid() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let unknown = tds_packet(0x7F, 0x01, &[]);
    write_frame(
        &mut client_io,
        SmpHeader::data(0, unknown.len(), 1, 4),
        &unknown,
    )
    .await;
    let violation = single_violation(client_io, server_task).await;
    assert!(violation.contains("Unsupported TDS packet"), "{violation}");
}

#[tokio::test]
async fn packet_shorter_than_its_header_is_rejected() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let short = [0x01, 0x01, 0x00, 0x04, 0, 0, 1, 0];
    write_frame(
        &mut client_io,
        SmpHeader::data(0, short.len(), 1, 4),
        &short,
    )
    .await;
    let violation = single_violation(client_io, server_task).await;
    assert!(violation.contains("length 4"), "{violation}");
}

/// Each client frame the mock accepts is published through `on_update`
/// before the mock waits for the next one, so a test sees it on an
/// otherwise idle connection.
#[tokio::test]
async fn every_accepted_client_frame_is_published() {
    let published = Arc::new(std::sync::Mutex::new(Vec::<SmpConnectionDetails>::new()));
    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    let snapshots = Arc::clone(&published);
    let _server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let (mut tx, mut tm) = (Vec::new(), Vec::new());
        run_smp_connection(
            server_io,
            Arc::new(Mutex::new(QueryRegistry::new())),
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            move |details, _, _| {
                snapshots.lock().unwrap().push(details.clone());
                async {}
            },
        )
        .await
    });
    let batch = build_sql_batch_packet("SELECT 1");
    type Shows = fn(&SmpConnectionDetails) -> bool;
    let frames: [(&str, Vec<u8>, Shows); 4] = [
        ("SYN", frame_bytes(SmpHeader::syn(0, 4), &[]), |details| {
            details.opened_sids == [0]
        }),
        (
            "DATA",
            frame_bytes(SmpHeader::data(0, batch.len(), 1, 4), &batch),
            |details| details.tds_packets.len() == 1,
        ),
        (
            "ACK",
            frame_bytes(SmpHeader::ack(0, 1, 5), &[]),
            |details| details.client_acks == [(0, 1, 5)],
        ),
        (
            "FIN",
            frame_bytes(SmpHeader::fin(0, 1, 5), &[]),
            |details| details.fin_sids == [0],
        ),
    ];
    for (frame, bytes, shows) in frames {
        client_io.write_all(&bytes).await.unwrap();
        let mut seen = false;
        for _ in 0..100 {
            if published.lock().unwrap().last().is_some_and(shows) {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            seen,
            "{frame} unpublished: {:?}",
            published.lock().unwrap().last()
        );
    }
}

/// A client `FIN` and any FIN-time violation are published to the snapshot
/// before the mock writes its `FIN` reply, so a caller inspecting telemetry
/// right after receiving the `FIN` handshake already sees them.
#[tokio::test]
async fn a_client_fin_is_published_before_its_fin_reply_is_written() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct SnapshotOnFinWrite {
        inner: tokio::io::DuplexStream,
        published: Arc<std::sync::Mutex<Vec<SmpConnectionDetails>>>,
        at_fin_reply: Arc<std::sync::Mutex<Option<Option<SmpConnectionDetails>>>>,
    }

    impl AsyncRead for SnapshotOnFinWrite {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for SnapshotOnFinWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.len() >= 2 && buf[0] == 0x53 && buf[1] == SmpFlags::Fin as u8 {
                let latest = self.published.lock().unwrap().last().cloned();
                *self.at_fin_reply.lock().unwrap() = Some(latest);
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let published = Arc::new(std::sync::Mutex::new(Vec::<SmpConnectionDetails>::new()));
    let at_fin_reply = Arc::new(std::sync::Mutex::new(None));
    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    let io = SnapshotOnFinWrite {
        inner: server_io,
        published: Arc::clone(&published),
        at_fin_reply: Arc::clone(&at_fin_reply),
    };
    let snapshots = Arc::clone(&published);
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let (mut tx, mut tm) = (Vec::new(), Vec::new());
        run_smp_connection(
            io,
            Arc::new(Mutex::new(QueryRegistry::new())),
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            move |details, _, _| {
                snapshots.lock().unwrap().push(details.clone());
                async {}
            },
        )
        .await
    });

    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    // SEQNUM 1 != last DATA SEQNUM 0 triggers a tolerated FIN-time violation
    // while still eliciting the mock's FIN reply.
    write_frame(&mut client_io, SmpHeader::fin(0, 1, 4), &[]).await;
    let (reply, body) = read_frame_within(&mut client_io).await;
    assert_eq!(reply.flags, SmpFlags::Fin);
    assert!(body.is_empty());
    drop(client_io);
    server_task.await.unwrap().unwrap();

    let snapshot = at_fin_reply
        .lock()
        .unwrap()
        .take()
        .expect("the mock wrote a FIN reply")
        .expect("a snapshot was published before the FIN reply");
    assert_eq!(snapshot.smp_fin_count, 1);
    assert_eq!(snapshot.fin_sids, [0]);
    assert!(
        matches!(
            &snapshot.protocol_violations[..],
            [only] if only.contains("SMP FIN SEQNUM 1 on SID 0")
        ),
        "{:?}",
        snapshot.protocol_violations
    );
}

/// Builds a valid `MS-TDS 2.2.6.1` `BulkLoadBCP` token stream with one `INT4`
/// column named `"id"`, one `ROW` (`0xD1`) per value in `rows`, and a 9-byte
/// client BCP `DONE` (`0xFD`) token.
fn valid_bulk_load_stream(rows: &[i32]) -> Vec<u8> {
    let mut stream = vec![
        0x81, // COLMETADATA
        1, 0, // 1 column
        0, 0, 0, 0, // UserType
        0x08, 0x00, // Flags (updatable, non-null)
        0x38, // INT4
        2, b'i', 0, b'd', 0, // ColName "id" (B_VARCHAR)
    ];
    for &value in rows {
        stream.push(0xD1); // ROW
        stream.extend_from_slice(&value.to_le_bytes());
    }
    // 9-byte client BCP DONE (Status=0, CurCmd=0, RowCount=0 u32).
    stream.extend_from_slice(&[0xFD, 0, 0, 0, 0, 0, 0, 0, 0]);
    stream
}

#[tokio::test]
async fn bulk_load_message_is_answered_with_done() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let payload = valid_bulk_load_stream(&[10, 20]);
    let (head, tail) = payload.split_at(payload.len() / 2);
    let first = tds_packet(0x07, 0x00, head);
    let last = tds_packet(0x07, 0x01, tail);
    write_frame(
        &mut client_io,
        SmpHeader::data(0, first.len(), 1, 4),
        &first,
    )
    .await;
    write_frame(&mut client_io, SmpHeader::data(0, last.len(), 2, 4), &last).await;

    let (hdr, body) = read_frame_within(&mut client_io).await;
    assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, 0));
    assert_eq!(body[0], PacketType::TabularResult as u8);
    assert_eq!(
        &body[PACKET_HEADER_SIZE..],
        &[0xFD, 0x10, 0x00, 0xC1, 0x00, 2, 0, 0, 0, 0, 0, 0, 0],
        "DONE_COUNT must report the 2 validated rows"
    );

    drop(client_io);
    let (result, details) = server_task.await.unwrap();
    result.unwrap();
    let statuses: Vec<_> = details
        .tds_packets
        .iter()
        .map(|p| (p.packet_type, p.status))
        .collect();
    assert_eq!(statuses, vec![(0x07, 0x00), (0x07, 0x01)]);
}

#[tokio::test]
async fn telemetry_records_packets_windows_and_acks() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 7), &[]).await;
    let mut batch = build_sql_batch_packet("SELECT 1");
    batch[1] = 0x09; // EOM | RESETCONNECTION
    write_frame(
        &mut client_io,
        SmpHeader::data(0, batch.len(), 1, 7),
        &batch,
    )
    .await;
    let (hdr, _) = read_frame_within(&mut client_io).await;
    assert_eq!((hdr.flags, hdr.seqnum), (SmpFlags::Data, 1));
    write_frame(&mut client_io, SmpHeader::ack(0, 1, 8), &[]).await;
    drop(client_io);

    let (result, details) = server_task.await.unwrap();
    result.unwrap();
    assert_eq!(details.syn_windows, vec![(0, 7)]);
    assert_eq!(details.client_acks, vec![(0, 1, 8)]);
    assert_eq!(
        details.tds_packets,
        vec![SmpTdsPacketRecord {
            sid: 0,
            packet_type: 0x01,
            status: 0x09,
            length: batch.len() as u16,
            transaction_descriptor: Some((0, 1)),
        }]
    );
    assert_eq!(details.reset_connection_count, 1);
    assert!(details.protocol_violations.is_empty());
}

/// A request's transaction descriptor is the one in the ALL_HEADERS that
/// opens its message (MS-TDS 2.2.5.3), not one a later packet's data
/// happens to spell.
#[tokio::test]
async fn only_a_requests_first_packet_records_its_transaction_descriptor() {
    let mut lookalike = 22u32.to_le_bytes().to_vec();
    lookalike.extend_from_slice(&18u32.to_le_bytes());
    lookalike.extend_from_slice(&2u16.to_le_bytes());
    lookalike.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    lookalike.extend_from_slice(&1u32.to_le_bytes());
    // The first packet of a batch in two is full (MS-TDS 2.2.3.1.3).
    let text_units = (MAX_PACKET_SIZE - PACKET_HEADER_SIZE - 22) / 2;
    let text = format!("SELECT 1{}", " ".repeat(text_units - 8));
    let mut body = build_sql_batch_packet(&text)[PACKET_HEADER_SIZE..].to_vec();
    body.extend_from_slice(&lookalike);
    let (head, tail) = body.split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);
    let packets = [tds_packet(0x01, 0x00, head), tds_packet(0x01, 0x01, tail)];

    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    for (seq, packet) in (1..).zip(&packets) {
        let hdr = SmpHeader::data(0, packet.len(), seq, 4);
        write_frame(&mut client_io, hdr, packet).await;
    }
    message_on(&mut client_io, 0).await;
    drop(client_io);

    let (result, details) = server_task.await.unwrap();
    result.unwrap();
    let descriptors: Vec<_> = details
        .tds_packets
        .iter()
        .map(|packet| (packet.length, packet.transaction_descriptor))
        .collect();
    assert_eq!(
        descriptors,
        [(MAX_PACKET_SIZE as u16, Some((0, 1))), (30, None)]
    );
    assert!(details.protocol_violations.is_empty());
}

#[tokio::test]
async fn fin_while_a_request_is_active_is_recorded() {
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    let batch = build_sql_batch_packet("SELECT 1");
    // SID 0: its request completes before the FIN.
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    write_frame(
        &mut client_io,
        SmpHeader::data(0, batch.len(), 1, 4),
        &batch,
    )
    .await;
    assert_eq!(
        read_frame_within(&mut client_io).await.0.flags,
        SmpFlags::Data
    );
    write_frame(&mut client_io, SmpHeader::fin(0, 1, 5), &[]).await;
    assert_eq!(
        read_frame_within(&mut client_io).await.0.flags,
        SmpFlags::Fin
    );
    // SID 1: the server holds part of a message.
    write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
    let partial = tds_packet(0x01, 0x00, &[0; 8]);
    write_frame(
        &mut client_io,
        SmpHeader::data(1, partial.len(), 1, 4),
        &partial,
    )
    .await;
    write_frame(&mut client_io, SmpHeader::fin(1, 1, 4), &[]).await;
    let (reply, _) = read_frame_within(&mut client_io).await;
    assert_eq!((reply.flags, reply.sid), (SmpFlags::Fin, 1));
    // SIDs 2 and 3: the server holds part of a packet, cut after its header
    // and inside its body.
    for (sid, cut) in [(2, PACKET_HEADER_SIZE), (3, PACKET_HEADER_SIZE + 4)] {
        write_frame(&mut client_io, SmpHeader::syn(sid, 4), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(sid, cut, 1, 4),
            &batch[..cut],
        )
        .await;
        write_frame(&mut client_io, SmpHeader::fin(sid, 1, 4), &[]).await;
        let (reply, _) = read_frame_within(&mut client_io).await;
        assert_eq!((reply.flags, reply.sid), (SmpFlags::Fin, sid));
    }

    drop(client_io);
    let (result, details) = server_task.await.unwrap();
    result.unwrap();
    assert_eq!(details.fin_sids, vec![0, 1, 2, 3]);
    assert_eq!(details.fins_on_active_requests, vec![1, 2, 3]);
}

#[tokio::test]
async fn client_fin_after_server_fin_is_not_echoed() {
    // MC-SMP 3.1.5.1.3: a FIN received in FIN SENT closes the session silently.
    let cfg = SmpMockConfig {
        server_fin_after_response_on_sid: Some(0),
        ..Default::default()
    };
    let (mut client_io, server_task) = spawn_mock(cfg);
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let batch = build_sql_batch_packet("SELECT 1");
    write_frame(
        &mut client_io,
        SmpHeader::data(0, batch.len(), 1, 4),
        &batch,
    )
    .await;
    assert_eq!(
        read_frame_within(&mut client_io).await.0.flags,
        SmpFlags::Data
    );
    assert_eq!(
        read_frame_within(&mut client_io).await.0.flags,
        SmpFlags::Fin
    );
    write_frame(&mut client_io, SmpHeader::fin(0, 1, 5), &[]).await;

    // The next frame is the answer on SID 1, not a second FIN on SID 0.
    write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
    write_frame(
        &mut client_io,
        SmpHeader::data(1, batch.len(), 1, 4),
        &batch,
    )
    .await;
    let (next, _) = read_frame_within(&mut client_io).await;
    assert_eq!((next.flags, next.sid), (SmpFlags::Data, 1));

    drop(client_io);
    let (result, details) = server_task.await.unwrap();
    result.unwrap();
    assert_eq!(details.smp_fin_count, 1);
}

/// The ALL_HEADERS and body of a transaction manager request of
/// `request_type` under `descriptor`, naming nothing and setting no flags.
fn tm_body(request_type: u16, descriptor: u64) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&22u32.to_le_bytes());
    body.extend_from_slice(&18u32.to_le_bytes());
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(&descriptor.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&request_type.to_le_bytes());
    body.extend_from_slice(&[0, 0]);
    body
}

fn tm_info(message: String) -> QueryResponse {
    QueryResponse::new(Vec::new(), Vec::new())
        .with_info_tokens(vec![InfoMessage::new(50010, 10, message)])
}

/// The packets of the next whole message the mock sends on `sid`.
async fn message_on<R: AsyncRead + Unpin>(r: &mut R, sid: u16) -> Vec<u8> {
    let mut wire = Vec::new();
    loop {
        let (hdr, body) = read_frame_within(r).await;
        if hdr.sid == sid && hdr.flags == SmpFlags::Data {
            wire.extend_from_slice(&body);
            if body[1] & 0x01 != 0 {
                return wire;
            }
        }
    }
}

/// Asserts the class, 16, and `state` of the ERROR in a refused transaction
/// manager answer.
fn assert_tm_refusal(payload: &[u8], state: u8) {
    // MS-TDS 2.2.7.13 / 2.2.7.10 / 2.2.7.9: skip a leading INFO or ENVCHANGE.
    let mut error = payload;
    while let [0xAB | 0xE3, lo, hi, rest @ ..] = error {
        error = &rest[usize::from(u16::from_le_bytes([*lo, *hi]))..];
    }
    assert_eq!(error[0], 0xAA);
    assert_eq!(
        (error[7], error[8]),
        (state, 16),
        "refusal state and class (docs/protocols/spec-ambiguities.md)"
    );
}

/// A transaction manager request of `request_type` under `descriptor` with
/// `payload` as its RequestPayload.
fn tm_request(request_type: u16, descriptor: u64, payload: &[u8]) -> Vec<u8> {
    let mut body = tm_body(request_type, descriptor);
    body.truncate(body.len() - 2);
    body.extend_from_slice(payload);
    body
}

/// `text` as a UTF-16LE B_VARBYTE.
fn tm_name(text: &str) -> Vec<u8> {
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    [vec![bytes.len() as u8], bytes].concat()
}

/// Sends `body` as the next transaction manager request on SID 1 and returns
/// the answer's token names, its payload and how long it took.
async fn tm_ask<S: AsyncRead + AsyncWrite + Unpin>(
    client_io: &mut S,
    seq: &mut u32,
    body: Vec<u8>,
) -> (Vec<String>, Vec<u8>, Duration) {
    let pkt = tds_packet(PacketType::TransactionManager as u8, 0x01, &body);
    *seq += 1;
    write_frame(client_io, SmpHeader::data(1, pkt.len(), *seq, 16), &pkt).await;
    let sent = tokio::time::Instant::now();
    let payload = message_payload(&message_on(client_io, 1).await);
    (token_names(&payload), payload, sent.elapsed())
}

/// The `DONE` SQL Server 2025 ends a transaction manager answer with: `CurCmd`
/// 0xFD and no rows, after success or with `DONE_ERROR` (MS-TDS 2.2.7.6,
/// docs/protocols/spec-ambiguities.md).
const TM_DONE: [u8; 13] = [0xFD, 0, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const TM_DONE_ERROR: [u8; 13] = [0xFD, 2, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Inside transaction `t` with savepoint `sp`, while another session's
/// output is unsent, each request gets what SQL Server 2025 LocalDB answered
/// over MARS, including the request's INFO and delay, the 3981 state, and the
/// rollback ENVCHANGE of a request that ends the transaction
/// (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.5.3.2 and 2.2.6.9).
#[tokio::test]
async fn beside_unsent_output_only_a_full_rollback_succeeds() {
    let delay = Duration::from_millis(300);
    let named = |name: &str| [tm_name(name), vec![0]].concat();
    let begin_next = |name: &str| [tm_name(name), vec![1, 0], tm_name("nt")].concat();
    let refused: &[&str] = &["ERROR 3981", "ENVCHANGE 10"];
    for (case, request, payload, outcome, state, delay_key) in [
        (
            "COMMIT",
            TM_COMMIT_XACT,
            named(""),
            refused,
            1,
            Some(TM_COMMIT_DELAY_KEY),
        ),
        (
            "COMMIT +nt",
            TM_COMMIT_XACT,
            begin_next(""),
            refused,
            1,
            Some(TM_COMMIT_DELAY_KEY),
        ),
        ("SAVE sp2", TM_SAVE_XACT, tm_name("sp2"), refused, 2, None),
        (
            "ROLLBACK sp",
            TM_ROLLBACK_XACT,
            named("sp"),
            refused,
            3,
            Some(TM_ROLLBACK_DELAY_KEY),
        ),
        (
            "ROLLBACK +nt",
            TM_ROLLBACK_XACT,
            begin_next(""),
            &["ENVCHANGE 10", "ERROR 3988"][..],
            1,
            Some(TM_ROLLBACK_DELAY_KEY),
        ),
        (
            "ROLLBACK",
            TM_ROLLBACK_XACT,
            named(""),
            &["ENVCHANGE 10"][..],
            0,
            Some(TM_ROLLBACK_DELAY_KEY),
        ),
        (
            "ROLLBACK t",
            TM_ROLLBACK_XACT,
            named("t"),
            &["ENVCHANGE 10"][..],
            0,
            Some(TM_ROLLBACK_DELAY_KEY),
        ),
        (
            "ROLLBACK zz",
            TM_ROLLBACK_XACT,
            named("zz"),
            &["ERROR 6401"][..],
            1,
            Some(TM_ROLLBACK_DELAY_KEY),
        ),
    ] {
        let mut variants = vec![(None, None), (Some("x".repeat(3000)), None)];
        if delay_key.is_some() {
            variants.push((None, delay_key));
        }
        for (info, delayed) in variants {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let rows: Vec<Row> = (0..10_000)
                .map(|i| Row::new(vec![ColumnValue::Int(i)]))
                .collect();
            {
                let mut registry = registry.lock().await;
                registry.register(
                    "SELECT BIG",
                    QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
                );
                if let Some(info) = &info {
                    registry.register(TM_INFO_KEY, tm_info(info.clone()));
                }
                if let Some(key) = delayed {
                    registry.register(
                        key,
                        QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
                    );
                }
            }
            let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
            write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
            write_frame(&mut client_io, SmpHeader::syn(1, 16), &[]).await;
            let mut seq = 0;
            let begin = tm_request(TM_BEGIN_XACT, 0, &[0, 2, b't', 0]);
            let (begun, _, _) = tm_ask(&mut client_io, &mut seq, begin).await;
            assert_eq!(begun[begun.len() - 2..], ["ENVCHANGE 8", "DONE"], "{case}");
            let save = tm_request(TM_SAVE_XACT, 0x55, &tm_name("sp"));
            let (saved, saved_payload, _) = tm_ask(&mut client_io, &mut seq, save).await;
            assert_eq!(saved[saved.len() - 1..], ["DONE"], "{case}");
            assert_eq!(saved.len(), 1 + usize::from(info.is_some()), "{case}");
            assert!(saved_payload.ends_with(&TM_DONE), "{case}");
            // Nothing pending yet, so the savepoint rollback runs; it uses up `sp`,
            // so save it again for the case under test.
            let back = tm_request(TM_ROLLBACK_XACT, 0x55, &named("sp"));
            let (_, back_payload, _) = tm_ask(&mut client_io, &mut seq, back).await;
            assert!(back_payload.ends_with(&TM_DONE), "{case}");
            let save = tm_request(TM_SAVE_XACT, 0x55, &tm_name("sp"));
            let (_, saved_again, _) = tm_ask(&mut client_io, &mut seq, save).await;
            assert!(saved_again.ends_with(&TM_DONE), "{case}");
            // SID 0's result outgrows the client's window of four frames and stalls.
            let big = build_sql_batch_packet("SELECT BIG");
            write_frame(&mut client_io, SmpHeader::data(0, big.len(), 1, 4), &big).await;

            let (names, payload, waited) = tm_ask(
                &mut client_io,
                &mut seq,
                tm_request(request, 0x55, &payload),
            )
            .await;
            let mut expected = [outcome, &["DONE"]].concat();
            if info.is_some() {
                expected.insert(0, "INFO 50010");
            }
            assert_eq!(names, expected, "{case}");
            if outcome.iter().any(|token| token.starts_with("ERROR")) {
                assert_tm_refusal(&payload, state);
                assert!(payload.ends_with(&TM_DONE_ERROR), "{case}");
            } else {
                assert!(payload.ends_with(&TM_DONE), "{case}");
            }
            assert!(
                delayed.is_none() || waited >= delay,
                "{case}: answered after {waited:?}"
            );

            drop(client_io);
            let (result, details) = server_task.await.unwrap();
            result.unwrap();
            assert_eq!(details.tm_requests_beside_pending, [request], "{case}");
            assert!(
                details.protocol_violations.is_empty(),
                "{case}: {details:?}"
            );
        }
    }
}

/// As SQL Server 2025 answers it, a BEGIN outside a transaction fails with
/// 3988 while another request has unsent output. One inside a transaction
/// gets a bare `DONE` on SQL Server, which the mock doesn't model, so it is
/// answered as usual. Either way `TM_INFO_KEY`'s INFO comes first.
#[tokio::test]
async fn begin_outside_a_transaction_while_another_request_has_unsent_output_fails_with_3988() {
    for (descriptor, refused) in [(0u64, true), (0x55, false)] {
        for with_info in [false, true] {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let rows: Vec<Row> = (0..10_000)
                .map(|i| Row::new(vec![ColumnValue::Int(i)]))
                .collect();
            {
                let mut registry = registry.lock().await;
                registry.register(
                    "SELECT BIG",
                    QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
                );
                if with_info {
                    registry.register(TM_INFO_KEY, tm_info("tm info".to_string()));
                }
            }
            let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
            write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
            write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
            let big = build_sql_batch_packet("SELECT BIG");
            write_frame(&mut client_io, SmpHeader::data(0, big.len(), 1, 4), &big).await;

            let begin = tds_packet(
                PacketType::TransactionManager as u8,
                0x01,
                &tm_body(TM_BEGIN_XACT, descriptor),
            );
            write_frame(
                &mut client_io,
                SmpHeader::data(1, begin.len(), 1, 4),
                &begin,
            )
            .await;

            let answer = message_on(&mut client_io, 1).await;
            let mut expected = vec![if refused { "ERROR 3988" } else { "ENVCHANGE 8" }, "DONE"];
            if with_info {
                expected.insert(0, "INFO 50010");
            }
            let payload = message_payload(&answer);
            assert_eq!(
                token_names(&payload),
                expected,
                "descriptor {descriptor:#x}"
            );
            if refused {
                assert_tm_refusal(&payload, 1);
                assert!(payload.ends_with(&TM_DONE_ERROR));
            }

            drop(client_io);
            let (result, details) = server_task.await.unwrap();
            result.unwrap();
            assert!(details.protocol_violations.is_empty(), "{details:?}");
        }
    }
}

/// Over MARS, an injected 3902 (`TM_COMMIT_ERROR_KEY`) on a COMMIT with
/// `fBeginXact` returns 3902 (state 3, no ENVCHANGE 10) both when idle and
/// beside an unread reader, and must not install the restart transaction name.
#[tokio::test]
async fn mars_commit_error_with_begin_xact_does_not_install_restart_name() {
    for beside_pending in [false, true] {
        let case = format!("beside_pending={beside_pending}");
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register(
                crate::query_response::TM_COMMIT_ERROR_KEY,
                QueryResponse::new(Vec::new(), Vec::new()),
            );
            if beside_pending {
                let rows: Vec<Row> = (0..10_000)
                    .map(|i| Row::new(vec![ColumnValue::Int(i)]))
                    .collect();
                reg.register(
                    "SELECT BIG",
                    QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
                );
            }
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 16), &[]).await;
        if beside_pending {
            let big = build_sql_batch_packet("SELECT BIG");
            write_frame(&mut client_io, SmpHeader::data(0, big.len(), 1, 4), &big).await;
        }
        let mut seq = 0;

        let commit_next = [tm_name(""), vec![1, 0], tm_name("nt")].concat();
        let (names, payload, _) = tm_ask(
            &mut client_io,
            &mut seq,
            tm_request(TM_COMMIT_XACT, 0, &commit_next),
        )
        .await;
        assert_eq!(names, ["ERROR 3902", "DONE"], "{case}");
        assert_tm_refusal(&payload, 3);
        assert!(payload.ends_with(&TM_DONE_ERROR), "{case}");

        let rollback_nt = [tm_name("nt"), vec![0]].concat();
        let (names, payload, _) = tm_ask(
            &mut client_io,
            &mut seq,
            tm_request(TM_ROLLBACK_XACT, 0x55, &rollback_nt),
        )
        .await;
        assert_eq!(
            names,
            ["ERROR 6401", "DONE"],
            "refused MARS COMMIT +nt must not install restart name nt ({case})"
        );
        assert!(payload.ends_with(&TM_DONE_ERROR), "{case}");

        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: {details:?}"
        );
    }
}

/// A transaction response that outgrows one packet, here through a long
/// `TM_INFO_KEY` message, is framed into packets that fit the 4096 bytes
/// the login granted, also when `TM_BEGIN_COMPLETION_DELAY_KEY` sends it in
/// two parts after a RESETCONNECTION acknowledgment.
#[tokio::test]
async fn transaction_response_with_a_long_info_message_spans_packets() {
    for (held_done, reset) in [(false, false), (true, false), (true, true)] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            registry.register(TM_INFO_KEY, tm_info("x".repeat(3000)));
            if held_done {
                registry.register(
                    TM_BEGIN_COMPLETION_DELAY_KEY,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_delay(Duration::from_millis(10)),
                );
            }
        }
        let (mut client_io, _server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let status = if reset { 0x09 } else { 0x01 };
        let begin = tds_packet(
            PacketType::TransactionManager as u8,
            status,
            &tm_body(TM_BEGIN_XACT, 0),
        );
        write_frame(
            &mut client_io,
            SmpHeader::data(0, begin.len(), 1, 4),
            &begin,
        )
        .await;

        let mut expected = vec!["INFO 50010", "ENVCHANGE 8", "DONE"];
        if reset {
            expected.insert(0, "ENVCHANGE 18");
        }
        assert_eq!(
            token_names(&message_payload(&message_on(&mut client_io, 0).await)),
            expected,
            "DONE held back: {held_done}, RESETCONNECTION: {reset}"
        );
    }
}

fn frame_bytes(hdr: SmpHeader, payload: &[u8]) -> Vec<u8> {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    hdr.encode(&mut raw);
    let mut frame = raw.to_vec();
    frame.extend_from_slice(payload);
    frame
}

/// The next frame, or `None` once the mock has closed the connection cleanly
/// at a frame boundary. Panics on a truncated header/payload or any non-EOF
/// read error so tests cannot mistake partial frames for clean disconnects.
async fn try_read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Option<(SmpHeader, Vec<u8>)> {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    let first = r
        .read(&mut raw[..1])
        .await
        .expect("read first SMP header byte");
    if first == 0 {
        return None;
    }
    r.read_exact(&mut raw[1..])
        .await
        .expect("truncated SMP header before EOF");
    let hdr = SmpHeader::decode(&raw).unwrap();
    let mut body = vec![0u8; hdr.payload_len()];
    if !body.is_empty() {
        r.read_exact(&mut body)
            .await
            .expect("truncated SMP payload before EOF");
    }
    Some((hdr, body))
}

/// `(flags, first token)` of each non-ACK frame on `sid` until the
/// connection is quiet for `quiet` or closes.
async fn frames_on<R: AsyncRead + Unpin>(
    r: &mut R,
    sid: u16,
    quiet: Duration,
) -> Vec<(SmpFlags, Option<u8>)> {
    let mut seen = Vec::new();
    while let Ok(Some((hdr, body))) = tokio::time::timeout(quiet, try_read_frame(r)).await {
        if hdr.sid == sid && hdr.flags != SmpFlags::Ack {
            seen.push((hdr.flags, body.get(PACKET_HEADER_SIZE).copied()));
        }
    }
    seen
}

/// Opens SIDs 0 and 1, sends `request` on SID 0, and returns once SID 1's
/// `SELECT 2`, sent next, is answered: the mock has dispatched `request`.
async fn dispatched_on_sid_0(
    registry: &Arc<Mutex<QueryRegistry>>,
    request: &[u8],
) -> tokio::io::DuplexStream {
    registry
        .lock()
        .await
        .register("SELECT 2", QueryResponse::select_one());
    let (mut client_io, _server_task) =
        spawn_mock_with(SmpMockConfig::default(), Arc::clone(registry));
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
    write_frame(
        &mut client_io,
        SmpHeader::data(0, request.len(), 1, 4),
        request,
    )
    .await;
    let quick = build_sql_batch_packet("SELECT 2");
    write_frame(
        &mut client_io,
        SmpHeader::data(1, quick.len(), 1, 4),
        &quick,
    )
    .await;
    assert_eq!(read_frame_within(&mut client_io).await.0.sid, 1);
    client_io
}

/// Stalls the mock's loop on the registry lock for `hold` while it answers
/// SID 1's next `SELECT 2` (DATA `seq`), and sends `then` in the same write.
/// Every completion that comes due meanwhile is queued before the mock reads
/// `then`, so a test can order completions against ATTENTION, FIN or SYN.
async fn send_with_loop_frozen(
    registry: &Arc<Mutex<QueryRegistry>>,
    client_io: &mut tokio::io::DuplexStream,
    seq: u32,
    then: &[u8],
    hold: Duration,
) {
    let held = registry.lock().await;
    let quick = build_sql_batch_packet("SELECT 2");
    let mut bytes = frame_bytes(SmpHeader::data(1, quick.len(), seq, 4), &quick);
    bytes.extend_from_slice(then);
    client_io.write_all(&bytes).await.unwrap();
    tokio::time::sleep(hold).await;
    drop(held);
}

/// A delayed response, or the first part of a BEGIN whose DONE is held,
/// that comes due just before the mock reads an ATTENTION is dropped:
/// the client reads up to the DONE_ATTN (MS-TDS 2.2.1.7), so anything
/// after it would land in the next request's response.
#[tokio::test]
async fn a_response_due_before_an_attention_is_read_does_not_follow_its_done_attn() {
    let empty = || QueryResponse::new(Vec::new(), Vec::new());
    let begin = tds_packet(
        PacketType::TransactionManager as u8,
        0x01,
        &tm_body(TM_BEGIN_XACT, 0),
    );
    let cases = [
        (
            "batch",
            vec![(
                "SELECT 1",
                QueryResponse::select_one().with_delay(Duration::from_millis(300)),
            )],
            build_sql_batch_packet("SELECT 1").to_vec(),
        ),
        (
            "BEGIN's first part",
            vec![
                (
                    TM_BEGIN_DELAY_KEY,
                    empty().with_delay(Duration::from_millis(300)),
                ),
                (
                    TM_BEGIN_COMPLETION_DELAY_KEY,
                    empty().with_delay(Duration::from_secs(10)),
                ),
            ],
            begin,
        ),
    ];
    for (case, keys, request) in cases {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        for (key, response) in keys {
            registry.lock().await.register(key, response);
        }
        let mut client_io = dispatched_on_sid_0(&registry, &request).await;
        let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
        let then = frame_bytes(SmpHeader::data(0, attention.len(), 2, 4), &attention);
        send_with_loop_frozen(
            &registry,
            &mut client_io,
            2,
            &then,
            Duration::from_millis(600),
        )
        .await;

        assert_eq!(
            frames_on(&mut client_io, 0, Duration::from_millis(500)).await,
            [(SmpFlags::Data, Some(0xFD))],
            "{case}: only the DONE_ATTN follows the ATTENTION"
        );
    }
}

/// An ATTENTION that cancels a reset-carrying request before its response
/// goes out still gets the reset acknowledgment, ahead of the DONE_ATTN:
/// SQL Server resets the connection before it runs the request (MS-TDS
/// 2.2.3.1.2) and sends the acknowledgment however soon the cancel comes
/// (MS-TDS 2.2.1.7, 3.2.5.9). An
/// acknowledgment already sent is not repeated, and the next request gets
/// none.
#[tokio::test]
async fn a_cancelled_request_still_acknowledges_its_reset() {
    use crate::query_response::RPC_DELAY_KEY;

    #[derive(Clone, Copy, PartialEq)]
    enum Cancel {
        InTheRequestsFrame,
        Later,
        AfterTheFirstPart,
    }
    // DONE's Status DONE_ATTN (MS-TDS 2.2.7.6).
    const ATTN: u16 = 0x0020;
    let held = || QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(30));
    let batch = build_sql_batch_packet("UPDATE T SET A = 1")[PACKET_HEADER_SIZE..].to_vec();
    // RPC by ProcID 10 (sp_executesql) without parameters (MS-TDS 2.2.6.6).
    let rpc = [&tm_body(0, 0)[..22], &[0xFF, 0xFF, 10, 0, 0, 0]].concat();
    let begin = tm_body(TM_BEGIN_XACT, 0);
    let delayed_batch = || {
        (
            "UPDATE T SET A = 1",
            QueryResponse::select_one().with_delay(Duration::from_secs(30)),
        )
    };
    let acked_attention = vec![(vec!["ENVCHANGE 18", "DONE"], Some(ATTN))];
    let attention = vec![(vec!["DONE"], Some(ATTN))];
    // The case, the registry entries, whether the acknowledgment is omitted,
    // the request and whether it carries a reset bit, when the ATTENTION
    // comes, and each part of the answer: its tokens and its DONE's Status.
    type Row = (
        &'static str,
        Vec<(&'static str, QueryResponse)>,
        bool,
        u8,
        Vec<u8>,
        bool,
        Cancel,
        Vec<(Vec<&'static str>, Option<u16>)>,
    );
    let cases: Vec<Row> = vec![
        (
            "batch, cancelled in its frame",
            vec![delayed_batch()],
            false,
            0x01,
            batch.clone(),
            true,
            Cancel::InTheRequestsFrame,
            acked_attention.clone(),
        ),
        (
            "batch, cancelled 50 ms later",
            vec![delayed_batch()],
            false,
            0x01,
            batch.clone(),
            true,
            Cancel::Later,
            acked_attention.clone(),
        ),
        (
            "RPC, cancelled",
            vec![(RPC_DELAY_KEY, held())],
            false,
            0x03,
            rpc,
            true,
            Cancel::InTheRequestsFrame,
            acked_attention.clone(),
        ),
        (
            "BEGIN, cancelled",
            vec![(TM_BEGIN_DELAY_KEY, held())],
            false,
            0x0E,
            begin.clone(),
            true,
            Cancel::InTheRequestsFrame,
            acked_attention.clone(),
        ),
        (
            "BEGIN, cancelled before its first part",
            vec![
                (TM_BEGIN_DELAY_KEY, held()),
                (TM_BEGIN_COMPLETION_DELAY_KEY, held()),
            ],
            false,
            0x0E,
            begin.clone(),
            true,
            Cancel::InTheRequestsFrame,
            acked_attention.clone(),
        ),
        (
            "BEGIN, cancelled after its first part",
            vec![(TM_BEGIN_COMPLETION_DELAY_KEY, held())],
            false,
            0x0E,
            begin,
            true,
            Cancel::AfterTheFirstPart,
            vec![
                (vec!["ENVCHANGE 18", "ENVCHANGE 8"], None),
                (vec!["DONE"], Some(ATTN)),
            ],
        ),
        (
            "batch, cancelled, its ATTENTION acknowledged later",
            vec![
                delayed_batch(),
                (
                    ATTENTION_DELAY_KEY,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_delay(Duration::from_millis(50)),
                ),
            ],
            false,
            0x01,
            batch.clone(),
            true,
            Cancel::InTheRequestsFrame,
            acked_attention.clone(),
        ),
        (
            "batch without a reset bit, cancelled",
            vec![delayed_batch()],
            false,
            0x01,
            batch.clone(),
            false,
            Cancel::InTheRequestsFrame,
            attention.clone(),
        ),
        (
            "batch, cancelled, acknowledgment omitted",
            vec![delayed_batch()],
            true,
            0x01,
            batch.clone(),
            true,
            Cancel::InTheRequestsFrame,
            attention,
        ),
        (
            "batch, answered before its ATTENTION",
            vec![],
            false,
            0x01,
            batch,
            true,
            Cancel::InTheRequestsFrame,
            vec![
                (vec!["ENVCHANGE 18", "DONE"], Some(0)),
                (vec!["DONE"], Some(ATTN)),
            ],
        ),
    ];
    let done_status = |payload: &[u8]| {
        let done = &payload[payload.len().saturating_sub(13)..];
        (done.len() == 13 && done[0] == 0xFD).then(|| u16::from_le_bytes([done[1], done[2]]))
    };
    let next = build_sql_batch_packet("UPDATE T SET A = 2");
    let mut failures = Vec::new();
    for (case, keys, omit_ack, packet_type, body, reset, cancel, expected) in cases {
        for (kind, bit) in [("RESETCONNECTION", 0x08), ("RESETCONNECTIONSKIPTRAN", 0x10)] {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            for (key, response) in keys.clone() {
                registry.lock().await.register(key, response);
            }
            let config = SmpMockConfig {
                omit_reset_connection_ack: omit_ack,
                ..SmpMockConfig::default()
            };
            let (mut client_io, _server_task) = spawn_mock_with(config, registry);
            let mut wndw = 4;
            write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
            let status = 0x01 | if reset { bit } else { 0 };
            let request = tds_packet(packet_type, status, &body);
            let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
            let mut parts = Vec::new();
            let mut first_packet = None;
            let mut seq = 1;
            if cancel == Cancel::InTheRequestsFrame {
                let both = [&request[..], &attention[..]].concat();
                let hdr = SmpHeader::data(0, both.len(), seq, wndw);
                write_frame(&mut client_io, hdr, &both).await;
            } else {
                let hdr = SmpHeader::data(0, request.len(), seq, wndw);
                write_frame(&mut client_io, hdr, &request).await;
                if cancel == Cancel::Later {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                } else {
                    // The first part is one packet without EOM.
                    let (_, first) = read_frame_within(&mut client_io).await;
                    parts.push(first[PACKET_HEADER_SIZE..].to_vec());
                    first_packet = Some(first);
                }
                seq += 1;
                let hdr = SmpHeader::data(0, attention.len(), seq, wndw);
                write_frame(&mut client_io, hdr, &attention).await;
            }
            let mut wire = Vec::new();
            let messages = expected.iter().filter(|(_, done)| done.is_some()).count();
            read_messages(&mut client_io, seq, &mut wndw, &mut wire, messages).await;
            if let Some(first) = first_packet {
                // The DONE_ATTN packet continues the partial BEGIN response's
                // packet sequence (packet IDs 1, 2) as one TDS message.
                let combined = message_payload(&[&first[..], &wire[..]].concat());
                parts.push(combined[first.len() - PACKET_HEADER_SIZE..].to_vec());
            } else {
                parts.extend(message_payloads(&wire));
            }

            seq += 1;
            let hdr = SmpHeader::data(0, next.len(), seq, wndw);
            write_frame(&mut client_io, hdr, &next).await;
            let mut after = Vec::new();
            read_messages(&mut client_io, seq, &mut wndw, &mut after, 1).await;
            parts.push(message_payload(&after));

            let observed: Vec<_> = parts
                .iter()
                .map(|part| (token_names(part), done_status(part)))
                .collect();
            let mut want: Vec<_> = expected
                .iter()
                .map(|(tokens, done)| (tokens.iter().map(ToString::to_string).collect(), *done))
                .collect();
            want.push((vec!["DONE".to_string()], Some(0)));
            if observed != want {
                failures.push(format!(
                    "{case} with {kind}\n  expected {want:?}\n  observed {observed:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A response that comes due just before the mock reads its session's FIN
/// is dropped, so it reaches neither a new session that reuses the SID nor,
/// as a close-after response, the connection.
#[tokio::test]
async fn a_response_due_before_its_sessions_fin_is_read_is_dropped() {
    for (case, closes_connection) in [("reopened SID", false), ("closing response", true)] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            registry.register(
                "SELECT 1",
                QueryResponse::select_one().with_delay(Duration::from_millis(300)),
            );
            if closes_connection {
                registry.close_connection_after("SELECT 1");
            }
        }
        let mut client_io =
            dispatched_on_sid_0(&registry, &build_sql_batch_packet("SELECT 1")).await;
        let fin = frame_bytes(SmpHeader::fin(0, 1, 4), &[]);
        send_with_loop_frozen(
            &registry,
            &mut client_io,
            2,
            &fin,
            Duration::from_millis(600),
        )
        .await;

        assert_eq!(
            frames_on(&mut client_io, 0, Duration::from_millis(500)).await,
            [(SmpFlags::Fin, None)],
            "{case}: only the mock's FIN follows the client's"
        );
        if !closes_connection {
            // MC-SMP 3.1.4.4: SID 0 may be reused once both FIN frames have completed.
            write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
            assert_eq!(
                frames_on(&mut client_io, 0, Duration::from_millis(200)).await,
                [],
                "{case}: stale response must not reach reopened SID 0"
            );
        }
        // A closed connection fails the write or ends the read.
        let quick = build_sql_batch_packet("SELECT 2");
        let next = frame_bytes(SmpHeader::data(1, quick.len(), 3, 4), &quick);
        let answer = tokio::time::timeout(Duration::from_secs(5), async {
            client_io.write_all(&next).await.ok()?;
            try_read_frame(&mut client_io).await
        })
        .await
        .unwrap();
        assert_eq!(
            answer.map(|(hdr, _)| (hdr.flags, hdr.sid)),
            Some((SmpFlags::Data, 1)),
            "{case}: the connection still answers"
        );
    }
}

/// The statuses of SID 0's TDS packets until the mock closes the
/// connection, granting four more packets of window for each one read.
async fn statuses_until_close<R: AsyncRead + AsyncWrite + Unpin>(r: &mut R) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), try_read_frame(r))
            .await
            .expect("the mock closed the connection within 5 s");
        let Some((hdr, body)) = frame else {
            return statuses;
        };
        if hdr.sid == 0 && hdr.flags == SmpFlags::Data {
            statuses.push(body[1]);
            let ack = frame_bytes(SmpHeader::ack(0, 1, hdr.seqnum.wrapping_add(4)), &[]);
            // The mock closes once its last packet is out, so the ACK of
            // that packet can find the connection gone.
            let _ = r.write_all(&ack).await;
        }
    }
}

/// A `close_connection_after` response goes out whole before the mock
/// closes the connection: past the client's window, and with the
/// payload-free EOM packet `empty_eom_delay` holds back.
#[tokio::test]
async fn a_closing_response_is_sent_whole_before_the_connection_closes() {
    let held_eom = SmpMockConfig {
        empty_eom_after_response: true,
        empty_eom_delay: Some(Duration::from_millis(100)),
        ..Default::default()
    };
    let rows: Vec<Row> = (0..10_000)
        .map(|i| Row::new(vec![ColumnValue::Int(i)]))
        .collect();
    let big = QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows);
    for (case, config, response) in [
        ("larger than the window", SmpMockConfig::default(), big),
        ("held EOM", held_eom, QueryResponse::select_one()),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            registry.register("SELECT 1", response);
            registry.close_connection_after("SELECT 1");
        }
        let (mut client_io, _server_task) = spawn_mock_with(config, registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let batch = build_sql_batch_packet("SELECT 1");
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;

        let statuses = statuses_until_close(&mut client_io).await;
        assert_eq!(
            statuses.last().map(|status| status & 0x01),
            Some(0x01),
            "{case}: the last of {} packets before the close ends the message",
            statuses.len()
        );
    }
}

/// An update count keeps the delay and `close_connection_after` registered
/// for its batch; only the result set gives way to a DONE_COUNT.
#[tokio::test]
async fn an_update_count_keeps_its_batchs_delay_and_close() {
    const UPDATE: &str = "UPDATE T SET A = 1";
    // DONE with DONE_COUNT, CurCmd 0xC5 (UPDATE) and DoneRowCount 2 (MS-TDS 2.2.7.6).
    const DONE_COUNT_2: [u8; 13] = [0xFD, 0x10, 0x00, 0xC5, 0x00, 2, 0, 0, 0, 0, 0, 0, 0];
    let delay = Duration::from_millis(200);
    for (delayed, closes) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("delayed {delayed}, closes {closes}");
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            let response = QueryResponse::new(Vec::new(), Vec::new());
            registry.register(
                UPDATE,
                if delayed {
                    response.with_delay(delay)
                } else {
                    response
                },
            );
            registry.set_update_count(UPDATE, 2);
            if closes {
                registry.close_connection_after(UPDATE);
            }
        }
        let (mut client_io, _server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let batch = build_sql_batch_packet(UPDATE);
        let sent = tokio::time::Instant::now();
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;
        let (_, response) = read_frame_within(&mut client_io).await;
        let waited = sent.elapsed();

        assert_eq!(message_payload(&response), DONE_COUNT_2, "{case}");
        assert!(
            !delayed || waited >= delay,
            "{case}: answered after {waited:?}"
        );
        let closed = matches!(
            tokio::time::timeout(Duration::from_millis(500), try_read_frame(&mut client_io)).await,
            Ok(None)
        );
        assert_eq!(closed, closes, "{case}");
    }
}

/// A delayed response's task ends with its connection however the
/// connection ends: the client closing it, a protocol error, or the engine
/// being cancelled.
#[tokio::test]
async fn a_delayed_response_ends_with_its_connection() {
    let metrics = tokio::runtime::Handle::current().metrics();
    let alive_within = async |expected: usize| {
        for _ in 0..200 {
            if metrics.num_alive_tasks() == expected {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    };
    let mut outlived = Vec::new();
    for exit in ["client closed", "protocol error", "engine cancelled"] {
        let base = metrics.num_alive_tasks();
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.register(
            "SELECT 1",
            QueryResponse::select_one().with_delay(Duration::from_secs(30)),
        );
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let batch = build_sql_batch_packet("SELECT 1");
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;
        assert!(
            alive_within(base + 2).await,
            "{exit}: the delay task never started"
        );

        match exit {
            "client closed" => drop(client_io),
            "protocol error" => {
                write_frame(
                    &mut client_io,
                    SmpHeader::data(1, batch.len(), 1, 4),
                    &batch,
                )
                .await;
            }
            _ => server_task.abort(),
        }
        // Only that the engine ended matters here, not how.
        let _ = server_task.await;
        if !alive_within(base).await {
            outlived.push(exit);
        }
    }
    assert!(outlived.is_empty(), "delay tasks outlived: {outlived:?}");
}

/// The output knobs keep their contracts in combination, for a response
/// of one packet and for one of several. Splitting chunks the stream, and
/// without it each DATA frame carries one TDS packet.
/// `empty_eom_after_response` ends the message with a payload-free packet,
/// and `empty_eom_delay` holds that packet back. Either way the client
/// gets the whole response the plain path frames.
#[tokio::test]
async fn output_knobs_keep_their_contracts_in_combination() {
    let delay = Duration::from_millis(200);
    let many = QueryResponse::new(
        vec![ColumnDefinition::new("n", SqlDataType::Int)],
        (0..1000)
            .map(|i| Row::new(vec![ColumnValue::Int(i)]))
            .collect(),
    );
    for (query, response) in [
        ("SELECT 1", QueryResponse::select_one()),
        ("SELECT MANY", many),
    ] {
        let expected = message_payload(&build_query_results(&response, &[], &[], &[]));
        for split in [None, Some(5)] {
            for (empty_eom, held) in [(false, false), (true, false), (true, true)] {
                let case = format!("{query}, split {split:?}, empty EOM {empty_eom}, held {held}");
                let config = SmpMockConfig {
                    split_smp_data_chunk_size: split,
                    empty_eom_after_response: empty_eom,
                    empty_eom_delay: held.then_some(delay),
                    ..Default::default()
                };
                let registry = Arc::new(Mutex::new(QueryRegistry::new()));
                registry.lock().await.register(query, response.clone());
                let (mut client_io, _server_task) = spawn_mock_with(config, registry);
                write_frame(&mut client_io, SmpHeader::syn(0, 64), &[]).await;
                let batch = build_sql_batch_packet(query);
                let sent = tokio::time::Instant::now();
                write_frame(
                    &mut client_io,
                    SmpHeader::data(0, batch.len(), 1, 64),
                    &batch,
                )
                .await;

                let mut wire = Vec::new();
                let ends_message = |wire: &[u8]| {
                    let mut rest = wire;
                    while rest.len() >= PACKET_HEADER_SIZE {
                        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
                        if rest.len() < length {
                            return false;
                        }
                        if rest[1] & 0x01 != 0 {
                            return true;
                        }
                        rest = &rest[length..];
                    }
                    false
                };
                let complete_payload_matches = |wire: &[u8]| {
                    let mut rest = wire;
                    let mut payload = Vec::new();
                    while rest.len() >= PACKET_HEADER_SIZE {
                        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
                        if length < PACKET_HEADER_SIZE || rest.len() < length {
                            return false;
                        }
                        payload.extend_from_slice(&rest[PACKET_HEADER_SIZE..length]);
                        rest = &rest[length..];
                    }
                    rest.is_empty() && payload == expected
                };
                let mut done_arrived_at: Option<tokio::time::Instant> = None;
                while !ends_message(&wire) {
                    let (hdr, body) = read_frame_within(&mut client_io).await;
                    if hdr.sid != 0 || hdr.flags != SmpFlags::Data {
                        continue;
                    }
                    match split {
                        Some(size) => {
                            assert!(body.len() <= size, "{case}: {} bytes", body.len())
                        }
                        None => assert_eq!(
                            usize::from(u16::from_be_bytes([body[2], body[3]])),
                            body.len(),
                            "{case}: one TDS packet per frame"
                        ),
                    }
                    wire.extend_from_slice(&body);
                    let window = hdr.seqnum.wrapping_add(64);
                    write_frame(&mut client_io, SmpHeader::ack(0, 1, window), &[]).await;
                    if held
                        && done_arrived_at.is_none()
                        && !ends_message(&wire)
                        && complete_payload_matches(&wire)
                    {
                        done_arrived_at = Some(tokio::time::Instant::now());
                        if query == "SELECT 1" {
                            // Confirm the empty EOM is actually withheld after DONE arrives,
                            // rather than sent alongside DONE after a whole-response delay.
                            let probe = tokio::time::timeout(
                                Duration::from_millis(50),
                                read_frame(&mut client_io),
                            )
                            .await;
                            assert!(
                                probe.is_err(),
                                "{case}: empty EOM arrived during withhold window after DONE"
                            );
                        }
                    }
                }
                let waited = sent.elapsed();

                assert_eq!(message_payload(&wire), expected, "{case}");
                let last_packet_length = {
                    let mut rest = &wire[..];
                    loop {
                        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
                        if length == rest.len() {
                            break length;
                        }
                        rest = &rest[length..];
                    }
                };
                assert_eq!(
                    last_packet_length == PACKET_HEADER_SIZE,
                    empty_eom,
                    "{case}: a payload-free EOM packet ends the message"
                );
                if held {
                    let done_at = done_arrived_at.unwrap_or_else(|| {
                        panic!("{case}: full non-EOM DONE payload never arrived before empty EOM")
                    });
                    if query == "SELECT 1" {
                        let eom_gap = done_at.elapsed();
                        assert!(
                            eom_gap >= delay / 2,
                            "{case}: empty EOM arrived only {eom_gap:?} after DONE"
                        );
                    }
                    assert!(waited >= delay, "{case}: EOM after {waited:?}");
                }
            }
        }
    }
}

/// The whole TDS messages at the start of `wire`.
fn messages_in(wire: &[u8]) -> usize {
    let mut rest = wire;
    let mut messages = 0;
    while rest.len() >= PACKET_HEADER_SIZE {
        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        if rest.len() < length {
            break;
        }
        messages += usize::from(rest[1] & 0x01);
        rest = &rest[length..];
    }
    messages
}

/// The payload of each whole TDS message in `wire`, framed as
/// [`message_payload`] checks.
fn message_payloads(wire: &[u8]) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < wire.len() {
        let ends_message = wire[at + 1] & 0x01 != 0;
        at += usize::from(u16::from_be_bytes([wire[at + 2], wire[at + 3]]));
        if ends_message {
            payloads.push(message_payload(&wire[start..at]));
            start = at;
        }
    }
    payloads
}

/// Reads SID 0's DATA into `wire`, granting window for each frame, until
/// `wire` holds `messages` whole TDS messages.
async fn read_messages<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    client_seq: u32,
    wndw: &mut u32,
    wire: &mut Vec<u8>,
    messages: usize,
) {
    while messages_in(wire) < messages {
        let (hdr, body) = read_frame_within(io).await;
        if hdr.sid == 0 && hdr.flags == SmpFlags::Data {
            wire.extend_from_slice(&body);
            *wndw = hdr.seqnum.wrapping_add(4);
            write_frame(io, SmpHeader::ack(0, client_seq, *wndw), &[]).await;
        }
    }
}

/// A request sent on a session before the response to its previous one
/// ended is the client's violation: until a response ends, only an
/// ATTENTION may follow its request (MS-TDS 3.2.5.8). The mock records it
/// and, as MS-TDS 3.3.5.9 asks of a server, runs it once that response is
/// complete, so neither response is lost, reordered or interleaved.
#[tokio::test]
async fn a_request_on_a_busy_session_waits_for_the_response_before_it() {
    const FIRST: &str = "UPDATE T SET A = 1";
    const SECOND: &str = "UPDATE T SET A = 2";
    // DONE with DONE_COUNT, CurCmd 0xC5 (UPDATE) and DoneRowCount (MS-TDS 2.2.7.6).
    let done_count = |rows: u8| vec![0xFD, 0x10, 0x00, 0xC5, 0x00, rows, 0, 0, 0, 0, 0, 0, 0];
    let delay = Duration::from_millis(200);
    let held_eom = SmpMockConfig {
        empty_eom_after_response: true,
        empty_eom_delay: Some(delay),
        ..Default::default()
    };
    let chunked = SmpMockConfig {
        split_smp_data_chunk_size: Some(5),
        ..Default::default()
    };
    // When the client sends the second request: in the first one's DATA
    // frame, after the first frame of its response, or after the response.
    #[derive(Clone, Copy, PartialEq)]
    enum Second {
        InSameFrame,
        AfterFirstFrame,
        AfterResponse,
    }
    let default = SmpMockConfig::default;
    let cases = [
        (
            "in one frame, first delayed",
            default(),
            4,
            [Some(delay), None],
            Second::InSameFrame,
        ),
        (
            "in one frame, both delayed",
            default(),
            4,
            [Some(delay), Some(delay / 2)],
            Second::InSameFrame,
        ),
        (
            "in one frame, none delayed",
            default(),
            4,
            [None, None],
            Second::InSameFrame,
        ),
        (
            "behind a held EOM",
            held_eom,
            4,
            [None, None],
            Second::AfterFirstFrame,
        ),
        (
            "beyond the window",
            chunked,
            1,
            [None, None],
            Second::AfterFirstFrame,
        ),
        (
            "after the response",
            default(),
            4,
            [None, None],
            Second::AfterResponse,
        ),
    ];
    for (case, config, window, delays, second) in cases {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            for ((sql, rows), delay) in [(FIRST, 1), (SECOND, 2)].into_iter().zip(delays) {
                let response = QueryResponse::new(Vec::new(), Vec::new());
                registry.register(
                    sql,
                    match delay {
                        Some(delay) => response.with_delay(delay),
                        None => response,
                    },
                );
                registry.set_update_count(sql, rows);
            }
        }
        let (mut client_io, server_task) = spawn_mock_with(config, registry);
        let mut wndw = window;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let first = build_sql_batch_packet(FIRST);
        let next = build_sql_batch_packet(SECOND);
        let mut wire = Vec::new();
        if second == Second::InSameFrame {
            let both = [&first[..], &next[..]].concat();
            let hdr = SmpHeader::data(0, both.len(), 1, wndw);
            write_frame(&mut client_io, hdr, &both).await;
            read_messages(&mut client_io, 1, &mut wndw, &mut wire, 2).await;
        } else {
            let hdr = SmpHeader::data(0, first.len(), 1, wndw);
            write_frame(&mut client_io, hdr, &first).await;
            let mut ack_after = None;
            if second == Second::AfterResponse {
                read_messages(&mut client_io, 1, &mut wndw, &mut wire, 1).await;
            } else {
                let (hdr, body) = read_frame_within(&mut client_io).await;
                assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
                wire.extend_from_slice(&body);
                ack_after = Some(hdr.seqnum.wrapping_add(4));
            }
            let hdr = SmpHeader::data(0, next.len(), 2, wndw);
            write_frame(&mut client_io, hdr, &next).await;
            if let Some(granted) = ack_after {
                wndw = granted;
                write_frame(&mut client_io, SmpHeader::ack(0, 2, wndw), &[]).await;
            }
            read_messages(&mut client_io, 2, &mut wndw, &mut wire, 2).await;
        }

        assert_eq!(
            message_payloads(&wire),
            [done_count(1), done_count(2)],
            "{case}"
        );
        drop(client_io);
        let (_, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        let queued = second != Second::AfterResponse;
        assert!(
            match &details.protocol_violations[..] {
                [] => !queued,
                [only] => queued && only.contains("SID 0"),
                _ => false,
            },
            "{case}: {:?}",
            details.protocol_violations
        );
    }
}

/// Each kind of request a busy session receives is queued behind the
/// response to the one before it and recorded once, also when it spans
/// several packets (MS-TDS 3.3.5.9).
#[tokio::test]
async fn every_kind_of_request_on_a_busy_session_is_queued_and_recorded_once() {
    const FIRST: &str = "UPDATE T SET A = 1";
    // DONE with DONE_COUNT, CurCmd 0xC5 (UPDATE) and DoneRowCount 1 (MS-TDS 2.2.7.6).
    let done_count_1 = vec![0xFD, 0x10, 0x00, 0xC5, 0x00, 1, 0, 0, 0, 0, 0, 0, 0];
    let batch = build_sql_batch_packet("SELECT 2");
    // The first packet of a batch in two is full (MS-TDS 2.2.3.1.3).
    let long = build_sql_batch_packet(&format!("SELECT 2{}", " ".repeat(2040)));
    let (head, tail) = long[PACKET_HEADER_SIZE..].split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);
    // RPC by ProcID 10 (sp_executesql) without parameters (MS-TDS 2.2.6.6).
    let mut rpc = tm_body(0, 0)[..22].to_vec();
    rpc.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0]);
    let cases = [
        ("SqlBatch", vec![batch.to_vec()]),
        (
            "SqlBatch",
            vec![tds_packet(0x01, 0x00, head), tds_packet(0x01, 0x01, tail)],
        ),
        ("RpcRequest", vec![tds_packet(0x03, 0x01, &rpc)]),
        (
            "TransactionManager",
            vec![tds_packet(0x0E, 0x01, &tm_body(TM_BEGIN_XACT, 0))],
        ),
        (
            "BulkLoad",
            vec![tds_packet(0x07, 0x01, &valid_bulk_load_stream(&[1]))],
        ),
    ];
    for (kind, packets) in cases {
        let case = format!("{kind} in {} packets", packets.len());
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            let delayed =
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(200));
            registry.register(FIRST, delayed);
            registry.set_update_count(FIRST, 1);
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        let mut wndw = 4;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let first = build_sql_batch_packet(FIRST);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, wndw),
            &first,
        )
        .await;
        let mut seq = 1;
        for packet in &packets {
            seq += 1;
            let hdr = SmpHeader::data(0, packet.len(), seq, wndw);
            write_frame(&mut client_io, hdr, packet).await;
        }
        let mut wire = Vec::new();
        read_messages(&mut client_io, seq, &mut wndw, &mut wire, 2).await;

        let payloads = message_payloads(&wire);
        assert_eq!((payloads.len(), &payloads[0]), (2, &done_count_1), "{case}");
        drop(client_io);
        let (_, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        assert!(
            matches!(
                &details.protocol_violations[..],
                [only] if only.starts_with(kind) && only.contains("SID 0")
            ),
            "{case}: {:?}",
            details.protocol_violations
        );
    }
}

/// A transaction request queued behind its session's response is refused
/// as one sent then would be: with 3981 while another session's request
/// has output it cannot send, and answered as usual while that session is
/// open but idle (MS-TDS 3.3.5.9).
#[tokio::test]
async fn a_queued_commit_is_refused_only_while_another_session_has_a_pending_request() {
    const FIRST: &str = "UPDATE T SET A = 1";
    for other_pending in [true, false] {
        let case = format!("other session pending: {other_pending}");
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            let rows: Vec<Row> = (0..10_000)
                .map(|i| Row::new(vec![ColumnValue::Int(i)]))
                .collect();
            registry.register(
                "SELECT BIG",
                QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
            );
            let delayed =
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(200));
            registry.register(FIRST, delayed);
            registry.set_update_count(FIRST, 1);
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
        if other_pending {
            // SID 1's result outgrows the client's window of four frames and stalls.
            let big = build_sql_batch_packet("SELECT BIG");
            write_frame(&mut client_io, SmpHeader::data(1, big.len(), 1, 4), &big).await;
        }
        let first = build_sql_batch_packet(FIRST);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, 4),
            &first,
        )
        .await;
        let commit = tds_packet(
            PacketType::TransactionManager as u8,
            0x01,
            &tm_body(TM_COMMIT_XACT, 0x55),
        );
        write_frame(
            &mut client_io,
            SmpHeader::data(0, commit.len(), 2, 4),
            &commit,
        )
        .await;

        message_on(&mut client_io, 0).await;
        let answer = message_on(&mut client_io, 0).await;
        let expected = if other_pending {
            &["ERROR 3981", "ENVCHANGE 10", "DONE"][..]
        } else {
            &["ENVCHANGE 9", "DONE"]
        };
        assert_eq!(token_names(&message_payload(&answer)), expected, "{case}");

        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(
            matches!(
                &details.protocol_violations[..],
                [only] if only.starts_with("TransactionManager") && only.contains("SID 0")
            ),
            "{case}: the COMMIT was not queued: {:?}",
            details.protocol_violations
        );
        let beside_pending: &[u16] = if other_pending {
            &[TM_COMMIT_XACT]
        } else {
            &[]
        };
        assert_eq!(details.tm_requests_beside_pending, beside_pending, "{case}");
    }
}

/// A request queued behind a response after which the mock closes the
/// session with `FIN` is not answered, since a client in FIN RECEIVED
/// closes the connection on DATA (MC-SMP 3.1.5.1.1). It is still recorded.
#[tokio::test]
async fn a_request_queued_behind_a_session_the_mock_closes_is_not_answered() {
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    {
        let mut registry = registry.lock().await;
        let delayed = QueryResponse::select_one().with_delay(Duration::from_millis(200));
        registry.register("SELECT 1", delayed);
        registry.fin_session_after("SELECT 1");
        registry.register("SELECT 2", QueryResponse::select_one());
    }
    let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    for (seq, sql) in [(1, "SELECT 1"), (2, "SELECT 2")] {
        let batch = build_sql_batch_packet(sql);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), seq, 4),
            &batch,
        )
        .await;
    }

    assert_eq!(
        frames_on(&mut client_io, 0, Duration::from_millis(500)).await,
        [(SmpFlags::Data, Some(0x81)), (SmpFlags::Fin, None)],
        "only SELECT 1's response, then the FIN"
    );
    drop(client_io);
    let (_, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("the mock ends with its connection")
        .unwrap();
    assert!(
        matches!(&details.protocol_violations[..], [only] if only.contains("SID 0")),
        "{:?}",
        details.protocol_violations
    );
}

/// A SQL batch, RPC or transaction manager request may carry
/// RESETCONNECTION or RESETCONNECTIONSKIPTRAN (MS-TDS 2.2.3.1.2), and its
/// response leads with the acknowledgment, ENVCHANGE type 18 (MS-TDS
/// 2.2.7.9), whatever the response is, an error or a rejection included.
/// A request withdrawn with EOM | IGNORE is ignored, its reset included,
/// so its answer is a single DONE with DONE_ERROR (MS-TDS 2.2.1.7).
/// However the request ends, the next one on the session, without a reset
/// bit, gets its own answer and no acknowledgment.
#[tokio::test]
async fn every_reset_carrying_request_is_acknowledged_first() {
    // ENVCHANGE (0xE3), Length 3, Type 18, empty new and old values.
    const RESET_ACK: [u8; 6] = [0xE3, 0x03, 0x00, 0x12, 0x00, 0x00];
    // DONE (0xFD) with Status DONE_ERROR, 0x0002 (MS-TDS 2.2.7.6).
    const DONE_ERROR: [u8; 3] = [0xFD, 0x02, 0x00];
    let (eom, withdraw) = (0x01, 0x03);
    let next = build_sql_batch_packet("UPDATE T SET A = 2");
    let headers = tm_body(0, 0)[..22].to_vec();
    // An odd byte count is no UTF-16 text (MS-TDS 2.2.6.7).
    let unparsable = [&headers[..], b"S\0E"].concat();
    // RPC by ProcID 10 (sp_executesql) without parameters (MS-TDS 2.2.6.6).
    let rpc = [&headers[..], &[0xFF, 0xFF, 10, 0, 0, 0]].concat();
    let batch = build_sql_batch_packet("UPDATE T SET A = 1")[PACKET_HEADER_SIZE..].to_vec();
    // A 26-byte Trace Activity header, which TDS 7.3 rejects (MS-TDS 2.2.5.3.3).
    let traced = [
        &48u32.to_le_bytes()[..],
        &headers[4..],
        &[26, 0, 0, 0, 3, 0],
        &[0; 20],
        &batch[22..],
    ]
    .concat();
    // A batch in two packets, the first of the packet size (MS-TDS 2.2.3.1.3).
    let long = build_sql_batch_packet(&format!("UPDATE T SET A = 1{}", " ".repeat(2021)))
        [PACKET_HEADER_SIZE..]
        .to_vec();
    let (head, tail) = long.split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);
    let (tds_7_3, tds_7_4) = (0x730B_0003, 0x7400_0004);
    // Each kind's packets as type, Status without the reset bit and body,
    // then how its answer starts and the tokens it holds. The reset bit
    // goes on the first packet.
    let kinds = [
        (
            "batch",
            tds_7_4,
            vec![(0x01, eom, batch.clone())],
            &RESET_ACK[..],
            vec!["ENVCHANGE 18", "DONE"],
        ),
        (
            "unparsable batch",
            tds_7_4,
            vec![(0x01, eom, unparsable)],
            &RESET_ACK[..],
            vec!["ENVCHANGE 18", "ERROR 50000", "DONE"],
        ),
        (
            "rejected batch",
            tds_7_3,
            vec![(0x01, eom, traced)],
            &RESET_ACK[..],
            vec!["ENVCHANGE 18", "ERROR 50000", "DONE"],
        ),
        (
            "RPC",
            tds_7_4,
            vec![(0x03, eom, rpc.clone())],
            &RESET_ACK[..],
            vec!["ENVCHANGE 18", "DONE"],
        ),
        (
            "BEGIN",
            tds_7_4,
            vec![(0x0E, eom, tm_body(TM_BEGIN_XACT, 0))],
            &RESET_ACK[..],
            vec!["ENVCHANGE 18", "ENVCHANGE 8", "DONE"],
        ),
        (
            "batch withdrawn in its only packet",
            tds_7_4,
            vec![(0x01, withdraw, batch)],
            &DONE_ERROR[..],
            vec!["DONE"],
        ),
        (
            "batch withdrawn after its first packet",
            tds_7_4,
            vec![(0x01, 0x00, head.to_vec()), (0x01, withdraw, tail.to_vec())],
            &DONE_ERROR[..],
            vec!["DONE"],
        ),
        (
            "RPC withdrawn",
            tds_7_4,
            vec![(0x03, withdraw, rpc)],
            &DONE_ERROR[..],
            vec!["DONE"],
        ),
        (
            "BEGIN withdrawn",
            tds_7_4,
            vec![(0x0E, withdraw, tm_body(TM_BEGIN_XACT, 0))],
            &DONE_ERROR[..],
            vec!["DONE"],
        ),
    ];
    for (kind, version, packets, lead, tokens) in kinds {
        for (reset, bit) in [("RESETCONNECTION", 0x08), ("RESETCONNECTIONSKIPTRAN", 0x10)] {
            let config = SmpMockConfig {
                login_ack_tds_version: version,
                ..SmpMockConfig::default()
            };
            let (mut client_io, _server_task) = spawn_mock(config);
            let mut wndw = 4;
            write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
            let mut seq = 0;
            for (packet_type, status, body) in &packets {
                let status = if seq == 0 { status | bit } else { *status };
                let packet = tds_packet(*packet_type, status, body);
                seq += 1;
                let hdr = SmpHeader::data(0, packet.len(), seq, wndw);
                write_frame(&mut client_io, hdr, &packet).await;
            }
            let mut wire = Vec::new();
            read_messages(&mut client_io, seq, &mut wndw, &mut wire, 1).await;

            let payload = message_payload(&wire);
            assert_eq!(payload.get(..lead.len()), Some(lead), "{kind} with {reset}");
            assert_eq!(token_names(&payload), tokens, "{kind} with {reset}");

            let hdr = SmpHeader::data(0, next.len(), seq + 1, wndw);
            write_frame(&mut client_io, hdr, &next).await;
            read_messages(&mut client_io, seq + 1, &mut wndw, &mut wire, 2).await;
            assert_eq!(
                token_names(&message_payloads(&wire)[1]),
                ["DONE"],
                "the request after {kind} with {reset}"
            );
        }
    }
}

/// An unparsable or ignored batch gets a response like any other, so
/// `server_fin_after_response_on_sid` sends `FIN` after it too.
#[tokio::test]
async fn every_response_on_a_fin_after_response_sid_is_followed_by_fin() {
    let unparsable = [&tm_body(0, 0)[..22], b"S\0E"].concat();
    let batch = build_sql_batch_packet("SELECT 1");
    let cases = [
        ("batch", batch.to_vec(), 0x81),
        (
            "unparsable batch",
            tds_packet(0x01, 0x01, &unparsable),
            0xAA,
        ),
        // EOM | IGNORE withdraws the batch; the server answers with one
        // DONE_ERROR (MS-TDS 2.2.1.7).
        (
            "ignored batch",
            tds_packet(0x01, 0x03, &batch[PACKET_HEADER_SIZE..]),
            0xFD,
        ),
    ];
    for (case, packet, first_token) in cases {
        let config = SmpMockConfig {
            server_fin_after_response_on_sid: Some(0),
            ..Default::default()
        };
        let (mut client_io, _server_task) = spawn_mock(config);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let hdr = SmpHeader::data(0, packet.len(), 1, 4);
        write_frame(&mut client_io, hdr, &packet).await;
        assert_eq!(
            frames_on(&mut client_io, 0, Duration::from_millis(300)).await,
            [(SmpFlags::Data, Some(first_token)), (SmpFlags::Fin, None)],
            "{case}"
        );
    }
}

/// A frame the mock sends: a DATA frame's SEQNUM, TDS status and first
/// token, an ACK's SEQNUM and WNDW, or a FIN's SEQNUM.
#[derive(Debug, PartialEq)]
enum Sent {
    Data(u32, u8, Option<u8>),
    Ack(u32, u32),
    Fin(u32),
}

/// Every DATA, ACK and FIN frame the mock sends on SID 0 until it is quiet
/// for `quiet` or closes.
async fn sent_on_sid_0<R: AsyncRead + Unpin>(r: &mut R, quiet: Duration) -> Vec<Sent> {
    let mut sent = Vec::new();
    while let Ok(Some((hdr, body))) = tokio::time::timeout(quiet, try_read_frame(r)).await {
        match hdr.flags {
            SmpFlags::Data if hdr.sid == 0 => sent.push(Sent::Data(
                hdr.seqnum,
                body[1],
                body.get(PACKET_HEADER_SIZE).copied(),
            )),
            SmpFlags::Ack if hdr.sid == 0 => sent.push(Sent::Ack(hdr.seqnum, hdr.wndw)),
            SmpFlags::Fin if hdr.sid == 0 => sent.push(Sent::Fin(hdr.seqnum)),
            _ => {}
        }
    }
    sent
}

/// The mock's own send order when it closes a session (MC-SMP 3.1.4.4):
/// whatever the session still owes, an ATTENTION's acknowledgment
/// included, goes out before one FIN, and nothing follows it, since a peer
/// that receives DATA, an ACK or a second FIN after a FIN SHOULD close the
/// connection (MC-SMP 3.1.5.1.1-3.1.5.1.3). Each FIN trigger meets each
/// way the response, or the mock's window credit, can be held and each
/// kind of acknowledgment.
#[tokio::test]
async fn a_server_fin_follows_everything_its_session_owes() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Trigger {
        Config,
        Registry,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Hold {
        Nothing,
        /// `empty_eom_delay` holds the response's last packet.
        HeldEom,
        /// The client opens its window only after the request.
        ClosedWindow,
        /// The response is still being produced when the ATTENTION arrives.
        InFlight,
        /// The mock withholds its receive window until a timer releases it
        /// (`stall_ack_on_sid`, `stall_ack_release_after`).
        StalledCredit,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Ack {
        NoAttention,
        Immediate,
        Delayed,
    }
    const COLMETADATA: Option<u8> = Some(0x81);
    const DONE: Option<u8> = Some(0xFD);
    const EOM: u8 = 0x01;
    const MORE: u8 = 0x00;
    let expected = |trigger: Trigger, hold: Hold, ack: Ack| {
        use Sent::{Data, Fin};
        match (hold, ack) {
            (Hold::HeldEom, Ack::NoAttention) => {
                vec![Data(1, MORE, COLMETADATA), Data(2, EOM, None), Fin(2)]
            }
            // The acknowledgment continues the response's message, which
            // its own held EOM ends: a client reads through to DONE_ATTN
            // (MS-TDS 4.19.2).
            (Hold::HeldEom, Ack::Immediate) => vec![
                Data(1, MORE, COLMETADATA),
                Data(2, MORE, DONE),
                Data(3, EOM, None),
                Fin(3),
            ],
            (Hold::HeldEom, Ack::Delayed) => vec![
                Data(1, MORE, COLMETADATA),
                Data(2, EOM, None),
                Data(3, MORE, DONE),
                Data(4, EOM, None),
                Fin(4),
            ],
            (_, Ack::NoAttention) => vec![Data(1, EOM, COLMETADATA), Fin(1)],
            // The ATTENTION ends the query before its response, so the
            // registry's FIN, which follows that response, never comes.
            (Hold::InFlight, _) if trigger == Trigger::Registry => vec![Data(1, EOM, DONE)],
            (Hold::InFlight, _) => vec![Data(1, EOM, DONE), Fin(1)],
            // The window opens while the acknowledgment is in flight, before
            // the FIN; after a FIN, nothing reopens it (MC-SMP 3.1.5.1.2).
            (Hold::StalledCredit, Ack::Delayed) => vec![
                Data(1, EOM, COLMETADATA),
                Sent::Ack(1, 5),
                Data(2, EOM, DONE),
                Fin(2),
            ],
            _ => vec![Data(1, EOM, COLMETADATA), Data(2, EOM, DONE), Fin(2)],
        }
    };

    let batch = build_sql_batch_packet("SELECT 1").to_vec();
    let attention = tds_packet(0x06, 0x01, &[]);
    let mut rows = Vec::new();
    for trigger in [Trigger::Config, Trigger::Registry] {
        for hold in [
            Hold::Nothing,
            Hold::HeldEom,
            Hold::ClosedWindow,
            Hold::InFlight,
            Hold::StalledCredit,
        ] {
            for ack in [Ack::NoAttention, Ack::Immediate, Ack::Delayed] {
                let request = match ack {
                    Ack::NoAttention => batch.clone(),
                    Ack::Immediate | Ack::Delayed => [&batch[..], &attention[..]].concat(),
                };
                rows.push(tokio::spawn(async move {
                    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
                    {
                        let mut registry = registry.lock().await;
                        if hold == Hold::InFlight {
                            registry.register(
                                "SELECT 1",
                                QueryResponse::select_one().with_delay(Duration::from_millis(200)),
                            );
                        }
                        if ack == Ack::Delayed {
                            registry.register(
                                ATTENTION_DELAY_KEY,
                                QueryResponse::select_one().with_delay(Duration::from_millis(300)),
                            );
                        }
                        if trigger == Trigger::Registry {
                            registry.fin_session_after("SELECT 1");
                        }
                    }
                    let config = SmpMockConfig {
                        server_fin_after_response_on_sid: (trigger == Trigger::Config).then_some(0),
                        empty_eom_after_response: hold == Hold::HeldEom,
                        empty_eom_delay: (hold == Hold::HeldEom)
                            .then_some(Duration::from_millis(100)),
                        stall_ack_on_sid: (hold == Hold::StalledCredit).then_some(0),
                        stall_ack_release_after: (hold == Hold::StalledCredit)
                            .then_some(Duration::from_millis(150)),
                        ..Default::default()
                    };
                    let (mut client_io, server_task) = spawn_mock_with(config, registry);
                    let window = if hold == Hold::ClosedWindow { 0 } else { 4 };
                    write_frame(&mut client_io, SmpHeader::syn(0, window), &[]).await;
                    let hdr = SmpHeader::data(0, request.len(), 1, window);
                    write_frame(&mut client_io, hdr, &request).await;
                    if hold == Hold::ClosedWindow {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        write_frame(&mut client_io, SmpHeader::ack(0, 1, 4), &[]).await;
                    }
                    let sent = sent_on_sid_0(&mut client_io, Duration::from_millis(600)).await;
                    drop(client_io);
                    let (result, details) = server_task.await.unwrap();
                    result.unwrap();
                    assert_eq!(details.protocol_violations, Vec::<String>::new());
                    ((trigger, hold, ack), sent)
                }));
            }
        }
    }
    let total = rows.len();
    let mut wrong = Vec::new();
    for row in rows {
        let ((trigger, hold, ack), sent) = row.await.unwrap();
        let want = expected(trigger, hold, ack);
        if sent != want {
            wrong.push(format!(
                "{trigger:?}, {hold:?}, {ack:?}: sent {sent:?}, expected {want:?}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {total} rows differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// `close_connection_after` and `fin_session_after` on the same batch: the
/// response goes out and the connection closes, with no FIN first.
#[tokio::test]
async fn close_connection_after_takes_precedence_over_fin_session_after() {
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    {
        let mut registry = registry.lock().await;
        registry.close_connection_after("SELECT 1");
        registry.fin_session_after("SELECT 1");
    }
    let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let batch = build_sql_batch_packet("SELECT 1");
    let hdr = SmpHeader::data(0, batch.len(), 1, 4);
    write_frame(&mut client_io, hdr, &batch).await;
    assert_eq!(
        sent_on_sid_0(&mut client_io, Duration::from_millis(600)).await,
        [Sent::Data(1, 0x01, Some(0x81))]
    );
    let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("the mock closed the connection")
        .unwrap();
    result.unwrap();
    assert_eq!(details.protocol_violations, Vec::<String>::new());
}

/// LOGINACK's TDS version values (MS-TDS 2.2.7.14, product behavior note
/// 72) before TDS 7.3 exempt a client from sending full packets
/// (MS-TDS 2.2.3.1.3); TDS 8.0 is 0x08000000.
#[test]
fn tds_versions_from_7_3_on_require_full_packets() {
    for (version, required) in [
        (0x0700_0000, false),
        (0x0701_0000, false),
        (0x7100_0001, false),
        (0x7209_0002, false),
        (0x730A_0003, true),
        (0x730B_0003, true),
        (0x7400_0004, true),
        (0x0800_0000, true),
    ] {
        assert_eq!(requires_full_packets(version), required, "0x{version:08X}");
    }
}

/// From TDS 7.3 on, a request packet that does not end its message has the
/// negotiated packet size (MS-TDS 2.2.3.1.3). The mock answers a request
/// sent in shorter packets as before and records it once per message.
#[tokio::test]
async fn a_request_packet_that_does_not_end_its_message_has_the_packet_size() {
    const TDS_7_2: u32 = 0x7209_0002;
    const TDS_7_4: u32 = 0x7400_0004;
    let headers = &tm_body(0, 0)[..22];
    let select = build_sql_batch_packet("SELECT 1")[PACKET_HEADER_SIZE..].to_vec();
    // 4,100 bytes: a full first packet and a 20-byte last one.
    let long = build_sql_batch_packet(&format!("SELECT 1{}", " ".repeat(2031)))
        [PACKET_HEADER_SIZE..]
        .to_vec();
    assert_eq!(long.len(), 4100);
    // RPC by ProcID 10 (sp_executesql) without parameters (MS-TDS 2.2.6.6).
    let rpc = [headers, &[0xFF, 0xFF, 10, 0, 0, 0]].concat();
    let begin = tm_body(TM_BEGIN_XACT, 0);
    // `body` cut into packets at `cuts`; only the last ends the message.
    let message = |packet_type: u8, body: &[u8], cuts: &[usize]| {
        let bounds = [&[0][..], cuts, &[body.len()]].concat();
        bounds
            .windows(2)
            .enumerate()
            .map(|(i, w)| {
                let status = if i + 2 == bounds.len() { 0x01 } else { 0x00 };
                tds_packet(packet_type, status, &body[w[0]..w[1]])
            })
            .collect::<Vec<_>>()
    };
    let short = |kind: &str, length: usize| {
        format!(
            "{kind} packet of {length} bytes on SID 0 does not end its message but is \
             shorter than the 4096-byte packet size (MS-TDS 2.2.3.1.3)"
        )
    };
    let cases = [
        (
            "SqlBatch in 3 short packets",
            TDS_7_4,
            vec![message(0x01, &select, &[10, 20])],
            vec![short("SqlBatch", 18)],
        ),
        (
            "SqlBatch in a full and a short packet",
            TDS_7_4,
            vec![message(0x01, &long, &[4088])],
            vec![],
        ),
        (
            "SqlBatch in 1 packet",
            TDS_7_4,
            vec![message(0x01, &select, &[])],
            vec![],
        ),
        (
            "SqlBatch in 2 short packets under TDS 7.2",
            TDS_7_2,
            vec![message(0x01, &select, &[10])],
            vec![],
        ),
        (
            "RpcRequest in 2 short packets",
            TDS_7_4,
            vec![message(0x03, &rpc, &[10])],
            vec![short("RpcRequest", 18)],
        ),
        (
            "TransactionManager in 2 short packets",
            TDS_7_4,
            vec![message(0x0E, &begin, &[10])],
            vec![short("TransactionManager", 18)],
        ),
        (
            "BulkLoad in 2 short packets",
            TDS_7_4,
            vec![message(0x07, &valid_bulk_load_stream(&[1]), &[2])],
            vec![short("BulkLoad", 10)],
        ),
        (
            "2 SqlBatches in 2 short packets each",
            TDS_7_4,
            vec![message(0x01, &select, &[10]), message(0x01, &select, &[10])],
            vec![short("SqlBatch", 18), short("SqlBatch", 18)],
        ),
    ];
    for (case, login_ack_tds_version, messages, expected) in cases {
        let config = SmpMockConfig {
            login_ack_tds_version,
            ..Default::default()
        };
        let (mut client_io, server_task) = spawn_mock(config);
        let mut wndw = 4;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let (mut seq, mut wire) = (0, Vec::new());
        for (answered, packets) in messages.iter().enumerate() {
            for packet in packets {
                seq += 1;
                let hdr = SmpHeader::data(0, packet.len(), seq, wndw);
                write_frame(&mut client_io, hdr, packet).await;
            }
            read_messages(&mut client_io, seq, &mut wndw, &mut wire, answered + 1).await;
        }
        drop(client_io);
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        assert!(result.is_ok(), "{case}: {result:?}");
        assert_eq!(details.protocol_violations, expected, "{case}");
    }
}

/// MS-TDS 2.2.3.1.2 constrains the Status a client sends: IGNORE needs EOM,
/// RESETCONNECTION and RESETCONNECTIONSKIPTRAN exclude each other, a reset
/// bit belongs in the first packet of a batch, RPC or transaction manager
/// request, and the unused bits are ignored. SQL Server's reaction to a
/// breach is unverified, so the mock records each one and answers as
/// before: one acknowledgment for a reset, nothing for a reset bit it
/// ignores, and DONE for a withdrawn request (MS-TDS 2.2.1.7).
#[tokio::test]
async fn every_status_rule_on_a_client_packet_is_checked() {
    let headers = &tm_body(0, 0)[..22];
    let update = build_sql_batch_packet("UPDATE T SET A = 1")[PACKET_HEADER_SIZE..].to_vec();
    // 4,100 bytes: a full first packet and a 12-byte last one.
    let long = build_sql_batch_packet(&format!("UPDATE T SET A = 1{}", " ".repeat(2021)))
        [PACKET_HEADER_SIZE..]
        .to_vec();
    assert_eq!(long.len(), 4100);
    let (first, last) = long.split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);
    // RPC by ProcID 10 (sp_executesql) without parameters (MS-TDS 2.2.6.6).
    let rpc = [headers, &[0xFF, 0xFF, 10, 0, 0, 0]].concat();
    let begin = tm_body(TM_BEGIN_XACT, 0);
    let rule =
        |kind: &str, breach: &str| format!("{kind} packet on SID 0 {breach} (MS-TDS 2.2.3.1.2)");
    let ignore = |kind| rule(kind, "sets IGNORE without EOM");
    let both = |kind| {
        rule(
            kind,
            "sets both RESETCONNECTION and RESETCONNECTIONSKIPTRAN",
        )
    };
    let later = |kind| rule(kind, "sets a reset bit but does not start its message");
    let carrier = |kind| {
        rule(
            kind,
            "sets a reset bit, which only a batch, RPC or transaction manager request carries",
        )
    };
    let one = |packet_type, status, body: &[u8]| vec![tds_packet(packet_type, status, body)];
    let two = |first_status, last_status| {
        vec![
            tds_packet(0x01, first_status, first),
            tds_packet(0x01, last_status, last),
        ]
    };
    let (done, reset) = (vec!["DONE"], vec!["ENVCHANGE 18", "DONE"]);
    let cases = [
        ("batch, EOM", one(0x01, 0x01, &update), done.clone(), vec![]),
        (
            "batch, EOM | 0x04",
            one(0x01, 0x05, &update),
            done.clone(),
            vec![],
        ),
        (
            "batch, EOM | 0x20",
            one(0x01, 0x21, &update),
            done.clone(),
            vec![],
        ),
        (
            "batch, EOM | 0x40",
            one(0x01, 0x41, &update),
            done.clone(),
            vec![],
        ),
        (
            "batch, EOM | 0x80",
            one(0x01, 0x81, &update),
            done.clone(),
            vec![],
        ),
        (
            "batch, EOM | IGNORE",
            one(0x01, 0x03, &update),
            done.clone(),
            vec![],
        ),
        (
            "batch, IGNORE without EOM",
            one(0x01, 0x02, &update),
            done.clone(),
            vec![ignore("SqlBatch")],
        ),
        (
            "transaction manager request, IGNORE without EOM",
            one(0x0E, 0x02, &begin),
            done.clone(),
            vec![ignore("TransactionManager")],
        ),
        (
            "batch withdrawn by EOM | IGNORE",
            two(0x00, 0x03),
            done.clone(),
            vec![],
        ),
        (
            "batch, RESETCONNECTION",
            one(0x01, 0x09, &update),
            reset.clone(),
            vec![],
        ),
        (
            "batch, RESETCONNECTIONSKIPTRAN",
            one(0x01, 0x11, &update),
            reset.clone(),
            vec![],
        ),
        (
            "batch, both reset bits",
            one(0x01, 0x19, &update),
            reset.clone(),
            vec![both("SqlBatch")],
        ),
        (
            "RPC, both reset bits",
            one(0x03, 0x19, &rpc),
            reset.clone(),
            vec![both("RpcRequest")],
        ),
        (
            "BEGIN, both reset bits",
            one(0x0E, 0x19, &begin),
            vec!["ENVCHANGE 18", "ENVCHANGE 8", "DONE"],
            vec![both("TransactionManager")],
        ),
        (
            "batch, reset bit on its first packet",
            two(0x08, 0x01),
            reset.clone(),
            vec![],
        ),
        (
            "batch, reset bit on its last packet",
            two(0x00, 0x09),
            done.clone(),
            vec![later("SqlBatch")],
        ),
        (
            "bulk load, reset bit",
            one(0x07, 0x09, &valid_bulk_load_stream(&[1])),
            reset.clone(),
            vec![carrier("BulkLoad")],
        ),
    ];
    let mut failures = Vec::new();
    for (case, packets, tokens, violations) in cases {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        let mut wndw = 4;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let mut seq = 0;
        for packet in &packets {
            seq += 1;
            let hdr = SmpHeader::data(0, packet.len(), seq, wndw);
            write_frame(&mut client_io, hdr, packet).await;
        }
        let mut wire = Vec::new();
        read_messages(&mut client_io, seq, &mut wndw, &mut wire, 1).await;
        drop(client_io);
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        let observed = (
            token_names(&message_payload(&wire)),
            details.protocol_violations,
            result.is_ok(),
        );
        let expected = (
            tokens.iter().map(ToString::to_string).collect(),
            violations,
            true,
        );
        if observed != expected {
            failures.push(format!(
                "{case}\n  expected {expected:?}\n  observed {observed:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An attention signal carries no data (MS-TDS 2.2.3.1.1). SQL Server's
/// reaction to one that does is unverified, so the mock records it and
/// acknowledges the attention as before.
#[tokio::test]
async fn an_attention_signal_carries_no_data() {
    // DONE (0xFD) with Status DONE_ATTN, 0x0020 (MS-TDS 2.2.7.6).
    const DONE_ATTN: [u8; 3] = [0xFD, 0x20, 0x00];
    let data = |bytes: usize| {
        format!(
            "Attention packet on SID 0 carries {bytes} bytes of data, where an attention \
             signal has none (MS-TDS 2.2.3.1.1)"
        )
    };
    // Only a batch, RPC or transaction manager request carries a reset bit
    // (MS-TDS 2.2.3.1.2): a breach in the same packet the data must not mask.
    let reset_bit = "Attention packet on SID 0 sets a reset bit, which only a batch, RPC or \
                     transaction manager request carries (MS-TDS 2.2.3.1.2)";
    let cases = [
        ("no data", 0x01, vec![], vec![]),
        ("1 byte", 0x01, vec![0], vec![data(1)]),
        ("8 bytes", 0x01, vec![0; 8], vec![data(8)]),
        (
            "8 bytes and a reset bit",
            0x09,
            vec![0; 8],
            vec![reset_bit.to_string(), data(8)],
        ),
    ];
    let mut failures = Vec::new();
    for (case, status, body, violations) in cases {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        let mut wndw = 4;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let packet = tds_packet(PacketType::Attention as u8, status, &body);
        let hdr = SmpHeader::data(0, packet.len(), 1, wndw);
        write_frame(&mut client_io, hdr, &packet).await;
        let mut wire = Vec::new();
        read_messages(&mut client_io, 1, &mut wndw, &mut wire, 1).await;
        drop(client_io);
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        let payload = message_payload(&wire);
        let observed = (
            payload.get(..3).map(<[u8]>::to_vec),
            token_names(&payload),
            details.protocol_violations,
            result.is_ok(),
        );
        let expected = (
            Some(DONE_ATTN.to_vec()),
            vec!["DONE".to_string()],
            violations,
            true,
        );
        if observed != expected {
            failures.push(format!(
                "{case}\n  expected {expected:?}\n  observed {observed:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// MS-TDS constrains the body of a batch, RPC or transaction manager
/// request: ALL_HEADERS' TotalLength and headers, one Transaction
/// Descriptor header of 18 bytes, each header at most once and of a defined
/// type, Query Notifications fields of whole UTF-16 code units and no such
/// header on a transaction manager request, and a 26-byte Trace Activity
/// header, none below TDS 7.4 (2.2.5.3 to 2.2.5.3.3); a SQLText of whole
/// UTF-16 code units (2.2.6.7); and a defined RequestType (2.2.6.9). A
/// request with a Trace Activity header below TDS 7.4 is rejected with an
/// error, as 2.2.5.3.3 requires; for RPC requests, other ALL_HEADERS
/// breaches close the connection with a protocol error; for batch and
/// transaction manager requests SQL Server's reaction is unverified, so the
/// mock records each breach and answers as before. Rows pair breaches, so one
/// cannot mask another. A lone surrogate
/// is text, not wire structure, and Microsoft.Data.SqlClient sends an
/// OutstandingRequestCount above 1 under MARS (MS-TDS 2.2.5.3.2;
/// Microsoft.Data.SqlClient TdsParser.WriteMarsHeaderData), so neither is
/// recorded.
#[tokio::test]
async fn every_request_body_rule_is_checked() {
    const TDS_7_3: u32 = 0x730B_0003;
    const TDS_7_4: u32 = 0x7400_0004;
    let le32 = |value: usize| u32::try_from(value).unwrap().to_le_bytes().to_vec();
    // HeaderLength counts itself; then HeaderType and HeaderData (2.2.5.3).
    let header = |kind: u16, data: &[u8]| {
        [
            le32(6 + data.len()),
            kind.to_le_bytes().to_vec(),
            data.to_vec(),
        ]
        .concat()
    };
    // TransactionDescriptor 0 and an OutstandingRequestCount (2.2.5.3.2).
    let td = |count: u32| header(2, &[vec![0; 8], count.to_le_bytes().to_vec()].concat());
    // Empty NotifyId and SSBDeployment (2.2.5.3.1).
    let qn = header(1, &[0, 0, 0, 0]);
    // A 16-byte activity GUID and a 4-byte sequence (2.2.5.3.3).
    let trace = header(3, &[0; 20]);
    let all = |headers: &[&[u8]]| {
        let headers = headers.concat();
        [le32(4 + headers.len()), headers].concat()
    };
    let text = |sql: &str| -> Vec<u8> { sql.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let batch = |headers: Vec<u8>, sql: &str| [headers, text(sql)].concat();
    // ProcID 10 (sp_executesql), no option flags or parameters (2.2.6.6).
    let rpc = |headers: Vec<u8>| [headers, vec![0xFF, 0xFF, 10, 0, 0, 0]].concat();
    let tm = |headers: Vec<u8>, request: &[u8]| [headers, request.to_vec()].concat();
    // TM_BEGIN_XACT, ISOLATION_LEVEL 0 and an empty BEGIN_XACT_NAME (2.2.6.9).
    let begin = [5, 0, 0, 0];
    let std = || all(&[&td(1)]);
    let (done, error, begun) = (
        vec!["DONE"],
        vec!["ERROR 50000", "DONE"],
        vec!["ENVCHANGE 8", "DONE"],
    );
    let rule = |kind: &str, breach: &str| format!("{kind} message on SID 0 {breach}");
    let no_td = "has no Transaction Descriptor header, which it requires (MS-TDS 2.2.5.3)";
    let below_7_4 = "carries a Trace Activity header, which a client must not send below TDS 7.4 \
                     (MS-TDS 2.2.5.3.3)";
    let one_left = "leaves 1 bytes of ALL_HEADERS after its last header, too few for another \
                    (MS-TDS 2.2.5.3)";
    // The case, LOGINACK's TDS version, the packet type and body, the tokens
    // answered and the violations recorded.
    type Row = (
        &'static str,
        u32,
        u8,
        Vec<u8>,
        Vec<&'static str>,
        Vec<String>,
    );
    let cases: Vec<Row> = vec![
        (
            "batch",
            TDS_7_4,
            0x01,
            batch(std(), "UPDATE T"),
            done.clone(),
            vec![],
        ),
        (
            "batch, every optional header once",
            TDS_7_4,
            0x01,
            batch(all(&[&qn, &td(1), &trace]), "UPDATE T"),
            done.clone(),
            vec![],
        ),
        // NotifyId "n", SSBDeployment "sb" and a NotifyTimeout of 10,000 ms.
        (
            "batch, Query Notifications fields and NotifyTimeout",
            TDS_7_4,
            0x01,
            batch(
                all(&[
                    &header(
                        1,
                        &[2, 0, b'n', 0, 4, 0, b's', 0, b'b', 0, 0x10, 0x27, 0, 0],
                    ),
                    &td(1),
                ]),
                "UPDATE T",
            ),
            done.clone(),
            vec![],
        ),
        (
            "batch, OutstandingRequestCount 2",
            TDS_7_4,
            0x01,
            batch(all(&[&td(2)]), "UPDATE T"),
            done.clone(),
            vec![],
        ),
        (
            "batch, lone surrogate",
            TDS_7_4,
            0x01,
            [std(), vec![0x00, 0xD8]].concat(),
            error.clone(),
            vec![],
        ),
        ("RPC", TDS_7_4, 0x03, rpc(std()), done.clone(), vec![]),
        (
            "BEGIN",
            TDS_7_4,
            0x0E,
            tm(std(), &begin),
            begun.clone(),
            vec![],
        ),
        (
            "TM_GET_DTC_ADDRESS",
            TDS_7_4,
            0x0E,
            tm(std(), &[0, 0, 0, 0]),
            done.clone(),
            vec![],
        ),
        // Each other RequestType 2.2.6.9 defines, with its payload.
        (
            "TM_PROPAGATE_XACT",
            TDS_7_4,
            0x0E,
            tm(std(), &[1, 0, 0, 0]),
            done.clone(),
            vec![],
        ),
        (
            "TM_PROMOTE_XACT",
            TDS_7_4,
            0x0E,
            tm(std(), &[6, 0]),
            done.clone(),
            vec![],
        ),
        (
            "TM_COMMIT_XACT",
            TDS_7_4,
            0x0E,
            tm(std(), &[7, 0, 0, 0]),
            vec!["ENVCHANGE 9", "DONE"],
            vec![],
        ),
        (
            "TM_ROLLBACK_XACT",
            TDS_7_4,
            0x0E,
            tm(std(), &[8, 0, 0, 0]),
            vec!["ENVCHANGE 10", "DONE"],
            vec![],
        ),
        (
            "TM_SAVE_XACT",
            TDS_7_4,
            0x0E,
            tm(std(), &[9, 0, 2, b'x', 0]),
            done.clone(),
            vec![],
        ),
        // Only a batch's body after ALL_HEADERS is UTF-16 text. A 1-char-named
        // NULLTYPE parameter is 5 bytes (odd) and valid MS-TDS 2.2.6.6 ParameterData.
        (
            "RPC, odd-length parameter data",
            TDS_7_4,
            0x03,
            [rpc(std()), vec![1, b'a', 0, 0, 0x1F]].concat(),
            done.clone(),
            vec![],
        ),
        (
            "batch, empty body",
            TDS_7_4,
            0x01,
            vec![],
            error.clone(),
            vec![rule(
                "SqlBatch",
                "has 0 bytes, too few for ALL_HEADERS' TotalLength (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "RPC, 3-byte body",
            TDS_7_4,
            0x03,
            vec![22, 0, 0],
            vec![],
            vec![rule(
                "RpcRequest",
                "has 3 bytes, too few for ALL_HEADERS' TotalLength (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, TotalLength 3",
            TDS_7_4,
            0x01,
            [le32(3), text("SE")].concat(),
            error.clone(),
            vec![rule(
                "SqlBatch",
                "gives ALL_HEADERS a TotalLength of 3 in a body of 8 bytes (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, TotalLength past the body",
            TDS_7_4,
            0x01,
            [le32(40), td(1), text("SE")].concat(),
            error.clone(),
            vec![rule(
                "SqlBatch",
                "gives ALL_HEADERS a TotalLength of 40 in a body of 26 bytes \
                 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "RPC, 5 bytes after the last header",
            TDS_7_4,
            0x03,
            rpc(all(&[&td(1), &[0; 5]])),
            vec![],
            vec![rule(
                "RpcRequest",
                "leaves 5 bytes of ALL_HEADERS after its last header, too few for another \
                 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "BEGIN, HeaderLength 5",
            TDS_7_4,
            0x0E,
            tm(all(&[&td(1), &[le32(5), vec![2, 0]].concat()]), &begin),
            begun.clone(),
            vec![rule(
                "TransactionManager",
                "has an ALL_HEADERS header at offset 22 whose HeaderLength 5 does not fit \
                 TotalLength 28 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, a header past TotalLength",
            TDS_7_4,
            0x01,
            batch(
                [le32(22), le32(40), td(1)[4..].to_vec()].concat(),
                "UPDATE T",
            ),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has an ALL_HEADERS header at offset 4 whose HeaderLength 40 does not fit \
                 TotalLength 22 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, no Transaction Descriptor header",
            TDS_7_4,
            0x01,
            batch(all(&[]), "UPDATE T"),
            done.clone(),
            vec![rule("SqlBatch", no_td)],
        ),
        (
            "RPC, only a Trace Activity header",
            TDS_7_4,
            0x03,
            rpc(all(&[&trace])),
            vec![],
            vec![rule("RpcRequest", no_td)],
        ),
        (
            "BEGIN, no Transaction Descriptor header",
            TDS_7_4,
            0x0E,
            tm(all(&[]), &begin),
            begun.clone(),
            vec![rule("TransactionManager", no_td)],
        ),
        (
            "batch, two Transaction Descriptor headers",
            TDS_7_4,
            0x01,
            batch(all(&[&td(1), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has 2 Transaction Descriptor headers, where each appears at most once \
                 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "RPC, two Query Notifications headers",
            TDS_7_4,
            0x03,
            rpc(all(&[&qn, &qn, &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has 2 Query Notifications headers, where each appears at most once \
                 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "BEGIN, two Trace Activity headers",
            TDS_7_4,
            0x0E,
            tm(all(&[&td(1), &trace, &trace]), &begin),
            begun.clone(),
            vec![rule(
                "TransactionManager",
                "has 2 Trace Activity headers, where each appears at most once \
                 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "BEGIN, a Query Notifications header",
            TDS_7_4,
            0x0E,
            tm(all(&[&qn, &td(1)]), &begin),
            begun.clone(),
            vec![rule(
                "TransactionManager",
                "carries a Query Notifications header, which a transaction manager request \
                 must not (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, a Trace Activity header under TDS 7.3",
            TDS_7_3,
            0x01,
            batch(all(&[&td(1), &trace]), "UPDATE T"),
            error.clone(),
            vec![rule("SqlBatch", below_7_4)],
        ),
        (
            "RPC, a Trace Activity header under TDS 7.3",
            TDS_7_3,
            0x03,
            rpc(all(&[&td(1), &trace])),
            error.clone(),
            vec![rule("RpcRequest", below_7_4)],
        ),
        // Rejected, the BEGIN begins nothing.
        (
            "BEGIN, a Trace Activity header under TDS 7.3",
            TDS_7_3,
            0x0E,
            tm(all(&[&td(1), &trace]), &begin),
            error.clone(),
            vec![rule("TransactionManager", below_7_4)],
        ),
        (
            "batch, a 25-byte Trace Activity header",
            TDS_7_4,
            0x01,
            batch(all(&[&td(1), &header(3, &[0; 19])]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Trace Activity header of 25 bytes, not 26 (MS-TDS 2.2.5.3.3)",
            )],
        ),
        (
            "RPC, a 27-byte Trace Activity header",
            TDS_7_4,
            0x03,
            rpc(all(&[&td(1), &header(3, &[0; 21])])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Trace Activity header of 27 bytes, not 26 (MS-TDS 2.2.5.3.3)",
            )],
        ),
        (
            "batch, a Query Notifications header ending before NotifyId's length",
            TDS_7_4,
            0x01,
            batch(all(&[&header(1, &[]), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Query Notifications header that ends before NotifyId's length \
                 (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "RPC, a Query Notifications header with one byte of NotifyId's length",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(1, &[0]), &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Query Notifications header that ends before NotifyId's length \
                 (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "batch, an odd NotifyId",
            TDS_7_4,
            0x01,
            batch(all(&[&header(1, &[1, 0, b'a', 0, 0]), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Query Notifications header whose NotifyId byte count, 1, is odd \
                 (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "RPC, a NotifyId past HeaderLength",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(1, &[10, 0, b'a', 0]), &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Query Notifications header whose NotifyId byte count, 10, runs past \
                 its HeaderLength (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "batch, a Query Notifications header ending before SSBDeployment's length",
            TDS_7_4,
            0x01,
            batch(all(&[&header(1, &[0, 0, 0]), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Query Notifications header that ends before SSBDeployment's length \
                 (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "RPC, an odd SSBDeployment",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(1, &[0, 0, 3, 0, b'a', 0, b'b']), &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Query Notifications header whose SSBDeployment byte count, 3, is \
                 odd (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "batch, an SSBDeployment past HeaderLength",
            TDS_7_4,
            0x01,
            batch(all(&[&header(1, &[0, 0, 8, 0, 0, 0]), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Query Notifications header whose SSBDeployment byte count, 8, runs \
                 past its HeaderLength (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "RPC, 2 bytes after SSBDeployment",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(1, &[0, 0, 0, 0, 0, 0]), &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Query Notifications header with 2 bytes after SSBDeployment, where \
                 only a 4-byte NotifyTimeout may follow (MS-TDS 2.2.5.3.1)",
            )],
        ),
        (
            "batch, 5 bytes after SSBDeployment",
            TDS_7_4,
            0x01,
            batch(
                all(&[&header(1, &[0, 0, 0, 0, 1, 0, 0, 0, 9]), &td(1)]),
                "UPDATE T",
            ),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Query Notifications header with 5 bytes after SSBDeployment, where \
                 only a 4-byte NotifyTimeout may follow (MS-TDS 2.2.5.3.1)",
            )],
        ),
        // A rule that holds once its header is seen still holds when a
        // malformed suffix ends the walk; only an absent header needs it all.
        (
            "batch, a Trace Activity header and a junk byte under TDS 7.3",
            TDS_7_3,
            0x01,
            batch(all(&[&td(1), &trace, &[0]]), "UPDATE T"),
            error.clone(),
            vec![rule("SqlBatch", one_left), rule("SqlBatch", below_7_4)],
        ),
        (
            "BEGIN, a Query Notifications header and a junk byte",
            TDS_7_4,
            0x0E,
            tm(all(&[&qn, &td(1), &[0]]), &begin),
            begun.clone(),
            vec![
                rule("TransactionManager", one_left),
                rule(
                    "TransactionManager",
                    "carries a Query Notifications header, which a transaction manager \
                     request must not (MS-TDS 2.2.5.3)",
                ),
            ],
        ),
        (
            "batch, two Transaction Descriptor headers and a junk byte",
            TDS_7_4,
            0x01,
            batch(all(&[&td(1), &td(1), &[0]]), "UPDATE T"),
            done.clone(),
            vec![
                rule("SqlBatch", one_left),
                rule(
                    "SqlBatch",
                    "has 2 Transaction Descriptor headers, where each appears at most once \
                     (MS-TDS 2.2.5.3)",
                ),
            ],
        ),
        (
            "batch, a junk byte and no Transaction Descriptor header",
            TDS_7_4,
            0x01,
            batch(all(&[&[0]]), "UPDATE T"),
            done.clone(),
            vec![rule("SqlBatch", one_left)],
        ),
        (
            "batch, a header of undefined type 4",
            TDS_7_4,
            0x01,
            batch(all(&[&td(1), &header(4, &[])]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has an ALL_HEADERS header of undefined type 0x0004 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "RPC, a header of undefined type 0",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(0, &[1, 2]), &td(1)])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has an ALL_HEADERS header of undefined type 0x0000 (MS-TDS 2.2.5.3)",
            )],
        ),
        (
            "batch, an undefined header and no Transaction Descriptor header",
            TDS_7_4,
            0x01,
            batch(all(&[&header(4, &[])]), "UPDATE T"),
            done.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has an ALL_HEADERS header of undefined type 0x0004 (MS-TDS 2.2.5.3)",
                ),
                rule("SqlBatch", no_td),
            ],
        ),
        // A header that overruns TotalLength still names its type within its
        // own HeaderLength, so the rules on that type's presence hold.
        (
            "batch, a Trace Activity header past TotalLength under TDS 7.3",
            TDS_7_3,
            0x01,
            batch(
                [le32(48), td(1), le32(40), vec![3, 0], vec![0; 20]].concat(),
                "UPDATE T",
            ),
            error.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has an ALL_HEADERS header at offset 22 whose HeaderLength 40 does not \
                     fit TotalLength 48 (MS-TDS 2.2.5.3)",
                ),
                rule("SqlBatch", below_7_4),
            ],
        ),
        (
            "BEGIN, a Query Notifications header past TotalLength",
            TDS_7_4,
            0x0E,
            tm(
                [le32(32), td(1), le32(30), vec![1, 0], vec![0; 4]].concat(),
                &begin,
            ),
            begun.clone(),
            vec![
                rule(
                    "TransactionManager",
                    "has an ALL_HEADERS header at offset 22 whose HeaderLength 30 does not \
                     fit TotalLength 32 (MS-TDS 2.2.5.3)",
                ),
                rule(
                    "TransactionManager",
                    "carries a Query Notifications header, which a transaction manager \
                     request must not (MS-TDS 2.2.5.3)",
                ),
            ],
        ),
        // A field of an odd byte count still ends where its count says, so
        // the fields after it are checked too.
        (
            "batch, an odd NotifyId and an odd SSBDeployment",
            TDS_7_4,
            0x01,
            batch(
                all(&[&header(1, &[1, 0, b'a', 1, 0, b'b']), &td(1)]),
                "UPDATE T",
            ),
            done.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has a Query Notifications header whose NotifyId byte count, 1, is odd \
                     (MS-TDS 2.2.5.3.1)",
                ),
                rule(
                    "SqlBatch",
                    "has a Query Notifications header whose SSBDeployment byte count, 1, is \
                     odd (MS-TDS 2.2.5.3.1)",
                ),
            ],
        ),
        (
            "RPC, an odd SSBDeployment and 2 trailing bytes",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(1, &[0, 0, 1, 0, b'x', 0, 0]), &td(1)])),
            vec![],
            vec![
                rule(
                    "RpcRequest",
                    "has a Query Notifications header whose SSBDeployment byte count, 1, is \
                     odd (MS-TDS 2.2.5.3.1)",
                ),
                rule(
                    "RpcRequest",
                    "has a Query Notifications header with 2 bytes after SSBDeployment, \
                     where only a 4-byte NotifyTimeout may follow (MS-TDS 2.2.5.3.1)",
                ),
            ],
        ),
        // Each breach next to an unrelated later one: neither masks the other.
        (
            "batch, a header past TotalLength and an odd SQLText",
            TDS_7_4,
            0x01,
            [
                le32(22),
                le32(40),
                td(1)[4..].to_vec(),
                text("UPDATE T"),
                vec![0x20],
            ]
            .concat(),
            error.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has an ALL_HEADERS header at offset 4 whose HeaderLength 40 does not \
                     fit TotalLength 22 (MS-TDS 2.2.5.3)",
                ),
                rule(
                    "SqlBatch",
                    "has a SQLText of 17 bytes, not whole UTF-16 code units (MS-TDS 2.2.6.7)",
                ),
            ],
        ),
        (
            "TM, a header past TotalLength and RequestType 2",
            TDS_7_4,
            0x0E,
            tm(
                [le32(22), le32(40), td(1)[4..].to_vec()].concat(),
                &[2, 0, 0, 0],
            ),
            done.clone(),
            vec![
                rule(
                    "TransactionManager",
                    "has an ALL_HEADERS header at offset 4 whose HeaderLength 40 does not \
                     fit TotalLength 22 (MS-TDS 2.2.5.3)",
                ),
                rule(
                    "TransactionManager",
                    "names RequestType 2, which is undefined; a server SHOULD disconnect \
                     (MS-TDS 2.2.6.9)",
                ),
            ],
        ),
        (
            "batch, a 25-byte Trace Activity header under TDS 7.3",
            TDS_7_3,
            0x01,
            batch(all(&[&td(1), &header(3, &[0; 19])]), "UPDATE T"),
            error.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has a Trace Activity header of 25 bytes, not 26 (MS-TDS 2.2.5.3.3)",
                ),
                rule("SqlBatch", below_7_4),
            ],
        ),
        (
            "batch, a 17-byte Transaction Descriptor header and a second one",
            TDS_7_4,
            0x01,
            batch(all(&[&header(2, &[0; 11]), &td(1)]), "UPDATE T"),
            done.clone(),
            vec![
                rule(
                    "SqlBatch",
                    "has a Transaction Descriptor header of 17 bytes, not 18 (MS-TDS 2.2.5.3.2)",
                ),
                rule(
                    "SqlBatch",
                    "has 2 Transaction Descriptor headers, where each appears at most once \
                     (MS-TDS 2.2.5.3)",
                ),
            ],
        ),
        (
            "batch, a 17-byte Transaction Descriptor header",
            TDS_7_4,
            0x01,
            batch(all(&[&header(2, &[0; 11])]), "UPDATE T"),
            done.clone(),
            vec![rule(
                "SqlBatch",
                "has a Transaction Descriptor header of 17 bytes, not 18 (MS-TDS 2.2.5.3.2)",
            )],
        ),
        (
            "RPC, a 22-byte Transaction Descriptor header",
            TDS_7_4,
            0x03,
            rpc(all(&[&header(2, &[0; 16])])),
            vec![],
            vec![rule(
                "RpcRequest",
                "has a Transaction Descriptor header of 22 bytes, not 18 (MS-TDS 2.2.5.3.2)",
            )],
        ),
        (
            "batch, an odd SQLText",
            TDS_7_4,
            0x01,
            [batch(std(), "UPDATE T"), vec![0x20]].concat(),
            error.clone(),
            vec![rule(
                "SqlBatch",
                "has a SQLText of 17 bytes, not whole UTF-16 code units (MS-TDS 2.2.6.7)",
            )],
        ),
        (
            "TM, no RequestType",
            TDS_7_4,
            0x0E,
            std(),
            done.clone(),
            vec![rule(
                "TransactionManager",
                "has no RequestType after ALL_HEADERS (MS-TDS 2.2.6.9)",
            )],
        ),
        (
            "TM, one byte of RequestType",
            TDS_7_4,
            0x0E,
            tm(std(), &[5]),
            done.clone(),
            vec![rule(
                "TransactionManager",
                "has no RequestType after ALL_HEADERS (MS-TDS 2.2.6.9)",
            )],
        ),
        (
            "TM, RequestType 2",
            TDS_7_4,
            0x0E,
            tm(std(), &[2, 0, 0, 0]),
            done.clone(),
            vec![rule(
                "TransactionManager",
                "names RequestType 2, which is undefined; a server SHOULD disconnect \
                 (MS-TDS 2.2.6.9)",
            )],
        ),
        (
            "TM, RequestType 10",
            TDS_7_4,
            0x0E,
            tm(std(), &[10, 0, 0, 0]),
            done.clone(),
            vec![rule(
                "TransactionManager",
                "names RequestType 10, which is undefined; a server SHOULD disconnect \
                 (MS-TDS 2.2.6.9)",
            )],
        ),
        (
            "batch, no headers and an odd SQLText",
            TDS_7_4,
            0x01,
            [all(&[]), vec![b'S', 0, 0xFF]].concat(),
            error.clone(),
            vec![
                rule("SqlBatch", no_td),
                rule(
                    "SqlBatch",
                    "has a SQLText of 3 bytes, not whole UTF-16 code units (MS-TDS 2.2.6.7)",
                ),
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (case, version, packet_type, body, tokens, violations) in cases {
        let config = SmpMockConfig {
            login_ack_tds_version: version,
            ..SmpMockConfig::default()
        };
        let (mut client_io, server_task) = spawn_mock(config);
        let mut wndw = 4;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let packet = tds_packet(packet_type, 0x01, &body);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, packet.len(), 1, wndw),
            &packet,
        )
        .await;
        let mut wire = Vec::new();
        if tokens.is_empty() {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                    .await
                    .expect("malformed RPC must close promptly without stalling"),
                None,
                "{case}: expected immediate EOF"
            );
        } else {
            read_messages(&mut client_io, 1, &mut wndw, &mut wire, 1).await;
            drop(client_io);
        }
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("the mock ends with its connection")
            .unwrap();
        let observed = (
            if wire.is_empty() {
                Vec::new()
            } else {
                token_names(&message_payload(&wire))
            },
            details.protocol_violations,
            result.is_ok(),
        );
        let expected = (
            tokens.iter().map(ToString::to_string).collect(),
            violations,
            !tokens.is_empty(),
        );
        if observed != expected {
            failures.push(format!(
                "{case}\n  expected {expected:?}\n  observed {observed:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// SEQNUM and WNDW are serial numbers that wrap at 2^32 (MC-SMP 2.2.1), so
/// the window checks hold across the wrap, and a value more than 2^31 ahead
/// reads as behind.
#[test]
fn sequence_numbers_compare_across_the_wrap() {
    assert!(seq_lt(u32::MAX, 0) && seq_le(u32::MAX, 2) && seq_ge(1, u32::MAX - 1));
    assert!(seq_le(5, 5) && seq_ge(5, 5) && !seq_lt(5, 5));
    assert!(!seq_le(3, u32::MAX) && !seq_ge(u32::MAX, 3));
    assert!(seq_lt(0, 0x8000_0000) && !seq_lt(0, 0x8000_0001));
}

/// Prepared RPC lifecycle across multiple MARS SIDs: `sp_prepexec` prepares a
/// connection-wide handle (returned in `RETURNVALUE` for an OUTPUT `@handle`,
/// procedure completion tokens `DONEINPROC + RETURNSTATUS + DONEPROC`),
/// another SID executes that handle via `sp_execute`, a piggybacked live handle
/// on `sp_prepexec` releases the old plan, `sp_unprepare` frees the new plan,
/// `NoExecFlag` suppresses execution without mutating handles, and a valid
/// unmatched RPC returns a lookup-miss `DONE` after `RPC_DELAY_KEY`.
#[tokio::test]
async fn prepared_rpc_lifecycle_shares_handles_across_sids_and_emits_procedure_tokens() {
    use crate::prepared::{RpcProcCall, SP_EXECUTE, SP_PREPEXEC, SP_UNPREPARE};
    use crate::query_response::RPC_DELAY_KEY;

    const COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
    let all_headers = || tm_body(0, 0)[..22].to_vec();
    let rpc_proc = |proc_id: u16, params: &[u8]| {
        let mut body = all_headers();
        body.extend_from_slice(&[0xFF, 0xFF]);
        body.extend_from_slice(&proc_id.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    };
    let intn_param = |status: u8, value: Option<i32>| {
        let mut p = vec![0, status, 0x26, 4];
        match value {
            None => p.push(0),
            Some(v) => {
                p.push(4);
                p.extend_from_slice(&v.to_le_bytes());
            }
        }
        p
    };
    let nvarchar_param = |text: Option<&str>| {
        let mut p = vec![0, 0, 0xE7];
        p.extend_from_slice(&8000u16.to_le_bytes());
        p.extend_from_slice(&COLLATION);
        match text {
            None => p.extend_from_slice(&u16::MAX.to_le_bytes()),
            Some(s) => {
                let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
                p.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
                p.extend_from_slice(&bytes);
            }
        }
        p
    };

    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT 1", QueryResponse::select_one());
        reg.register("SELECT 2", QueryResponse::select_one());
        reg.register(
            RPC_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(50)),
        );
    }

    let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
    let mut wndw0 = 4u32;
    let wndw1 = 4u32;
    write_frame(&mut client_io, SmpHeader::syn(0, wndw0), &[]).await;
    write_frame(&mut client_io, SmpHeader::syn(1, wndw1), &[]).await;

    let mut seq0 = 0u32;
    let mut seq1 = 0u32;

    // 1. SID 0: sp_prepexec with fByRefValue=1 -> allocates handle 1, emits RETURNVALUE.
    let mut prep1_params = intn_param(0x01, None);
    prep1_params.extend_from_slice(&nvarchar_param(None));
    prep1_params.extend_from_slice(&nvarchar_param(Some("SELECT 1")));
    let pkt = tds_packet(0x03, 0x01, &rpc_proc(SP_PREPEXEC, &prep1_params));
    seq0 += 1;
    write_frame(
        &mut client_io,
        SmpHeader::data(0, pkt.len(), seq0, wndw0),
        &pkt,
    )
    .await;
    let mut wire = Vec::new();
    read_messages(&mut client_io, seq0, &mut wndw0, &mut wire, 1).await;
    let payload = message_payload(&wire);
    // COLMETADATA (0x81) ... DONEINPROC (0xFF) + RETURNSTATUS (0x79) + RETURNVALUE (0xAC) + DONEPROC (0xFE).
    assert_eq!(payload[0], 0x81);
    assert!(
        payload.contains(&0xAC),
        "fByRefValue=1 sp_prepexec must emit RETURNVALUE"
    );
    assert_eq!(
        payload[payload.len() - 13],
        0xFE,
        "must close with DONEPROC"
    );

    // 2. SID 1: sp_execute(handle=1) succeeds across sessions.
    let pkt = tds_packet(
        0x03,
        0x01,
        &rpc_proc(SP_EXECUTE, &intn_param(0x00, Some(1))),
    );
    seq1 += 1;
    write_frame(
        &mut client_io,
        SmpHeader::data(1, pkt.len(), seq1, wndw1),
        &pkt,
    )
    .await;
    let (hdr, body) = read_frame_within(&mut client_io).await;
    assert_eq!((hdr.sid, hdr.flags), (1, SmpFlags::Data));
    let exec1 = message_payload(&body);
    assert_eq!(exec1[0], 0x81);
    assert!(
        !exec1.contains(&0xAC),
        "sp_execute must not emit RETURNVALUE"
    );
    assert_eq!(exec1[exec1.len() - 13], 0xFE, "must close with DONEPROC");

    // 3. SID 0: sp_prepexec passing live handle 1 as OUTPUT releases it and
    //    returns handle 2 under the request's empty name with flags 0.
    let mut prep2_params = intn_param(0x01, Some(1));
    prep2_params.extend_from_slice(&nvarchar_param(None));
    prep2_params.extend_from_slice(&nvarchar_param(Some("SELECT 2")));
    let pkt = tds_packet(0x03, 0x01, &rpc_proc(SP_PREPEXEC, &prep2_params));
    seq0 += 1;
    write_frame(
        &mut client_io,
        SmpHeader::data(0, pkt.len(), seq0, wndw0),
        &pkt,
    )
    .await;
    wire.clear();
    read_messages(&mut client_io, seq0, &mut wndw0, &mut wire, 1).await;
    let prep2 = message_payload(&wire);
    assert_eq!(prep2[0], 0x81);
    assert!(
        prep2.ends_with(&[
            0x79, 0, 0, 0, 0, 0xAC, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x26, 4, 4, 2, 0, 0, 0, 0xFE, 0,
            0, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]),
        "{prep2:02X?}"
    );

    // 4. SID 1: sp_execute(handle=1) is now a lookup miss (lone DONE, after RPC_DELAY_KEY).
    let pkt = tds_packet(
        0x03,
        0x01,
        &rpc_proc(SP_EXECUTE, &intn_param(0x00, Some(1))),
    );
    seq1 += 1;
    let sent_at = tokio::time::Instant::now();
    write_frame(
        &mut client_io,
        SmpHeader::data(1, pkt.len(), seq1, wndw1),
        &pkt,
    )
    .await;
    let (hdr, body) = read_frame_within(&mut client_io).await;
    assert!(sent_at.elapsed() >= Duration::from_millis(45));
    assert_eq!((hdr.sid, hdr.flags), (1, SmpFlags::Data));
    assert_eq!(token_names(&message_payload(&body)), ["DONE"]);

    // 5. SID 1: sp_unprepare(handle=2) with trailing NoExecFlag (0xFE) suppresses execution
    //    and leaves handle 2 intact.
    let mut noexec_params = intn_param(0x00, Some(2));
    noexec_params.push(0xFE);
    let pkt = tds_packet(0x03, 0x01, &rpc_proc(SP_UNPREPARE, &noexec_params));
    seq1 += 1;
    write_frame(
        &mut client_io,
        SmpHeader::data(1, pkt.len(), seq1, wndw1),
        &pkt,
    )
    .await;
    let (hdr, body) = read_frame_within(&mut client_io).await;
    assert_eq!((hdr.sid, hdr.flags), (1, SmpFlags::Data));
    let noexec_payload = message_payload(&body);
    assert_eq!(noexec_payload[0], 0xAA, "NoExecFlag must emit ERROR");
    assert_eq!(
        &noexec_payload[3..7],
        &590u32.to_le_bytes(),
        "NoExecFlag must emit error 590"
    );
    assert_eq!(
        noexec_payload[7], 1,
        "NoExecFlag error 590 must use state 1"
    );
    assert_eq!(
        noexec_payload[noexec_payload.len() - 13],
        0xFE,
        "NoExecFlag must close with DONEPROC"
    );

    // 6. SID 1: handle 2 is still live and unprepares cleanly without NoExecFlag.
    let pkt = tds_packet(
        0x03,
        0x01,
        &rpc_proc(SP_UNPREPARE, &intn_param(0x00, Some(2))),
    );
    seq1 += 1;
    write_frame(
        &mut client_io,
        SmpHeader::data(1, pkt.len(), seq1, wndw1),
        &pkt,
    )
    .await;
    let (hdr, body) = read_frame_within(&mut client_io).await;
    assert_eq!((hdr.sid, hdr.flags), (1, SmpFlags::Data));
    let unprep = message_payload(&body);
    assert_eq!(unprep[0], 0x79, "sp_unprepare must emit RETURNSTATUS");
    assert_eq!(
        unprep[unprep.len() - 13],
        0xFE,
        "sp_unprepare must emit DONEPROC"
    );

    drop(client_io);
    let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server exits on EOF")
        .unwrap();
    result.unwrap();
    assert!(details.protocol_violations.is_empty());
    assert_eq!(
        details.rpc_calls,
        [
            (
                0,
                RpcProcCall {
                    proc_id: SP_PREPEXEC,
                    first_int: None,
                }
            ),
            (
                1,
                RpcProcCall {
                    proc_id: SP_EXECUTE,
                    first_int: Some(1),
                }
            ),
            (
                0,
                RpcProcCall {
                    proc_id: SP_PREPEXEC,
                    first_int: Some(1),
                }
            ),
            (
                1,
                RpcProcCall {
                    proc_id: SP_EXECUTE,
                    first_int: Some(1),
                }
            ),
            (
                1,
                RpcProcCall {
                    proc_id: SP_UNPREPARE,
                    first_int: Some(2),
                }
            ),
            (
                1,
                RpcProcCall {
                    proc_id: SP_UNPREPARE,
                    first_int: Some(2),
                }
            ),
        ]
    );
}

/// `MS-TDS 2.2.3.1.2`: `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` must clear
/// connection-wide prepared statement handles before processing the request
/// (independently of `omit_reset_connection_ack`) while keeping newly allocated
/// handle IDs monotonic.
#[tokio::test]
async fn reset_connection_clears_prepared_plans_before_processing_request() {
    use crate::prepared::{SP_EXECUTE, SP_PREPEXEC};

    let intn_param = |status: u8, value: Option<i32>| -> Vec<u8> {
        let mut p = vec![0, status, 0x26, 4];
        match value {
            Some(v) => {
                p.push(4);
                p.extend_from_slice(&v.to_le_bytes());
            }
            None => p.push(0),
        }
        p
    };
    let nvarchar_param = |text: Option<&str>| -> Vec<u8> {
        let mut p = vec![0, 0, 0xE7, 0xFF, 0xFF, 0x09, 0x04, 0xD0, 0x00, 0x34];
        match text {
            None => p.extend_from_slice(&u64::MAX.to_le_bytes()),
            Some(s) => {
                let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
                p.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                if !bytes.is_empty() {
                    p.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    p.extend_from_slice(&bytes);
                }
                p.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        p
    };
    let rpc_proc = |proc_id: u16, params: &[u8]| -> Vec<u8> {
        let mut body = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&[0xFF, 0xFF]);
        body.extend_from_slice(&proc_id.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    };
    let prepexec_body = |sql: &str| {
        let mut p = intn_param(0x01, None);
        p.extend_from_slice(&nvarchar_param(None));
        p.extend_from_slice(&nvarchar_param(Some(sql)));
        rpc_proc(SP_PREPEXEC, &p)
    };

    // 1. sp_execute(handle=1) with RESETCONNECTION (0x08) receives the reset
    //    ENVCHANGE followed by the lookup-miss DONE; re-preparing allocates
    //    handle 2 monotonically (not 1).
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 8), &[]).await;

        let prep = tds_packet(0x03, 0x01, &prepexec_body("SELECT 1"));
        write_frame(&mut client_io, SmpHeader::data(0, prep.len(), 1, 8), &prep).await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(message_payload(&body)[0], 0x81);

        // Pre-reset execute succeeds on SID 1.
        let exec1 = tds_packet(0x03, 0x01, &rpc_proc(SP_EXECUTE, &intn_param(0, Some(1))));
        write_frame(
            &mut client_io,
            SmpHeader::data(1, exec1.len(), 1, 8),
            &exec1,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(message_payload(&body)[0], 0x81);

        // Execute handle 1 with EOM | RESETCONNECTION (0x09): reset clears handle 1
        // before sp_execute runs -> ENVCHANGE 18 followed by lookup-miss DONE.
        let exec1_reset = tds_packet(0x03, 0x09, &rpc_proc(SP_EXECUTE, &intn_param(0, Some(1))));
        write_frame(
            &mut client_io,
            SmpHeader::data(1, exec1_reset.len(), 2, 8),
            &exec1_reset,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(
            token_names(&message_payload(&body)),
            ["ENVCHANGE 18", "DONE"],
            "RESETCONNECTION must clear prepared plans before executing sp_execute(1)"
        );

        // Preparing again allocates monotonic handle 2 (not 1), and handle 2 executes.
        write_frame(&mut client_io, SmpHeader::data(0, prep.len(), 2, 8), &prep).await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert!(message_payload(&body).contains(&0xAC));
        let exec2 = tds_packet(0x03, 0x01, &rpc_proc(SP_EXECUTE, &intn_param(0, Some(2))));
        write_frame(
            &mut client_io,
            SmpHeader::data(1, exec2.len(), 3, 8),
            &exec2,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(
            message_payload(&body)[0],
            0x81,
            "handle IDs must stay monotonic after reset (handle 2)"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.reset_connection_count, 1);
    }

    // 2. RESETCONNECTIONSKIPTRAN (0x10) on a SqlBatch with omit_reset_connection_ack
    //    still clears prepared plans before subsequent sp_execute(1).
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig {
            omit_reset_connection_ack: true,
            ..SmpMockConfig::default()
        });
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;

        let prep = tds_packet(0x03, 0x01, &prepexec_body("SELECT 1"));
        write_frame(&mut client_io, SmpHeader::data(0, prep.len(), 1, 8), &prep).await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(message_payload(&body)[0], 0x81);

        let mut batch_reset = build_sql_batch_packet("SELECT 1");
        batch_reset[1] = 0x01 | 0x10; // EOM | RESETCONNECTIONSKIPTRAN
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch_reset.len(), 2, 8),
            &batch_reset,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(message_payload(&body)[0], 0x81);

        let exec1 = tds_packet(0x03, 0x01, &rpc_proc(SP_EXECUTE, &intn_param(0, Some(1))));
        write_frame(
            &mut client_io,
            SmpHeader::data(0, exec1.len(), 3, 8),
            &exec1,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(
            token_names(&message_payload(&body)),
            ["DONE"],
            "RESETCONNECTIONSKIPTRAN with omit_reset_connection_ack must still clear prepared plans"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.reset_connection_count, 1);
    }
}

/// `MS-TDS 2.2.3.1.2` / `2.2.1.7`: withdrawing a reset-carrying request with
/// `EOM | IGNORE` (either on its only packet or on a later packet of a
/// multi-packet request) must withdraw the reset too — emitting only
/// `DONE_ERROR`, leaving `reset_connection_count == 0`, and keeping existing
/// prepared handles executable.
#[tokio::test]
async fn ignored_reset_request_does_not_count_reset_or_clear_prepared_plans() {
    use crate::prepared::{SP_EXECUTE, SP_PREPEXEC};

    let intn_param = |status: u8, value: Option<i32>| -> Vec<u8> {
        let mut p = vec![0, status, 0x26, 4];
        match value {
            Some(v) => {
                p.push(4);
                p.extend_from_slice(&v.to_le_bytes());
            }
            None => p.push(0),
        }
        p
    };
    let nvarchar_param = |text: Option<&str>| -> Vec<u8> {
        let mut p = vec![0, 0, 0xE7, 0xFF, 0xFF, 0x09, 0x04, 0xD0, 0x00, 0x34];
        match text {
            None => p.extend_from_slice(&u64::MAX.to_le_bytes()),
            Some(s) => {
                let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
                p.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                if !bytes.is_empty() {
                    p.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    p.extend_from_slice(&bytes);
                }
                p.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        p
    };
    let rpc_proc = |proc_id: u16, params: &[u8]| -> Vec<u8> {
        let mut body = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&[0xFF, 0xFF]);
        body.extend_from_slice(&proc_id.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    };
    let mut prep_params = intn_param(0x01, None);
    prep_params.extend_from_slice(&nvarchar_param(None));
    prep_params.extend_from_slice(&nvarchar_param(Some("SELECT 1")));
    let prep = tds_packet(0x03, 0x01, &rpc_proc(SP_PREPEXEC, &prep_params));
    let exec1 = tds_packet(0x03, 0x01, &rpc_proc(SP_EXECUTE, &intn_param(0, Some(1))));

    let short_body = build_sql_batch_packet("SELECT 1")[PACKET_HEADER_SIZE..].to_vec();
    let long_body = build_sql_batch_packet(&format!("SELECT 1{}", " ".repeat(2030)))
        [PACKET_HEADER_SIZE..]
        .to_vec();
    let (head, tail) = long_body.split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);

    let cases = [
        (
            "single-packet EOM|IGNORE|RESETCONNECTION",
            vec![(0x01 | 0x02 | 0x08, short_body.as_slice())],
        ),
        (
            "single-packet EOM|IGNORE|RESETCONNECTIONSKIPTRAN",
            vec![(0x01 | 0x02 | 0x10, short_body.as_slice())],
        ),
        (
            "multi-packet RESETCONNECTION followed by EOM|IGNORE",
            vec![(0x08, head), (0x01 | 0x02, tail)],
        ),
    ];

    for (case, withdrawn_packets) in cases {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;

        let mut seq = 1u32;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, prep.len(), seq, 8),
            &prep,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(message_payload(&body)[0], 0x81, "{case}: prepare failed");

        for (status, body_slice) in withdrawn_packets {
            let pkt = tds_packet(0x01, status, body_slice);
            seq += 1;
            write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), seq, 8), &pkt).await;
        }
        let (_, body) = read_frame_within(&mut client_io).await;
        let payload = message_payload(&body);
        assert_eq!(
            token_names(&payload),
            ["DONE"],
            "{case}: withdrawn reset must emit no ENVCHANGE 18"
        );
        assert_eq!(
            &payload[..3],
            &[0xFD, 0x02, 0x00],
            "{case}: withdrawn request must emit DONE_ERROR"
        );

        // Pre-existing handle 1 must still execute cleanly.
        seq += 1;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, exec1.len(), seq, 8),
            &exec1,
        )
        .await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(
            message_payload(&body)[0],
            0x81,
            "{case}: ignored reset must not clear prepared handle 1"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");
        assert_eq!(
            details.reset_connection_count, 0,
            "{case}: withdrawn reset must not increment reset_connection_count"
        );
    }
}

#[tokio::test]
async fn smp_prepare_option_error_leaves_session_ready_for_metadata() {
    use crate::protocol::test_oracle::{
        assert_prepare_columns, assert_prepare_option_error, prepare_requests,
    };
    let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let mut wndw = 4;
    for (seq, body) in (1..).zip(prepare_requests()) {
        let pkt = tds_packet(0x03, 0x01, &body);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, pkt.len(), seq, wndw),
            &pkt,
        )
        .await;
        let mut wire = Vec::new();
        read_messages(&mut client_io, seq, &mut wndw, &mut wire, 1).await;
        let tokens = message_payload(&wire);
        if seq == 1 {
            assert_prepare_option_error(&tokens, "");
        } else {
            assert_prepare_columns(&tokens, "", "", seq as i32 - 1);
        }
    }
    drop(client_io);
    let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server exits on EOF")
        .unwrap();
    result.unwrap();
    assert!(details.protocol_violations.is_empty());
    assert_eq!(details.rpc_calls.len(), 3);
}

/// Malformed RPC targets and parameters (with valid ALL_HEADERS) must close
/// the SMP connection immediately with EOF and record a protocol violation
/// rather than returning a lookup-miss `DONE` or recording an `rpc_calls` entry.
#[tokio::test]
async fn malformed_rpc_requests_close_connection_without_lookup_miss_done() {
    use crate::protocol::test_oracle::PREPARE_WITH_METADATA;

    let hdrs = tm_body(0, 0)[..22].to_vec();
    let overlong_name = {
        let mut body = hdrs.clone();
        body.extend_from_slice(&524u16.to_le_bytes());
        body.extend(std::iter::repeat_n(b'a', 524 * 2));
        body.extend_from_slice(&[0, 0]);
        body
    };
    let cases = [
        (
            "truncated parameter after sp_prepare RETURN_METADATA",
            [PREPARE_WITH_METADATA, &[0]].concat(),
        ),
        ("truncated NameLenProcID", [&hdrs[..], &[0xFF]].concat()),
        (
            "undefined ProcID 0",
            [&hdrs[..], &[0xFF, 0xFF, 0, 0, 0, 0]].concat(),
        ),
        (
            "undefined ProcID 16",
            [&hdrs[..], &[0xFF, 0xFF, 16, 0, 0, 0]].concat(),
        ),
        ("overlong ProcName (524 UTF-16 units)", overlong_name),
        (
            "invalid INTN max_len 3",
            [&hdrs[..], &[0xFF, 0xFF, 12, 0, 0, 0, 0, 0, 0x26, 3, 0]].concat(),
        ),
        (
            "truncated trailing parameter",
            [&hdrs[..], &[0xFF, 0xFF, 10, 0, 0, 0, 0]].concat(),
        ),
        (
            "unnegotiated fEncrypted parameter",
            [&hdrs[..], &[0xFF, 0xFF, 10, 0, 0, 0, 0, 0x08, 0x1F]].concat(),
        ),
        (
            "malformed second RPC after BatchFlag (truncated ProcID)",
            [&hdrs[..], &[0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10]].concat(),
        ),
        (
            "malformed second RPC parameter after BatchFlag",
            [
                &hdrs[..],
                &[0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10, 0, 0, 0, 0],
            ]
            .concat(),
        ),
        (
            "truncated UDT parameter (00 00 F0)",
            [&hdrs[..], &[0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0]].concat(),
        ),
        (
            "truncated UDT in second RPC after BatchFlag",
            [
                &hdrs[..],
                &[
                    0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0,
                ],
            ]
            .concat(),
        ),
        (
            "truncated TVP in second RPC after BatchFlag",
            [
                &hdrs[..],
                &[
                    0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF3, 0, 0, 1,
                    b't', 0,
                ],
            ]
            .concat(),
        ),
        (
            "malformed parameter on unsupported sp_cursorprepare (ProcID 3)",
            [&hdrs[..], &[0xFF, 0xFF, 3, 0, 0, 0, 0]].concat(),
        ),
    ];

    for (case, body) in cases {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x03, 0x01, &body);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("malformed RPC must disconnect immediately"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on protocol error")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(_))),
            "{case}: expected ProtocolError::Protocol, got {result:?}"
        );
        assert_eq!(
            details.protocol_violations.len(),
            1,
            "{case}: {:?}",
            details.protocol_violations
        );
        assert!(
            details.rpc_calls.is_empty(),
            "{case}: malformed RPC must not record rpc_calls"
        );
    }

    // Spec-valid MS-TDS 2.2.6.6 RPC constructs not yet implemented by this mock
    // (UDT 0xF0, TVP 0xF3, and valid multi-RPC batches after BatchFlag/NoExecFlag)
    // close with UnsupportedByMock and zero client protocol violations.
    for (case, expected_substr, suffix) in [
        (
            "UDTTYPE (0xF0) RPC parameter",
            "0xf0",
            vec![
                0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
        ),
        (
            "TVPTYPE (0xF3) RPC parameter",
            "0xf3",
            vec![0, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00, 0x00],
        ),
        (
            "TVPTYPE (0xF3) with usReserved column bit 11 (0x0800) and 0xFC00 ignored (MS-TDS 2.2.5.5.5.1)",
            "0xf3",
            vec![
                0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0xFF, 0xFD, 0x26, 4, 0, 0x00, 0x01,
                4, 7, 0, 0, 0, 0x00,
            ],
        ),
        (
            "TVPTYPE (0xF3) with CLR UDT (0xF0) column and PLP row",
            "0xf3",
            vec![
                0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x01, 0xF0, 0, 3, b'd', 0,
                b'b', 0, b'o', 0, 1, b'p', 0, 0, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0x00,
            ],
        ),
        (
            "TVPTYPE (0xF3) with IMAGE (0x22) column and LONGLEN row",
            "0xf3",
            vec![
                0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, 0x22, 16, 0, 0, 0, 0,
                0x00, 0x01, 2, 0, 0, 0, 0xAA, 0xBB, 0x00,
            ],
        ),
        (
            "valid two-RPC batch after BatchFlag (0xFF)",
            "BatchFlag",
            vec![0xFF, 0xFF, 0xFF, 10, 0, 0, 0],
        ),
        (
            "valid two-RPC batch after NoExecFlag (0xFE)",
            "NoExecFlag",
            vec![0xFE, 0xFF, 0xFF, 10, 0, 0, 0],
        ),
        (
            "valid two-RPC batch with valid UDT in second RPC",
            "BatchFlag",
            vec![
                0xFF, 0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
        ),
        (
            "valid two-RPC batch with valid NULL TVP in second RPC",
            "BatchFlag",
            vec![
                0xFF, 0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00, 0x00,
            ],
        ),
    ] {
        let body = [&hdrs[..], &[0xFF, 0xFF, 10, 0, 0, 0], &suffix].concat();
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x03, 0x01, &body);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("unsupported RPC construct must close promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on UnsupportedByMock")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::UnsupportedByMock(ref m)) if m.contains(expected_substr)),
            "{case}: expected UnsupportedByMock({expected_substr}), got {result:?}"
        );
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: spec-valid unimplemented RPC construct must not record client violation: {:?}",
            details.protocol_violations
        );
        assert!(details.rpc_calls.is_empty(), "{case}");
    }

    // Spec-valid unimplemented system RPCs
    // close with UnsupportedByMock and zero client protocol violations.
    for (case, body) in [
        (
            "sp_cursorprepare (ProcID 3)",
            [&hdrs[..], &[0xff, 0xff, 3, 0, 0, 0]].concat(),
        ),
        (
            "sp_prepexecrpc (ProcID 14)",
            [&hdrs[..], &[0xff, 0xff, 14, 0, 0, 0]].concat(),
        ),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x03, 0x01, &body);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("unsupported system RPC must close promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on UnsupportedByMock")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::UnsupportedByMock(_))),
            "{case}: expected UnsupportedByMock, got {result:?}"
        );
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: must not record client violation: {:?}",
            details.protocol_violations
        );
        assert!(details.rpc_calls.is_empty(), "{case}");
    }
}

/// When a response flushes non-EOM packet(s) before a wait (`dispatch_begun_then_done`
/// with single- or multi-packet prefix, or an immediate `Attention` while
/// `held_eom` is waiting), the interrupting `Attention` acknowledgment must
/// continue TDS packet numbering from `next_packet_id` rather than restarting at 1.
#[tokio::test]
async fn attention_after_partial_response_continues_in_flight_packet_numbering() {
    let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
    let begin = tds_packet(0x0E, 0x01, &tm_body(TM_BEGIN_XACT, 0));

    // Single-packet and multi-packet BEGIN prefixes, interrupted immediately or with ATTENTION_DELAY_KEY.
    for (case, info_chars, attn_delay, expected_ids) in [
        (
            "single-packet BEGIN, immediate attn",
            None,
            None,
            vec![1u8, 2],
        ),
        (
            "single-packet BEGIN, delayed attn",
            None,
            Some(Duration::from_millis(50)),
            vec![1, 2],
        ),
        (
            "multi-packet BEGIN, immediate attn",
            Some(2500usize),
            None,
            vec![1, 2, 3],
        ),
        (
            "multi-packet BEGIN, delayed attn",
            Some(2500usize),
            Some(Duration::from_millis(50)),
            vec![1, 2, 3],
        ),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register(
                TM_BEGIN_COMPLETION_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(30)),
            );
            if let Some(chars) = info_chars {
                reg.register(TM_INFO_KEY, tm_info("x".repeat(chars)));
            }
            if let Some(delay) = attn_delay {
                reg.register(
                    ATTENTION_DELAY_KEY,
                    QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
                );
            }
        }
        let (mut client_io, _server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        let mut wndw = 8u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, begin.len(), 1, wndw),
            &begin,
        )
        .await;

        let prefix_packets = expected_ids.len() - 1;
        let mut ids = Vec::new();
        for _ in 0..prefix_packets {
            let (hdr, body) = read_frame_within(&mut client_io).await;
            assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
            assert_eq!(body[1] & 0x01, 0, "{case}: prefix packet must not set EOM");
            ids.push(body[6]);
        }

        write_frame(
            &mut client_io,
            SmpHeader::data(0, attention.len(), 2, wndw),
            &attention,
        )
        .await;
        let (hdr, ack) = read_frame_within(&mut client_io).await;
        assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
        assert_eq!(ack[1] & 0x01, 0x01, "{case}: DONE_ATTN must set EOM");
        assert_eq!(
            &ack[PACKET_HEADER_SIZE..PACKET_HEADER_SIZE + 3],
            &[0xFD, 0x20, 0x00],
            "{case}: expected DONE_ATTN"
        );
        ids.push(ack[6]);
        assert_eq!(ids, expected_ids, "{case}");
        wndw += 1;
        let _ = wndw;
    }

    // Immediate ATTENTION while `held_eom` is pending also continues packet IDs [1, 2, 3].
    let config = SmpMockConfig {
        empty_eom_after_response: true,
        empty_eom_delay: Some(Duration::from_millis(80)),
        ..Default::default()
    };
    let (mut client_io, _server_task) = spawn_mock(config);
    write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
    let combined = [&build_sql_batch_packet("SELECT 1")[..], &attention[..]].concat();
    write_frame(
        &mut client_io,
        SmpHeader::data(0, combined.len(), 1, 4),
        &combined,
    )
    .await;
    let mut ids = Vec::new();
    for expected_eom in [0x00u8, 0x00, 0x01] {
        let (hdr, body) = read_frame_within(&mut client_io).await;
        assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data));
        assert_eq!(body[1] & 0x01, expected_eom);
        ids.push(body[6]);
    }
    assert_eq!(ids, [1, 2, 3]);
}

/// Unregistered SQL batches honor both `close_connection_after` and
/// `fin_session_after`, and `close_connection_after` takes precedence when both
/// are set on the same unregistered query.
#[tokio::test]
async fn unregistered_sql_batch_honors_close_connection_after_and_fin_session_after() {
    const UNREG: &str = "SELECT UNREGISTERED_CLOSE_FIN";
    for (case, close_after, fin_after) in [
        ("close only", true, false),
        ("fin only", false, true),
        ("both (close wins)", true, true),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            if close_after {
                reg.close_connection_after(UNREG);
            }
            if fin_after {
                reg.fin_session_after(UNREG);
            }
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let batch = build_sql_batch_packet(UNREG);
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;

        let sent = sent_on_sid_0(&mut client_io, Duration::from_millis(300)).await;
        if close_after {
            assert_eq!(sent, [Sent::Data(1, 0x01, Some(0xFD))], "{case}");
            let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
                .await
                .expect("server must close connection after unregistered closing batch")
                .unwrap();
            result.unwrap();
            assert!(details.protocol_violations.is_empty(), "{case}");
        } else {
            assert_eq!(
                sent,
                [Sent::Data(1, 0x01, Some(0xFD)), Sent::Fin(1)],
                "{case}"
            );
            drop(client_io);
            let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
                .await
                .expect("server exits on client EOF")
                .unwrap();
            result.unwrap();
            assert!(details.protocol_violations.is_empty(), "{case}");
        }
    }
}

/// Post-login SMP sessions must reject non-request TDS packet types
/// (`PreLogin`, `Login7`, `TabularResult`, `FedAuthToken`) immediately with EOF
/// and a protocol error rather than stalling.
#[tokio::test]
async fn unexpected_post_login_packet_types_close_smp_connection() {
    for (case, packet_type) in [
        ("PreLogin", PacketType::PreLogin as u8),
        ("Login7", PacketType::Login7 as u8),
        ("TabularResult", PacketType::TabularResult as u8),
        ("FedAuthToken", PacketType::FedAuthToken as u8),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(packet_type, 0x01, &[0x00]);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("unexpected packet must disconnect promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on protocol error")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(ref msg)) if msg.contains("Unexpected")),
            "{case}: got {result:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1, "{case}");
    }
}

/// Every `[MC-SMP]` framing and state-machine guard rejects invalid control and
/// data frames immediately with EOF and a protocol violation, while recording
/// non-fatal `SHOULD` violations (`SYN` with non-zero `SEQNUM`, `FIN` with
/// mismatched `SEQNUM`) and ignoring `DATA` in `FIN SENT` (`MC-SMP 3.1.5.1.1`).
#[tokio::test]
async fn smp_control_window_and_fin_sent_guards_enforce_mc_smp_rules() {
    let batch = build_sql_batch_packet("SELECT 1");

    // 1. Fatal MC-SMP frame errors that must close the connection immediately.
    type Case = (
        &'static str,
        SmpMockConfig,
        Vec<(SmpHeader, Vec<u8>)>,
        &'static str,
    );
    let fatal_cases: Vec<Case> = vec![
        (
            "duplicate SYN on active SID",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::syn(0, 4), vec![]),
            ],
            "Duplicate SMP SYN",
        ),
        (
            "ACK for unknown SID",
            SmpMockConfig::default(),
            vec![(SmpHeader::ack(0, 0, 4), vec![])],
            "SMP ACK for unknown SID",
        ),
        (
            "ACK SEQNUM mismatch",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::ack(0, 1, 4), vec![]),
            ],
            "SMP ACK SEQNUM mismatch",
        ),
        (
            "ACK WNDW regressed",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::ack(0, 0, 3), vec![]),
            ],
            "SMP ACK WNDW regressed",
        ),
        (
            "FIN for unknown SID",
            SmpMockConfig::default(),
            vec![(SmpHeader::fin(0, 0, 4), vec![])],
            "SMP FIN for unknown SID",
        ),
        (
            "FIN beyond advertised window",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::fin(0, INITIAL_SMP_WINDOW + 1, 4), vec![]),
            ],
            "SMP FIN beyond the advertised window",
        ),
        (
            "FIN WNDW regressed",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::fin(0, 0, 3), vec![]),
            ],
            "SMP FIN WNDW regressed",
        ),
        (
            "DATA WNDW regressed",
            SmpMockConfig::default(),
            vec![
                (SmpHeader::syn(0, 4), vec![]),
                (SmpHeader::data(0, batch.len(), 1, 3), batch.to_vec()),
            ],
            "SMP DATA WNDW regressed",
        ),
        (
            "DATA beyond advertised window when ACK credit is stalled",
            SmpMockConfig {
                stall_ack_on_sid: Some(0),
                ..SmpMockConfig::default()
            },
            {
                let mut frames = vec![(SmpHeader::syn(0, 16), vec![])];
                for seq in 1..=INITIAL_SMP_WINDOW + 1 {
                    frames.push((SmpHeader::data(0, 0, seq, 16), vec![]));
                }
                frames
            },
            "SMP DATA beyond the advertised window",
        ),
        (
            "non-ATTENTION packet type mid-request",
            SmpMockConfig::default(),
            {
                let both = [
                    tds_packet(0x01, 0x00, &[0, 0]),
                    tds_packet(0x03, 0x01, &[0, 0]),
                ]
                .concat();
                vec![
                    (SmpHeader::syn(0, 4), vec![]),
                    (SmpHeader::data(0, both.len(), 1, 4), both),
                ]
            },
            "in the middle of a 0x01 message",
        ),
    ];

    for (case, config, frames, expected_err) in fatal_cases {
        let (mut client_io, server_task) = spawn_mock(config);
        for (hdr, payload) in frames {
            write_frame(&mut client_io, hdr, &payload).await;
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("fatal SMP error must close promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on fatal SMP error")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(ref msg)) if msg.contains(expected_err)),
            "{case}: expected error containing {expected_err:?}, got {result:?}"
        );
        assert!(
            details
                .protocol_violations
                .iter()
                .any(|v| v.contains(expected_err)),
            "{case}: {:?}",
            details.protocol_violations
        );
    }

    // 2. Non-fatal SHOULD violations (SYN SEQNUM != 0, FIN SEQNUM != last DATA SEQNUM)
    //    are recorded without tearing down the connection.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        let mut bad_syn = SmpHeader::syn(0, 4);
        bad_syn.seqnum = 7;
        write_frame(&mut client_io, bad_syn, &[]).await;
        // FIN with SEQNUM 1 when no DATA (last DATA SEQNUM = 0) was sent, still within WNDW 4.
        write_frame(&mut client_io, SmpHeader::fin(0, 1, 4), &[]).await;
        let (fin_reply, payload) = read_frame_within(&mut client_io).await;
        assert_eq!(fin_reply.flags, SmpFlags::Fin);
        assert!(payload.is_empty());
        drop(client_io);
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on EOF")
            .unwrap();
        result.unwrap();
        assert_eq!(details.protocol_violations.len(), 2);
        assert!(details.protocol_violations[0].contains("SMP SYN SEQNUM 7"));
        assert!(details.protocol_violations[1].contains("SMP FIN SEQNUM 1"));
    }

    // 3. DATA arriving in FIN SENT is ignored after validating sequence/window (MC-SMP 3.1.5.1.1).
    {
        let config = SmpMockConfig {
            server_fin_after_response_on_sid: Some(0),
            ..SmpMockConfig::default()
        };
        let (mut client_io, server_task) = spawn_mock(config);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;
        let (resp_hdr, _) = read_frame_within(&mut client_io).await;
        assert_eq!(resp_hdr.flags, SmpFlags::Data);
        let (srv_fin, _) = read_frame_within(&mut client_io).await;
        assert_eq!(srv_fin.flags, SmpFlags::Fin);

        // Send a DATA frame after server FIN; server ignores its TDS payload without error.
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 2, 4),
            &batch,
        )
        .await;
        // Completing the handshake with client FIN closes the session cleanly with no echo FIN.
        write_frame(&mut client_io, SmpHeader::fin(0, 2, 4), &[]).await;
        assert_eq!(
            sent_on_sid_0(&mut client_io, Duration::from_millis(200)).await,
            []
        );
        drop(client_io);
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits cleanly")
            .unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty());
        // Only the pre-FIN batch was dispatched into TDS packet telemetry.
        assert_eq!(details.tds_packets.len(), 1);
    }
}

/// Coalesced follow-up requests arriving in the same read buffer (same-SID
/// frame, cross-SID frame, or second TDS packet inside one SMP DATA frame)
/// after a `close_connection_after` batch must never be dispatched or answered.
#[tokio::test]
async fn closing_response_stops_draining_coalesced_frames_and_packets() {
    let close_batch = build_sql_batch_packet("SELECT CLOSE_NOW");
    let follow_up = build_sql_batch_packet("SELECT AFTER_CLOSE");

    for (case, setup_sid1, payload) in [
        (
            "same-SID coalesced DATA frames",
            false,
            [
                frame_bytes(SmpHeader::data(0, close_batch.len(), 1, 4), &close_batch),
                frame_bytes(SmpHeader::data(0, follow_up.len(), 2, 4), &follow_up),
            ]
            .concat(),
        ),
        (
            "cross-SID coalesced DATA frames",
            true,
            [
                frame_bytes(SmpHeader::data(0, close_batch.len(), 1, 4), &close_batch),
                frame_bytes(SmpHeader::data(1, follow_up.len(), 1, 4), &follow_up),
            ]
            .concat(),
        ),
        ("two TDS packets inside one SMP DATA frame", false, {
            let combined = [&close_batch[..], &follow_up[..]].concat();
            frame_bytes(SmpHeader::data(0, combined.len(), 1, 4), &combined)
        }),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT CLOSE_NOW", QueryResponse::select_one());
            reg.close_connection_after("SELECT CLOSE_NOW");
            reg.register("SELECT AFTER_CLOSE", QueryResponse::select_one());
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        if setup_sid1 {
            write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
        }
        // Single write guarantees both requests arrive in one transport read.
        client_io.write_all(&payload).await.unwrap();
        client_io.flush().await.unwrap();

        let (hdr, body) = read_frame_within(&mut client_io).await;
        assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
        assert_eq!(
            body[PACKET_HEADER_SIZE], 0x81,
            "{case}: closing batch response"
        );

        // Must disconnect immediately without answering the follow-up request.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("server must close immediately after closing response"),
            None,
            "{case}: follow-up request must not be answered"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits cleanly")
            .unwrap();
        result.unwrap();
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: {:?}",
            details.protocol_violations
        );
        assert_eq!(
            details.tds_packets.len(),
            1,
            "{case}: follow-up packet must not be dispatched"
        );
    }
}

/// A delayed `ATTENTION` acknowledgment racing `empty_eom_delay` must choose
/// its packet ID when applied: shorter delay continues the unfinished message
/// (`[1, 2, 3]`), longer delay starts a second message (`[1, 2]` + `[1, 2]`),
/// and equal delay produces valid consecutive IDs either way — never `[1, 1, 2]`.
#[tokio::test]
async fn delayed_attention_against_held_eom_keeps_valid_packet_ids() {
    let batch = build_sql_batch_packet("SELECT 1");
    let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
    let combined = [&batch[..], &attention[..]].concat();

    fn split_message_packet_ids(wire: &[u8]) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        let mut current = Vec::new();
        let mut msg_bytes = Vec::new();
        let mut pos = 0usize;
        while pos < wire.len() {
            let len = usize::from(u16::from_be_bytes([wire[pos + 2], wire[pos + 3]]));
            let pkt = &wire[pos..pos + len];
            current.push(pkt[6]);
            msg_bytes.extend_from_slice(pkt);
            if pkt[1] & 0x01 != 0 {
                // Independent packet-sequence oracle: asserts IDs 1..=N and EOM on last only.
                let _ = message_payload(&msg_bytes);
                messages.push(std::mem::take(&mut current));
                msg_bytes.clear();
            }
            pos += len;
        }
        assert!(current.is_empty(), "unfinished TDS message in {wire:02X?}");
        messages
    }

    for (case, attn_delay, eom_delay, expected) in [
        (
            "shorter attention delay continues unfinished message",
            Duration::from_millis(30),
            Duration::from_millis(200),
            Some(vec![vec![1u8, 2, 3]]),
        ),
        (
            "longer attention delay starts fresh message after held EOM",
            Duration::from_millis(220),
            Duration::from_millis(50),
            Some(vec![vec![1u8, 2], vec![1u8, 2]]),
        ),
        (
            "equal delay produces valid consecutive IDs either ordering",
            Duration::from_millis(80),
            Duration::from_millis(80),
            None,
        ),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.register(
            ATTENTION_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(attn_delay),
        );
        let config = SmpMockConfig {
            empty_eom_after_response: true,
            empty_eom_delay: Some(eom_delay),
            ..Default::default()
        };
        let (mut client_io, server_task) = spawn_mock_with(config, registry);
        let mut wndw = 8u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, combined.len(), 1, wndw),
            &combined,
        )
        .await;

        let mut wire = Vec::new();
        while let Ok(Some((hdr, body))) =
            tokio::time::timeout(Duration::from_millis(450), try_read_frame(&mut client_io)).await
        {
            if hdr.sid == 0 && hdr.flags == SmpFlags::Data {
                wire.extend_from_slice(&body);
                wndw = wndw.wrapping_add(1);
            }
        }
        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");

        let observed = split_message_packet_ids(&wire);
        if let Some(want) = expected {
            assert_eq!(observed, want, "{case}");
        } else {
            assert!(
                observed == vec![vec![1, 2, 3]] || observed == vec![vec![1, 2], vec![1, 2]],
                "{case}: unexpected packet IDs {observed:?}"
            );
        }
    }
}

/// `BulkLoad` (`0x07`, `MS-TDS 2.2.6.1`) validates `COLMETADATA -> ROW* -> DONE`
/// across fixed, nullable, temporal, decimal, bounded string/binary, and PLP/XML/JSON
/// columns (accepting both 9-byte client BCP `DONE` and 13-byte TDS 7.2+ `DONE`)
/// and rejects malformed token streams immediately with EOF.
#[tokio::test]
async fn bulk_load_validates_token_stream_and_rejects_malformed_payloads() {
    const COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

    // 1. Multi-column valid BulkLoad covering all validated column classes + 13-byte DONE.
    let mut multi = vec![
        0x81, 14, 0, // COLMETADATA, 14 columns
        // 1: INT4 (fixed 4)
        0, 0, 0, 0, 0x08, 0, 0x38, 0, // 2: INTN(4)
        0, 0, 0, 0, 0x09, 0, 0x26, 4, 0, // 3: BITN(1)
        0, 0, 0, 0, 0x09, 0, 0x68, 1, 0, // 4: FLTN(8)
        0, 0, 0, 0, 0x09, 0, 0x6D, 8, 0, // 5: GUID(16)
        0, 0, 0, 0, 0x09, 0, 0x24, 16, 0, // 6: DATEN
        0, 0, 0, 0, 0x09, 0, 0x28, 0, // 7: TIMEN(scale=7 -> 5 bytes)
        0, 0, 0, 0, 0x09, 0, 0x29, 7, 0, // 8: DATETIME2N(scale=3 -> 7 bytes)
        0, 0, 0, 0, 0x09, 0, 0x2A, 3, 0, // 9: DATETIMEOFFSETN(scale=0 -> 8 bytes)
        0, 0, 0, 0, 0x09, 0, 0x2B, 0, 0, // 10: DECIMALN(max=9, p=10, s=2)
        0, 0, 0, 0, 0x09, 0, 0x6A, 9, 10, 2, 0, // 11: NVARCHAR(10 bytes) + collation
        0, 0, 0, 0, 0x09, 0, 0xE7, 10, 0,
    ];
    multi.extend_from_slice(&COLLATION);
    multi.push(0); // empty ColName
    // 12: BIGVARBINARY(8)
    multi.extend_from_slice(&[0, 0, 0, 0, 0x09, 0, 0xA5, 8, 0, 0]);
    // 13: NVARCHAR(MAX) PLP + collation
    multi.extend_from_slice(&[0, 0, 0, 0, 0x09, 0, 0xE7, 0xFF, 0xFF]);
    multi.extend_from_slice(&COLLATION);
    multi.push(0);
    // 14: JSON (MS-TDS 2.2.5.4.2: no schema byte) with non-empty ColName "doc"
    multi.extend_from_slice(&[0, 0, 0, 0, 0x09, 0, 0xF4, 3, b'd', 0, b'o', 0, b'c', 0]);

    // Row 1: non-NULL values for every column.
    multi.push(0xD1);
    multi.extend_from_slice(&42i32.to_le_bytes()); // INT4
    multi.extend_from_slice(&[4, 1, 0, 0, 0]); // INTN(4)
    multi.extend_from_slice(&[1, 1]); // BITN(1)
    multi.extend_from_slice(&[8, 0, 0, 0, 0, 0, 0, 0, 0]); // FLTN(8)
    multi.extend_from_slice(&[16, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]); // GUID
    multi.extend_from_slice(&[3, 1, 2, 3]); // DATEN
    multi.extend_from_slice(&[5, 0, 0, 0, 0, 0]); // TIMEN(7)
    multi.extend_from_slice(&[7, 0, 0, 0, 0, 0, 0, 0]); // DATETIME2N(3)
    multi.extend_from_slice(&[8, 0, 0, 0, 0, 0, 0, 0x48, 0x03]); // DATETIMEOFFSETN(0), +840
    multi.extend_from_slice(&[5, 1, 10, 0, 0, 0]); // DECIMALN(5 <= 9)
    multi.extend_from_slice(&[4, 0, b'h', 0, b'i', 0]); // NVARCHAR "hi"
    multi.extend_from_slice(&[2, 0, 0xAA, 0xBB]); // BIGVARBINARY
    // NVARCHAR(MAX) PLP: unknown len + 2-byte chunk + terminator
    multi.extend_from_slice(&(u64::MAX - 1).to_le_bytes());
    multi.extend_from_slice(&2u32.to_le_bytes());
    multi.extend_from_slice(&[b'a', 0]);
    multi.extend_from_slice(&0u32.to_le_bytes());
    // JSON PLP NULL
    multi.extend_from_slice(&u64::MAX.to_le_bytes());

    // Row 2: NULL for all nullable columns.
    multi.push(0xD1);
    multi.extend_from_slice(&99i32.to_le_bytes()); // INT4
    multi.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0]); // INTN..DECIMALN NULL
    multi.extend_from_slice(&[0xFF, 0xFF]); // NVARCHAR NULL
    multi.extend_from_slice(&[0xFF, 0xFF]); // BIGVARBINARY NULL
    multi.extend_from_slice(&u64::MAX.to_le_bytes()); // NVARCHAR(MAX) NULL
    multi.extend_from_slice(&u64::MAX.to_le_bytes()); // JSON NULL

    // 13-byte TDS 7.2+ DONE token.
    multi.extend_from_slice(&[0xFD, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);

    for (case, stream, expected_rows) in [
        (
            "0-row valid BCP stream (9-byte DONE)",
            valid_bulk_load_stream(&[]),
            0u64,
        ),
        ("multi-column 2-row stream (13-byte DONE)", multi, 2u64),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x07, 0x01, &stream);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;
        let (hdr, body) = read_frame_within(&mut client_io).await;
        assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
        let mut expected_done = vec![0xFD, 0x10, 0x00, 0xC1, 0x00];
        expected_done.extend_from_slice(&expected_rows.to_le_bytes());
        assert_eq!(
            &body[PACKET_HEADER_SIZE..],
            expected_done.as_slice(),
            "{case}"
        );
        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");
    }

    // 2. Malformed BulkLoad streams must disconnect immediately with EOF.
    let mut with_trailing = valid_bulk_load_stream(&[1]);
    with_trailing.push(0x00);
    let mut truncated_done = valid_bulk_load_stream(&[1]);
    truncated_done.pop();
    let zero_row_done_with_status = |status: u16, wide: bool| {
        let mut s = vec![0x81, 1, 0, 0, 0, 0, 0, 0x08, 0, 0x38, 0, 0xFD];
        s.extend_from_slice(&status.to_le_bytes());
        s.extend_from_slice(&0u16.to_le_bytes());
        s.extend_from_slice(if wide { &[0u8; 8][..] } else { &[0u8; 4][..] });
        s
    };
    // Defined DONE status bits (e.g. DONE_COUNT 0x0010) remain valid on both DONE widths.
    for (case, wide) in [
        ("9-byte DONE DONE_COUNT", false),
        ("13-byte DONE DONE_COUNT", true),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x07, 0x01, &zero_row_done_with_status(0x0010, wide));
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;
        let (_, body) = read_frame_within(&mut client_io).await;
        assert_eq!(
            &body[PACKET_HEADER_SIZE..],
            &[0xFD, 0x10, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
            "{case}"
        );
        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");
    }
    let malformed: [(&str, Vec<u8>); 36] = [
        ("empty body", vec![]),
        ("arbitrary non-token bytes", b"rows".to_vec()),
        (
            "NO_METADATA 0xFFFF",
            vec![0x81, 0xFF, 0xFF, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        ("truncated column descriptor", vec![0x81, 1, 0, 0, 0, 0]),
        (
            "unnegotiated fEncrypted column",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x08, 0x08, 0x38, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "forbidden XMLTYPE (0xF1) in BulkLoad (MS-TDS 2.2.6.1)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF1, 0, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "forbidden UDTTYPE (0xF0) in BulkLoad (MS-TDS 2.2.6.1)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF0, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0xFD, 0, 0, 0, 0,
                0, 0, 0, 0,
            ],
        ),
        (
            "forbidden TVPTYPE (0xF3) in BulkLoad (MS-TDS 2.2.6.1)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0, 0, 0xFD, 0,
                0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "forbidden DECIMALTYPE (0x37) in BulkLoad (MS-TDS 2.2.6.1)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x37, 9, 10, 2, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "forbidden NUMERICTYPE (0x3F) in BulkLoad (MS-TDS 2.2.6.1)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x3F, 9, 10, 2, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "JSONTYPE with bogus extra schema byte before ColName",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF4, 0, 3, b'd', 0, b'o', 0, b'c', 0, 0xFD, 0, 0,
                0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "invalid INTN max_len 3",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x26, 3, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "odd NVARCHAR max_len 5",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xE7, 5, 0, 0, 0, 0, 0, 0, 0, 0xFD, 0, 0, 0, 0, 0,
                0, 0, 0,
            ],
        ),
        (
            "invalid temporal scale 8",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x29, 8, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "truncated INT4 row value",
            vec![0x81, 1, 0, 0, 0, 0, 0, 0x08, 0, 0x38, 0, 0xD1, 1, 2],
        ),
        (
            "missing terminal DONE",
            vec![0x81, 1, 0, 0, 0, 0, 0, 0x08, 0, 0x38, 0, 0xD1, 1, 0, 0, 0],
        ),
        ("truncated DONE token", truncated_done),
        ("trailing byte after DONE", with_trailing),
        (
            "zero-row 9-byte DONE undefined Status 0x8000",
            zero_row_done_with_status(0x8000, false),
        ),
        (
            "zero-row 13-byte DONE undefined Status 0x8000",
            zero_row_done_with_status(0x8000, true),
        ),
        (
            "zero-row 9-byte DONE undefined Status bit 0x0008",
            zero_row_done_with_status(0x0008, false),
        ),
        (
            "zero-row 13-byte DONE undefined Status bit 0x0080",
            zero_row_done_with_status(0x0080, true),
        ),
        (
            "truncated BulkLoad SSVARIANT column metadata",
            vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49],
        ),
        (
            "BulkLoad VECTOR column missing terminal DONE",
            vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF5, 20, 0, 0, 1, b'v', 0],
        ),
        (
            "truncated BulkLoad IMAGE TableName",
            vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x22, 10, 0, 0, 0, 1],
        ),
        (
            "BulkLoad SSVARIANT INT4 missing 4-byte value (02 00 00 00 38 00)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49, 0x1F, 0, 0, 1, b'v', 0, 0xD1, 2, 0, 0,
                0, 0x38, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad SSVARIANT DECIMALN invalid sign byte 0x02",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49, 0x1F, 0, 0, 1, b'v', 0, 0xD1, 9, 0, 0,
                0, 0x6A, 2, 9, 2, 0x02, 1, 0, 0, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad SSVARIANT DECIMALN unscaled 10,000,000,000 exceeds precision 10",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49, 0x1F, 0, 0, 1, b'v', 0, 0xD1, 17, 0,
                0, 0, 0x6A, 2, 10, 2, 1, 0, 0xE4, 0x0B, 0x54, 2, 0, 0, 0, 0, 0, 0, 0, 0xFD, 0, 0,
                0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad SSVARIANT DATETIMEOFFSETN offset +841 minutes (MS-TDS 2.2.5.5.1.8)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49, 0x1F, 0, 0, 1, b'v', 0, 0xD1, 11, 0,
                0, 0, 0x2B, 1, 0, 0, 0, 0, 0, 0, 0, 0x49, 0x03, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad DATETIMEOFFSETN offset -841 minutes (MS-TDS 2.2.5.5.1.8)",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x2B, 0, 1, b'v', 0, 0xD1, 8, 0, 0, 0, 0, 0, 0,
                0xB7, 0xFC, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad SSVARIANT BIGBINARY(4) unpadded 2-byte payload",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62, 0x49, 0x1F, 0, 0, 1, b'v', 0, 0xD1, 6, 0, 0,
                0, 0xAD, 2, 4, 0, 0xAA, 0xBB, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad BITN invalid boolean value 0x02",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x68, 1, 1, b'b', 0, 0xD1, 1, 0x02, 0xFD, 0, 0, 0,
                0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad VECTOR 8-byte all-zero payload",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF5, 20, 0, 0, 1, b'v', 0, 0xD1, 8, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad IMAGE max_len = 0x80000000 exceeds 2GB limit",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x22, 0x00, 0x00, 0x00, 0x80, 1, 1, 0, b't', 0, 1,
                b'c', 0, 0xD1, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad TEXT max_len = 0xFFFFFFFF exceeds 2GB limit",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x23, 0xFF, 0xFF, 0xFF, 0xFF, 0x09, 0x04, 0xD0,
                0x00, 0x34, 1, 1, 0, b't', 0, 1, b'c', 0, 0xD1, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            "BulkLoad NTEXT max_len = 0x80000000 exceeds 2GB limit",
            vec![
                0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x63, 0x00, 0x00, 0x00, 0x80, 0x09, 0x04, 0xD0,
                0x00, 0x34, 1, 1, 0, b't', 0, 1, b'c', 0, 0xD1, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
    ];

    for (case, bad) in malformed {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x07, 0x01, &bad);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("malformed BulkLoad must close promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on protocol error")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(_))),
            "{case}: expected ProtocolError::Protocol, got {result:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1, "{case}");
    }

    // 3. Spec-valid MS-TDS 2.2.6.1 BulkLoad types not yet implemented by the mock
    //    (IMAGE 0x22, TEXT 0x23, SSVARIANT 0x62, NTEXT 0x63, VECTOR 0xF5) must
    //    close with UnsupportedByMock without recording a client protocol violation.
    let lob_stream = |type_id: u8, with_collation: bool| {
        let mut s = vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, type_id];
        s.extend_from_slice(&0x7FFF_FFFEu32.to_le_bytes());
        if with_collation {
            s.extend_from_slice(&COLLATION);
        }
        // TableName: NumParts=1, US_VARCHAR "t"; ColName: B_VARCHAR "c"
        s.extend_from_slice(&[1, 1, 0, b't', 0, 1, b'c', 0]);
        // One NULL ROW (TEXTPTR len 0) + 9-byte client BCP DONE
        s.extend_from_slice(&[0xD1, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0]);
        s
    };
    let mut ssvariant_stream = vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62];
    ssvariant_stream.extend_from_slice(&8009u32.to_le_bytes());
    ssvariant_stream
        .extend_from_slice(&[1, b'v', 0, 0xD1, 0, 0, 0, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0]);
    // MS-TDS 2.2.5.5.1.6 and 2.2.5.5.1.8: a compact decimal(10,2) and offset -840.
    let mut ssvariant_bounds_stream = vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0x62];
    ssvariant_bounds_stream.extend_from_slice(&8009u32.to_le_bytes());
    ssvariant_bounds_stream.extend_from_slice(&[1, b'v', 0]);
    ssvariant_bounds_stream.extend_from_slice(&[0xD1, 9, 0, 0, 0, 0x6A, 2, 10, 2, 1, 1, 0, 0, 0]);
    // Padded decimal(10,2) 1.23 (docs/protocols/spec-ambiguities.md).
    ssvariant_bounds_stream.extend_from_slice(&[
        0xD1, 17, 0, 0, 0, 0x6A, 2, 10, 2, 1, 123, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    // DATETIMEOFFSET(0) on day 1 at -840, so the local time stays in range.
    ssvariant_bounds_stream.extend_from_slice(&[0xD1, 11, 0, 0, 0, 0x2B, 1, 0, 0, 0, 0, 1, 0, 0]);
    ssvariant_bounds_stream.extend_from_slice(&[0xB8, 0xFC, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut vector_stream = vec![0x81, 1, 0, 0, 0, 0, 0, 0x09, 0, 0xF5];
    vector_stream.extend_from_slice(&20u16.to_le_bytes()); // 8-byte header + 3*f32
    vector_stream.push(0x00); // Float32 base type
    vector_stream.extend_from_slice(&[1, b'v', 0, 0xD1, 0xFF, 0xFF, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0]);

    for (case, expected_hex, stream) in [
        ("IMAGETYPE (0x22)", "0x22", lob_stream(0x22, false)),
        ("TEXTTYPE (0x23)", "0x23", lob_stream(0x23, true)),
        ("SSVARIANTTYPE (0x62)", "0x62", ssvariant_stream),
        (
            "SSVARIANTTYPE (0x62) compact and padded DECIMALN and DATETIMEOFFSETN -840",
            "0x62",
            ssvariant_bounds_stream,
        ),
        ("NTEXTTYPE (0x63)", "0x63", lob_stream(0x63, true)),
        ("VECTORTYPE (0xF5)", "0xf5", vector_stream),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x07, 0x01, &stream);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("unsupported BulkLoad type must close promptly"),
            None,
            "{case}: expected immediate EOF"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on UnsupportedByMock")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::UnsupportedByMock(ref m)) if m.contains(expected_hex)),
            "{case}: expected ProtocolError::UnsupportedByMock({expected_hex}), got {result:?}"
        );
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: spec-valid unimplemented BulkLoad type must not record client violation: {:?}",
            details.protocol_violations
        );
    }
}

/// EOF with partial SMP header or partial SMP payload bytes still buffered must
/// fail with a framing `ProtocolError` rather than returning a clean `Ok(())`,
/// while EOF at a clean frame boundary still returns `Ok(())`.
#[tokio::test]
async fn truncated_smp_frame_on_eof_returns_protocol_error() {
    // Clean EOF after a complete SYN frame succeeds.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty());
    }

    // Truncated header (1, 8, 15 bytes) and truncated DATA payload (declares 10, sends 4).
    let syn_bytes = frame_bytes(SmpHeader::syn(0, 4), &[]);
    let mut partial_payload = frame_bytes(SmpHeader::data(0, 10, 1, 4), &[1, 2, 3, 4]);
    partial_payload.truncate(SMP_HEADER_SIZE + 4);

    for (case, bytes) in [
        ("1-byte truncated header", syn_bytes[..1].to_vec()),
        ("8-byte truncated header", syn_bytes[..8].to_vec()),
        ("15-byte truncated header", syn_bytes[..15].to_vec()),
        (
            "truncated DATA payload after SYN",
            [syn_bytes.clone(), partial_payload].concat(),
        ),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        client_io.write_all(&bytes).await.unwrap();
        client_io.flush().await.unwrap();
        drop(client_io);

        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on EOF")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(ref msg)) if msg.contains("Truncated SMP frame")),
            "{case}: expected truncated-frame ProtocolError, got {result:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1, "{case}");
    }
}

/// `try_read_frame` must return `None` only on clean EOF before byte 0 and
/// panic loudly on truncated SMP headers or payloads so tests cannot mistake
/// partial server frames for clean disconnects.
#[tokio::test]
async fn try_read_frame_rejects_truncated_frames_and_accepts_clean_eof() {
    // Clean EOF returns None.
    let mut empty = std::io::Cursor::new(Vec::<u8>::new());
    assert_eq!(try_read_frame(&mut empty).await, None);

    // Truncated header (7 bytes) panics instead of returning None.
    let syn = frame_bytes(SmpHeader::syn(0, 4), &[]);
    let partial_header = tokio::spawn(async move {
        let mut cur = std::io::Cursor::new(syn[..7].to_vec());
        let _ = try_read_frame(&mut cur).await;
    })
    .await;
    assert!(
        partial_header.is_err() && partial_header.unwrap_err().is_panic(),
        "truncated SMP header must panic"
    );

    // Truncated payload (declares 10 payload bytes, delivers 3) panics instead of returning None.
    let mut hdr_raw = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(0, 10, 1, 4).encode(&mut hdr_raw);
    let mut partial_data = hdr_raw.to_vec();
    partial_data.extend_from_slice(&[1, 2, 3]);
    let partial_payload = tokio::spawn(async move {
        let mut cur = std::io::Cursor::new(partial_data);
        let _ = try_read_frame(&mut cur).await;
    })
    .await;
    assert!(
        partial_payload.is_err() && partial_payload.unwrap_err().is_panic(),
        "truncated SMP payload must panic"
    );
}

/// If a second `ATTENTION` arrives before a delayed first `ATTENTION`
/// acknowledgment completes for an unfinished partial response (single- or
/// multi-packet `BEGIN` prefix), the replacement `InFlight` must preserve the
/// continuation packet ID (`[1, 2]` or `[1, 2, 3]`, never `[1, 1]`).
#[tokio::test]
async fn repeated_attentions_before_delayed_ack_preserve_continuation_packet_id() {
    let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
    let begin = tds_packet(0x0E, 0x01, &tm_body(TM_BEGIN_XACT, 0));

    for (case, info_chars, expected_ids) in [
        ("single-packet BEGIN prefix", None, vec![1u8, 2]),
        (
            "multi-packet BEGIN prefix",
            Some(2500usize),
            vec![1u8, 2, 3],
        ),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register(
                TM_BEGIN_COMPLETION_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(30)),
            );
            reg.register(
                ATTENTION_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(120)),
            );
            if let Some(chars) = info_chars {
                reg.register(TM_INFO_KEY, tm_info("x".repeat(chars)));
            }
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        let wndw = 8u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, begin.len(), 1, wndw),
            &begin,
        )
        .await;

        let mut msg_wire = Vec::new();
        let mut ids = Vec::new();
        for _ in 0..(expected_ids.len() - 1) {
            let (hdr, body) = read_frame_within(&mut client_io).await;
            assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data), "{case}");
            assert_eq!(body[1] & 0x01, 0, "{case}: prefix packet must not set EOM");
            ids.push(body[6]);
            msg_wire.extend_from_slice(&body);
        }

        // Send first ATTENTION, then a second ATTENTION before the 120ms ack completes.
        write_frame(
            &mut client_io,
            SmpHeader::data(0, attention.len(), 2, wndw),
            &attention,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, attention.len(), 3, wndw),
            &attention,
        )
        .await;

        // Drain any SMP ACK before reading the final DONE_ATTN DATA frame.
        let ack = loop {
            let (hdr, body) = read_frame_within(&mut client_io).await;
            if hdr.flags == SmpFlags::Data {
                break body;
            }
        };
        assert_eq!(ack[1] & 0x01, 0x01, "{case}: DONE_ATTN must set EOM");
        assert_eq!(
            &ack[PACKET_HEADER_SIZE..PACKET_HEADER_SIZE + 3],
            &[0xFD, 0x20, 0x00],
            "{case}: expected DONE_ATTN"
        );
        ids.push(ack[6]);
        msg_wire.extend_from_slice(&ack);

        // Independent packet-sequence oracle confirms strictly consecutive IDs 1..=N.
        let _ = message_payload(&msg_wire);
        assert_eq!(ids, expected_ids, "{case}");

        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");
    }
}

/// When two sessions both have held empty EOMs due in the same flush pass and
/// one session has `close_connection_after`, `flush_all_outbound` must stop
/// immediately after flushing the closing session's final EOM without draining
/// the other session's held EOM (regardless of which SID is closing).
#[tokio::test]
async fn closing_session_flush_stops_before_draining_other_sessions_held_eom() {
    let close_batch = build_sql_batch_packet("SELECT CLOSE_NOW");
    let keep_batch = build_sql_batch_packet("SELECT KEEP_OPEN");

    for (case, closing_sid, other_sid) in [
        ("closing SID 0, other SID 1", 0u16, 1u16),
        ("closing SID 1, other SID 0", 1u16, 0u16),
    ] {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT CLOSE_NOW", QueryResponse::select_one());
            reg.close_connection_after("SELECT CLOSE_NOW");
            reg.register("SELECT KEEP_OPEN", QueryResponse::select_one());
        }
        let config = SmpMockConfig {
            empty_eom_after_response: true,
            empty_eom_delay: Some(Duration::from_millis(80)),
            ..Default::default()
        };
        let (mut client_io, server_task) = spawn_mock_with(config, registry);
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;

        // Send both batches in one write so both held EOMs schedule at the same
        // instant and become due together; test both SID orderings.
        let both = [
            frame_bytes(
                SmpHeader::data(closing_sid, close_batch.len(), 1, 4),
                &close_batch,
            ),
            frame_bytes(
                SmpHeader::data(other_sid, keep_batch.len(), 1, 4),
                &keep_batch,
            ),
        ]
        .concat();
        client_io.write_all(&both).await.unwrap();
        client_io.flush().await.unwrap();

        let mut received = Vec::new();
        while let Some((hdr, body)) =
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("server must close promptly after closing EOM flushes")
        {
            if hdr.flags == SmpFlags::Data {
                received.push((hdr.sid, body[1] & 0x01, body.len()));
            }
        }
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits cleanly")
            .unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");

        // The closing session's final EOM packet must be the last frame sent:
        // no EOM (or any other DATA frame) for the non-closing session may follow it.
        let closing_eom_pos = received
            .iter()
            .position(|&(sid, eom, len)| {
                sid == closing_sid && eom == 0x01 && len == PACKET_HEADER_SIZE
            })
            .unwrap_or_else(|| panic!("{case}: missing closing EOM in {received:?}"));
        assert_eq!(
            closing_eom_pos + 1,
            received.len(),
            "{case}: unexpected frames sent after closing session's final EOM: {received:?}"
        );
        assert!(
            !received
                .iter()
                .any(|&(sid, eom, _)| sid == other_sid && eom == 0x01),
            "{case}: other session's held EOM must not be drained after closing session: {received:?}"
        );
    }
}

/// Every defined `TransactionManager` `RequestType` (`MS-TDS 2.2.6.9`) validates
/// its full `RequestPayload`: valid payloads succeed with zero violations, while
/// truncated, out-of-range, odd-UTF-16LE, or trailing-byte
/// payloads record a violation and close the connection instead of emitting a
/// successful `ENVCHANGE`/`DONE`.
#[tokio::test]
async fn malformed_transaction_manager_payloads_record_violation_and_close() {
    let std_hdr = tm_body(0, 0)[..22].to_vec();
    let empty_hdr = 4u32.to_le_bytes().to_vec();
    let make = |hdr: &[u8], payload: &[u8]| [hdr, payload].concat();

    // 1. Valid payloads across all 7 defined RequestTypes succeed cleanly.
    for (case, payload, expected_tokens) in [
        ("TM_GET_DTC_ADDRESS", &[0u8, 0, 0, 0][..], vec!["DONE"]),
        (
            "TM_PROPAGATE_XACT with 4-byte buffer",
            &[1, 0, 4, 0, 1, 2, 3, 4],
            vec!["DONE"],
        ),
        (
            "TM_BEGIN_XACT Snapshot + UTF-16LE name",
            &[5, 0, 0x05, 4, b't', 0, b'1', 0],
            vec!["ENVCHANGE 8", "DONE"],
        ),
        ("TM_PROMOTE_XACT", &[6, 0], vec!["DONE"]),
        (
            "TM_COMMIT_XACT with name + fBeginXact=1 + next BEGIN",
            &[7, 0, 2, b'a', 0, 0x01, 0x02, 2, b'b', 0],
            vec!["ENVCHANGE 9", "ENVCHANGE 8", "DONE"],
        ),
        (
            "TM_COMMIT_XACT with fBeginXact=1 and omitted optional BEGIN pair (MS-TDS 2.2.6.9)",
            &[7, 0, 0, 0x01],
            vec!["ENVCHANGE 9", "ENVCHANGE 8", "DONE"],
        ),
        // A name that is neither a savepoint nor the transaction's (MS-TDS 2.2.6.9).
        (
            "TM_ROLLBACK_XACT with name + fBeginXact=0",
            &[8, 0, 2, b'a', 0, 0x00],
            vec!["ERROR 6401", "DONE"],
        ),
        (
            "TM_ROLLBACK_XACT with fBeginXact=1 and omitted optional BEGIN pair (MS-TDS 2.2.6.9)",
            &[8, 0, 0, 0x01],
            vec!["ENVCHANGE 10", "ENVCHANGE 8", "DONE"],
        ),
        // MS-TDS 2.2.6.9 / 2.2.5.1: only bit 0 of XACT_FLAGS controls the next BEGIN.
        (
            "TM_COMMIT_XACT reserved bits without fBeginXact",
            &[7, 0, 0, 0xFE],
            vec!["ENVCHANGE 9", "DONE"],
        ),
        (
            "TM_ROLLBACK_XACT reserved bits without fBeginXact",
            &[8, 0, 0, 0xFE],
            vec!["ENVCHANGE 10", "DONE"],
        ),
        (
            "TM_COMMIT_XACT reserved bits with fBeginXact and BEGIN pair",
            &[7, 0, 0, 0xFF, 2, 0],
            vec!["ENVCHANGE 9", "ENVCHANGE 8", "DONE"],
        ),
        (
            "TM_ROLLBACK_XACT reserved bits with fBeginXact and BEGIN pair",
            &[8, 0, 0, 0xFF, 2, 0],
            vec!["ENVCHANGE 10", "ENVCHANGE 8", "DONE"],
        ),
        (
            "TM_SAVE_XACT non-empty UTF-16LE name",
            &[9, 0, 4, b's', 0, b'1', 0],
            vec!["DONE"],
        ),
    ] {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        let mut wndw = 4u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let pkt = tds_packet(0x0E, 0x01, &make(&std_hdr, payload));
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, wndw), &pkt).await;
        let mut wire = Vec::new();
        read_messages(&mut client_io, 1, &mut wndw, &mut wire, 1).await;
        assert_eq!(
            token_names(&message_payload(&wire)),
            expected_tokens,
            "{case}"
        );
        drop(client_io);
        let (result, details) = server_task.await.unwrap();
        result.unwrap();
        assert!(details.protocol_violations.is_empty(), "{case}");
    }

    // 2. Malformed payloads record MS-TDS 2.2.6.9 violation(s) and close immediately.
    let invalid_cases: [(&str, Vec<u8>, usize); 17] = [
        (
            "TM_GET_DTC_ADDRESS non-zero payload",
            make(&std_hdr, &[0, 0, 1, 0]),
            1,
        ),
        (
            "TM_PROPAGATE_XACT truncated buffer",
            make(&std_hdr, &[1, 0, 4, 0, 1, 2]),
            1,
        ),
        (
            "TM_BEGIN_XACT missing ISOLATION_LEVEL",
            make(&std_hdr, &[5, 0]),
            1,
        ),
        (
            "TM_BEGIN_XACT invalid ISOLATION_LEVEL 0x06",
            make(&std_hdr, &[5, 0, 0x06, 0]),
            1,
        ),
        (
            "TM_BEGIN_XACT odd BEGIN_XACT_NAME length",
            make(&std_hdr, &[5, 0, 0x02, 1, b'a']),
            1,
        ),
        (
            "TM_BEGIN_XACT trailing byte",
            make(&std_hdr, &[5, 0, 0x02, 0, 0xFF]),
            1,
        ),
        (
            "TM_PROMOTE_XACT unexpected payload byte",
            make(&std_hdr, &[6, 0, 0x00]),
            1,
        ),
        (
            "TM_COMMIT_XACT missing XACT_FLAGS",
            make(&std_hdr, &[7, 0, 0]),
            1,
        ),
        (
            "TM_COMMIT_XACT reserved bit does not enable a follow-up BEGIN",
            make(&std_hdr, &[7, 0, 0, 0x02, 2, 0]),
            1,
        ),
        (
            "TM_ROLLBACK_XACT reserved bit does not enable a follow-up BEGIN",
            make(&std_hdr, &[8, 0, 0, 0x02, 2, 0]),
            1,
        ),
        (
            "TM_COMMIT_XACT fBeginXact=1 truncated follow-up BEGIN (missing BEGIN_XACT_NAME)",
            make(&std_hdr, &[7, 0, 0, 0x01, 0x02]),
            1,
        ),
        (
            "TM_ROLLBACK_XACT fBeginXact=1 invalid follow-up ISOLATION_LEVEL 0x06",
            make(&std_hdr, &[8, 0, 0, 0x01, 0x06, 0]),
            1,
        ),
        (
            "TM_COMMIT_XACT trailing byte with fBeginXact=0",
            make(&std_hdr, &[7, 0, 0, 0x00, 0xFF]),
            1,
        ),
        (
            "TM_ROLLBACK_XACT truncated XACT_NAME",
            make(&std_hdr, &[8, 0, 4, b'a', 0]),
            1,
        ),
        (
            "TM_SAVE_XACT empty savepoint name",
            make(&std_hdr, &[9, 0, 0]),
            1,
        ),
        (
            "TM_SAVE_XACT odd savepoint name length",
            make(&std_hdr, &[9, 0, 1, b'x']),
            1,
        ),
        (
            "missing TD header paired with truncated TM_BEGIN_XACT records both breaches",
            make(&empty_hdr, &[5, 0]),
            2,
        ),
    ];

    for (case, body, expected_violations) in invalid_cases {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let pkt = tds_packet(0x0E, 0x01, &body);
        write_frame(&mut client_io, SmpHeader::data(0, pkt.len(), 1, 4), &pkt).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("malformed TransactionManager must disconnect promptly"),
            None,
            "{case}: expected immediate EOF instead of success response"
        );
        let (result, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server exits on protocol error")
            .unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(ref msg)) if msg.contains("MS-TDS 2.2.6.9")),
            "{case}: expected MS-TDS 2.2.6.9 ProtocolError, got {result:?}"
        );
        assert_eq!(
            details.protocol_violations.len(),
            expected_violations,
            "{case}: {:?}",
            details.protocol_violations
        );
    }
}

/// A backpressured outbound response filling a tiny duplex buffer must not
/// stall the frame-reading loop: a concurrent multi-packet upload on another
/// SID completes before the peer reads any response bytes, and both responses
/// then drain intact (also verified when the backpressured response closes the
/// connection).
#[tokio::test]
async fn backpressured_response_writes_do_not_deadlock_concurrent_upload() {
    let big_rows: Vec<Row> = (0..2_000)
        .map(|i| Row::new(vec![ColumnValue::Int(i)]))
        .collect();
    let big_resp = QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], big_rows);
    // ~10 KB SQLBatch spanning 3 TDS packets (2 full 4,096-byte packets + tail),
    // fitting inside INITIAL_SMP_WINDOW (4) while dwarfing the 256-byte duplex.
    let upload_sql = format!("SELECT UPLOAD_{}", "A".repeat(4_800));
    let upload_body = build_sql_batch_packet(&upload_sql)[PACKET_HEADER_SIZE..].to_vec();
    let chunk = MAX_PACKET_SIZE - PACKET_HEADER_SIZE;
    let upload_packets = [
        tds_packet(0x01, 0x00, &upload_body[..chunk]),
        tds_packet(0x01, 0x00, &upload_body[chunk..2 * chunk]),
        tds_packet(0x01, 0x01, &upload_body[2 * chunk..]),
    ];

    // 1. Both sessions stay open: SID 0 fills the 256-byte server->client duplex
    //    while client uploads all 3 packets (~10 KB) on SID 1 before reading.
    {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT BIG", big_resp.clone());
            reg.register(&upload_sql, QueryResponse::select_one());
        }
        let (mut client_io, server_io) = tokio::io::duplex(256);
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                server_io,
                registry,
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 16), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 16), &[]).await;
        let big_req = build_sql_batch_packet("SELECT BIG");
        write_frame(
            &mut client_io,
            SmpHeader::data(0, big_req.len(), 1, 16),
            &big_req,
        )
        .await;
        // Let server dispatch SELECT BIG and fill the 256-byte server->client buffer.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Upload ~10 KB on SID 1 BEFORE reading a single byte from server.
        tokio::time::timeout(Duration::from_secs(3), async {
            for (i, pkt) in upload_packets.iter().enumerate() {
                write_frame(
                    &mut client_io,
                    SmpHeader::data(1, pkt.len(), (i + 1) as u32, 16),
                    pkt,
                )
                .await;
            }
        })
        .await
        .expect("backpressured response write deadlocked concurrent upload on SID 1");

        // Now drain both complete responses from the 256-byte duplex.
        let mut wire0 = Vec::new();
        let mut wire1 = Vec::new();
        let (mut done0, mut done1) = (false, false);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done0 || !done1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.flags == SmpFlags::Data {
                    if hdr.sid == 0 {
                        wire0.extend_from_slice(&body);
                        if body[1] & 0x01 != 0 {
                            done0 = true;
                        }
                    } else if hdr.sid == 1 {
                        wire1.extend_from_slice(&body);
                        if body[1] & 0x01 != 0 {
                            done1 = true;
                        }
                    }
                }
            }
        })
        .await
        .expect("both responses must complete");

        let payload0 = message_payload(&wire0);
        assert_eq!(payload0[0], 0x81);
        assert_eq!(
            &payload0[payload0.len() - 13..],
            &[0xFD, 0x00, 0x00, 0xC1, 0x00, 0xD0, 0x07, 0, 0, 0, 0, 0, 0],
            "SID 0 must deliver all 2,000 rows"
        );
        let payload1 = message_payload(&wire1);
        assert_eq!(payload1[0], 0x81);
        assert_eq!(payload1[payload1.len() - 13], 0xFD);

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.tds_packets.len(), 4);
    }

    // 2. Backpressured closing response on SID 0 + concurrent large upload on SID 1:
    //    no deadlock while draining closing response, and SID 1 upload is never dispatched.
    {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.register("SELECT BIG", big_resp);
            reg.close_connection_after("SELECT BIG");
            reg.register(&upload_sql, QueryResponse::select_one());
        }
        let (mut client_io, server_io) = tokio::io::duplex(256);
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                server_io,
                registry,
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 16), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 16), &[]).await;
        let big_req = build_sql_batch_packet("SELECT BIG");
        write_frame(
            &mut client_io,
            SmpHeader::data(0, big_req.len(), 1, 16),
            &big_req,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Upload on SID 1 while SID 0's closing response is backpressured on the 256-byte duplex.
        tokio::time::timeout(Duration::from_secs(3), async {
            for (i, pkt) in upload_packets.iter().enumerate() {
                write_frame(
                    &mut client_io,
                    SmpHeader::data(1, pkt.len(), (i + 1) as u32, 16),
                    pkt,
                )
                .await;
            }
        })
        .await
        .expect("backpressured closing response must not deadlock concurrent upload");

        let mut wire0 = Vec::new();
        while let Some((hdr, body)) =
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("closing response must finish and close")
        {
            assert_eq!((hdr.sid, hdr.flags), (0, SmpFlags::Data));
            wire0.extend_from_slice(&body);
        }
        let payload0 = message_payload(&wire0);
        assert_eq!(payload0[0], 0x81);
        assert_eq!(
            &payload0[payload0.len() - 13..],
            &[0xFD, 0x00, 0x00, 0xC1, 0x00, 0xD0, 0x07, 0, 0, 0, 0, 0, 0],
        );

        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.tds_packets.len(), 1);
    }
}

/// Two same-SID requests arriving in separate coalesced SMP `DATA` frames in
/// one transport read must still see the first response queued in `OutQueue`
/// as pending: a second request is queued with the `MS-TDS 3.2.5.8` violation
/// and answered after the first response flushes, while an `ATTENTION` stays
/// exempt with zero violations.
#[tokio::test]
async fn coalesced_separate_data_frames_on_same_sid_queue_requests_and_exempt_attention() {
    let first = build_sql_batch_packet("UPDATE T SET A = 1");
    let second = build_sql_batch_packet("UPDATE T SET A = 2");
    let attention = tds_packet(PacketType::Attention as u8, 0x01, &[]);
    let done_count = |rows: u8| vec![0xFD, 0x10, 0x00, 0xC5, 0x00, rows, 0, 0, 0, 0, 0, 0, 0];

    // 1. Two coalesced DATA frames carrying two SqlBatch requests on SID 0.
    {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.set_update_count("UPDATE T SET A = 1", 1);
            reg.set_update_count("UPDATE T SET A = 2", 2);
        }
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        let mut wndw = 4u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        // Single write guarantees both separate SMP DATA frames land in one read_buf.
        let both = [
            frame_bytes(SmpHeader::data(0, first.len(), 1, wndw), &first),
            frame_bytes(SmpHeader::data(0, second.len(), 2, wndw), &second),
        ]
        .concat();
        client_io.write_all(&both).await.unwrap();
        client_io.flush().await.unwrap();

        let mut wire = Vec::new();
        read_messages(&mut client_io, 2, &mut wndw, &mut wire, 2).await;
        assert_eq!(message_payloads(&wire), [done_count(1), done_count(2)]);

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(
            matches!(
                &details.protocol_violations[..],
                [only] if only.starts_with("SqlBatch on SID 0") && only.contains("MS-TDS 3.2.5.8")
            ),
            "expected one MS-TDS 3.2.5.8 violation, got {:?}",
            details.protocol_violations
        );
    }

    // 2. Coalesced separate DATA frames carrying SqlBatch then ATTENTION on SID 0:
    //    ATTENTION remains exempt and records zero violations.
    {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry
            .lock()
            .await
            .set_update_count("UPDATE T SET A = 1", 1);
        let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
        let mut wndw = 4u32;
        write_frame(&mut client_io, SmpHeader::syn(0, wndw), &[]).await;
        let both = [
            frame_bytes(SmpHeader::data(0, first.len(), 1, wndw), &first),
            frame_bytes(SmpHeader::data(0, attention.len(), 2, wndw), &attention),
        ]
        .concat();
        client_io.write_all(&both).await.unwrap();
        client_io.flush().await.unwrap();

        let mut wire = Vec::new();
        read_messages(&mut client_io, 2, &mut wndw, &mut wire, 2).await;
        assert_eq!(
            message_payloads(&wire),
            [
                done_count(1),
                vec![0xFD, 0x20, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
            ]
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(
            details.protocol_violations.is_empty(),
            "ATTENTION must stay exempt: {:?}",
            details.protocol_violations
        );
    }
}

struct FlushGate {
    released: std::sync::atomic::AtomicBool,
    waker: std::sync::Mutex<Option<std::task::Waker>>,
    buffered_bytes: std::sync::atomic::AtomicUsize,
}

impl FlushGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: std::sync::atomic::AtomicBool::new(false),
            waker: std::sync::Mutex::new(None),
            buffered_bytes: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn release(&self) {
        self.released
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

struct GatedFlushIo {
    inner: tokio::io::DuplexStream,
    buf: Vec<u8>,
    gate: Arc<FlushGate>,
}

impl AsyncRead for GatedFlushIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GatedFlushIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // Accept the whole frame immediately into the local buffer without
        // forwarding to `inner` until `poll_flush` is released.
        self.buf.extend_from_slice(data);
        self.gate
            .buffered_bytes
            .store(self.buf.len(), std::sync::atomic::Ordering::Release);
        std::task::Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this
            .gate
            .released
            .load(std::sync::atomic::Ordering::Acquire)
        {
            *this.gate.waker.lock().unwrap() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        while !this.buf.is_empty() {
            match std::pin::Pin::new(&mut this.inner).poll_write(cx, &this.buf) {
                std::task::Poll::Ready(Ok(n)) => {
                    this.buf.drain(..n);
                }
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
        std::pin::Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// With a buffered `AsyncWrite` whose `poll_write` accepts whole frames before
/// `poll_flush` drains them, accepted-but-unflushed `DATA` frames must still
/// count as pending per SID until `flush()` succeeds (queueing same-SID
/// requests and refusing cross-SID `COMMIT` with 3981), while a
/// client `FIN` records the active request and clears the closed SID's
/// unflushed tracking immediately.
#[tokio::test]
async fn buffered_writer_unflushed_output_keeps_session_pending_until_flush() {
    use std::sync::atomic::Ordering;

    let first = build_sql_batch_packet("UPDATE T SET A = 1");
    let second = build_sql_batch_packet("UPDATE T SET A = 2");
    let commit = tds_packet(
        PacketType::TransactionManager as u8,
        0x01,
        &tm_body(TM_COMMIT_XACT, 1),
    );
    let done_count = |rows: u8| vec![0xFD, 0x10, 0x00, 0xC5, 0x00, rows, 0, 0, 0, 0, 0, 0, 0];

    // 1. While SID 0's multi-frame reply has frame 1 accepted-but-unflushed and
    //    frame 2 still queued in OutQueue (genuinely unfinished): a second
    //    same-SID request is queued (MS-TDS 3.2.5.8) AND a cross-SID COMMIT is
    //    refused (3981).
    let multi_frame_cfg = SmpMockConfig {
        split_smp_data_chunk_size: Some(12),
        ..SmpMockConfig::default()
    };
    {
        let gate = FlushGate::new();
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.set_update_count("UPDATE T SET A = 1", 1);
            reg.set_update_count("UPDATE T SET A = 2", 2);
        }
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = GatedFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let cfg = multi_frame_cfg.clone();
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                registry,
                cfg,
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 64), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 64), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, 64),
            &first,
        )
        .await;
        // Wait until the first reply is accepted into GatedFlushIo (popped from
        // OutQueue::frames) while `poll_flush` remains Pending.
        for _ in 0..100 {
            if gate.buffered_bytes.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            gate.buffered_bytes.load(Ordering::Acquire) > 0,
            "first reply must be accepted into buffered writer"
        );

        // Send a second same-SID request AND a cross-SID COMMIT before flush releases.
        write_frame(
            &mut client_io,
            SmpHeader::data(0, second.len(), 2, 64),
            &second,
        )
        .await;
        write_frame(
            &mut client_io,
            SmpHeader::data(1, commit.len(), 1, 64),
            &commit,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        gate.release();

        let mut wire0 = Vec::new();
        let mut wire1 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while messages_in(&wire0) < 2 || messages_in(&wire1) < 1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.flags == SmpFlags::Data {
                    if hdr.sid == 0 {
                        wire0.extend_from_slice(&body);
                    } else if hdr.sid == 1 {
                        wire1.extend_from_slice(&body);
                    }
                }
            }
        })
        .await
        .expect("all buffered responses must drain after flush release");

        assert_eq!(message_payloads(&wire0), [done_count(1), done_count(2)]);
        assert_eq!(
            token_names(&message_payload(&wire1)),
            ["ERROR 3981", "ENVCHANGE 10", "DONE"],
            "cross-SID COMMIT must be refused while SID 0 output is unflushed"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert_eq!(details.tm_requests_beside_pending, [TM_COMMIT_XACT]);
        assert!(
            matches!(
                &details.protocol_violations[..],
                [only] if only.starts_with("SqlBatch on SID 0") && only.contains("MS-TDS 3.2.5.8")
            ),
            "second same-SID request must record early-request violation: {:?}",
            details.protocol_violations
        );
    }

    // 2. Client FIN on SID 0 while its reply is accepted-but-unflushed records
    //    `fins_on_active_requests` AND clears SID 0's pending state for a
    //    cross-SID COMMIT before flush; once the FIN reply flushes, recycling
    //    SID 0 (`SYN(0)`) succeeds cleanly without inheriting old pending state.
    {
        let gate = FlushGate::new();
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.set_update_count("UPDATE T SET A = 1", 1);
            reg.set_update_count("UPDATE T SET A = 2", 2);
        }
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = GatedFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let cfg = multi_frame_cfg.clone();
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                registry,
                cfg,
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 8), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, 8),
            &first,
        )
        .await;
        for _ in 0..100 {
            if gate.buffered_bytes.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(gate.buffered_bytes.load(Ordering::Acquire) > 0);

        // Close SID 0 while old SID 0's reply is unflushed, then COMMIT on SID 1 before flush.
        write_frame(&mut client_io, SmpHeader::fin(0, 1, 8), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(1, commit.len(), 1, 8),
            &commit,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        gate.release();

        let mut saw_fin0 = false;
        let mut wire0 = Vec::new();
        let mut wire1 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !saw_fin0 || messages_in(&wire1) < 1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.sid == 0 && hdr.flags == SmpFlags::Fin {
                    saw_fin0 = true;
                } else if hdr.flags == SmpFlags::Data {
                    if hdr.sid == 0 {
                        wire0.extend_from_slice(&body);
                    } else if hdr.sid == 1 {
                        wire1.extend_from_slice(&body);
                    }
                }
            }
        })
        .await
        .expect("old reply, FIN, and COMMIT must drain after flush");

        // Recycle SID 0 after the FIN handshake completes.
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, second.len(), 1, 8),
            &second,
        )
        .await;
        let mut recycled_wire = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while messages_in(&recycled_wire) < 1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.sid == 0 && hdr.flags == SmpFlags::Data {
                    recycled_wire.extend_from_slice(&body);
                }
            }
        })
        .await
        .expect("recycled SID 0 reply must complete");

        assert_eq!(message_payloads(&recycled_wire), [done_count(2)]);
        assert_eq!(
            token_names(&message_payload(&wire1)),
            ["ENVCHANGE 9", "DONE"],
            "FIN on SID 0 must clear its unflushed state before SID 1 COMMIT"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert_eq!(details.fins_on_active_requests, [0]);
        assert!(details.tm_requests_beside_pending.is_empty());
        assert!(
            details.protocol_violations.is_empty(),
            "recycled SID 0 must not inherit old unflushed pending state: {:?}",
            details.protocol_violations
        );
    }
}

/// When two queued sessions become ready together and the first runs a
/// `close_connection_after` batch while the second holds a queued malformed
/// RPC, releasing the first session must immediately stop dispatching further
/// queued sessions so the closing reply is sent intact and the connection
/// closes cleanly (`Ok(())`).
#[tokio::test]
async fn queued_closing_session_stops_dispatching_other_ready_sessions() {
    let rows: Vec<Row> = (0..1_000)
        .map(|i| Row::new(vec![ColumnValue::Int(i)]))
        .collect();
    let two_packet = QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows);
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    {
        let mut reg = registry.lock().await;
        reg.register("SELECT HOLD", two_packet);
        reg.register("SELECT CLOSE_QUEUED", QueryResponse::select_one());
        reg.close_connection_after("SELECT CLOSE_QUEUED");
    }
    let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
    // Window = 1 holds SELECT HOLD's second packet in pending_sends on both SIDs.
    write_frame(&mut client_io, SmpHeader::syn(0, 1), &[]).await;
    write_frame(&mut client_io, SmpHeader::syn(1, 1), &[]).await;

    let hold = build_sql_batch_packet("SELECT HOLD");
    let close_queued = build_sql_batch_packet("SELECT CLOSE_QUEUED");
    // Malformed RPC (undefined ProcID 0) that would fail the connection with
    // ProtocolError if dispatched after SID 0's closing batch.
    let bad_rpc = tds_packet(
        0x03,
        0x01,
        &[&tm_body(0, 0)[..22], &[0xFF, 0xFF, 0, 0, 0, 0]].concat(),
    );

    // Queue SELECT CLOSE_QUEUED behind SELECT HOLD on SID 0 and bad_rpc behind
    // SELECT HOLD on SID 1, then read the first packet on each SID.
    for (sid, follow) in [(0u16, &close_queued[..]), (1u16, &bad_rpc[..])] {
        write_frame(
            &mut client_io,
            SmpHeader::data(sid, hold.len(), 1, 1),
            &hold,
        )
        .await;
        write_frame(
            &mut client_io,
            SmpHeader::data(sid, follow.len(), 2, 1),
            follow,
        )
        .await;
    }
    let mut sid0_wire = Vec::new();
    let mut sid1_wire = Vec::new();
    let (mut got0, mut got1) = (false, false);
    while !got0 || !got1 {
        let (hdr, body) = read_frame_within(&mut client_io).await;
        if hdr.flags == SmpFlags::Data {
            if hdr.sid == 0 {
                sid0_wire.extend_from_slice(&body);
                got0 = true;
            } else if hdr.sid == 1 {
                sid1_wire.extend_from_slice(&body);
                got1 = true;
            }
        }
    }

    // Open both windows in a single write so both SIDs drain SELECT HOLD and
    // enter `ready` in the same loop pass.
    let acks = [
        frame_bytes(SmpHeader::ack(0, 2, 8), &[]),
        frame_bytes(SmpHeader::ack(1, 2, 8), &[]),
    ]
    .concat();
    client_io.write_all(&acks).await.unwrap();
    client_io.flush().await.unwrap();

    while let Some((hdr, body)) =
        tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
            .await
            .expect("server must close cleanly after queued closing batch")
    {
        if hdr.flags == SmpFlags::Data {
            if hdr.sid == 0 {
                sid0_wire.extend_from_slice(&body);
            } else if hdr.sid == 1 {
                sid1_wire.extend_from_slice(&body);
            }
        }
    }
    assert_eq!(
        messages_in(&sid0_wire),
        2,
        "SID 0 must receive both SELECT HOLD and SELECT CLOSE_QUEUED whole"
    );
    assert!(
        messages_in(&sid1_wire) <= 1,
        "SID 1 must not receive any response past SELECT HOLD"
    );

    let (res, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server exits cleanly")
        .unwrap();
    res.unwrap();
    // Both queued requests recorded their arrival MS-TDS 3.2.5.8 violations,
    // and no malformed-RPC violation was triggered.
    assert!(
        details
            .protocol_violations
            .iter()
            .all(|v| v.contains("MS-TDS 3.2.5.8")),
        "unexpected violations: {:?}",
        details.protocol_violations
    );
}

/// Receive credit must not be considered advertised until its ACK / piggybacked
/// DATA / FIN frame has been flushed to the transport: five empty `DATA` frames
/// coalesced in one read exceed `INITIAL_SMP_WINDOW` (4) and must be rejected
/// immediately with a window violation, and piggybacked `DATA` credit must not
/// open the window before `flush()` succeeds either.
#[tokio::test]
async fn coalesced_over_window_data_frames_are_rejected_before_credit_is_flushed() {
    // 1. Five empty DATA frames (SEQNUM 1..=5) coalesced in a single write after
    //    SYN(0, 8): frames 2 and 4 queue ACKs, but none are flushed yet, so frame 5
    //    exceeds the advertised window of 4 and closes the connection.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        let mut five = Vec::new();
        for seq in 1..=INITIAL_SMP_WINDOW + 1 {
            five.extend_from_slice(&frame_bytes(SmpHeader::data(0, 0, seq, 8), &[]));
        }
        client_io.write_all(&five).await.unwrap();
        client_io.flush().await.unwrap();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("over-window coalesced frames must disconnect promptly"),
            None,
            "expected immediate EOF with no ACK flushed"
        );
        let (res, details) = server_task.await.unwrap();
        assert!(
            matches!(
                res,
                Err(ProtocolError::Protocol(ref msg))
                    if msg.contains("beyond the advertised window") && msg.contains("SEQNUM 5, WNDW 4")
            ),
            "expected over-window ProtocolError, got {res:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1);
    }

    // 2. Piggybacked DATA credit (frame 1 batch + 4 empty frames coalesced in one
    //    read): frame 1 queues a DATA reply carrying WNDW=5, but it has not been
    //    flushed yet, so frame 5 must still be rejected against WNDW 4.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        let batch = build_sql_batch_packet("SELECT 1");
        let mut five = frame_bytes(SmpHeader::data(0, batch.len(), 1, 8), &batch);
        for seq in 2..=INITIAL_SMP_WINDOW + 1 {
            five.extend_from_slice(&frame_bytes(SmpHeader::data(0, 0, seq, 8), &[]));
        }
        client_io.write_all(&five).await.unwrap();
        client_io.flush().await.unwrap();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("over-window coalesced frames after DATA must disconnect promptly"),
            None
        );
        let (res, details) = server_task.await.unwrap();
        assert!(
            matches!(
                res,
                Err(ProtocolError::Protocol(ref msg))
                    if msg.contains("beyond the advertised window") && msg.contains("SEQNUM 5, WNDW 4")
            ),
            "expected over-window ProtocolError on piggybacked DATA credit, got {res:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1);
    }
}

/// Receive credit carried by an ACK (or earlier frame) must commit as soon as
/// that frame flushes — not wait for unrelated later frames in `OutQueue` to
/// drain: when SID 0's `ACK(WNDW=6)` reaches the peer while a subsequent large
/// SID 1 response hits backpressure on a 256-byte duplex, legal SID 0 `DATA`
/// with `SEQNUM=5` must be accepted cleanly instead of closing the connection.
#[tokio::test]
async fn flushed_ack_commits_receive_credit_before_later_session_response_blocks() {
    let big_rows: Vec<Row> = (0..2_000)
        .map(|i| Row::new(vec![ColumnValue::Int(i)]))
        .collect();
    let big_resp = QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], big_rows);
    let registry = Arc::new(Mutex::new(QueryRegistry::new()));
    registry.lock().await.register("SELECT BIG", big_resp);

    let (mut client_io, server_io) = tokio::io::duplex(256);
    let server_task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let (mut tx, mut tm) = (Vec::new(), Vec::new());
        let res = run_smp_connection(
            server_io,
            registry,
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await;
        (res, details)
    });

    write_frame(&mut client_io, SmpHeader::syn(0, 16), &[]).await;
    write_frame(&mut client_io, SmpHeader::syn(1, 16), &[]).await;

    // Coalesce 2 empty DATA frames on SID 0 (queuing ACK WNDW=6) followed by
    // SELECT BIG on SID 1 (queuing ~12 KB of DATA right behind SID 0's ACK).
    let big_req = build_sql_batch_packet("SELECT BIG");
    let burst = [
        frame_bytes(SmpHeader::data(0, 0, 1, 16), &[]),
        frame_bytes(SmpHeader::data(0, 0, 2, 16), &[]),
        frame_bytes(SmpHeader::data(1, big_req.len(), 1, 16), &big_req),
    ]
    .concat();
    client_io.write_all(&burst).await.unwrap();
    client_io.flush().await.unwrap();

    // Read ONLY SID 0's ACK(WNDW=6), leaving SID 1's 12 KB response blocked on
    // the 256-byte server->client duplex buffer.
    let (ack_hdr, ack_body) =
        tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_io))
            .await
            .expect("server must flush SID 0 ACK");
    assert_eq!(ack_hdr, SmpHeader::ack(0, 0, 6));
    assert!(ack_body.is_empty());
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Send legal SID 0 DATA frames SEQNUM 3, 4, and 5 (using WNDW=6 just
    // received) while SID 1's response is still backpressured.
    let sid0_more = [
        frame_bytes(SmpHeader::data(0, 0, 3, 16), &[]),
        frame_bytes(SmpHeader::data(0, 0, 4, 16), &[]),
        frame_bytes(SmpHeader::data(0, 0, 5, 16), &[]),
    ]
    .concat();
    tokio::time::timeout(Duration::from_secs(3), async {
        client_io.write_all(&sid0_more).await.unwrap();
        client_io.flush().await.unwrap();
    })
    .await
    .expect("sending legal SID 0 frames within WNDW=6 must not stall");

    // Now drain SID 1's complete 2,000-row response and confirm zero errors.
    let mut wire1 = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while messages_in(&wire1) < 1 {
            let (hdr, body) = read_frame(&mut client_io).await;
            if hdr.sid == 1 && hdr.flags == SmpFlags::Data {
                wire1.extend_from_slice(&body);
            }
        }
    })
    .await
    .expect("SID 1 response must complete after legal SID 0 SEQNUM 5");
    let payload1 = message_payload(&wire1);
    assert_eq!(payload1[0], 0x81);
    assert_eq!(
        &payload1[payload1.len() - 13..],
        &[0xFD, 0x00, 0x00, 0xC1, 0x00, 0xD0, 0x07, 0, 0, 0, 0, 0, 0],
    );

    drop(client_io);
    let (res, details) = server_task.await.unwrap();
    res.unwrap();
    assert!(
        details.protocol_violations.is_empty(),
        "legal SID 0 SEQNUM 5 after flushed ACK must record no violation: {:?}",
        details.protocol_violations
    );
}

/// On an unbuffered transport, `OutQueue::step` must flush and commit receive
/// credit in the same turn as the completed `ACK` write: even if the peer's
/// legal `DATA` frames (`SEQNUM 3..=5`) become readable synchronously during
/// `poll_write` of `ACK(WNDW=6)`, unbiased `select!` must never read `SEQNUM 5`
/// while the enforced window is still 4.
#[tokio::test]
async fn immediate_peer_data_on_ack_write_sees_committed_receive_credit() {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct ReplyOnAckWriteIo {
        incoming: VecDeque<u8>,
        on_ack_reply: Option<Vec<u8>>,
        ack_written: bool,
    }

    impl AsyncRead for ReplyOnAckWriteIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if this.incoming.is_empty() {
                if this.ack_written {
                    // Clean EOF once the post-ACK frames have been consumed.
                    return Poll::Ready(Ok(()));
                }
                return Poll::Pending;
            }
            let n = buf.remaining().min(this.incoming.len());
            for _ in 0..n {
                buf.put_slice(&[this.incoming.pop_front().unwrap()]);
            }
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for ReplyOnAckWriteIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            if data.len() >= SMP_HEADER_SIZE
                && data[0] == SMP_ID
                && data[1] == SmpFlags::Ack as u8
                && let Some(reply) = this.on_ack_reply.take()
            {
                // Make SEQNUM 3..=5 immediately readable before poll_write even returns.
                this.incoming.extend(reply);
                this.ack_written = true;
            }
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let initial = [
        frame_bytes(SmpHeader::syn(0, 8), &[]),
        frame_bytes(SmpHeader::data(0, 0, 1, 8), &[]),
        frame_bytes(SmpHeader::data(0, 0, 2, 8), &[]),
    ]
    .concat();
    let follow_up = [
        frame_bytes(SmpHeader::data(0, 0, 3, 8), &[]),
        frame_bytes(SmpHeader::data(0, 0, 4, 8), &[]),
        frame_bytes(SmpHeader::data(0, 0, 5, 8), &[]),
    ]
    .concat();

    // Repeat 20 times to defeat any `tokio::select!` random-branch luck.
    for iter in 0..20 {
        let io = ReplyOnAckWriteIo {
            incoming: VecDeque::from(initial.clone()),
            on_ack_reply: Some(follow_up.clone()),
            ack_written: false,
        };
        let mut details = SmpConnectionDetails::default();
        let (mut tx, mut tm) = (Vec::new(), Vec::new());
        let res = run_smp_connection(
            io,
            Arc::new(Mutex::new(QueryRegistry::new())),
            SmpMockConfig::default(),
            &mut details,
            &mut tx,
            &mut tm,
            |_, _, _| async {},
        )
        .await;
        res.unwrap_or_else(|e| {
            panic!("iteration {iter}: legal SEQNUM 5 after unbuffered ACK write failed: {e}")
        });
        assert!(
            details.protocol_violations.is_empty(),
            "iteration {iter}: {:?}",
            details.protocol_violations
        );
    }
}

/// `MC-SMP 3.1.4.4`: a session ID cannot be recycled until both `FIN` frames
/// have been sent and received. Coalescing `FIN(0)` + `SYN(0)` before the
/// server's `FIN` reply flushes must be rejected, while sending `SYN(0)` after
/// receiving the server's `FIN` reply succeeds cleanly.
#[tokio::test]
async fn premature_syn_before_fin_reply_flushes_is_rejected_and_reuse_after_fin_succeeds() {
    use std::sync::atomic::Ordering;
    // 1. Coalesced FIN(0) + SYN(0) in one write: server has not sent FIN reply yet.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let premature = [
            frame_bytes(SmpHeader::fin(0, 0, 4), &[]),
            frame_bytes(SmpHeader::syn(0, 4), &[]),
        ]
        .concat();
        client_io.write_all(&premature).await.unwrap();
        client_io.flush().await.unwrap();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), try_read_frame(&mut client_io))
                .await
                .expect("premature SYN reuse must disconnect promptly"),
            None
        );
        let (res, details) = server_task.await.unwrap();
        assert!(
            matches!(res, Err(ProtocolError::Protocol(ref m)) if m.contains("Duplicate SMP SYN")),
            "expected Duplicate SMP SYN error, got {res:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1);
    }

    // 2. FIN(0) reply queued in OutQueue behind another session's unflushed DATA
    //    frame has not yet been written to the transport: SYN(0) must be rejected.
    {
        let gate = FlushGate::new();
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = GatedFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                Arc::new(Mutex::new(QueryRegistry::new())),
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
        let batch = build_sql_batch_packet("SELECT 1");
        write_frame(
            &mut client_io,
            SmpHeader::data(1, batch.len(), 1, 4),
            &batch,
        )
        .await;
        for _ in 0..100 {
            if gate.buffered_bytes.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(gate.buffered_bytes.load(Ordering::Acquire) > 0);

        // SID 0's FIN reply is queued behind SID 1's blocked flush, so SYN(0) is premature.
        write_frame(&mut client_io, SmpHeader::fin(0, 0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let (res, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("premature SYN while FIN is still queued must disconnect promptly")
            .unwrap();
        assert!(
            matches!(res, Err(ProtocolError::Protocol(ref m)) if m.contains("Duplicate SMP SYN")),
            "queued FIN reply must reject premature SYN(0), got {res:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1);
    }

    // 3. Reuse after receiving the server's FIN reply succeeds cleanly.
    {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::fin(0, 0, 4), &[]).await;
        let (fin_reply, payload) = read_frame_within(&mut client_io).await;
        assert_eq!(fin_reply.flags, SmpFlags::Fin);
        assert!(payload.is_empty());

        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let batch = build_sql_batch_packet("SELECT 1");
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;
        let (resp_hdr, resp_body) = read_frame_within(&mut client_io).await;
        assert_eq!((resp_hdr.sid, resp_hdr.flags), (0, SmpFlags::Data));
        assert_eq!(resp_body[PACKET_HEADER_SIZE], 0x81);

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.opened_sids, [0, 0]);
        assert_eq!(details.fin_sids, [0]);
    }
}

/// Buffered writer that delivers buffered bytes to the peer during `poll_flush`
/// and still returns `Poll::Pending` until `gate` is released — modeling TLS or
/// buffered streams that push records to the socket before `poll_flush` returns
/// `Ready`.
struct DeliverThenPendingFlushIo {
    inner: tokio::io::DuplexStream,
    buf: Vec<u8>,
    gate: Arc<FlushGate>,
}

impl AsyncRead for DeliverThenPendingFlushIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for DeliverThenPendingFlushIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.buf.extend_from_slice(data);
        self.gate
            .buffered_bytes
            .store(self.buf.len(), std::sync::atomic::Ordering::Release);
        std::task::Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        while !this.buf.is_empty() {
            match std::pin::Pin::new(&mut this.inner).poll_write(cx, &this.buf) {
                std::task::Poll::Ready(Ok(n)) => {
                    this.buf.drain(..n);
                }
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
        if !this
            .gate
            .released
            .load(std::sync::atomic::Ordering::Acquire)
        {
            *this.gate.waker.lock().unwrap() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        std::pin::Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// When a buffered writer delivers `ACK(WNDW=6)` or `FIN(0)` during `poll_flush`
/// and still returns `Pending`, frames that depend on that pending flush
/// checkpoint (`DATA 5`, recycled `SYN(0)`) must be deferred until `poll_flush`
/// completes — continuing to buffer reads and cleanly handling peer EOF — while
/// genuinely over-window frames (`SEQNUM 7 > 6`) are still rejected immediately.
#[tokio::test]
async fn delivered_ack_or_fin_during_pending_flush_defers_dependent_frames_and_rejects_over_window()
{
    let batch = build_sql_batch_packet("SELECT 1");

    // 1. ACK(WNDW=6) delivered inside poll_flush while poll_flush stays Pending:
    //    peer sends legal DATA 3..=5 plus work on SID 1; server defers DATA 5
    //    until flush settles and answers both sessions cleanly.
    {
        let gate = FlushGate::new();
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                Arc::new(Mutex::new(QueryRegistry::new())),
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 1, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 2, 8), &[]).await;
        let (ack, _) = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_io))
            .await
            .expect("poll_flush must deliver ACK(WNDW=6) even before returning Ready");
        assert_eq!((ack.flags, ack.sid, ack.wndw), (SmpFlags::Ack, 0, 6));

        // Send legal DATA 3, 4, 5 (SELECT 1) plus SID 1 work while poll_flush is still Pending.
        write_frame(&mut client_io, SmpHeader::data(0, 0, 3, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 4, 8), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 5, 8),
            &batch,
        )
        .await;
        write_frame(&mut client_io, SmpHeader::syn(1, 8), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(1, batch.len(), 1, 8),
            &batch,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        gate.release();

        let mut got0 = false;
        let mut got1 = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !got0 || !got1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.flags == SmpFlags::Data {
                    assert_eq!(body[PACKET_HEADER_SIZE], 0x81);
                    if hdr.sid == 0 {
                        got0 = true;
                    } else if hdr.sid == 1 {
                        got1 = true;
                    }
                }
            }
        })
        .await
        .expect("deferred DATA 5 and SID 1 request must complete once flush settles");

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
    }

    // 2. Genuinely over-window frame (SEQNUM 7 > unflushed credit 6) is still
    //    rejected immediately without waiting for poll_flush to settle.
    {
        let gate = FlushGate::new();
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                Arc::new(Mutex::new(QueryRegistry::new())),
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 1, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 2, 8), &[]).await;
        let (ack, _) = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_io))
            .await
            .expect("ACK(WNDW=6) delivered");
        assert_eq!((ack.flags, ack.wndw), (SmpFlags::Ack, 6));

        write_frame(&mut client_io, SmpHeader::data(0, 0, 3, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::data(0, 0, 4, 8), &[]).await;
        write_frame(&mut client_io, SmpHeader::fin(0, 7, 8), &[]).await;

        let (res, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("genuinely over-window SEQNUM 7 must fail promptly")
            .unwrap();
        assert!(
            matches!(res, Err(ProtocolError::Protocol(ref m)) if m.contains("beyond the advertised window")),
            "expected window error, got {res:?}"
        );
        assert_eq!(details.protocol_violations.len(), 1);
    }

    // 3. FIN(0) reply delivered inside poll_flush while poll_flush stays Pending:
    //    peer's legal SYN(0) + DATA 1 + clean write-half EOF drains cleanly once
    //    poll_flush settles.
    {
        let gate = FlushGate::new();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                Arc::new(Mutex::new(QueryRegistry::new())),
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_write, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_write, SmpHeader::fin(0, 0, 8), &[]).await;
        let (fin_reply, _) =
            tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_read))
                .await
                .expect("FIN reply delivered during poll_flush");
        assert_eq!((fin_reply.flags, fin_reply.sid), (SmpFlags::Fin, 0));

        write_frame(&mut client_write, SmpHeader::syn(0, 8), &[]).await;
        write_frame(&mut client_write, SmpHeader::data(0, 0, 1, 8), &[]).await;
        client_write.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        gate.release();
        let (res, details) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("deferred SYN(0) + EOF must drain cleanly after flush settles")
            .unwrap();
        res.unwrap();
        assert!(details.protocol_violations.is_empty());
        assert_eq!(details.opened_sids, [0, 0]);
        assert_eq!(details.fin_sids, [0]);
    }

    // 4. Terminal response EOM delivered inside poll_flush while poll_flush stays
    //    Pending: legal follow-up batch at SEQNUM=2/WNDW=4 on SID 0, legal
    //    cross-SID COMMIT on SID 1, and legal FIN(0) all succeed without false
    //    early-request violations, 3981 refusals, or fins_on_active_requests.
    {
        let first = build_sql_batch_packet("UPDATE T SET A = 1");
        let second = build_sql_batch_packet("UPDATE T SET A = 2");
        let commit = tds_packet(
            PacketType::TransactionManager as u8,
            0x01,
            &tm_body(TM_COMMIT_XACT, 1),
        );
        let done_count = |rows: u8| vec![0xFD, 0x10, 0x00, 0xC5, 0x00, rows, 0, 0, 0, 0, 0, 0, 0];

        // 4a. Delivered EOM -> legal next batch on SID 0 (SEQNUM=2, WNDW=4) + legal COMMIT on SID 1.
        let gate = FlushGate::new();
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.set_update_count("UPDATE T SET A = 1", 1);
            reg.set_update_count("UPDATE T SET A = 2", 2);
        }
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                registry,
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });

        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, 4),
            &first,
        )
        .await;
        // Receive the delivered final EOM response while poll_flush is still Pending.
        let (resp1_hdr, resp1_body) = read_frame_within(&mut client_io).await;
        assert_eq!((resp1_hdr.sid, resp1_hdr.flags), (0, SmpFlags::Data));
        assert_eq!(message_payload(&resp1_body), done_count(1));

        // Client legally sends cross-SID COMMIT and next SID 0 batch at SEQNUM=2/WNDW=4.
        write_frame(
            &mut client_io,
            SmpHeader::data(1, commit.len(), 1, 4),
            &commit,
        )
        .await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, second.len(), 2, 4),
            &second,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        gate.release();

        let mut wire0 = Vec::new();
        let mut wire1 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while messages_in(&wire0) < 1 || messages_in(&wire1) < 1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.flags == SmpFlags::Data {
                    if hdr.sid == 0 {
                        wire0.extend_from_slice(&body);
                    } else if hdr.sid == 1 {
                        wire1.extend_from_slice(&body);
                    }
                }
            }
        })
        .await
        .expect("COMMIT and follow-up batch must complete once terminal flush settles");

        assert_eq!(message_payload(&wire0), done_count(2));
        assert_eq!(
            token_names(&message_payload(&wire1)),
            ["ENVCHANGE 9", "DONE"],
            "cross-SID COMMIT after delivered EOM must not be refused with 3981"
        );

        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(
            details.protocol_violations.is_empty(),
            "legal SEQNUM=2 batch after delivered EOM must not record early violation: {:?}",
            details.protocol_violations
        );
        assert!(details.tm_requests_beside_pending.is_empty());

        // 4b. Delivered EOM -> legal FIN(0) while poll_flush stays Pending must not
        //     record fins_on_active_requests.
        let gate = FlushGate::new();
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                Arc::new(Mutex::new(QueryRegistry::new())),
                SmpMockConfig::default(),
                &mut details,
                &mut tx,
                &mut tm,
                |_, _, _| async {},
            )
            .await;
            (res, details)
        });
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, batch.len(), 1, 4),
            &batch,
        )
        .await;
        let (resp_hdr, _) = read_frame_within(&mut client_io).await;
        assert_eq!((resp_hdr.sid, resp_hdr.flags), (0, SmpFlags::Data));
        write_frame(&mut client_io, SmpHeader::fin(0, 1, 4), &[]).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        gate.release();
        let (fin_reply, _) = read_frame_within(&mut client_io).await;
        assert_eq!((fin_reply.sid, fin_reply.flags), (0, SmpFlags::Fin));
        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert!(details.fins_on_active_requests.is_empty());
        assert!(details.protocol_violations.is_empty());

        // 4c. Genuinely unfinished multi-frame response where frame 1 (non-EOM)
        //     is delivered during pending poll_flush while frame 2 (EOM) is
        //     still queued in OutQueue: early SEQNUM=2 batch and cross-SID
        //     COMMIT are caught immediately (3.2.5.8 + 3981) BEFORE flush settles.
        let gate = FlushGate::new();
        let tm_before_flush = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tm_seen = Arc::clone(&tm_before_flush);
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut reg = registry.lock().await;
            reg.set_update_count("UPDATE T SET A = 1", 1);
            reg.set_update_count("UPDATE T SET A = 2", 2);
        }
        let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
        let io = DeliverThenPendingFlushIo {
            inner: server_io,
            buf: Vec::new(),
            gate: Arc::clone(&gate),
        };
        let server_task = tokio::spawn(async move {
            let mut details = SmpConnectionDetails::default();
            let (mut tx, mut tm) = (Vec::new(), Vec::new());
            let res = run_smp_connection(
                io,
                registry,
                SmpMockConfig {
                    split_smp_data_chunk_size: Some(12),
                    ..SmpMockConfig::default()
                },
                &mut details,
                &mut tx,
                &mut tm,
                |d, _, _| {
                    tm_seen.store(
                        d.tm_requests_beside_pending.len(),
                        std::sync::atomic::Ordering::Release,
                    );
                    async {}
                },
            )
            .await;
            (res, details)
        });
        write_frame(&mut client_io, SmpHeader::syn(0, 64), &[]).await;
        write_frame(&mut client_io, SmpHeader::syn(1, 64), &[]).await;
        write_frame(
            &mut client_io,
            SmpHeader::data(0, first.len(), 1, 64),
            &first,
        )
        .await;
        let (part1_hdr, part1_body) = read_frame_within(&mut client_io).await;
        assert_eq!((part1_hdr.sid, part1_hdr.flags), (0, SmpFlags::Data));
        assert_eq!(part1_body.len(), 12);

        // Send early next batch and cross-SID COMMIT before frame 2 (EOM) is even written.
        write_frame(
            &mut client_io,
            SmpHeader::data(0, second.len(), 2, 64),
            &second,
        )
        .await;
        write_frame(
            &mut client_io,
            SmpHeader::data(1, commit.len(), 1, 64),
            &commit,
        )
        .await;
        for _ in 0..100 {
            if tm_before_flush.load(std::sync::atomic::Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            tm_before_flush.load(std::sync::atomic::Ordering::Acquire),
            1,
            "unfinished multi-frame COMMIT must be refused immediately without deferring on flush"
        );
        gate.release();

        let mut wire0 = part1_body;
        let mut wire1 = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while messages_in(&wire0) < 2 || messages_in(&wire1) < 1 {
                let (hdr, body) = read_frame(&mut client_io).await;
                if hdr.flags == SmpFlags::Data {
                    if hdr.sid == 0 {
                        wire0.extend_from_slice(&body);
                    } else if hdr.sid == 1 {
                        wire1.extend_from_slice(&body);
                    }
                }
            }
        })
        .await
        .expect("unfinished multi-frame replies must drain after flush");
        assert_eq!(message_payloads(&wire0), [done_count(1), done_count(2)]);
        assert_eq!(
            token_names(&message_payload(&wire1)),
            ["ERROR 3981", "ENVCHANGE 10", "DONE"]
        );
        drop(client_io);
        let (res, details) = server_task.await.unwrap();
        res.unwrap();
        assert_eq!(details.tm_requests_beside_pending, [TM_COMMIT_XACT]);
        assert!(
            matches!(&details.protocol_violations[..], [only] if only.contains("MS-TDS 3.2.5.8")),
            "{:?}",
            details.protocol_violations
        );
    }
}
