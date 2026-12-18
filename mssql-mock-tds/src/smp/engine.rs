// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` server session state machine, framing loop, and outbound scheduler.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio::task::AbortHandle;
use tracing::{debug, warn};

use crate::prepared::PreparedPlans;
use crate::protocol::{PACKET_HEADER_SIZE, PacketType, ProtocolError, debug_assert_packets_fit};
use crate::query_response::QueryRegistry;

use super::codec::{
    INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpConnectionDetails, SmpFlags, SmpHeader, SmpMockConfig,
    seq_ge, seq_le, seq_lt,
};
use super::dispatch::process_session_tds_packets;

pub(super) struct ServerSmpSession {
    pub(super) sid: u16,
    pub(super) seq_num_for_send: u32,
    pub(super) high_water_for_send: u32,
    pub(super) seq_num_for_recv: u32,
    pub(super) high_water_for_recv: u32,
    pub(super) last_high_water_for_recv: u32,
    /// Outbound SMP DATA payloads queued waiting for client `WNDW` to open.
    pub(super) pending_sends: VecDeque<Bytes>,
    /// True if server should emit `FIN` once `pending_sends` finishes draining.
    pub(super) pending_server_fin: bool,
    /// Incoming TDS stream buffer for this SID.
    pub(super) tds_buffer: BytesMut,
    /// Multi-packet TDS message accumulator for this SID.
    pub(super) pending_batch: BytesMut,
    /// True if the first packet of the current message carried RESETCONNECTION / SKIPTRAN.
    pub(super) current_message_reset: bool,
    /// The response a task is producing for this session's request, if any.
    pub(super) in_flight: Option<InFlight>,
    /// The server sent `FIN`: the session is in FIN SENT (`MC-SMP 3.1.1.2`).
    pub(super) fin_sent: bool,
    /// A request at the front of `tds_buffer` waits for the response to the
    /// one before it, and its violation is recorded.
    pub(super) request_queued: bool,
    /// A packet of the current request message was shorter than the packet
    /// size without ending the message, and its violation is recorded.
    pub(super) short_packet_recorded: bool,
    /// A response's last packet, as the frames it goes out in, held until the
    /// instant, per `empty_eom_delay`, together with its TDS packet ID.
    pub(super) held_eom: Option<(Vec<Bytes>, tokio::time::Instant, u8)>,
    /// The connection closes once this session's output is sent.
    pub(super) closes_connection: bool,
}

/// A response a spawned task produces for a session's current request.
pub(super) struct InFlight {
    /// Tags the task's completions, so the loop can drop those that arrive
    /// after an ATTENTION or a `FIN` ended the request.
    pub(super) request: u64,
    pub(super) task: AbortHandle,
    /// The request's reset acknowledgment has not gone out yet, so an
    /// ATTENTION that ends the request sends it.
    pub(super) reset_ack_owed: bool,
    /// Next TDS packet ID to continue from if an ATTENTION interrupts after
    /// non-EOM packet(s) have already been enqueued for this response.
    pub(super) next_packet_id: u8,
}

impl InFlight {
    /// Spawns the task `produce` returns for a new request id, preserving
    /// `next_packet_id` across replacement tasks (such as repeated `Attention`
    /// acknowledgments for an unfinished message).
    pub(super) fn spawn<F>(
        reset_ack_owed: bool,
        next_packet_id: u8,
        produce: impl FnOnce(u64) -> F,
    ) -> Self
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
            next_packet_id,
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
    pub(super) fn request_pending(&self) -> bool {
        self.in_flight.is_some() || self.has_unsent_output()
    }

    /// Whether output waits for the client's window or for its held EOM.
    pub(super) fn has_unsent_output(&self) -> bool {
        !self.pending_sends.is_empty() || self.held_eom.is_some()
    }

    /// Ends the request in flight, so its task's completions are dropped, and
    /// returns `(reset_ack_owed, next_packet_id)`.
    pub(super) fn abort_in_flight(&mut self) -> (bool, u8) {
        self.in_flight.take().map_or((false, 1), |in_flight| {
            (in_flight.reset_ack_owed, in_flight.next_packet_id)
        })
    }

