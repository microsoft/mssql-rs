// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;
use std::time::Duration;

use mssql_mock_tds::protocol::ProtocolError;
use mssql_mock_tds::smp::{SmpHeader, run_smp_connection};
use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryRegistry, QueryResponse, Row,
    SmpConnectionDetails, SmpMockConfig, SqlDataType,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(5);

// MS-TDS 2.2.6.7 and 2.2.5.3.2: an autocommit SQL batch.
const BATCH_A: [u8; 46] = [
    0x01, 0x01, 0x00, 0x2e, 0, 0, 1, 0, 0x16, 0, 0, 0, 0x12, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 0, 0, 0, b'S', 0, b'E', 0, b'L', 0, b'E', 0, b'C', 0, b'T', 0, b' ', 0, b'A', 0,
];
const BATCH_B: [u8; 46] = [
    0x01, 0x01, 0x00, 0x2e, 0, 0, 1, 0, 0x16, 0, 0, 0, 0x12, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 0, 0, 0, b'S', 0, b'E', 0, b'L', 0, b'E', 0, b'C', 0, b'T', 0, b' ', 0, b'B', 0,
];
const MALFORMED_BATCH: [u8; 15] = [1, 1, 0, 15, 0, 0, 1, 0, 4, 0, 0, 0, b'S', 0, 0xff];

// MS-TDS 2.2.7.4, 2.2.7.20 and 2.2.7.6: one nullable INTN column, two rows, DONE.
const RESULT_A: [u8; 47] = [
    4, 1, 0, 0x2f, 0, 0, 1, 0, 0x81, 1, 0, 0, 0, 0, 0, 1, 0, 0x26, 4, 1, b'v', 0, 0xd1, 4, 11, 0,
    0, 0, 0xd1, 4, 12, 0, 0, 0, 0xfd, 0, 0, 0xc1, 0, 2, 0, 0, 0, 0, 0, 0, 0,
];
const RESULT_B: [u8; 47] = [
    4, 1, 0, 0x2f, 0, 0, 1, 0, 0x81, 1, 0, 0, 0, 0, 0, 1, 0, 0x26, 4, 1, b'v', 0, 0xd1, 4, 21, 0,
    0, 0, 0xd1, 4, 22, 0, 0, 0, 0xfd, 0, 0, 0xc1, 0, 2, 0, 0, 0, 0, 0, 0, 0,
];

fn rows(values: &[i32]) -> QueryResponse {
    QueryResponse::new(
        vec![ColumnDefinition::new("v", SqlDataType::Int)],
        values
            .iter()
            .map(|&value| Row::new(vec![ColumnValue::Int(value)]))
            .collect(),
    )
}

// MC-SMP 2.2.1: construct the peer's frames without the mock's encoder.
fn frame(flags: u8, sid: u16, seq: u32, window: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x53, flags];
    bytes.extend_from_slice(&sid.to_le_bytes());
    bytes.extend_from_slice(&(16u32 + payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&window.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

async fn read_frame<R: AsyncRead + Unpin>(stream: &mut R) -> ([u8; 16], Vec<u8>) {
    let mut header = [0; 16];
    tokio::time::timeout(WAIT, stream.read_exact(&mut header))
        .await
        .expect("timed out reading SMP header")
        .unwrap();
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    assert!((16..=4096 + 16).contains(&len), "invalid SMP length {len}");
    let mut payload = vec![0; len - 16];
    tokio::time::timeout(WAIT, stream.read_exact(&mut payload))
        .await
        .expect("timed out reading SMP payload")
        .unwrap();
    (header, payload)
}

type EngineTask = JoinHandle<(Result<(), ProtocolError>, SmpConnectionDetails)>;

fn start_engine(config: SmpMockConfig, registry: QueryRegistry) -> (DuplexStream, EngineTask) {
    let (client, server) = tokio::io::duplex(8192);
    let registry = Arc::new(Mutex::new(registry));
    let task = tokio::spawn(async move {
        let mut details = SmpConnectionDetails::default();
        let mut tx_headers = Vec::new();
        let mut tm_requests = Vec::new();
        let result = run_smp_connection(
            server,
            registry,
            config,
            &mut details,
            &mut tx_headers,
            &mut tm_requests,
            |_, _, _| async {},
        )
        .await;
        (result, details)
    });
    (client, task)
}

fn registry() -> QueryRegistry {
    let mut registry = QueryRegistry::new();
    registry.register("SELECT A", rows(&[11, 12]));
    registry.register("SELECT B", rows(&[21, 22]));
    registry
}

/// `SELECT A` padded with spaces to `units` UTF-16 code units.
fn padded_query(units: usize) -> String {
    format!("SELECT A{}", " ".repeat(units - 8))
}

// MS-TDS 2.2.6.7: `query` after BATCH_A's autocommit ALL_HEADERS (2.2.5.3.2).
fn batch_body(query: &str) -> Vec<u8> {
    let mut body = BATCH_A[8..30].to_vec();
    body.extend(query.encode_utf16().flat_map(u16::to_le_bytes));
    body
}

// MS-TDS 2.2.3.1: a SQL batch packet carrying `body`, with Status `status`.
fn batch_packet(status: u8, body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(8 + body.len()).unwrap();
    let mut packet = vec![0x01, status];
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 1, 0]);
    packet.extend_from_slice(body);
    packet
}

