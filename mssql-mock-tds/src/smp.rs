// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Server-side `[MC-SMP]` engine for `mssql-mock-tds`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use byteorder::{ByteOrder, LittleEndian};
use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio::task::AbortHandle;
use tracing::{debug, warn};

use crate::prepared::{PreparedPlans, RpcProcCall};
use crate::protocol::{
    MAX_PACKET_SIZE, PACKET_HEADER_SIZE, PacketHeader, PacketType, ProtocolError, TM_BEGIN_XACT,
    TM_COMMIT_XACT, TM_ROLLBACK_XACT, answer_transaction_manager_request,
    build_attention_ack_packet, build_done_token, build_done_token_with_status,
    build_error_response, build_query_results, build_reset_connection_envchange_token,
    build_update_count_response, check_request_body, debug_assert_packets_fit, frame_message,
    frame_packets, parse_sql_batch, parse_transaction_descriptor_header,
    parse_transaction_manager_flags, parse_transaction_manager_request, prepend_env_changes,
    prepend_reset_connection_ack,
};
use crate::query_response::{ATTENTION_DELAY_KEY, QueryRegistry, TerminalError};

/// `MC-SMP 2.2.1`: SMP magic byte (`SMID`).
pub const SMP_ID: u8 = 0x53;

/// `MC-SMP 2.2`: SMP header size in bytes.
pub const SMP_HEADER_SIZE: usize = 16;

/// `MC-SMP 3.1.3.1`: initial window size.
pub const INITIAL_SMP_WINDOW: u32 = 4;

/// `MC-SMP 2.2.1.1`: mutually exclusive SMP control flags.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmpFlags {
    Syn = 0x01,
    Ack = 0x02,
    Fin = 0x04,
    Data = 0x08,
}

impl SmpFlags {
    pub fn from_byte(b: u8) -> Result<Self, ProtocolError> {
        match b {
            0x01 => Ok(Self::Syn),
            0x02 => Ok(Self::Ack),
            0x04 => Ok(Self::Fin),
            0x08 => Ok(Self::Data),
            other => Err(ProtocolError::Protocol(format!(
                "Invalid SMP control flags: 0x{other:02x}"
            ))),
        }
    }
}

/// 16-byte little-endian SMP header (`MC-SMP 2.2.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmpHeader {
    pub flags: SmpFlags,
    pub sid: u16,
    pub length: u32,
    pub seqnum: u32,
    pub wndw: u32,
}

impl SmpHeader {
    pub fn syn(sid: u16, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Syn,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum: 0,
            wndw,
        }
    }

    pub fn ack(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Ack,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub fn fin(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Fin,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub fn data(sid: u16, payload_len: usize, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Data,
            sid,
            length: (SMP_HEADER_SIZE + payload_len) as u32,
            seqnum,
            wndw,
        }
    }

    pub fn payload_len(&self) -> usize {
        (self.length as usize).saturating_sub(SMP_HEADER_SIZE)
    }

    pub fn encode(&self, out: &mut [u8; SMP_HEADER_SIZE]) {
        out[0] = SMP_ID;
        out[1] = self.flags as u8;
        LittleEndian::write_u16(&mut out[2..4], self.sid);
        LittleEndian::write_u32(&mut out[4..8], self.length);
        LittleEndian::write_u32(&mut out[8..12], self.seqnum);
        LittleEndian::write_u32(&mut out[12..16], self.wndw);
    }

    pub fn decode(bytes: &[u8; SMP_HEADER_SIZE]) -> Result<Self, ProtocolError> {
        if bytes[0] != SMP_ID {
            return Err(ProtocolError::Protocol(format!(
                "Invalid SMP SMID: 0x{:02x}",
                bytes[0]
            )));
        }
        let flags = SmpFlags::from_byte(bytes[1])?;
        let sid = LittleEndian::read_u16(&bytes[2..4]);
        let length = LittleEndian::read_u32(&bytes[4..8]);
        let seqnum = LittleEndian::read_u32(&bytes[8..12]);
        let wndw = LittleEndian::read_u32(&bytes[12..16]);

        match flags {
            SmpFlags::Syn | SmpFlags::Ack | SmpFlags::Fin => {
                if length != SMP_HEADER_SIZE as u32 {
                    return Err(ProtocolError::Protocol(format!(
                        "Invalid SMP {flags:?} length: {length}"
                    )));
                }
            }
            SmpFlags::Data => {
                if (length as usize) < SMP_HEADER_SIZE {
                    return Err(ProtocolError::Protocol(format!(
                        "Invalid SMP DATA length: {length}"
                    )));
                }
            }
        }
        Ok(Self {
            flags,
            sid,
            length,
            seqnum,
            wndw,
        })
    }
}

/// Configuration and fault-injection knobs for mock server MARS / SMP behavior.
#[derive(Debug, Clone)]
pub struct SmpMockConfig {
    /// Whether PRELOGIN echoes `MARS = 0x01` when client requests MARS.
    pub mars_supported: bool,
    /// Server major version advertised in PRELOGIN & LOGINACK (default 16 = SQL Server 2022).
    pub prelogin_major_version: u8,
    /// TDS version advertised in LOGINACK (default `0x74000004` = TDS 7.4).
    pub login_ack_tds_version: u32,
    /// When true, suppress `ENVCHANGE` type 18 on `RESETCONNECTION` to test fail-closed verification.
    pub omit_reset_connection_ack: bool,
    /// Optional outbound chunk size for splitting TDS responses, as the other
    /// output options shape them, across multiple SMP DATA frames.
    pub split_smp_data_chunk_size: Option<usize>,
    /// When true, emit a 0-byte SMP DATA frame (`LENGTH = 16`) before each response.
    pub emit_zero_byte_data_before_response: bool,
    /// Optional SID on which the server withholds receive-window credit, in ACKs
    /// and in the WNDW of its DATA frames (tests client send-window stall/cancel).
    pub stall_ack_on_sid: Option<u16>,
    /// Ends the `stall_ack_on_sid` stall this long after the first `DATA` frame
    /// it receives on that SID, sending the withheld ACKs, except on a session
    /// it has closed with `FIN`, and acknowledging normally afterwards.
    pub stall_ack_release_after: Option<std::time::Duration>,
    /// Optional SID on which the server closes the session with `FIN`
    /// (MC-SMP 3.1.4.4) after a response, once the session owes nothing else: a
    /// held last packet, or an ATTENTION's acknowledgment still in flight, goes
    /// out first.
    pub server_fin_after_response_on_sid: Option<u16>,
    /// Ends every response with a payload-free end-of-message packet, the final
    /// DONE arriving in a packet without EOM, as a server whose last token fills
    /// a packet can send it.
    pub empty_eom_after_response: bool,
    /// Holds the payload-free end-of-message packet of
    /// `empty_eom_after_response` this long after its response, as a server that
    /// still owes a response's last packet; its request counts as pending
    /// meanwhile, so a COMMIT or ROLLBACK from another session fails with 3981.
    pub empty_eom_delay: Option<std::time::Duration>,
}

impl Default for SmpMockConfig {
    fn default() -> Self {
        Self {
            mars_supported: true,
            prelogin_major_version: 16,
            login_ack_tds_version: 0x74000004,
            omit_reset_connection_ack: false,
            split_smp_data_chunk_size: None,
            emit_zero_byte_data_before_response: false,
            stall_ack_on_sid: None,
            stall_ack_release_after: None,
            server_fin_after_response_on_sid: None,
            empty_eom_after_response: false,
            empty_eom_delay: None,
        }
    }
}

