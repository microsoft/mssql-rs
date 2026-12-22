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

// MS-TDS 2.2.3.1: a packet of `packet_type` carrying `body`, with Status `status`.
fn request_packet(packet_type: u8, status: u8, body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(8 + body.len()).unwrap();
    let mut packet = vec![packet_type, status];
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 1, 0]);
    packet.extend_from_slice(body);
    packet
}

// MS-TDS 2.2.3.1: a SQL batch packet carrying `body`, with Status `status`.
fn batch_packet(status: u8, body: &[u8]) -> Vec<u8> {
    request_packet(0x01, status, body)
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
    assert!(
        details.protocol_violations.is_empty(),
        "{:?}",
        details.protocol_violations
    );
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
    let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
    assert!(
        details.protocol_violations.is_empty(),
        "{:?}",
        details.protocol_violations
    );
}

#[tokio::test]
async fn raw_peer_handles_empty_and_fragmented_smp_data() {
    let config = SmpMockConfig {
        split_smp_data_chunk_size: Some(8),
        emit_zero_byte_data_before_response: true,
        ..Default::default()
    };
    let (mut client, task) = start_engine(config, registry());
    // SQL Server accepts SID 5 once SIDs 0-4 are open: it takes a SYN only for
    // the next new SID or a closed lower one (MC-SMP 3.3.2.2 asks only for a
    // unique SID).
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
    let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
    assert!(
        details.protocol_violations.is_empty(),
        "{:?}",
        details.protocol_violations
    );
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
    let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    result.unwrap();
    assert!(
        details.protocol_violations.is_empty(),
        "{:?}",
        details.protocol_violations
    );
}

/// A frame the mock sent: FLAGS, SID, SEQNUM, WNDW and payload length.
type Sent = (u8, u16, u32, u32, usize);

/// How the mock answers a row of `raw_peer_frames_follow_every_mc_smp_receive_rule`.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    /// It closes the connection and records this violation of a MUST.
    Closed(&'static str),
    /// It accepts every frame.
    Accepted,
    /// It records this deviation, which a server may tolerate, and keeps the
    /// connection.
    Recorded(&'static str),
}

/// A row of `raw_peer_frames_follow_every_mc_smp_receive_rule`: the rule, the
/// mock's configuration, the `(bytes, expected_replies)` exchanges the client
/// drives before shutting down its write half, every frame the mock sends back,
/// and the outcome.
type RuleRow = (
    &'static str,
    SmpMockConfig,
    Vec<(Vec<u8>, usize)>,
    Vec<Sent>,
    Outcome,
);

// MC-SMP 2.2.1: a header whose LENGTH is given, not derived from a payload.
fn header(flags: u8, sid: u16, length: u32, seq: u32, window: u32) -> Vec<u8> {
    let mut bytes = vec![0x53, flags];
    bytes.extend_from_slice(&sid.to_le_bytes());
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&window.to_le_bytes());
    bytes
}

fn decode_sent_frame(head: &[u8; 16], payload_len: usize) -> Sent {
    let word = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
    let sid = u16::from_le_bytes([head[2], head[3]]);
    (head[1], sid, word(8), word(12), payload_len)
}

/// Every frame the mock sends until it closes its end of the connection.
async fn sent_frames(client: &mut DuplexStream) -> Vec<Sent> {
    let mut bytes = Vec::new();
    tokio::time::timeout(WAIT, client.read_to_end(&mut bytes))
        .await
        .expect("the mock closes its end")
        .unwrap();
    let mut frames = Vec::new();
    let mut rest = &bytes[..];
    while let Some(head) = rest.first_chunk::<16>() {
        let length = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
        assert!(
            length >= 16 && rest.len() >= length,
            "a partial frame: {rest:02x?}"
        );
        frames.push(decode_sent_frame(head, length - 16));
        rest = &rest[length..];
    }
    assert!(rest.is_empty(), "a partial frame: {rest:02x?}");
    frames
}