fn assert_parse_error(packet: &[u8]) {
    // MS-TDS 2.2.7.10 and 2.2.7.6: ERROR and terminal DONE_ERROR.
    assert_eq!(packet.len(), 150);
    assert_eq!(
        &packet[..19],
        &[
            4, 1, 0, 0x96, 0, 0, 1, 0, 0xaa, 0x7e, 0, 0x50, 0xc3, 0, 0, 1, 16, 56, 0
        ]
    );
    let message: Vec<u16> = packet[19..131]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    assert_eq!(
        String::from_utf16(&message).unwrap(),
        "Parse error: Protocol error: Invalid UTF-16 in SQL batch"
    );
    assert_eq!(
        &packet[131..],
        &[
            0, 0, 1, 0, 0, 0, 0xfd, 2, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]
    );
}

#[test]
fn mc_smp_headers_match_spec_bytes_and_reject_invalid_fields() {
    // MC-SMP 4.1-4.3, plus nonzero multi-byte SID and sequence values.
    let cases = [
        (
            SmpHeader::syn(0, 4),
            [0x53, 1, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0],
        ),
        (
            SmpHeader::ack(5, 16, 18),
            [0x53, 2, 5, 0, 16, 0, 0, 0, 16, 0, 0, 0, 18, 0, 0, 0],
        ),
        (
            SmpHeader::fin(0x1234, 2, 6),
            [0x53, 4, 0x34, 0x12, 16, 0, 0, 0, 2, 0, 0, 0, 6, 0, 0, 0],
        ),
        (
            SmpHeader::data(0x1234, 3, 0x01020304, 0x11223344),
            [
                0x53, 8, 0x34, 0x12, 19, 0, 0, 0, 4, 3, 2, 1, 0x44, 0x33, 0x22, 0x11,
            ],
        ),
    ];
    for (header, expected) in cases {
        let mut actual = [0; 16];
        header.encode(&mut actual);
        assert_eq!(actual, expected);
        assert_eq!(SmpHeader::decode(&expected).unwrap(), header);
    }

    for (bytes, expected) in [
        (
            [0x52, 1, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0],
            "Invalid SMP SMID: 0x52",
        ),
        (
            [0x53, 6, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0],
            "Invalid SMP control flags: 0x06",
        ),
        (
            [0x53, 1, 0, 0, 17, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0],
            "Invalid SMP Syn length: 17",
        ),
        (
            [0x53, 8, 0, 0, 15, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0],
            "Invalid SMP DATA length: 15",
        ),
    ] {
        assert!(
            matches!(SmpHeader::decode(&bytes), Err(ProtocolError::Protocol(ref message)) if message == expected),
            "wrong rejection for {bytes:02x?}"
        );
    }
}