/// Telemetry recorded by the mock server for MARS / SMP verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmpConnectionDetails {
    /// True if client requested MARS in PRELOGIN and server accepted it.
    pub mars_negotiated: bool,
    /// Total SMP `SYN` packets accepted on this connection.
    pub smp_syn_count: u64,
    /// Total SMP `FIN` packets received from the client on this connection.
    pub smp_fin_count: u64,
    /// SIDs the client sent `FIN` on, in arrival order.
    pub fin_sids: Vec<u16>,
    /// SIDs the client sent `FIN` on while a request there was still active: a
    /// partial message, a response being produced, or output not yet sent. SQL
    /// Server 2025 puts the server session in the kill state then, and the
    /// connection's next request fails with Msg 596; MC-SMP 3.1.4.4 lets a
    /// client close a session at any time without saying what happens to its
    /// running request.
    pub fins_on_active_requests: Vec<u16>,
    /// SIDs opened on this connection, in arrival order.
    pub opened_sids: Vec<u16>,
    /// Count of requests carrying `RESETCONNECTION` or `RESETCONNECTIONSKIPTRAN`.
    pub reset_connection_count: u64,
    /// Every TDS packet received, across all SIDs, in arrival order.
    pub tds_packets: Vec<SmpTdsPacketRecord>,
    /// `(SID, WNDW)` advertised by each client `SYN`, in arrival order.
    pub syn_windows: Vec<(u16, u32)>,
    /// `(SID, SEQNUM, WNDW)` of each client `ACK`, in arrival order.
    pub client_acks: Vec<(u16, u32, u32)>,
    /// Client protocol violations. The mock closes the connection on each but
    /// these, which it records and tolerates as a server may: a request sent on
    /// a session before the response to its previous request ended, which it
    /// queues (MS-TDS 3.3.5.9); from TDS 7.3 on, a request packet that does not
    /// end its message but is shorter than the packet size (MS-TDS 2.2.3.1.3),
    /// once per message; a packet whose Status sets IGNORE without EOM, sets
    /// both reset bits, or sets a reset bit outside the first packet of a batch,
    /// RPC or transaction manager request (MS-TDS 2.2.3.1.2); an ATTENTION that
    /// carries data (MS-TDS 2.2.3.1.1); a batch, RPC or transaction manager
    /// request whose ALL_HEADERS breaks MS-TDS 2.2.5.3 to 2.2.5.3.3, a batch
    /// whose SQLText has an odd byte count (MS-TDS 2.2.6.7), and a transaction
    /// manager request whose RequestType is missing or undefined (MS-TDS
    /// 2.2.6.9), where a request with a Trace Activity header below TDS 7.4 is
    /// also rejected with an error, as MS-TDS 2.2.5.3.3 requires; a SYN whose
    /// SEQNUM is not 0 (MC-SMP 2.2.2, 3.2.4.1); and a FIN whose SEQNUM is not
    /// the last DATA's (MC-SMP 2.2.1, 3.1.5.1.3).
    pub protocol_violations: Vec<String>,
    /// `(SID, call)` of each RPC request calling a system stored procedure (by
    /// `ProcID` or normalized name), in arrival order (MS-TDS 2.2.6.6), such as
    /// `sp_prepexec`, `sp_execute` or `sp_unprepare` and the handle it names.
    pub rpc_calls: Vec<(u16, RpcProcCall)>,
    /// Request types (`MS-TDS 2.2.6.9`) of the transaction manager requests that
    /// arrived while a request on another session was still pending (running or
    /// owing output), in arrival order. SQL Server 2025 refuses COMMIT and
    /// ROLLBACK then with error 3981, which the MARS transaction descriptor rules
    /// (MS-TDS 2.2.5.3.2) leave unstated; this records every type, including
    /// those the mock answers normally.
    pub tm_requests_beside_pending: Vec<u16>,
}

/// One TDS packet the mock received inside an SMP `DATA` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmpTdsPacketRecord {
    pub sid: u16,
    pub packet_type: u8,
    /// Raw status byte (`MS-TDS 2.2.3.1.2`): EOM `0x01`, IGNORE `0x02`,
    /// RESETCONNECTION `0x08`, RESETCONNECTIONSKIPTRAN `0x10`.
    pub status: u8,
    pub length: u16,
    /// `(TransactionDescriptor, OutstandingRequestCount)` from the ALL_HEADERS of
    /// the first packet of a SQL batch, RPC, or transaction manager request.
    pub transaction_descriptor: Option<(u64, u32)>,
}

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[inline]
fn seq_ge(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) >= 0
}

struct ServerSmpSession {
    sid: u16,
    seq_num_for_send: u32,
    high_water_for_send: u32,
    seq_num_for_recv: u32,
    high_water_for_recv: u32,
    last_high_water_for_recv: u32,
    /// Outbound SMP DATA payloads queued waiting for client `WNDW` to open.
    pending_sends: VecDeque<Bytes>,
    /// True if server should emit `FIN` once `pending_sends` finishes draining.
    pending_server_fin: bool,
    /// Incoming TDS stream buffer for this SID.
    tds_buffer: BytesMut,
    /// Multi-packet TDS SQLBatch accumulator for this SID.
    pending_batch: BytesMut,
    /// True if the first packet of the current message carried RESETCONNECTION / SKIPTRAN.
    current_message_reset: bool,
    /// The response a task is producing for this session's request, if any.
    in_flight: Option<InFlight>,
    /// The server sent `FIN`: the session is in FIN SENT (`MC-SMP 3.1.1.2`).
    fin_sent: bool,
    /// A request at the front of `tds_buffer` waits for the response to the
    /// one before it, and its violation is recorded.
    request_queued: bool,
    /// A packet of the current request message was shorter than the packet
    /// size without ending the message, and its violation is recorded.
    short_packet_recorded: bool,
    /// A response's last packet, as the frames it goes out in, held until the
    /// instant, per `empty_eom_delay`.
    held_eom: Option<(Vec<Bytes>, tokio::time::Instant)>,
    /// The connection closes once this session's output is sent.
    closes_connection: bool,
}

/// A response a spawned task produces for a session's current request.
struct InFlight {
    /// Tags the task's completions, so the loop can drop those that arrive
    /// after an ATTENTION or a `FIN` ended the request.
    request: u64,
    task: AbortHandle,
    /// The request's reset acknowledgment has not gone out yet, so an
    /// ATTENTION that ends the request sends it.
    reset_ack_owed: bool,
}

impl InFlight {
    /// Spawns the task `produce` returns for a new request id.
    fn spawn<F>(reset_ack_owed: bool, produce: impl FnOnce(u64) -> F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let task = tokio::spawn(produce(request)).abort_handle();
        Self {
            request,
            task,
            reset_ack_owed,
        }
    }
}

/// Dropping an `AbortHandle` leaves its task running, so whatever drops the
/// request (a cancellation, its session, or the whole engine) aborts it here.
impl Drop for InFlight {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ServerSmpSession {
    fn new(sid: u16, initial_peer_wndw: u32) -> Self {
        Self {
            sid,
            seq_num_for_send: 0,
            high_water_for_send: initial_peer_wndw,
            seq_num_for_recv: 0,
            high_water_for_recv: INITIAL_SMP_WINDOW,
            last_high_water_for_recv: INITIAL_SMP_WINDOW,
            pending_sends: VecDeque::new(),
            pending_server_fin: false,
            tds_buffer: BytesMut::with_capacity(4096),
            pending_batch: BytesMut::new(),
            current_message_reset: false,
            in_flight: None,
            fin_sent: false,
            request_queued: false,
            short_packet_recorded: false,
            held_eom: None,
            closes_connection: false,
        }
    }

    /// Whether this session's request still runs or owes output.
    fn request_pending(&self) -> bool {
        self.in_flight.is_some() || self.has_unsent_output()
    }