    /// Queues a request's final response and what follows it.
    pub(super) fn finish_response(
        &mut self,
        mut response: BytesMut,
        after: AfterResponse,
        continues_held_eom: bool,
        config: &SmpMockConfig,
    ) {
        if continues_held_eom && let Some(&(_, _, held_id)) = self.held_eom.as_ref() {
            renumber_packets(&mut response, held_id);
        }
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
    pub(super) fn holds_partial_message(&self) -> bool {
        !self.pending_batch.is_empty() || !self.tds_buffer.is_empty()
    }

    /// Queues a held last packet once its time has come.
    pub(super) fn release_held_eom(&mut self, now: tokio::time::Instant) {
        if self.held_eom.as_ref().is_some_and(|&(_, at, _)| at <= now)
            && let Some((eom, _, _)) = self.held_eom.take()
        {
            self.pending_sends.extend(eom);
        }
    }

    pub(super) fn enqueue_tds_response(&mut self, response: BytesMut, config: &SmpMockConfig) {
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
                    Some(delay) => held = Some((eom, delay, next_id)),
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
        if let Some((eom, delay, next_id)) = held {
            self.held_eom = Some((frames(&eom), tokio::time::Instant::now() + delay, next_id));
        }
    }
}

/// A part of a response that a request's task produced. The loop applies it
/// only while that request is still its session's request in flight: an
/// ATTENTION or `FIN` ends the request, and a reopened SID is a new session.
pub(super) struct CompletedResponse {
    pub(super) sid: u16,
    /// The [`InFlight::request`] that produced it.
    pub(super) request: u64,
    pub(super) response: BytesMut,
    pub(super) after: AfterResponse,
    /// Not the response's last part: its request stays in flight.
    pub(super) partial: bool,
    /// Next TDS packet ID following `response` when `partial` is true.
    pub(super) next_packet_id: u8,
    /// True for an `Attention` acknowledgment starting at packet ID 1, so if a
    /// held empty EOM is still unreleased when this completion is applied, it
    /// continues that unfinished message's packet ID sequence instead of
    /// restarting at 1.
    pub(super) continues_held_eom: bool,
}

fn renumber_packets(wire: &mut [u8], mut id: u8) {
    let mut pos = 0usize;
    while pos + PACKET_HEADER_SIZE <= wire.len() {
        let pkt_len = u16::from_be_bytes([wire[pos + 2], wire[pos + 3]]) as usize;
        if pkt_len < PACKET_HEADER_SIZE || pos + pkt_len > wire.len() {
            break;
        }
        wire[pos + 6] = id;
        id = id.wrapping_add(1);
        pos += pkt_len;
    }
}

fn ready_to_close(sessions: &HashMap<u16, ServerSmpSession>) -> bool {
    sessions
        .values()
        .any(|session| session.closes_connection && !session.has_unsent_output())
}

/// What the server does once a response is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterResponse {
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
pub(crate) async fn run_smp_connection<S, F, Fut>(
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

    'conn: loop {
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
        if ready_to_close(&sessions) {
            break 'conn;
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
            .filter_map(|session| session.held_eom.as_ref().map(|&(_, at, _)| at))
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
                    if !read_buf.is_empty() {
                        return Err(ProtocolError::Protocol(format!(
                            "Truncated SMP frame on EOF ({} trailing bytes)",
                            read_buf.len()
                        )));
                    }
                    debug!("SMP client closed connection");
                    break 'conn;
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
                    if ready_to_close(&sessions) {
                        break 'conn;
                    }
                }
            }
            Some(completed) = resp_rx.recv() => {
                // Release any held EOM whose timer has already expired before
                // deciding whether a delayed ATTENTION ack continues that
                // unfinished message or starts a fresh one.
                let now = tokio::time::Instant::now();
                for session in sessions.values_mut() {
                    session.release_held_eom(now);
                }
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
                            in_flight.next_packet_id = completed.next_packet_id;
                        }
                        session.enqueue_tds_response(completed.response, &config);
                    } else {
                        session.in_flight = None;
                        session.finish_response(
                            completed.response,
                            completed.after,
                            completed.continues_held_eom,
                            &config,
                        );
                    }
                }
                flush_all_outbound(&mut writer, &mut sessions, stalled_sid(&config, stall_released)).await?;
                if ready_to_close(&sessions) {
                    break 'conn;
                }
            }
        }
    }
    Ok(())
}

/// The SID whose receive window the mock currently withholds, if any.
pub(super) fn stalled_sid(config: &SmpMockConfig, stall_released: bool) -> Option<u16> {
    config.stall_ack_on_sid.filter(|_| !stall_released)
}

async fn flush_all_outbound<W: AsyncWrite + Unpin>(
    writer: &mut W,
    sessions: &mut HashMap<u16, ServerSmpSession>,
    stalled: Option<u16>,
) -> Result<(), ProtocolError> {
    let mut sids: Vec<u16> = sessions.keys().copied().collect();
    // Flush connection-closing sessions first so once a closing response
    // finishes draining, no other session's queued output is written after it.
    sids.sort_by_key(|&sid| (!sessions[&sid].closes_connection, sid));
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
        if session.closes_connection && !session.has_unsent_output() {
            return Ok(());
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

pub(super) async fn write_smp_frame<W: AsyncWrite + Unpin>(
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