#[tokio::test]
async fn raw_peer_interleaves_distinct_results_and_recycles_a_sid() {
    let (mut client, task) = start_engine(SmpMockConfig::default(), registry());
    let mut writes = Vec::new();
    writes.extend(frame(1, 0, 0, 4, &[]));
    writes.extend(frame(1, 1, 0, 4, &[]));
    writes.extend(frame(8, 0, 1, 4, &BATCH_A));
    writes.extend(frame(8, 1, 1, 4, &BATCH_B));
    client.write_all(&writes).await.unwrap();

    let mut seen = [false; 2];
    for _ in 0..2 {
        let (header, payload) = read_frame(&mut client).await;
        let sid = header[2] as usize;
        assert!(sid < 2 && !seen[sid], "unexpected or repeated SID {sid}");
        seen[sid] = true;
        assert_eq!(
            header,
            [0x53, 8, sid as u8, 0, 0x3f, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]
        );
        assert_eq!(payload, if sid == 0 { &RESULT_A } else { &RESULT_B });
    }
    assert_eq!(seen, [true, true]);

    client.write_all(&frame(4, 0, 1, 4, &[])).await.unwrap();
    let (header, payload) = read_frame(&mut client).await;
    assert_eq!(header, [0x53, 4, 0, 0, 16, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]);
    assert!(payload.is_empty());
    client.write_all(&frame(1, 0, 0, 4, &[])).await.unwrap();
    client.write_all(&frame(4, 0, 0, 4, &[])).await.unwrap();
    let (header, payload) = read_frame(&mut client).await;
    assert_eq!(header, [0x53, 4, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0]);
    assert!(payload.is_empty());
    drop(client);

    let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
    assert_eq!(details.opened_sids, [0, 1, 0]);
    assert_eq!(details.smp_fin_count, 2);
}

#[tokio::test]
async fn raw_peer_resumes_after_more_than_one_flow_control_window() {
    let config = SmpMockConfig {
        split_smp_data_chunk_size: Some(8),
        ..Default::default()
    };
    let (mut client, task) = start_engine(config, registry());
    client.write_all(&frame(1, 0, 0, 4, &[])).await.unwrap();
    client
        .write_all(&frame(8, 0, 1, 4, &BATCH_A))
        .await
        .unwrap();

    let mut response = Vec::new();
    for seq in 1..=4 {
        let (header, payload) = read_frame(&mut client).await;
        assert_eq!(header[0..4], [0x53, 8, 0, 0]);
        assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), seq);
        response.extend(payload);
    }
    let mut extra = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(100), client.read(&mut extra))
            .await
            .is_err(),
        "server sent DATA beyond the advertised window"
    );
    client.write_all(&frame(2, 0, 1, 6, &[])).await.unwrap();
    for seq in 5..=6 {
        let (header, payload) = read_frame(&mut client).await;
        assert_eq!(header[0..4], [0x53, 8, 0, 0]);
        assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), seq);
        response.extend(payload);
    }
    assert_eq!(response, RESULT_A);
    drop(client);
    let (result, _) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
}

#[tokio::test]
async fn raw_peer_handles_empty_and_fragmented_smp_data() {
    let config = SmpMockConfig {
        split_smp_data_chunk_size: Some(8),
        emit_zero_byte_data_before_response: true,
        ..Default::default()
    };
    let (mut client, task) = start_engine(config, registry());
    // SQL Server accepts SID 5 once SIDs 0-4 are open (spec-ambiguities.md, MC-SMP 3.3.2.2).
    let mut bytes: Vec<u8> = (0..=5).flat_map(|sid| frame(1, sid, 0, 10, &[])).collect();
    bytes.extend(frame(8, 5, 1, 10, &[]));
    bytes.extend(frame(8, 5, 2, 10, &BATCH_A[..20]));
    bytes.extend(frame(8, 5, 3, 10, &BATCH_A[20..]));
    client.write_all(&bytes[..3]).await.unwrap();
    tokio::task::yield_now().await;
    client.write_all(&bytes[3..]).await.unwrap();

    let (ack, payload) = read_frame(&mut client).await;
    assert_eq!(ack, [0x53, 2, 5, 0, 16, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0]);
    assert!(payload.is_empty());
    let (empty, payload) = read_frame(&mut client).await;
    assert_eq!(empty, [0x53, 8, 5, 0, 16, 0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0]);
    assert!(payload.is_empty());
    let mut response = Vec::new();
    for seq in 2..=7 {
        let (header, payload) = read_frame(&mut client).await;
        assert_eq!(header[0..4], [0x53, 8, 5, 0]);
        assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), seq);
        response.extend(payload);
    }
    assert_eq!(response, RESULT_A);
    drop(client);
    let (result, _) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
}