    /// Whether output waits for the client's window or for its held EOM.
    fn has_unsent_output(&self) -> bool {
        !self.pending_sends.is_empty() || self.held_eom.is_some()
    }

    /// Ends the request in flight, so its task's completions are dropped, and
    /// returns whether it still owes its reset acknowledgment.
    fn abort_in_flight(&mut self) -> bool {
        self.in_flight
            .take()
            .is_some_and(|in_flight| in_flight.reset_ack_owed)
    }

    /// Queues a request's final response and what follows it.
    fn finish_response(
        &mut self,
        response: BytesMut,
        after: AfterResponse,
        config: &SmpMockConfig,
    ) {
        self.enqueue_tds_response(response, config);
        if config.server_fin_after_response_on_sid == Some(self.sid)
            || after == AfterResponse::FinSession
        {
            self.pending_server_fin = true;
        }
        if after == AfterResponse::CloseConnection {
            self.closes_connection = true;
        }
    }

    /// Whether part of a client message has arrived: whole packets of an
    /// unfinished message, or the start of a packet.
    fn holds_partial_message(&self) -> bool {
        !self.pending_batch.is_empty() || !self.tds_buffer.is_empty()
    }

    /// Queues a held last packet once its time has come.
    fn release_held_eom(&mut self, now: tokio::time::Instant) {
        if self.held_eom.as_ref().is_some_and(|&(_, at)| at <= now)
            && let Some((eom, _)) = self.held_eom.take()
        {
            self.pending_sends.extend(eom);
        }
    }

    fn enqueue_tds_response(&mut self, response: BytesMut, config: &SmpMockConfig) {
        debug_assert!(
            !self.fin_sent,
            "output queued on SID {} after its FIN",
            self.sid
        );
        debug_assert_packets_fit(&response);
        if config.emit_zero_byte_data_before_response {
            self.pending_sends.push_back(Bytes::new());
        }
        // Each TDS packet, with `empty_eom_after_response` moving EOM onto a
        // payload-free packet of its own.
        let mut packets = Vec::new();
        let mut held = None;
        let mut pos = 0usize;
        while pos + PACKET_HEADER_SIZE <= response.len() {
            let pkt_len = u16::from_be_bytes([response[pos + 2], response[pos + 3]]) as usize;
            if pkt_len < PACKET_HEADER_SIZE || pos + pkt_len > response.len() {
                break;
            }
            let mut packet = BytesMut::from(&response[pos..pos + pkt_len]);
            let ends_message = packet[1] & 0x01 != 0;
            if ends_message && config.empty_eom_after_response {
                packet[1] &= !0x01;
                let next_id = packet[6].wrapping_add(1);
                packets.push(packet.freeze());
                let eom = Bytes::copy_from_slice(&[
                    PacketType::TabularResult as u8,
                    0x01,
                    0x00,
                    PACKET_HEADER_SIZE as u8,
                    0x00,
                    0x00,
                    next_id,
                    0x00,
                ]);
                match config.empty_eom_delay {
                    Some(delay) => held = Some((eom, delay)),
                    None => packets.push(eom),
                }
            } else {
                packets.push(packet.freeze());
            }
            pos += pkt_len;
        }
        if pos < response.len() {
            packets.push(Bytes::copy_from_slice(&response[pos..]));
        }

        // The split, when configured, chunks what is sent now and the held EOM
        // alike; otherwise each TDS packet gets one SMP DATA frame, as SQL
        // Server's SMUX sends them.
        let chunk_size = config.split_smp_data_chunk_size.filter(|&c| c > 0);
        let frames = |bytes: &[u8]| -> Vec<Bytes> {
            bytes
                .chunks(chunk_size.unwrap_or(bytes.len().max(1)))
                .map(Bytes::copy_from_slice)
                .collect()
        };
        match chunk_size {
            Some(_) => self.pending_sends.extend(frames(&packets.concat())),
            None => self.pending_sends.extend(packets),
        }
        if let Some((eom, delay)) = held {
            self.held_eom = Some((frames(&eom), tokio::time::Instant::now() + delay));
        }
    }
}

/// A part of a response that a request's task produced. The loop applies it
/// only while that request is still its session's request in flight: an
/// ATTENTION or `FIN` ends the request, and a reopened SID is a new session.
struct CompletedResponse {
    sid: u16,
    /// The [`InFlight::request`] that produced it.
    request: u64,
    response: BytesMut,
    after: AfterResponse,
    /// Not the response's last part: its request stays in flight.
    partial: bool,
}

/// What the server does once a response is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterResponse {
    Nothing,
    /// Closes the response's session with `FIN` (`MC-SMP 3.1.5.1.3`).
    FinSession,
    /// Closes the connection once the response, held EOM included, is sent.
    CloseConnection,
}