/// MC-SMP's receive rules (2.2.1-2.2.5, 3.1.5.1-3.1.5.2, 3.2.4.1), one row per
/// cell: a packet type against SID, SEQNUM, WNDW, LENGTH, FLAGS and session
/// state, with every frame the mock sends in answer.
///
/// A MUST, or a packet that section 2 forbids (3.1.7), closes the connection
/// and is recorded. A deviation the spec lets a server tolerate is recorded and
/// the connection kept. The mock answers a client FIN at once (3.1.4.4), so no
/// session stays in FIN RECEIVED, and the cells that SHOULD close there are the
/// unknown-SID MUST. A frame cut short by the end of the stream fails with a
/// framing protocol error (3.1.7) and is recorded.
#[tokio::test]
async fn raw_peer_frames_follow_every_mc_smp_receive_rule() {
    use Outcome::{Accepted, Closed, Recorded};
    const SYN: u8 = 1;
    const ACK: u8 = 2;
    const FIN: u8 = 4;
    const DATA: u8 = 8;
    let plain = SmpMockConfig::default;
    let fin_after = || SmpMockConfig {
        server_fin_after_response_on_sid: Some(0),
        ..SmpMockConfig::default()
    };
    let stalled = |fin| SmpMockConfig {
        stall_ack_on_sid: Some(0),
        server_fin_after_response_on_sid: fin,
        ..SmpMockConfig::default()
    };
    let then = |setup: &[u8], frames: &[Vec<u8>]| [setup, frames.concat().as_slice()].concat();
    let one = |bytes: Vec<u8>, replies: usize| vec![(bytes, replies)];
    let after = |setup: &[u8], setup_replies: usize, frames: &[Vec<u8>], replies: usize| {
        vec![(setup.to_vec(), setup_replies), (frames.concat(), replies)]
    };
    let empty_data = |seqs: std::ops::RangeInclusive<u32>, window| {
        seqs.map(|seq| frame(DATA, 0, seq, window, &[]))
            .collect::<Vec<_>>()
    };

    // SID 0 open (SESSION ESTABLISHED).
    let open = frame(SYN, 0, 0, 4, &[]);
    // With `fin_after`, the mock answers BATCH_A and then sends FIN (FIN SENT):
    // its receive window is 5 once it has read one DATA.
    let fin_sent = then(&open, &[frame(DATA, 0, 1, 4, &BATCH_A)]);
    let answered: Vec<Sent> = vec![(DATA, 0, 1, 5, 47), (FIN, 0, 1, 5, 0)];
    // Both sides sent FIN: the mock answers the client's and recycles SID 0.
    let closed = then(&open, &[frame(FIN, 0, 0, 4, &[])]);
    let fin_reply: Sent = (FIN, 0, 0, 4, 0);
    let mut bad_smid = open.clone();
    bad_smid[0] = 0x52;

    let rows: Vec<RuleRow> = vec![
        // Header.
        (
            "2.2.1 MUST: SMID is 0x53",
            plain(),
            one(bad_smid, 0),
            vec![],
            Closed("Invalid SMP SMID: 0x52"),
        ),
        (
            "2.2.1.1: FLAGS names a packet type",
            plain(),
            one(frame(0x00, 0, 0, 4, &[]), 0),
            vec![],
            Closed("Invalid SMP control flags: 0x00"),
        ),
        (
            "2.2.1.1 MUST NOT: SYN with ACK",
            plain(),
            one(frame(0x03, 0, 0, 4, &[]), 0),
            vec![],
            Closed("Invalid SMP control flags: 0x03"),
        ),
        (
            "2.2.1.1 MUST NOT: ACK with FIN",
            plain(),
            one(frame(0x06, 0, 0, 4, &[]), 0),
            vec![],
            Closed("Invalid SMP control flags: 0x06"),
        ),
        (
            "2.2.1.1 MUST NOT: FIN with DATA",
            plain(),
            one(frame(0x0C, 0, 0, 4, &[]), 0),
            vec![],
            Closed("Invalid SMP control flags: 0x0c"),
        ),
        (
            "2.2.1.1: an undefined flag",
            plain(),
            one(frame(0x80, 0, 0, 4, &[]), 0),
            vec![],
            Closed("Invalid SMP control flags: 0x80"),
        ),
        (
            "2.2.2 MUST: SYN LENGTH is 16",
            plain(),
            one(header(SYN, 0, 17, 0, 4), 0),
            vec![],
            Closed("Invalid SMP Syn length: 17"),
        ),
        (
            "2.2.3 MUST: ACK LENGTH is 16",
            plain(),
            one(header(ACK, 0, 15, 0, 4), 0),
            vec![],
            Closed("Invalid SMP Ack length: 15"),
        ),
        (
            "2.2.4 MUST: FIN LENGTH is 16",
            plain(),
            one(header(FIN, 0, 32, 0, 4), 0),
            vec![],
            Closed("Invalid SMP Fin length: 32"),
        ),
        (
            "2.2.5 MUST: DATA LENGTH is at least 16",
            plain(),
            one(header(DATA, 0, 15, 1, 4), 0),
            vec![],
            Closed("Invalid SMP DATA length: 15"),
        ),
        (
            "2.2.5: an empty DATA",
            plain(),
            one(then(&open, &[frame(DATA, 0, 1, 4, &[])]), 0),
            vec![],
            Accepted,
        ),
        (
            "3.1.7: a header cut short by the end of the stream",
            plain(),
            one(
                then(&open, &[frame(DATA, 0, 1, 4, &BATCH_A)[..10].to_vec()]),
                0,
            ),
            vec![],
            Closed("Truncated SMP frame on EOF (10 trailing bytes)"),
        ),
        (
            "3.1.7: a payload cut short by the end of the stream",
            plain(),
            one(
                then(&open, &[frame(DATA, 0, 1, 4, &BATCH_A)[..30].to_vec()]),
                0,
            ),
            vec![],
            Closed("Truncated SMP frame on EOF (30 trailing bytes)"),
        ),
        // SYN.
        (
            "3.2.4.1, 3.1.5.1.1: SYN opens a session, and DATA in sequence is answered",
            plain(),
            one(then(&open, &[frame(DATA, 0, 1, 4, &BATCH_A)]), 1),
            vec![(DATA, 0, 1, 5, 47)],
            Accepted,
        ),
        (
            "SQL Server parity (3.3.2.2): a SYN that skips ahead of the next new SID",
            plain(),
            one(frame(SYN, 1, 0, 4, &[]), 0),
            vec![],
            Closed("SMP SYN for SID 1 skips ahead of the next new SID 0"),
        ),
        (
            "3.1.5.1 MUST: SYN for an established session",
            plain(),
            one(then(&open, std::slice::from_ref(&open)), 0),
            vec![],
            Closed("Duplicate SMP SYN for active SID 0"),
        ),
        (
            "3.1.5.1 MUST: SYN for a session in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, std::slice::from_ref(&open), 0),
            answered.clone(),
            Closed("Duplicate SMP SYN for active SID 0"),
        ),
        (
            "3.1.4.4: SYN reopens a SID both sides closed",
            plain(),
            after(
                &closed,
                1,
                &[open.clone(), frame(DATA, 0, 1, 4, &BATCH_A)],
                1,
            ),
            vec![fin_reply, (DATA, 0, 1, 5, 47)],
            Accepted,
        ),
        (
            "2.2.2 SHOULD, 3.2.4.1 MAY: SYN SEQNUM other than 0",
            plain(),
            one(frame(SYN, 0, 1, 4, &[]), 0),
            vec![],
            Recorded("SMP SYN SEQNUM 1 on SID 0 is not 0 (MC-SMP 2.2.2, 3.2.4.1)"),
        ),
        (
            "3.1.5.2.1: SYN WNDW 0 grants no DATA",
            plain(),
            one(
                [frame(SYN, 0, 0, 0, &[]), frame(DATA, 0, 1, 0, &BATCH_A)].concat(),
                0,
            ),
            vec![],
            Accepted,
        ),
        (
            "3.1.5.2.1: after SYN WNDW 0, an ACK grants the DATA",
            plain(),
            one(
                [
                    frame(SYN, 0, 0, 0, &[]),
                    frame(DATA, 0, 1, 0, &BATCH_A),
                    frame(ACK, 0, 1, 1, &[]),
                ]
                .concat(),
                1,
            ),
            vec![(DATA, 0, 1, 5, 47)],
            Accepted,
        ),
        // ACK.
        (
            "3.1.5.1 MUST: ACK for an unknown SID",
            plain(),
            one(frame(ACK, 1, 0, 4, &[]), 0),
            vec![],
            Closed("SMP ACK for unknown SID 1"),
        ),
        (
            "3.1.5.1.2: ACK with the last DATA SEQNUM and a wider WNDW",
            plain(),
            one(then(&open, &[frame(ACK, 0, 0, 6, &[])]), 0),
            vec![],
            Accepted,
        ),
        (
            "3.1.5.1.2 MUST: ACK SEQNUM other than the last DATA's",
            plain(),
            one(then(&open, &[frame(ACK, 0, 5, 4, &[])]), 0),
            vec![],
            Closed("SMP ACK SEQNUM mismatch on SID 0: expected 0, got 5"),
        ),
        (
            "3.1.5.1 MUST: ACK WNDW below the window the peer granted",
            plain(),
            one(then(&open, &[frame(ACK, 0, 0, 3, &[])]), 0),
            vec![],
            Closed("SMP ACK WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.1.2: ACK in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(ACK, 0, 1, 6, &[])], 0),
            answered.clone(),
            Accepted,
        ),
        (
            "3.1.5.2.2: ACK in FIN SENT after DATA the mock ignored",
            fin_after(),
            after(
                &fin_sent,
                2,
                &[frame(DATA, 0, 2, 5, &BATCH_B), frame(ACK, 0, 2, 5, &[])],
                0,
            ),
            answered.clone(),
            Accepted,
        ),
        (
            "3.1.5.2.1: DATA the mock ignored still sets the peer's window",
            fin_after(),
            after(
                &fin_sent,
                2,
                &[frame(DATA, 0, 2, 6, &[]), frame(ACK, 0, 2, 5, &[])],
                0,
            ),
            answered.clone(),
            Closed("SMP ACK WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.1 MUST: ACK WNDW regressed in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(ACK, 0, 1, 3, &[])], 0),
            answered.clone(),
            Closed("SMP ACK WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.1 MUST, 3.1.5.1.2 SHOULD: ACK after both sides' FIN",
            plain(),
            after(&closed, 1, &[frame(ACK, 0, 0, 4, &[])], 0),
            vec![fin_reply],
            Closed("SMP ACK for unknown SID 0"),
        ),
        // FIN.
        (
            "3.1.5.1 MUST: FIN for an unknown SID",
            plain(),
            one(frame(FIN, 1, 0, 4, &[]), 0),
            vec![],
            Closed("SMP FIN for unknown SID 1"),
        ),
        (
            "3.1.5.1.3: FIN closes an established session and is answered",
            plain(),
            one(closed.clone(), 1),
            vec![fin_reply],
            Accepted,
        ),
        (
            "3.1.5.1 MUST: FIN SEQNUM beyond the window (SYN WNDW 4, FIN SEQNUM 5 WNDW 3)",
            plain(),
            one(then(&open, &[frame(FIN, 0, 5, 3, &[])]), 0),
            vec![],
            Closed("SMP FIN beyond the advertised window on SID 0: SEQNUM 5, WNDW 4"),
        ),
        (
            "3.1.5.1 MUST: FIN WNDW below the window the peer granted",
            plain(),
            one(then(&open, &[frame(FIN, 0, 0, 3, &[])]), 0),
            vec![],
            Closed("SMP FIN WNDW regressed on SID 0"),
        ),
        (
            "2.2.1 SHOULD, 3.1.5.1.3 MAY: FIN SEQNUM other than the last DATA's still closes",
            plain(),
            after(
                &then(&open, &[frame(FIN, 0, 2, 4, &[])]),
                1,
                std::slice::from_ref(&open),
                0,
            ),
            vec![fin_reply],
            Recorded(
                "SMP FIN SEQNUM 2 on SID 0 is not the last DATA SEQNUM 0 (MC-SMP 2.2.1, 3.1.5.1.3)",
            ),
        ),
        (
            "3.1.5.1.3: FIN in FIN SENT recycles the session unanswered",
            fin_after(),
            after(&fin_sent, 2, &[frame(FIN, 0, 1, 5, &[]), open.clone()], 0),
            answered.clone(),
            Accepted,
        ),
        (
            "3.1.5.1 MUST: FIN SEQNUM beyond the window in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(FIN, 0, 6, 5, &[])], 0),
            answered.clone(),
            Closed("SMP FIN beyond the advertised window on SID 0: SEQNUM 6, WNDW 5"),
        ),
        (
            "3.1.5.1 MUST: FIN WNDW regressed in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(FIN, 0, 1, 3, &[])], 0),
            answered.clone(),
            Closed("SMP FIN WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.2.2: FIN after DATA the mock ignored carries that DATA's SEQNUM",
            fin_after(),
            after(
                &fin_sent,
                2,
                &[frame(DATA, 0, 2, 5, &[]), frame(FIN, 0, 2, 5, &[])],
                0,
            ),
            answered.clone(),
            Accepted,
        ),
        (
            "2.2.1: FIN at the window's edge, after ignored DATA used all of it",
            fin_after(),
            after(
                &fin_sent,
                2,
                &[empty_data(2..=5, 5).concat(), frame(FIN, 0, 5, 5, &[])],
                0,
            ),
            answered.clone(),
            Accepted,
        ),
        (
            "3.1.5.1 MUST, 3.1.5.1.3 SHOULD: FIN after both sides' FIN",
            plain(),
            after(&closed, 1, &[frame(FIN, 0, 0, 4, &[])], 0),
            vec![fin_reply],
            Closed("SMP FIN for unknown SID 0"),
        ),
        (
            "2.2.1: the mock's FIN grants no more window than a stall leaves",
            stalled(Some(0)),
            after(&fin_sent, 2, &[frame(FIN, 0, 1, 4, &[])], 0),
            vec![(DATA, 0, 1, 4, 47), (FIN, 0, 1, 4, 0)],
            Accepted,
        ),
        // DATA.
        (
            "3.1.5.1 MUST: DATA for an unknown SID",
            plain(),
            one(frame(DATA, 99, 1, 4, &[]), 0),
            vec![],
            Closed("SMP DATA for unknown SID 99"),
        ),
        (
            "3.1.5.1.1 MUST: DATA SEQNUM other than the last plus one",
            plain(),
            one(then(&open, &[frame(DATA, 0, 2, 4, &[])]), 0),
            vec![],
            Closed("SMP DATA SEQNUM error on SID 0: expected 1, got 2"),
        ),
        (
            "3.1.5.1 MUST: DATA WNDW below the window the peer granted",
            plain(),
            one(then(&open, &[frame(DATA, 0, 1, 3, &[])]), 0),
            vec![],
            Closed("SMP DATA WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.1 MUST: DATA beyond the window the mock advertised",
            stalled(None),
            one(then(&open, &empty_data(1..=5, 4)), 0),
            vec![],
            Closed("SMP DATA beyond the advertised window on SID 0: SEQNUM 5, WNDW 4"),
        ),
        (
            "3.1.5.1.1: DATA in FIN SENT is ignored",
            fin_after(),
            after(&fin_sent, 2, &[frame(DATA, 0, 2, 5, &BATCH_B)], 0),
            answered.clone(),
            Accepted,
        ),
        (
            "2.2.1 MUST, 3.1.7: DATA out of sequence in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(DATA, 0, 3, 5, &[])], 0),
            answered.clone(),
            Closed("SMP DATA SEQNUM error on SID 0: expected 2, got 3"),
        ),
        (
            "3.1.5.1 MUST: DATA WNDW regressed in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &[frame(DATA, 0, 2, 3, &[])], 0),
            answered.clone(),
            Closed("SMP DATA WNDW regressed on SID 0"),
        ),
        (
            "3.1.5.1 MUST: DATA beyond the window in FIN SENT",
            fin_after(),
            after(&fin_sent, 2, &empty_data(2..=6, 5), 0),
            answered.clone(),
            Closed("SMP DATA beyond the advertised window on SID 0: SEQNUM 6, WNDW 5"),
        ),
        (
            "3.1.5.1 MUST, 3.1.5.1.1 SHOULD: DATA after both sides' FIN",
            plain(),
            after(&closed, 1, &[frame(DATA, 0, 1, 4, &[])], 0),
            vec![fin_reply],
            Closed("SMP DATA for unknown SID 0"),
        ),
        (
            "MS-TDS 2.2.3.1.3: a TDS packet longer than the 4,096 bytes the mock negotiates",
            plain(),
            one(
                then(
                    &open,
                    &[frame(
                        DATA,
                        0,
                        1,
                        4,
                        &batch_packet(0x01, &batch_body(&padded_query(2485))),
                    )],
                ),
                0,
            ),
            vec![],
            Closed(
                "Unsupported TDS packet on SID 0: Protocol error: TDS packet length 5000 is \
                 longer than the 4096 bytes the mock negotiates",
            ),
        ),
        // Answers: BATCH_A's 47 bytes after the 6-byte RESETCONNECTION
        // acknowledgment (MS-TDS 2.2.7.9), and a withdrawn request's 13-byte DONE
        // (MS-TDS 2.2.1.7, 2.2.7.6) in an 8-byte packet header.
        (
            "MS-TDS 2.2.3.1.2 MUST NOT: RESETCONNECTION with RESETCONNECTIONSKIPTRAN",
            plain(),
            one(
                then(
                    &open,
                    &[frame(DATA, 0, 1, 4, &batch_packet(0x19, &BATCH_A[8..]))],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 53)],
            Recorded(
                "SqlBatch packet on SID 0 sets both RESETCONNECTION and \
                 RESETCONNECTIONSKIPTRAN (MS-TDS 2.2.3.1.2)",
            ),
        ),
        (
            "MS-TDS 2.2.3.1.2 MUST: IGNORE without EOM",
            plain(),
            one(
                then(
                    &open,
                    &[frame(DATA, 0, 1, 4, &batch_packet(0x02, &BATCH_A[8..]))],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 21)],
            Recorded("SqlBatch packet on SID 0 sets IGNORE without EOM (MS-TDS 2.2.3.1.2)"),
        ),
        // The attention's acknowledgment: a 13-byte DONE with DONE_ATTN
        // (MS-TDS 2.2.7.6) in an 8-byte packet header.
        (
            "MS-TDS 2.2.3.1.1: an attention signal carries no data",
            plain(),
            one(
                then(
                    &open,
                    &[frame(DATA, 0, 1, 4, &request_packet(0x06, 0x01, &[0; 4]))],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 21)],
            Recorded(
                "Attention packet on SID 0 carries 4 bytes of data, where an attention signal \
                 has none (MS-TDS 2.2.3.1.1)",
            ),
        ),
        // Answers: BATCH_A's 47 bytes, a parse error's 150 (MS-TDS 2.2.7.10,
        // 2.2.7.6), and a transaction manager request's 13-byte DONE in an
        // 8-byte packet header.
        (
            "MS-TDS 2.2.5.3: a batch carries a Transaction Descriptor header",
            plain(),
            one(
                then(
                    &open,
                    &[frame(
                        DATA,
                        0,
                        1,
                        4,
                        &batch_packet(0x01, &[&[4, 0, 0, 0][..], &BATCH_A[30..]].concat()),
                    )],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 47)],
            Recorded(
                "SqlBatch message on SID 0 has no Transaction Descriptor header, which it \
                 requires (MS-TDS 2.2.5.3)",
            ),
        ),
        (
            "MS-TDS 2.2.6.7: a batch's SQLText is whole UTF-16 code units",
            plain(),
            one(
                then(
                    &open,
                    &[frame(
                        DATA,
                        0,
                        1,
                        4,
                        &batch_packet(0x01, &[&BATCH_A[8..], &[0x20][..]].concat()),
                    )],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 150)],
            Recorded(
                "SqlBatch message on SID 0 has a SQLText of 17 bytes, not whole UTF-16 code \
                 units (MS-TDS 2.2.6.7)",
            ),
        ),
        (
            "MS-TDS 2.2.6.9 SHOULD: disconnect on an undefined RequestType",
            plain(),
            one(
                then(
                    &open,
                    &[frame(
                        DATA,
                        0,
                        1,
                        4,
                        &request_packet(0x0E, 0x01, &[&BATCH_A[8..30], &[2, 0, 0, 0][..]].concat()),
                    )],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 21)],
            Recorded(
                "TransactionManager message on SID 0 names RequestType 2, which is undefined; \
                 a server SHOULD disconnect (MS-TDS 2.2.6.9)",
            ),
        ),
        // Rejected with an ERROR (2.2.7.10) whose 76-character message makes it
        // 3 + 6 + 2 + 152 + 1 + 1 + 4 bytes, then a 13-byte DONE in an 8-byte
        // packet header: 190 bytes.
        (
            "MS-TDS 2.2.5.3.3 MUST: reject a Trace Activity header below TDS 7.4",
            SmpMockConfig {
                login_ack_tds_version: 0x730B_0003,
                ..SmpMockConfig::default()
            },
            one(
                then(
                    &open,
                    &[frame(
                        DATA,
                        0,
                        1,
                        4,
                        &batch_packet(
                            0x01,
                            &[
                                &[48, 0, 0, 0][..],
                                &BATCH_A[12..30],
                                &[26, 0, 0, 0, 3, 0],
                                &[0; 20],
                                &BATCH_A[30..],
                            ]
                            .concat(),
                        ),
                    )],
                ),
                1,
            ),
            vec![(DATA, 0, 1, 5, 190)],
            Recorded(
                "SqlBatch message on SID 0 carries a Trace Activity header, which a client must \
                 not send below TDS 7.4 (MS-TDS 2.2.5.3.3)",
            ),
        ),
    ];

    let mut failures = Vec::new();
    for (rule, config, steps, sent, outcome) in rows {
        let (mut client, task) = start_engine(config, registry());
        let mut received = Vec::new();
        for (bytes, replies) in steps {
            client.write_all(&bytes).await.unwrap();
            for _ in 0..replies {
                let (head, payload) = read_frame(&mut client).await;
                received.push(decode_sent_frame(&head, payload.len()));
            }
        }
        // The end of the stream follows every row, so a mock that wrongly keeps
        // the connection open still ends, and the row reports it.
        client.shutdown().await.unwrap();
        let (result, details) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
        received.extend(sent_frames(&mut client).await);
        let observed = (
            result.err().map(|error| match error {
                ProtocolError::Protocol(message) => message,
                other => format!("{other:?}"),
            }),
            details.protocol_violations,
            received,
        );
        let expected = match outcome {
            Closed(message) => (Some(message.to_string()), vec![message.to_string()], sent),
            Accepted => (None, vec![], sent),
            Recorded(message) => (None, vec![message.to_string()], sent),
        };
        if observed != expected {
            failures.push(format!(
                "{rule}\n  expected {expected:?}\n  observed {observed:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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
            // The store publishes the session while the connection is open, and
            // the well-formed exchange so far broke no rule.
            let id = *store.lock().await.all().keys().next().expect("logged in");
            tokio::time::timeout(WAIT, async {
                while store.lock().await.smp_details(id).is_none_or(|details| {
                    details.opened_sids != [0] || details.tds_packets.len() != 1
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("SID 0 and its batch published before the connection closed");
            let violations = store
                .lock()
                .await
                .smp_details(id)
                .unwrap()
                .protocol_violations
                .clone();
            assert!(violations.is_empty(), "{violations:?}");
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
        let id = *store
            .lock()
            .await
            .all()
            .keys()
            .next()
            .expect("authenticated connection");
        tokio::time::timeout(WAIT, async {
            while !store.lock().await.is_transport_closed(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connection released its transport");
        let mut store = store.lock().await;
        let details = store.smp_details(id).unwrap();
        assert_eq!(details.mars_negotiated, mars);
        assert_eq!(details.smp_syn_count, u64::from(mars));
        // Only the malformed batch and frame this test sends break a rule. The
        // plain path records none yet (#989).
        let expected: &[&str] = if mars {
            &[
                "SqlBatch message on SID 0 has no Transaction Descriptor header",
                "SqlBatch message on SID 0 has a SQLText of 3 bytes",
                "SMP DATA SEQNUM error on SID 0",
            ]
        } else {
            &[]
        };
        assert_eq!(
            details.protocol_violations.len(),
            expected.len(),
            "{:?}",
            details.protocol_violations
        );
        for (violation, start) in details.protocol_violations.iter().zip(expected) {
            assert!(violation.starts_with(start), "{violation}");
        }
        assert!(store.login_details(id).is_some());
        store.clear();
        assert!(store.all().is_empty());
        assert!(store.login_details(id).is_none());
        assert!(store.smp_details(id).is_none());
        assert!(!store.is_transport_closed(id));
    }
}

/// `MockTdsServer::run_with_shutdown` joins only the accept loop; connection
/// handlers run detached. Reading `ConnectionStore` right after shutdown can
/// therefore miss a late protocol violation recorded on teardown/EOF unless the
/// caller first waits for `is_transport_closed`.
#[tokio::test]
async fn telemetry_waits_for_detached_handler_close_to_observe_late_eof_violation() {
    let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr();
    server
        .query_registry()
        .lock()
        .await
        .register("SELECT A", rows(&[11, 12]));
    let store = server.connection_store();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

    let mut client = TcpStream::connect(addr).await.unwrap();
    let prelogin = [
        0x12, 1, 0, 0x20, 0, 0, 1, 0, 0, 0, 0x10, 0, 6, 1, 0, 0x16, 0, 1, 4, 0, 0x17, 0, 1, 0xff,
        16, 0, 0, 0, 0, 0, 2, 1,
    ];
    client.write_all(&prelogin).await.unwrap();
    let mut prelogin_resp = [0; 38];
    tokio::time::timeout(WAIT, client.read_exact(&mut prelogin_resp))
        .await
        .unwrap()
        .unwrap();

    let mut login = [0; 102];
    login[..8].copy_from_slice(&[0x10, 1, 0, 0x66, 0, 0, 1, 0]);
    login[8..20].copy_from_slice(&[94, 0, 0, 0, 4, 0, 0, 0x74, 0, 0x10, 0, 0]);
    client.write_all(&login).await.unwrap();
    let mut hdr = [0; 8];
    tokio::time::timeout(WAIT, client.read_exact(&mut hdr))
        .await
        .unwrap()
        .unwrap();
    let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    let mut login_resp = vec![0; len - 8];
    tokio::time::timeout(WAIT, client.read_exact(&mut login_resp))
        .await
        .unwrap()
        .unwrap();

    client.write_all(&frame(1, 0, 0, 4, &[])).await.unwrap();
    client
        .write_all(&frame(8, 0, 1, 4, &BATCH_A))
        .await
        .unwrap();
    let (_reply_hdr, reply_payload) = read_frame(&mut client).await;
    assert_eq!(reply_payload, RESULT_A);

    // Stop the accept loop while the detached connection handler is still alive.
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let id = *store
        .lock()
        .await
        .all()
        .keys()
        .next()
        .expect("logged-in connection");
    assert!(
        !store.lock().await.is_transport_closed(id),
        "run_with_shutdown returns while detached handlers are still open"
    );
    assert!(
        store
            .lock()
            .await
            .smp_details(id)
            .unwrap()
            .protocol_violations
            .is_empty(),
        "pre-close snapshot has not yet observed teardown violations"
    );

    // Send a truncated SMP frame and close so the violation lands during teardown.
    client
        .write_all(&frame(8, 0, 2, 4, &BATCH_A)[..10])
        .await
        .unwrap();
    drop(client);

    tokio::time::timeout(WAIT, async {
        while !store.lock().await.is_transport_closed(id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("detached handler must publish transport closure");

    let locked = store.lock().await;
    let violations = &locked.smp_details(id).unwrap().protocol_violations;
    assert_eq!(
        violations,
        &["Truncated SMP frame on EOF (10 trailing bytes)"],
        "waiting for is_transport_closed must observe late teardown violations"
    );
}

/// The mock's test certificate, made by `scripts/generate_mock_tds_server_certs.sh`
/// (or `.ps1` on Windows).
fn test_identity() -> native_tls::Identity {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mssql-tds/tests/test_certificates"
    );
    #[cfg(windows)]
    let identity = mssql_mock_tds::load_identity_from_file(&format!("{dir}/identity.pfx"), "");
    #[cfg(not(windows))]
    let identity = mssql_mock_tds::create_test_identity(
        &std::fs::read(format!("{dir}/valid_cert.pem")).unwrap(),
        &std::fs::read(format!("{dir}/key.pem")).unwrap(),
    );
    identity.expect("generate the test certificates with scripts/generate_mock_tds_server_certs")
}

/// MS-TDS 2.2.6.5: in TDS 7.x the client's TLS handshake travels in PRELOGIN
/// packets and the server's in TabularResult packets; afterwards TLS records
/// flow unwrapped.
#[derive(Debug)]
struct PreloginWrapped {
    tcp: std::net::TcpStream,
    handshake: bool,
    unread: usize,
}

impl std::io::Read for PreloginWrapped {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.handshake {
            return self.tcp.read(buf);
        }
        while self.unread == 0 {
            let mut header = [0; 8];
            self.tcp.read_exact(&mut header)?;
            assert_eq!(header[0], 0x04, "handshake reply must be TabularResult");
            self.unread = usize::from(u16::from_be_bytes([header[2], header[3]])) - 8;
        }
        let limit = buf.len().min(self.unread);
        let n = self.tcp.read(&mut buf[..limit])?;
        self.unread -= n;
        Ok(n)
    }
}

impl std::io::Write for PreloginWrapped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.handshake {
            return self.tcp.write(buf);
        }
        let chunk = &buf[..buf.len().min(4096 - 8)];
        self.tcp.write_all(&request_packet(0x12, 0x01, chunk))?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

fn read_tds_message(stream: &mut impl std::io::Read) -> Vec<u8> {
    let mut header = [0; 8];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(header[1], 0x01, "single-packet reply");
    let mut body = vec![0; usize::from(u16::from_be_bytes([header[2], header[3]])) - 8];
    stream.read_exact(&mut body).unwrap();
    body
}

/// Logs in with MARS over TDS 8.0 strict TLS or TDS 7.4 wrapped TLS, sending
/// LOGIN7 as one packet or split in two, runs `SELECT A` on SID 0, then cancels
/// a delayed `SELECT B` with ATTENTION and reuses the SID.
fn tls_mars_client(addr: std::net::SocketAddr, strict: bool, split_login: bool) {
    use std::io::{Read, Write};

    let mut tcp = std::net::TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(WAIT)).unwrap();
    // MS-TDS 2.2.6.5: VERSION, ENCRYPTION = ENCRYPT_ON, MARS = 1.
    let prelogin = [
        0x12, 1, 0, 0x20, 0, 0, 1, 0, 0, 0, 0x10, 0, 6, 1, 0, 0x16, 0, 1, 4, 0, 0x17, 0, 1, 0xff,
        16, 0, 0, 0, 0, 0, 1, 1,
    ];
    let mut builder = native_tls::TlsConnector::builder();
    builder
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true);
    let mut tls = if strict {
        // MS-TDS 1.7: TDS 8.0 establishes TLS, identified by ALPN `tds/8.0`,
        // before PRELOGIN, which then travels inside it.
        let connector = builder.request_alpns(&["tds/8.0"]).build().unwrap();
        let plain = PreloginWrapped {
            tcp,
            handshake: false,
            unread: 0,
        };
        let mut tls = connector.connect("localhost", plain).unwrap();
        tls.write_all(&prelogin).unwrap();
        read_tds_message(&mut tls);
        tls
    } else {
        tcp.write_all(&prelogin).unwrap();
        read_tds_message(&mut tcp);
        let connector = builder
            .max_protocol_version(Some(native_tls::Protocol::Tlsv12))
            .build()
            .unwrap();
        let wrapped = PreloginWrapped {
            tcp,
            handshake: true,
            unread: 0,
        };
        let mut tls = connector.connect("localhost", wrapped).unwrap();
        tls.get_mut().handshake = false;
        tls
    };

    // MS-TDS 2.2.6.4: a 94-byte TDS 7.4 LOGIN7 with no variable data.
    let mut body = [0; 94];
    body[..12].copy_from_slice(&[94, 0, 0, 0, 4, 0, 0, 0x74, 0, 0x10, 0, 0]);
    let syn = frame(1, 0, 0, 4, &[]);
    let data = frame(8, 0, 1, 4, &BATCH_A);
    if split_login {
        tls.write_all(&request_packet(0x10, 0x00, &body[..64]))
            .unwrap();
        tls.get_ref()
            .tcp
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let early = tls.read(&mut [0]);
        assert!(
            matches!(&early, Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
            "expected no reply before LOGIN7 EOM, got {early:?}"
        );
        tls.get_ref().tcp.set_read_timeout(Some(WAIT)).unwrap();
        // Stress the mock's handoff by putting both SMP frames in the final login read.
        let mut last = request_packet(0x10, 0x01, &body[64..]);
        last.extend_from_slice(&syn);
        last.extend_from_slice(&data);
        tls.write_all(&last).unwrap();
    } else {
        tls.write_all(&request_packet(0x10, 0x01, &body)).unwrap();
    }
    // MS-TDS 2.2.7.14: the reply carries one LOGINACK.
    let login_reply = read_tds_message(&mut tls);
    assert_eq!(login_reply[0], 0xad);
    assert_eq!(login_reply.iter().filter(|&&b| b == 0xad).count(), 1);

    if !split_login {
        tls.write_all(&syn).unwrap();
        tls.write_all(&data).unwrap();
    }
    let mut header = [0; 16];
    tls.read_exact(&mut header).unwrap();
    assert_eq!(
        header,
        [0x53, 8, 0, 0, 63, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0],
        "SID 0 DATA, SEQNUM 1, window 5"
    );
    let mut payload = [0; 47];
    tls.read_exact(&mut payload).unwrap();
    assert_eq!(payload, RESULT_A);

    // MS-TDS 2.2.1.7 and 2.2.4.3, MC-SMP 3.1.5.2: a delayed request and its
    // ATTENTION in one TLS write; the mock acknowledges both and answers DONE_ATTN.
    let mut cancel = frame(8, 0, 2, 4, &BATCH_B);
    cancel.extend(frame(8, 0, 3, 4, &[6, 1, 0, 8, 0, 0, 1, 0]));
    tls.write_all(&cancel).unwrap();
    let (mut saw_ack, mut saw_attention) = (false, false);
    for _ in 0..2 {
        let mut header = [0; 16];
        tls.read_exact(&mut header).unwrap();
        match header[1] {
            2 => {
                assert_eq!(header, [0x53, 2, 0, 0, 16, 0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0]);
                assert!(!saw_ack);
                saw_ack = true;
            }
            8 => {
                assert_eq!(header, [0x53, 8, 0, 0, 37, 0, 0, 0, 2, 0, 0, 0, 7, 0, 0, 0]);
                let mut payload = [0; 21];
                tls.read_exact(&mut payload).unwrap();
                assert_eq!(
                    payload,
                    [
                        4, 1, 0, 21, 0, 0, 1, 0, 0xfd, 0x20, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0
                    ]
                );
                assert!(!saw_attention);
                saw_attention = true;
            }
            _ => panic!("unexpected SMP frame {header:02x?}"),
        }
    }
    assert!(saw_ack && saw_attention);
    tls.write_all(&frame(8, 0, 4, 4, &BATCH_A)).unwrap();
    tls.read_exact(&mut header).unwrap();
    assert_eq!(header, [0x53, 8, 0, 0, 63, 0, 0, 0, 3, 0, 0, 0, 8, 0, 0, 0]);
    tls.read_exact(&mut payload).unwrap();
    assert_eq!(payload, RESULT_A);
    tls.shutdown().unwrap();
}

/// Both TLS modes reach the shared login-to-[MC-SMP] switch inside TLS
/// records. A LOGIN7 split across packets is answered once, after EOM, and
/// ATTENTION cancels a delayed request on the multiplexed session.
#[tokio::test]
async fn tls_mars_login_query_and_attention_on_sid_0() {
    for (strict, split_login) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("strict={strict} split_login={split_login}");
        let server = if strict {
            MockTdsServer::new_with_strict_tls("127.0.0.1:0", test_identity()).await
        } else {
            MockTdsServer::new_with_tls("127.0.0.1:0", Some(test_identity())).await
        }
        .unwrap();
        let addr = server.local_addr();
        {
            let registry = server.query_registry();
            let mut registry = registry.lock().await;
            registry.register("SELECT A", rows(&[11, 12]));
            registry.register(
                "SELECT B",
                rows(&[21, 22]).with_delay(Duration::from_secs(30)),
            );
        }
        let store = server.connection_store();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        tokio::time::timeout(
            WAIT * 2,
            tokio::task::spawn_blocking(move || tls_mars_client(addr, strict, split_login)),
        )
        .await
        .unwrap_or_else(|_| panic!("TLS MARS client timed out: {case}"))
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));

        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(WAIT, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(WAIT, async {
            while !store.lock().await.is_transport_closed(0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connection released its transport");
        let store = store.lock().await;
        let details = store.smp_details(0).unwrap();
        assert!(details.mars_negotiated, "{case}");
        assert_eq!(details.opened_sids, [0], "{case}");
        assert!(
            details.protocol_violations.is_empty(),
            "{case}: {:?}",
            details.protocol_violations
        );
    }
}