#[tokio::test]
async fn raw_peer_cancels_one_sid_without_interrupting_another() {
    let mut registry = registry();
    registry.register(
        "SELECT A",
        rows(&[11, 12]).with_delay(Duration::from_secs(30)),
    );
    let (mut client, task) = start_engine(SmpMockConfig::default(), registry);
    let mut bytes = frame(1, 0, 0, 4, &[]);
    bytes.extend(frame(1, 1, 0, 4, &[]));
    bytes.extend(frame(8, 0, 1, 4, &BATCH_A));
    bytes.extend(frame(8, 1, 1, 4, &BATCH_B));
    bytes.extend(frame(8, 0, 2, 4, &[6, 1, 0, 8, 0, 0, 1, 0]));
    client.write_all(&bytes).await.unwrap();

    let mut saw_ack = false;
    let mut saw_attention = false;
    let mut saw_sibling = false;
    for _ in 0..3 {
        let (header, payload) = read_frame(&mut client).await;
        match (header[1], header[2]) {
            (2, 0) => {
                assert_eq!(header, [0x53, 2, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0]);
                assert!(payload.is_empty());
                assert!(!saw_ack);
                saw_ack = true;
            }
            (8, 0) => {
                assert_eq!(header, [0x53, 8, 0, 0, 37, 0, 0, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
                assert_eq!(
                    payload,
                    [
                        4, 1, 0, 21, 0, 0, 1, 0, 0xfd, 0x20, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0
                    ]
                );
                assert!(!saw_attention);
                saw_attention = true;
            }
            (8, 1) => {
                assert_eq!(
                    header,
                    [0x53, 8, 1, 0, 0x3f, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]
                );
                assert_eq!(payload, RESULT_B);
                assert!(!saw_sibling);
                saw_sibling = true;
            }
            _ => panic!("unexpected SMP frame {header:02x?}"),
        }
    }
    assert!(saw_ack && saw_attention && saw_sibling);
    client
        .write_all(&frame(8, 0, 3, 4, &BATCH_B))
        .await
        .unwrap();
    let (header, payload) = read_frame(&mut client).await;
    assert_eq!(
        header,
        [0x53, 8, 0, 0, 0x3f, 0, 0, 0, 2, 0, 0, 0, 7, 0, 0, 0]
    );
    assert_eq!(payload, RESULT_B);
    drop(client);
    let (result, _) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
}

#[tokio::test]
async fn raw_peer_protocol_errors_close_the_transport() {
    let cases = [
        (frame(8, 99, 1, 4, &[]), "SMP DATA for unknown SID 99"),
        (
            frame(1, 1, 0, 4, &[]),
            "SMP SYN for SID 1 skips ahead of the next new SID 0",
        ),
        (
            [frame(1, 0, 0, 4, &[]), frame(8, 0, 2, 4, &[])].concat(),
            "SMP DATA SEQNUM error on SID 0: expected 1, got 2",
        ),
        (
            [frame(1, 0, 0, 4, &[]), frame(2, 0, 0, 3, &[])].concat(),
            "SMP ACK WNDW regressed on SID 0",
        ),
        (
            [frame(1, 0, 0, 4, &[]), frame(1, 0, 0, 4, &[])].concat(),
            "Duplicate SMP SYN for active SID 0",
        ),
        // MS-TDS 2.2.3.1.3: past the 4,096 bytes the login granted.
        (
            [
                frame(1, 0, 0, 4, &[]),
                frame(
                    8,
                    0,
                    1,
                    4,
                    &batch_packet(0x01, &batch_body(&padded_query(2485))),
                ),
            ]
            .concat(),
            "Unsupported TDS packet on SID 0: Protocol error: TDS packet length 5000 is longer \
             than the 4096 bytes the mock negotiates",
        ),
    ];
    for (bytes, expected) in cases {
        let (mut client, task) = start_engine(SmpMockConfig::default(), registry());
        client.write_all(&bytes).await.unwrap();
        let (result, _) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
        assert!(
            matches!(result, Err(ProtocolError::Protocol(ref message)) if message == expected),
            "wrong rejection for {expected}: {result:?}"
        );
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
    }
}

/// A DATA frame may carry several TDS packets (MC-SMP 2.2.1): a batch sent as a
/// full 4,096-byte packet and its EOM packet, in one frame longer than 4,096
/// bytes, is answered as usual (MS-TDS 2.2.3.1.3).
#[tokio::test]
async fn raw_peer_sends_a_frame_of_several_full_packets() {
    let query = padded_query(2100);
    let body = batch_body(&query);
    let (first, last) = body.split_at(4096 - 8);
    let packets = [batch_packet(0x00, first), batch_packet(0x01, last)].concat();
    let mut registry = registry();
    registry.register(query, rows(&[11, 12]));
    let (mut client, task) = start_engine(SmpMockConfig::default(), registry);
    client
        .write_all(&[frame(1, 0, 0, 4, &[]), frame(8, 0, 1, 4, &packets)].concat())
        .await
        .unwrap();

    let (_, payload) = read_frame(&mut client).await;
    assert_eq!(payload, RESULT_A);
    drop(client);
    let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
    assert!(
        details.protocol_violations.is_empty(),
        "{:?}",
        details.protocol_violations
    );
}

#[tokio::test]
async fn raw_prelogin_activates_mars_only_when_requested() {
    for mars in [false, true] {
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let registry = server.query_registry();
        registry.lock().await.register("SELECT A", rows(&[11, 12]));
        let store = server.connection_store();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
        let mut client = TcpStream::connect(addr).await.unwrap();

        // MS-TDS 2.2.6.5: VERSION, ENCRYPTION and MARS options.
        let mut prelogin = [
            0x12, 1, 0, 0x20, 0, 0, 1, 0, 0, 0, 0x10, 0, 6, 1, 0, 0x16, 0, 1, 4, 0, 0x17, 0, 1,
            0xff, 16, 0, 0, 0, 0, 0, 2, 0,
        ];
        prelogin[31] = u8::from(mars);
        client.write_all(&prelogin).await.unwrap();
        let mut response = [0; 38];
        tokio::time::timeout(WAIT, client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();
        let mut expected = [
            4, 1, 0, 0x26, 0, 0, 1, 0, 0, 0, 0x15, 0, 6, 1, 0, 0x1b, 0, 1, 4, 0, 0x1c, 0, 1, 6, 0,
            0x1d, 0, 1, 0xff, 16, 0, 0, 0, 0, 0, 2, 0, 1,
        ];
        expected[36] = u8::from(mars);
        assert_eq!(response, expected);

        // A minimal LOGIN7: 94-byte body, TDS 7.4 and 4096-byte packets.
        let mut login = [0; 102];
        login[..8].copy_from_slice(&[0x10, 1, 0, 0x66, 0, 0, 1, 0]);
        login[8..20].copy_from_slice(&[94, 0, 0, 0, 4, 0, 0, 0x74, 0, 0x10, 0, 0]);
        client.write_all(&login).await.unwrap();
        let mut header = [0; 8];
        tokio::time::timeout(WAIT, client.read_exact(&mut header))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(header[0..2], [4, 1]);
        let length = u16::from_be_bytes([header[2], header[3]]) as usize;
        assert!((8..=4096).contains(&length));
        let mut login_response = vec![0; length - 8];
        tokio::time::timeout(WAIT, client.read_exact(&mut login_response))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&login_response[..9], &[0xad, 0x24, 0, 1, 0x74, 0, 0, 4, 13]);

        if mars {
            client.write_all(&frame(1, 0, 0, 4, &[])).await.unwrap();
            client
                .write_all(&frame(8, 0, 1, 4, &BATCH_A))
                .await
                .unwrap();
            let (header, payload) = read_frame(&mut client).await;
            assert_eq!(
                header,
                [0x53, 8, 0, 0, 0x3f, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]
            );
            assert_eq!(payload, RESULT_A);
            client
                .write_all(&frame(8, 0, 2, 4, &MALFORMED_BATCH))
                .await
                .unwrap();
            let (header, payload) = read_frame(&mut client).await;
            assert_eq!(
                header,
                [0x53, 8, 0, 0, 0xa6, 0, 0, 0, 2, 0, 0, 0, 6, 0, 0, 0]
            );
            assert_parse_error(&payload);
            client.write_all(&frame(8, 0, 4, 4, &[])).await.unwrap();
            let mut byte = [0];
            let closed = tokio::time::timeout(WAIT, client.read(&mut byte))
                .await
                .expect("malformed SMP frame did not close the physical connection");
            assert!(
                matches!(closed, Ok(0))
                    || matches!(closed, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "expected closed connection, got {closed:?}"
            );
        } else {
            client.write_all(&MALFORMED_BATCH).await.unwrap();
            let mut error = [0; 150];
            tokio::time::timeout(WAIT, client.read_exact(&mut error))
                .await
                .unwrap()
                .unwrap();
            assert_parse_error(&error);
            client.write_all(&BATCH_A).await.unwrap();
            let mut response = [0; 47];
            tokio::time::timeout(WAIT, client.read_exact(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response, RESULT_A);
        }

        drop(client);
        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(WAIT, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let store = store.lock().await;
        let &id = store.all().keys().next().expect("authenticated connection");
        let details = store.smp_details(id).unwrap();
        assert_eq!(details.mars_negotiated, mars);
        assert_eq!(details.smp_syn_count, u64::from(mars));
    }
}