/// Runs the post-login server-side `[MC-SMP]` multiplexing loop over `socket`.
///
/// Updates `details`, `tx_headers`, and `tm_requests` and notifies `on_update`
/// after each client frame it accepts.
#[allow(clippy::too_many_arguments)]
pub async fn run_smp_connection<S, F, Fut>(
    socket: S,
    query_registry: Arc<Mutex<QueryRegistry>>,
    config: SmpMockConfig,
    details: &mut SmpConnectionDetails,
    tx_headers: &mut Vec<(u64, u32)>,
    tm_requests: &mut Vec<(u16, Option<u8>)>,
    on_update: F,
) -> Result<(), ProtocolError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut(&SmpConnectionDetails, &[(u64, u32)], &[(u16, Option<u8>)]) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let result = serve_smp_connection(
        socket,
        query_registry,
        config,
        details,
        tx_headers,
        tm_requests,
        on_update,
    )
    .await;
    // Every protocol error is a client's violation and closes the connection,
    // so recording them here keeps `protocol_violations` complete.
    if let Err(ProtocolError::Protocol(message)) = &result {
        warn!("Mock SMP: {message}");
        details.protocol_violations.push(message.clone());
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn serve_smp_connection<S, F, Fut>(
    socket: S,
    query_registry: Arc<Mutex<QueryRegistry>>,
    config: SmpMockConfig,
    details: &mut SmpConnectionDetails,
    tx_headers: &mut Vec<(u64, u32)>,
    tm_requests: &mut Vec<(u16, Option<u8>)>,
    mut on_update: F,
) -> Result<(), ProtocolError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut(&SmpConnectionDetails, &[(u64, u32)], &[(u16, Option<u8>)]) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (mut reader, mut writer) = tokio::io::split(socket);
    let mut sessions: HashMap<u16, ServerSmpSession> = HashMap::new();
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<CompletedResponse>();
    let mut read_buf = BytesMut::with_capacity(8192);
    let mut stall_release: Option<tokio::time::Instant> = None;
    let mut stall_released = false;
    // One past the highest SID opened so far: SQL Server accepts a SYN for this SID
    // or for a closed lower one, and closes the connection on any SID above it.
    let mut next_new_sid: u32 = 0;
    let mut prepared = PreparedPlans::default();

    loop {
        let now = tokio::time::Instant::now();
        for session in sessions.values_mut() {
            session.release_held_eom(now);
        }
        // Flush any outbound SMP frames whose send window is currently open.
        flush_all_outbound(
            &mut writer,
            &mut sessions,
            stalled_sid(&config, stall_released),
        )
        .await?;
        if sessions
            .values()
            .any(|session| session.closes_connection && !session.has_unsent_output())
        {
            break;
        }
        // MS-TDS 3.3.5.9: a request queued behind its session's previous one
        // runs once that one's response is complete.
        let ready: Vec<u16> = sessions
            .values()
            .filter(|session| {
                session.request_queued && !session.fin_sent && !session.request_pending()
            })
            .map(|session| session.sid)
            .collect();
        if !ready.is_empty() {
            for sid in ready {
                let requests_pending_elsewhere = sessions
                    .iter()
                    .any(|(&other_sid, other)| other_sid != sid && other.request_pending());
                let session = sessions.get_mut(&sid).expect("a ready session");
                process_session_tds_packets(
                    session,
                    &query_registry,
                    &config,
                    &resp_tx,
                    details,
                    tx_headers,
                    tm_requests,
                    &mut prepared,
                    requests_pending_elsewhere,
                )
                .await?;
            }
            on_update(details, tx_headers, tm_requests).await;
            continue;
        }

        let release_at = stall_release;
        let held_until = sessions
            .values()
            .filter_map(|session| session.held_eom.as_ref().map(|&(_, at)| at))
            .min();
        tokio::select! {
            () = async {
                match held_until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
            () = async {
                match release_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                stall_release = None;
                stall_released = true;
                // Nothing follows a session's FIN, an ACK included: a peer in FIN
                // RECEIVED SHOULD close the connection on one (MC-SMP 3.1.5.1.2).
                for session in sessions.values_mut().filter(|session| !session.fin_sent) {
                    if session.high_water_for_recv != session.last_high_water_for_recv {
                        session.last_high_water_for_recv = session.high_water_for_recv;
                        let ack = SmpHeader::ack(
                            session.sid,
                            session.seq_num_for_send,
                            session.high_water_for_recv,
                        );
                        write_smp_frame(&mut writer, ack, &[]).await?;
                    }
                }
            }
            read_res = reader.read_buf(&mut read_buf) => {
                let n = read_res?;
                if n == 0 {
                    debug!("SMP client closed connection");
                    break;
                }
                while read_buf.len() >= SMP_HEADER_SIZE {
                    let raw_hdr: [u8; SMP_HEADER_SIZE] = read_buf[..SMP_HEADER_SIZE]
                        .try_into()
                        .expect("16 bytes");
                    let header = SmpHeader::decode(&raw_hdr)?;
                    let total_len = header.length as usize;
                    if read_buf.len() < total_len {
                        break;
                    }
                    let frame = read_buf.split_to(total_len);
                    let payload = &frame[SMP_HEADER_SIZE..];

                    match header.flags {
                        SmpFlags::Syn => {
                            if sessions.contains_key(&header.sid) {
                                return Err(ProtocolError::Protocol(format!(
                                    "Duplicate SMP SYN for active SID {}",
                                    header.sid
                                )));
                            }
                            // MC-SMP 3.3.2.2 asks only for a unique SID; SQL Server also
                            // closes the connection on a SYN that skips past the next new SID.
                            let sid = u32::from(header.sid);
                            if sid > next_new_sid {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP SYN for SID {sid} skips ahead of the next new SID \
                                     {next_new_sid}"
                                )));
                            }
                            if sid == next_new_sid {
                                next_new_sid += 1;
                            }
                            details.smp_syn_count += 1;
                            details.opened_sids.push(header.sid);
                            details.syn_windows.push((header.sid, header.wndw));
                            // A SYN's SEQNUM SHOULD be 0 (MC-SMP 2.2.2), and a server
                            // MAY close the connection otherwise (3.2.4.1).
                            if header.seqnum != 0 {
                                details.protocol_violations.push(format!(
                                    "SMP SYN SEQNUM {} on SID {} is not 0 (MC-SMP 2.2.2, 3.2.4.1)",
                                    header.seqnum, header.sid
                                ));
                            }
                            sessions.insert(
                                header.sid,
                                ServerSmpSession::new(header.sid, header.wndw),
                            );
                            on_update(details, tx_headers, tm_requests).await;
                        }
                        SmpFlags::Ack => {
                            let session = sessions.get_mut(&header.sid).ok_or_else(|| {
                                ProtocolError::Protocol(format!(
                                    "SMP ACK for unknown SID {}",
                                    header.sid
                                ))
                            })?;
                            details
                                .client_acks
                                .push((header.sid, header.seqnum, header.wndw));
                            if header.seqnum != session.seq_num_for_recv {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP ACK SEQNUM mismatch on SID {}: expected {}, got {}",
                                    header.sid, session.seq_num_for_recv, header.seqnum
                                )));
                            }
                            if !seq_ge(header.wndw, session.high_water_for_send) {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP ACK WNDW regressed on SID {}",
                                    header.sid
                                )));
                            }
                            session.high_water_for_send = header.wndw;
                            on_update(details, tx_headers, tm_requests).await;
                        }
                        SmpFlags::Fin => {
                            let Some(mut session) = sessions.remove(&header.sid) else {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP FIN for unknown SID {}",
                                    header.sid
                                )));
                            };
                            // MC-SMP 3.1.5.1: a FIN, like every packet on a session, stays
                            // within the window last advertised (2.2.1) and keeps WNDW from
                            // regressing.
                            if !seq_le(header.seqnum, session.last_high_water_for_recv) {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP FIN beyond the advertised window on SID {}: SEQNUM {}, WNDW {}",
                                    header.sid, header.seqnum, session.last_high_water_for_recv
                                )));
                            }
                            if !seq_ge(header.wndw, session.high_water_for_send) {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP FIN WNDW regressed on SID {}",
                                    header.sid
                                )));
                            }
                            // A FIN's SEQNUM SHOULD stay the last DATA's (MC-SMP 2.2.1), and
                            // a server MAY close the connection otherwise (3.1.5.1.3).
                            if header.seqnum != session.seq_num_for_recv {
                                details.protocol_violations.push(format!(
                                    "SMP FIN SEQNUM {} on SID {} is not the last DATA SEQNUM {} \
                                     (MC-SMP 2.2.1, 3.1.5.1.3)",
                                    header.seqnum, header.sid, session.seq_num_for_recv
                                ));
                            }
                            let active =
                                session.request_pending() || session.holds_partial_message();
                            session.abort_in_flight();
                            details.smp_fin_count += 1;
                            details.fin_sids.push(header.sid);
                            if active {
                                details.fins_on_active_requests.push(header.sid);
                            }
                            // Publish before writing the FIN reply so a caller reading telemetry
                            // right after the FIN handshake sees the FIN counts and any FIN-time
                            // violation (is_transport_closed stays the documented teardown wait).
                            on_update(details, tx_headers, tm_requests).await;
                            // MC-SMP 3.1.5.1.3: FIN in FIN SENT closes the session; FIN in
                            // ESTABLISHED moves to FIN RECEIVED, and closing from there
                            // sends our FIN (3.1.4.4).
                            if !session.fin_sent {
                                let reply = SmpHeader::fin(
                                    session.sid,
                                    session.seq_num_for_send,
                                    session.high_water_for_recv,
                                );
                                write_smp_frame(&mut writer, reply, &[]).await?;
                            }
                        }
                        SmpFlags::Data => {
                            // SQL Server refuses COMMIT, ROLLBACK and a BEGIN outside a
                            // transaction while another request of the connection still
                            // runs or has output it cannot send.
                            let requests_pending_elsewhere =
                                sessions.iter().any(|(&sid, other)| {
                                    sid != header.sid && other.request_pending()
                                });
                            let session = sessions.get_mut(&header.sid).ok_or_else(|| {
                                ProtocolError::Protocol(format!(
                                    "SMP DATA for unknown SID {}",
                                    header.sid
                                ))
                            })?;
                            // DATA SEQNUMs rise by one (MC-SMP 2.2.1) in every state.
                            let expected = session.seq_num_for_recv.wrapping_add(1);
                            if header.seqnum != expected {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP DATA SEQNUM error on SID {}: expected {expected}, got {}",
                                    header.sid, header.seqnum
                                )));
                            }
                            // MC-SMP 3.1.5.2: a sender stays within the last WNDW the
                            // receiver advertised, not the receiver's current high water.
                            if !seq_le(header.seqnum, session.last_high_water_for_recv) {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP DATA beyond the advertised window on SID {}: SEQNUM {}, WNDW {}",
                                    header.sid, header.seqnum, session.last_high_water_for_recv
                                )));
                            }
                            if !seq_ge(header.wndw, session.high_water_for_send) {
                                return Err(ProtocolError::Protocol(format!(
                                    "SMP DATA WNDW regressed on SID {}",
                                    header.sid
                                )));
                            }
                            session.seq_num_for_recv = header.seqnum;
                            session.high_water_for_send = header.wndw;
                            // MC-SMP 3.1.5.1.1: DATA in FIN SENT is ignored, once it has
                            // passed the checks every packet gets (3.1.5.1) and moved the
                            // sequence and window the session tracks (3.1.5.2).
                            if session.fin_sent {
                                continue;
                            }
                            session.tds_buffer.extend_from_slice(payload);

                            // Higher layer immediately consumes the DATA frame into TDS buffer;
                            // advance receive window and send delayed ACK every 2 frames unless stalled.
                            session.high_water_for_recv = session.high_water_for_recv.wrapping_add(1);
                            let stall =
                                config.stall_ack_on_sid == Some(header.sid) && !stall_released;
                            if stall
                                && stall_release.is_none()
                                && let Some(after) = config.stall_ack_release_after
                            {
                                stall_release = Some(tokio::time::Instant::now() + after);
                            }
                            if !stall
                                && session
                                    .high_water_for_recv
                                    .wrapping_sub(session.last_high_water_for_recv)
                                    >= 2
                            {
                                session.last_high_water_for_recv = session.high_water_for_recv;
                                let ack = SmpHeader::ack(
                                    session.sid,
                                    session.seq_num_for_send,
                                    session.high_water_for_recv,
                                );
                                write_smp_frame(&mut writer, ack, &[]).await?;
                            }

                            // Process any complete TDS messages accumulated on this SID.
                            process_session_tds_packets(
                                session,
                                &query_registry,
                                &config,
                                &resp_tx,
                                details,
                                tx_headers,
                                tm_requests,
                                &mut prepared,
                                requests_pending_elsewhere,
                            )
                            .await?;
                            on_update(details, tx_headers, tm_requests).await;
                        }
                    }
                    flush_all_outbound(&mut writer, &mut sessions, stalled_sid(&config, stall_released)).await?;
                }
            }
            Some(completed) = resp_rx.recv() => {
                // The client reads up to an ATTENTION's acknowledgment (MS-TDS
                // 2.2.1.7), so a completion of the request it ended would land
                // in the next request's response.
                let current = sessions.get_mut(&completed.sid).filter(|session| {
                    session
                        .in_flight
                        .as_ref()
                        .is_some_and(|in_flight| in_flight.request == completed.request)
                });
                if let Some(session) = current {
                    if completed.partial {
                        // A response's first part leads with its reset acknowledgment.
                        if let Some(in_flight) = session.in_flight.as_mut() {
                            in_flight.reset_ack_owed = false;
                        }
                        session.enqueue_tds_response(completed.response, &config);
                    } else {
                        session.in_flight = None;
                        session.finish_response(completed.response, completed.after, &config);
                    }
                }
                flush_all_outbound(&mut writer, &mut sessions, stalled_sid(&config, stall_released)).await?;
            }
        }
    }
    Ok(())
}

/// The SID whose receive window the mock currently withholds, if any.
fn stalled_sid(config: &SmpMockConfig, stall_released: bool) -> Option<u16> {
    config.stall_ack_on_sid.filter(|_| !stall_released)
}

async fn flush_all_outbound<W: AsyncWrite + Unpin>(
    writer: &mut W,
    sessions: &mut HashMap<u16, ServerSmpSession>,
    stalled: Option<u16>,
) -> Result<(), ProtocolError> {
    let mut sids: Vec<u16> = sessions.keys().copied().collect();
    sids.sort_unstable();
    for sid in sids {
        let Some(session) = sessions.get_mut(&sid) else {
            continue;
        };
        while !session.pending_sends.is_empty()
            && seq_lt(session.seq_num_for_send, session.high_water_for_send)
        {
            let Some(payload) = session.pending_sends.pop_front() else {
                break;
            };
            session.seq_num_for_send = session.seq_num_for_send.wrapping_add(1);
            // Every packet's WNDW grants credit (MC-SMP 2.2.1), so a stalled
            // session keeps advertising the window it last granted.
            if stalled != Some(sid) {
                session.last_high_water_for_recv = session.high_water_for_recv;
            }
            let hdr = SmpHeader::data(
                session.sid,
                payload.len(),
                session.seq_num_for_send,
                session.last_high_water_for_recv,
            );
            write_smp_frame(writer, hdr, &payload).await?;
        }
        // Whatever the session still owes goes out before its FIN, a held last
        // packet or an ATTENTION's acknowledgment still in flight included: a
        // peer receiving DATA, or a second FIN, after a FIN SHOULD close the
        // connection (MC-SMP 3.1.5.1.1, 3.1.5.1.3).
        if session.pending_server_fin && !session.request_pending() {
            session.pending_server_fin = false;
            session.fin_sent = true;
            // A FIN's WNDW grants credit like any packet's (MC-SMP 2.2.1), so it is
            // stamped, and remembered, as DATA's is.
            if stalled != Some(sid) {
                session.last_high_water_for_recv = session.high_water_for_recv;
            }
            let fin = SmpHeader::fin(
                session.sid,
                session.seq_num_for_send,
                session.last_high_water_for_recv,
            );
            write_smp_frame(writer, fin, &[]).await?;
        }
    }
    Ok(())
}

async fn write_smp_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: SmpHeader,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    writer.write_all(&raw).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Whether the TDS version a LOGINACK names requires a client packet that does
/// not end its request to have the negotiated size: from TDS 7.3 on (MS-TDS
/// 2.2.3.1.3). LOGINACK names TDS 7.0 to 7.2 with a leading byte of 0x07, 0x71
/// or 0x72 (MS-TDS 2.2.7.14).
fn requires_full_packets(login_ack_tds_version: u32) -> bool {
    !matches!(login_ack_tds_version >> 24, 0x07 | 0x71 | 0x72)
}

#[allow(clippy::too_many_arguments)]
async fn process_session_tds_packets(
    session: &mut ServerSmpSession,
    query_registry: &Arc<Mutex<QueryRegistry>>,
    config: &SmpMockConfig,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    details: &mut SmpConnectionDetails,
    tx_headers: &mut Vec<(u64, u32)>,
    tm_requests: &mut Vec<(u16, Option<u8>)>,
    prepared: &mut PreparedPlans,
    requests_pending_elsewhere: bool,
) -> Result<(), ProtocolError> {
    while session.tds_buffer.len() >= PACKET_HEADER_SIZE {
        let header = match PacketHeader::parse(&mut &session.tds_buffer[..]) {
            Ok(h) => h,
            Err(err) => {
                return Err(ProtocolError::Protocol(format!(
                    "Unsupported TDS packet on SID {}: {err}",
                    session.sid
                )));
            }
        };
        let length = usize::from(header.length);
        if session.tds_buffer.len() < length {
            break;
        }
        // Until a response ends, only an ATTENTION may follow its request
        // (MS-TDS 3.2.5.8). A server queues a request sent sooner and runs it
        // once that response is complete (MS-TDS 3.3.5.9), so the request
        // stays in `tds_buffer` until then, and so does what follows it.
        if session.pending_batch.is_empty()
            && matches!(
                header.packet_type,
                PacketType::SqlBatch
                    | PacketType::RpcRequest
                    | PacketType::BulkLoad
                    | PacketType::TransactionManager
            )
            && session.request_pending()
        {
            if !session.request_queued {
                session.request_queued = true;
                details.protocol_violations.push(format!(
                    "{:?} on SID {} before the response to its previous request ended \
                     (MS-TDS 3.2.5.8); queued (MS-TDS 3.3.5.9)",
                    header.packet_type, session.sid
                ));
            }
            break;
        }
        session.request_queued = false;
        let packet_data = session.tds_buffer.split_to(length);
        let packet_type = header.packet_type;
        let first_of_message = session.pending_batch.is_empty();
        details.tds_packets.push(SmpTdsPacketRecord {
            sid: session.sid,
            packet_type: packet_type as u8,
            status: header.status.bits(),
            length: header.length,
            transaction_descriptor: if first_of_message
                && matches!(
                    packet_type,
                    PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
                ) {
                parse_transaction_descriptor_header(&packet_data[PACKET_HEADER_SIZE..])
            } else {
                None
            },
        });

        if !first_of_message && session.pending_batch[0] != packet_type as u8 {
            // MS-TDS 2.2.1.7: a request that is not completely sent must be ended
            // with EOM | IGNORE; an attention may only follow a complete request.
            let message = if packet_type == PacketType::Attention {
                format!(
                    "ATTENTION on SID {} in the middle of a request message (MS-TDS 2.2.1.7)",
                    session.sid
                )
            } else {
                format!(
                    "{packet_type:?} packet on SID {} in the middle of a 0x{:02x} message",
                    session.sid, session.pending_batch[0]
                )
            };
            return Err(ProtocolError::Protocol(message));
        }

        // MS-TDS 2.2.3.1.2 constrains the Status a client sends. SQL Server's
        // reaction to a breach is unverified, so the mock records it and answers
        // as before; the unused bits it ignores, as the section requires.
        let status = header.status;
        let resets = status.is_reset_connection() || status.is_reset_connection_skip_tran();
        let mut breaches = Vec::new();
        if status.is_ignore() && !status.is_end_of_message() {
            breaches.push("sets IGNORE without EOM");
        }
        if status.is_reset_connection() && status.is_reset_connection_skip_tran() {
            breaches.push("sets both RESETCONNECTION and RESETCONNECTIONSKIPTRAN");
        }
        if resets && !first_of_message {
            breaches.push("sets a reset bit but does not start its message");
        } else if resets
            && !matches!(
                packet_type,
                PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
            )
        {
            breaches.push(
                "sets a reset bit, which only a batch, RPC or transaction manager request carries",
            );
        }
        for breach in breaches {
            details.protocol_violations.push(format!(
                "{packet_type:?} packet on SID {} {breach} (MS-TDS 2.2.3.1.2)",
                session.sid
            ));
        }

        if first_of_message && resets {
            session.current_message_reset = true;
            details.reset_connection_count += 1;
        }

        if matches!(
            packet_type,
            PacketType::SqlBatch
                | PacketType::RpcRequest
                | PacketType::BulkLoad
                | PacketType::TransactionManager
        ) {
            if header.status.is_ignore() {
                session.pending_batch.clear();
                session.current_message_reset = false;
                let done = build_done_token_with_status(0x0002, 0);
                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                let mut pkt = BytesMut::with_capacity(total as usize);
                PacketHeader::new(PacketType::TabularResult, total, 1).write(&mut pkt);
                pkt.extend_from_slice(&done);
                session.finish_response(pkt, AfterResponse::Nothing, config);
                continue;
            }
            if !header.status.is_end_of_message() {
                if first_of_message {
                    session.short_packet_recorded = false;
                }
                // From TDS 7.3 on, a client packet that does not end its
                // request has the negotiated packet size (MS-TDS 2.2.3.1.3).
                // SQL Server's reaction is unverified, so the mock reassembles
                // the request as before and only records the violation.
                if length != MAX_PACKET_SIZE
                    && !session.short_packet_recorded
                    && requires_full_packets(config.login_ack_tds_version)
                {
                    session.short_packet_recorded = true;
                    details.protocol_violations.push(format!(
                        "{packet_type:?} packet of {length} bytes on SID {} does not end its \
                         message but is shorter than the {MAX_PACKET_SIZE}-byte packet size \
                         (MS-TDS 2.2.3.1.3)",
                        session.sid
                    ));
                }
                if session.pending_batch.is_empty() {
                    session.pending_batch.extend_from_slice(&packet_data);
                } else {
                    session
                        .pending_batch
                        .extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
                }
                continue;
            }
        }

        let full_packet = if !session.pending_batch.is_empty() {
            let mut merged = std::mem::take(&mut session.pending_batch);
            merged.extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
            merged
        } else {
            packet_data
        };
        let wants_reset_ack =
            std::mem::take(&mut session.current_message_reset) && !config.omit_reset_connection_ack;

        let packet_body = &full_packet[PACKET_HEADER_SIZE..];
        let sid = session.sid;

        // MS-TDS constrains the body of a batch, RPC or transaction manager
        // request (2.2.5.3, 2.2.6.7, 2.2.6.9). Where a rule names the server's
        // reaction, the mock follows it: a request it must reject gets an error,
        // and the server stays logged in (3.3.5.9). Elsewhere SQL Server's
        // reaction is unverified, so the mock records the breach and answers as
        // before.
        if matches!(
            packet_type,
            PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
        ) {
            let check = check_request_body(packet_type, packet_body, config.login_ack_tds_version);
            for breach in check.breaches {
                details
                    .protocol_violations
                    .push(format!("{packet_type:?} message on SID {sid} {breach}"));
            }
            if let Some(rejection) = check.rejection {
                // The reset comes before the request is processed (MS-TDS 2.2.3.1.2).
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    None,
                    build_error_response(rejection),
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
                continue;
            }
        }

        match header.packet_type {
            PacketType::Attention => {
                // An attention signal carries no data (MS-TDS 2.2.3.1.1). SQL
                // Server's reaction to one that does is unverified, so the mock
                // records it and acknowledges the attention as before.
                if !packet_body.is_empty() {
                    details.protocol_violations.push(format!(
                        "Attention packet on SID {sid} carries {} bytes of data, where an \
                         attention signal has none (MS-TDS 2.2.3.1.1)",
                        packet_body.len()
                    ));
                }
                // SQL Server sends the reset acknowledgment of a request it
                // cancels ahead of the DONE_ATTN, however soon the ATTENTION
                // follows (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.1.7 /
                // 3.2.5.9).
                let owes_reset_ack = session.abort_in_flight();
                let delay = query_registry
                    .lock()
                    .await
                    .get(ATTENTION_DELAY_KEY)
                    .and_then(|r| r.delay);
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    delay,
                    build_attention_ack_packet(),
                    owes_reset_ack,
                    AfterResponse::Nothing,
                );
            }
            PacketType::SqlBatch => {
                if let Some(h) = parse_transaction_descriptor_header(packet_body) {
                    tx_headers.push(h);
                }
                match parse_sql_batch(packet_body) {
                    Ok(sql) => {
                        let reg = query_registry.lock().await;
                        let database_change = reg.database_change(&sql).map(str::to_string);
                        let language_change = reg.language_change(&sql).map(str::to_string);
                        let update_count = reg.update_count(&sql);
                        let fin_after = reg.fins_session_after(&sql);
                        let closes_after = reg.closes_connection_after(&sql);
                        let lookup = reg.get(&sql).cloned().map(|r| {
                            (
                                r,
                                reg.data_classification(&sql).to_vec(),
                                reg.following_result_sets(&sql).to_vec(),
                                reg.trailing_info(&sql).to_vec(),
                            )
                        });
                        drop(reg);

                        // An update count replaces only the result sets: the
                        // registered delay and close policy still apply.
                        let (delay, mut resp, close_after) = match (update_count, lookup) {
                            (Some(rows), lookup) => (
                                lookup.and_then(|(response, ..)| response.delay),
                                build_update_count_response(rows),
                                closes_after,
                            ),
                            (
                                None,
                                Some((
                                    response_data,
                                    data_classification,
                                    following_result_sets,
                                    trailing_info,
                                )),
                            ) => {
                                let pkt = build_query_results(
                                    &response_data,
                                    &data_classification,
                                    &following_result_sets,
                                    &trailing_info,
                                );
                                (response_data.delay, pkt, closes_after)
                            }
                            (None, None) => {
                                let done = build_done_token(0);
                                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                                let mut pkt = BytesMut::with_capacity(total as usize);
                                PacketHeader::new(PacketType::TabularResult, total, 1)
                                    .write(&mut pkt);
                                pkt.extend_from_slice(&done);
                                (None, pkt, false)
                            }
                        };
                        resp = prepend_env_changes(
                            resp,
                            database_change.as_deref(),
                            language_change.as_deref(),
                        );
                        let after = if close_after {
                            AfterResponse::CloseConnection
                        } else if fin_after {
                            AfterResponse::FinSession
                        } else {
                            AfterResponse::Nothing
                        };
                        dispatch_response(
                            session,
                            resp_tx,
                            config,
                            delay,
                            resp,
                            wants_reset_ack,
                            after,
                        );
                    }
                    Err(err) => {
                        warn!("Mock SMP failed to parse SQL batch on SID {sid}: {err}");
                        // The reset comes before the batch is processed (MS-TDS
                        // 2.2.3.1.2), so a batch that fails to parse acknowledges it too.
                        dispatch_response(
                            session,
                            resp_tx,
                            config,
                            None,
                            build_error_response(&format!("Parse error: {err}")),
                            wants_reset_ack,
                            AfterResponse::Nothing,
                        );
                    }
                }
            }
            PacketType::RpcRequest => {
                if let Some(h) = parse_transaction_descriptor_header(packet_body) {
                    tx_headers.push(h);
                }
                let answer = prepared.answer(packet_body, &*query_registry.lock().await);
                if let Some(call) = answer.call {
                    details.rpc_calls.push((sid, call));
                }
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    answer.delay,
                    answer.response,
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
            }
            PacketType::TransactionManager => {
                let request_type = parse_transaction_manager_request(packet_body).unwrap_or(0);
                let flags = parse_transaction_manager_flags(packet_body);
                tm_requests.push((request_type, flags));
                if requests_pending_elsewhere {
                    details.tm_requests_beside_pending.push(request_type);
                }
                // While another request of the connection is pending, SQL Server
                // 2025 refuses COMMIT and ROLLBACK with 3981, and a BEGIN outside a
                // transaction with 3988, beginning nothing; the MARS transaction
                // descriptor rules (MS-TDS 2.2.5.3.2) do not say.
                let refusal = match request_type {
                    _ if !requests_pending_elsewhere => None,
                    TM_COMMIT_XACT | TM_ROLLBACK_XACT => Some(TerminalError::new(
                        3981,
                        16,
                        "The transaction operation cannot be performed because there are \
                         pending requests working on this transaction.",
                    )),
                    TM_BEGIN_XACT
                        if parse_transaction_descriptor_header(packet_body)
                            .is_some_and(|(descriptor, _)| descriptor == 0) =>
                    {
                        Some(TerminalError::new(
                            3988,
                            16,
                            "New transaction is not allowed because there are other threads \
                             running in the session.",
                        ))
                    }
                    _ => None,
                };
                let answer = answer_transaction_manager_request(
                    &*query_registry.lock().await,
                    request_type,
                    flags,
                    refusal.as_ref(),
                );
                match answer.completion_delay {
                    Some(completion_delay) => dispatch_begun_then_done(
                        session,
                        resp_tx,
                        answer.delay,
                        answer.tokens,
                        wants_reset_ack,
                        completion_delay,
                    ),
                    None => dispatch_response(
                        session,
                        resp_tx,
                        config,
                        answer.delay,
                        frame_message(PacketType::TabularResult, answer.tokens),
                        wants_reset_ack,
                        AfterResponse::Nothing,
                    ),
                }
            }
            PacketType::BulkLoad => {
                // Rows are not stored; a final DONE completes the bulk load.
                let done = build_done_token(0);
                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                let mut pkt = BytesMut::with_capacity(total as usize);
                PacketHeader::new(PacketType::TabularResult, total, 1).write(&mut pkt);
                pkt.extend_from_slice(&done);
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    None,
                    pkt,
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
            }
            other => {
                return Err(ProtocolError::Protocol(format!(
                    "Unexpected {other:?} packet on SMP SID {sid} after login"
                )));
            }
        }
    }
    Ok(())
}

/// Sends `response` now, or once `delay` passes unless an ATTENTION or `FIN`
/// ends its request first. With `reset_ack`, the response leads with the
/// reset acknowledgment, which a delayed request owes until it is sent.
fn dispatch_response(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    config: &SmpMockConfig,
    delay: Option<Duration>,
    response: BytesMut,
    reset_ack: bool,
    after: AfterResponse,
) {
    let response = if reset_ack {
        prepend_reset_connection_ack(response)
    } else {
        response
    };
    let Some(delay) = delay else {
        session.finish_response(response, after, config);
        return;
    };
    let tx = resp_tx.clone();
    let sid = session.sid;
    session.in_flight = Some(InFlight::spawn(reset_ack, |request| async move {
        tokio::time::sleep(delay).await;
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response,
            after,
            partial: false,
        });
    }));
}

/// Sends a BEGIN response's `tokens` (after `delay`) in two parts, as
/// [`TM_BEGIN_COMPLETION_DELAY_KEY`](crate::query_response::TM_BEGIN_COMPLETION_DELAY_KEY)
/// asks: everything before its final DONE in packets without EOM, then the DONE
/// once `completion_delay` passes. The request stays in flight in between, so an
/// ATTENTION then cancels only the DONE: the transaction has begun. With
/// `reset_ack`, the first part leads with the reset acknowledgment, which the
/// request owes until that part is sent.
fn dispatch_begun_then_done(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    delay: Option<Duration>,
    tokens: BytesMut,
    reset_ack: bool,
    completion_delay: Duration,
) {
    let tokens = if reset_ack {
        let mut acked = build_reset_connection_envchange_token();
        acked.extend_from_slice(&tokens);
        acked
    } else {
        tokens
    };
    let split = tokens.len() - build_done_token(0).len();
    let (begun, next_id) = frame_packets(PacketType::TabularResult, &tokens[..split], 1, false);
    let (done, _) = frame_packets(PacketType::TabularResult, &tokens[split..], next_id, true);
    let tx = resp_tx.clone();
    let sid = session.sid;
    session.in_flight = Some(InFlight::spawn(reset_ack, |request| async move {
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response: begun,
            after: AfterResponse::Nothing,
            partial: true,
        });
        tokio::time::sleep(completion_delay).await;
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response: done,
            after: AfterResponse::Nothing,
            partial: false,
        });
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::test_oracle::{message_payload, token_names};
    use crate::query_response::{
        ColumnDefinition, ColumnValue, InfoMessage, QueryResponse, Row, SqlDataType,
        TM_BEGIN_COMPLETION_DELAY_KEY, TM_BEGIN_DELAY_KEY, TM_COMMIT_DELAY_KEY, TM_INFO_KEY,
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

    #[tokio::test]
    async fn bulk_load_message_is_answered_with_done() {
        let (mut client_io, server_task) = spawn_mock(SmpMockConfig::default());
        write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
        let first = tds_packet(0x07, 0x00, b"rows-1");
        let last = tds_packet(0x07, 0x01, b"rows-2");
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
        assert_eq!(body[PACKET_HEADER_SIZE], 0xFD, "DONE token");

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

    /// A COMMIT fails with 3981 while another session's result stalls on the
    /// client's window. The refusal is a transaction manager response like any
    /// other: `TM_INFO_KEY`'s INFO precedes it however long it is, and
    /// `TM_COMMIT_DELAY_KEY` holds it back.
    #[tokio::test]
    async fn commit_while_another_request_has_unsent_output_fails_with_3981() {
        let delay = Duration::from_millis(300);
        for (info, delayed) in [(None, false), (Some("x".repeat(3000)), false), (None, true)] {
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
                if delayed {
                    registry.register(
                        TM_COMMIT_DELAY_KEY,
                        QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
                    );
                }
            }
            let (mut client_io, server_task) = spawn_mock_with(SmpMockConfig::default(), registry);
            write_frame(&mut client_io, SmpHeader::syn(0, 4), &[]).await;
            write_frame(&mut client_io, SmpHeader::syn(1, 4), &[]).await;
            // SID 0's result outgrows the client's window of four frames and stalls.
            let big = build_sql_batch_packet("SELECT BIG");
            write_frame(&mut client_io, SmpHeader::data(0, big.len(), 1, 4), &big).await;

            let commit = tds_packet(
                PacketType::TransactionManager as u8,
                0x01,
                &tm_body(TM_COMMIT_XACT, 0x55),
            );
            let sent = tokio::time::Instant::now();
            write_frame(
                &mut client_io,
                SmpHeader::data(1, commit.len(), 1, 4),
                &commit,
            )
            .await;

            let answer = message_on(&mut client_io, 1).await;
            let waited = sent.elapsed();
            let mut expected = vec!["ERROR 3981", "DONE"];
            if info.is_some() {
                expected.insert(0, "INFO 50010");
            }
            assert_eq!(token_names(&message_payload(&answer)), expected);
            assert!(!delayed || waited >= delay, "answered after {waited:?}");

            drop(client_io);
            let (result, _) = server_task.await.unwrap();
            result.unwrap();
        }
    }

    /// As SQL Server 2025 answers it, a BEGIN outside a transaction fails with
    /// 3988 while another request has unsent output. One inside a transaction
    /// was not measured, so it is answered as usual. Either way
    /// `TM_INFO_KEY`'s INFO comes first.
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
                        QueryResponse::new(
                            vec![ColumnDefinition::new("n", SqlDataType::Int)],
                            rows,
                        ),
                    );
                    if with_info {
                        registry.register(TM_INFO_KEY, tm_info("tm info".to_string()));
                    }
                }
                let (mut client_io, server_task) =
                    spawn_mock_with(SmpMockConfig::default(), registry);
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
                assert_eq!(
                    token_names(&message_payload(&answer)),
                    expected,
                    "descriptor {descriptor:#x}"
                );

                drop(client_io);
                let (result, _) = server_task.await.unwrap();
                result.unwrap();
            }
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

    /// The next frame, or `None` once the mock has closed the connection.
    async fn try_read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Option<(SmpHeader, Vec<u8>)> {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        r.read_exact(&mut raw).await.ok()?;
        let hdr = SmpHeader::decode(&raw).unwrap();
        let mut body = vec![0u8; hdr.payload_len()];
        if !body.is_empty() {
            r.read_exact(&mut body).await.ok()?;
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
    /// (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.1.7 / 3.2.5.9). An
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
        let held =
            || QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(30));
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
                    }
                    seq += 1;
                    let hdr = SmpHeader::data(0, attention.len(), seq, wndw);
                    write_frame(&mut client_io, hdr, &attention).await;
                }
                let mut wire = Vec::new();
                let messages = expected.iter().filter(|(_, done)| done.is_some()).count();
                read_messages(&mut client_io, seq, &mut wndw, &mut wire, messages).await;
                parts.extend(message_payloads(&wire));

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
            let mut then = frame_bytes(SmpHeader::fin(0, 1, 4), &[]);
            if !closes_connection {
                then.extend(frame_bytes(SmpHeader::syn(0, 4), &[]));
            }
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
                [(SmpFlags::Fin, None)],
                "{case}: only the mock's FIN follows the client's"
            );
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
                let response = QueryResponse::select_one();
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
                tokio::time::timeout(Duration::from_millis(500), try_read_frame(&mut client_io))
                    .await,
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
                    let case =
                        format!("{query}, split {split:?}, empty EOM {empty_eom}, held {held}");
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
                    assert!(!held || waited >= delay, "{case}: EOM after {waited:?}");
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
                    let response = QueryResponse::select_one();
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
        let (head, tail) =
            long[PACKET_HEADER_SIZE..].split_at(MAX_PACKET_SIZE - PACKET_HEADER_SIZE);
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
            ("BulkLoad", vec![tds_packet(0x07, 0x01, b"rows")]),
        ];
        for (kind, packets) in cases {
            let case = format!("{kind} in {} packets", packets.len());
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            {
                let mut registry = registry.lock().await;
                let delayed = QueryResponse::select_one().with_delay(Duration::from_millis(200));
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
                let delayed = QueryResponse::select_one().with_delay(Duration::from_millis(200));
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
                ["ERROR 3981", "DONE"]
            } else {
                ["ENVCHANGE 9", "DONE"]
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
                                    QueryResponse::select_one()
                                        .with_delay(Duration::from_millis(200)),
                                );
                            }
                            if ack == Ack::Delayed {
                                registry.register(
                                    ATTENTION_DELAY_KEY,
                                    QueryResponse::select_one()
                                        .with_delay(Duration::from_millis(300)),
                                );
                            }
                            if trigger == Trigger::Registry {
                                registry.fin_session_after("SELECT 1");
                            }
                        }
                        let config = SmpMockConfig {
                            server_fin_after_response_on_sid: (trigger == Trigger::Config)
                                .then_some(0),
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
                vec![message(0x07, b"rows", &[2])],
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
        let rule = |kind: &str, breach: &str| {
            format!("{kind} packet on SID 0 {breach} (MS-TDS 2.2.3.1.2)")
        };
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
                one(0x07, 0x09, b"rows"),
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
    /// error, as 2.2.5.3.3 requires; for the other breaches SQL Server's
    /// reaction is unverified, so the mock records each one and answers as
    /// before. Rows pair breaches, so one cannot mask another. A lone surrogate
    /// is text, not wire structure, and Microsoft.Data.SqlClient sends an
    /// OutstandingRequestCount above 1 under MARS
    /// (docs/protocols/spec-ambiguities.md), so neither is recorded.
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
        let text =
            |sql: &str| -> Vec<u8> { sql.encode_utf16().flat_map(u16::to_le_bytes).collect() };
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
                tm(std(), &[9, 0, 1, b'x']),
                done.clone(),
                vec![],
            ),
            // Only a batch's body after ALL_HEADERS is UTF-16 text.
            (
                "RPC, odd-length parameter data",
                TDS_7_4,
                0x03,
                [rpc(std()), vec![0]].concat(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
                done.clone(),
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
            read_messages(&mut client_io, 1, &mut wndw, &mut wire, 1).await;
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
}
