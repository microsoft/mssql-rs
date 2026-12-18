// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` server session state machine, framing loop, and outbound scheduler.

use std::collections::{HashMap, HashSet, VecDeque};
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

#[derive(Default)]
pub(super) struct ServerSmpSession {
    pub(super) sid: u16,
    pub(super) seq_num_for_send: u32,
    pub(super) high_water_for_send: u32,
    pub(super) seq_num_for_recv: u32,
    pub(super) high_water_for_recv: u32,
    pub(super) last_high_water_for_recv: u32,
    pub(super) pending_sends: VecDeque<Bytes>,
    pub(super) pending_server_fin: bool,
    pub(super) tds_buffer: BytesMut,
    pub(super) pending_batch: BytesMut,
    pub(super) current_message_reset: bool,
    pub(super) in_flight: Option<InFlight>,
    /// Server sent `FIN`: session is in FIN SENT (`MC-SMP 3.1.1.2`).
    pub(super) fin_sent: bool,
    pub(super) request_queued: bool,
    pub(super) short_packet_recorded: bool,
    /// Held empty-EOM frames, release deadline, and TDS packet ID (`empty_eom_delay`).
    pub(super) held_eom: Option<(Vec<Bytes>, tokio::time::Instant, u8)>,
    pub(super) closes_connection: bool,
}

pub(super) struct InFlight {
    pub(super) request: u64,
    pub(super) task: AbortHandle,
    pub(super) reset_ack_owed: bool,
    pub(super) next_packet_id: u8,
}

impl InFlight {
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

/// Abort in-flight response tasks on cancellation, session FIN, or connection close.
impl Drop for InFlight {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ServerSmpSession {
    fn new(sid: u16, initial_peer_wndw: u32) -> Self {
        Self {
            sid,
            high_water_for_send: initial_peer_wndw,
            high_water_for_recv: INITIAL_SMP_WINDOW,
            last_high_water_for_recv: INITIAL_SMP_WINDOW,
            tds_buffer: BytesMut::with_capacity(4096),
            ..Self::default()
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

/// Cancellation-safe outbound SMP frame queue polled inside `tokio::select!`
/// so backpressured transport writes never stall incoming frame reads.
#[derive(Default)]
struct OutQueue {
    frames: VecDeque<(Option<u16>, Bytes)>,
    /// SIDs whose `DATA` frames were accepted by `poll_write` but not yet flushed.
    unflushed_sids: HashSet<u16>,
    needs_flush: bool,
}

impl OutQueue {
    fn push(&mut self, data_sid: Option<u16>, header: SmpHeader, payload: &[u8]) {
        let mut buf = BytesMut::with_capacity(SMP_HEADER_SIZE + payload.len());
        let mut raw = [0u8; SMP_HEADER_SIZE];
        header.encode(&mut raw);
        buf.extend_from_slice(&raw);
        buf.extend_from_slice(payload);
        self.frames.push_back((data_sid, buf.freeze()));
        self.needs_flush = true;
    }
    fn has_pending(&self) -> bool {
        !self.frames.is_empty() || self.needs_flush
    }
    fn has_data_for(&self, sid: u16) -> bool {
        self.unflushed_sids.contains(&sid) || self.frames.iter().any(|&(s, _)| s == Some(sid))
    }
    fn clear_data_sid(&mut self, sid: u16) {
        self.unflushed_sids.remove(&sid);
        for (s, _) in &mut self.frames {
            if *s == Some(sid) {
                *s = None;
            }
        }
    }
    async fn step<W: AsyncWrite + Unpin>(&mut self, writer: &mut W) -> Result<(), ProtocolError> {
        if let Some((_, front)) = self.frames.front_mut() {
            let n = writer.write_buf(front).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write SMP frame",
                )
                .into());
            }
            if front.is_empty()
                && let Some((Some(sid), _)) = self.frames.pop_front()
            {
                self.unflushed_sids.insert(sid);
            }
        } else if self.needs_flush {
            writer.flush().await?;
            self.needs_flush = false;
            self.unflushed_sids.clear();
        }
        Ok(())
    }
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
    mut on_update: F,
) -> Result<(), ProtocolError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    F: FnMut(&SmpConnectionDetails, &[(u64, u32)], &[(u16, Option<u8>)]) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let result: Result<(), ProtocolError> = async {
        let (mut reader, mut writer) = tokio::io::split(socket);
        let mut sessions: HashMap<u16, ServerSmpSession> = HashMap::new();
        let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<CompletedResponse>();
        let mut read_buf = BytesMut::with_capacity(8192);
        let mut out = OutQueue::default();
        let mut closing = false;
        let mut peer_eof = false;
        let mut stall_release: Option<tokio::time::Instant> = None;
        let mut stall_released = false;
        // One past the highest SID opened so far: SQL Server accepts a SYN for this SID
        // or for a closed lower one, and closes the connection on any SID above it.
        let mut next_new_sid: u32 = 0;
        let mut prepared = PreparedPlans::default();

        'conn: loop {
            if closing {
                if !out.has_pending() {
                    break 'conn;
                }
                let mut discard = [0u8; 1024];
                tokio::select! {
                    res = out.step(&mut writer) => res?,
                    res = reader.read(&mut discard), if !peer_eof => {
                        if res? == 0 {
                            peer_eof = true;
                        }
                    }
                }
                continue;
            }
            let now = tokio::time::Instant::now();
            for session in sessions.values_mut() {
                session.release_held_eom(now);
            }
            if queue_outbound(
                &mut out,
                &mut sessions,
                stalled_sid(&config, stall_released),
            ) {
                closing = true;
                continue;
            }
            // MS-TDS 3.3.5.9: a request queued behind its session's previous one
            // runs once that one's response is complete.
            let ready: Vec<u16> = sessions
                .values()
                .filter(|s| {
                    s.request_queued
                        && !s.fin_sent
                        && !s.request_pending()
                        && !out.has_data_for(s.sid)
                })
                .map(|s| s.sid)
                .collect();
            if !ready.is_empty() {
                for sid in ready {
                    let requests_pending_elsewhere = sessions.iter().any(|(&other_sid, other)| {
                        other_sid != sid && (other.request_pending() || out.has_data_for(other_sid))
                    });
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
                        false,
                    )
                    .await?;
                }
                on_update(details, tx_headers, tm_requests).await;
                continue;
            }

            let release_at = stall_release;
            let held_until = sessions
                .values()
                .filter_map(|s| s.held_eom.as_ref().map(|&(_, at, _)| at))
                .min();
            tokio::select! {
                res = out.step(&mut writer), if out.has_pending() => res?,
                () = sleep_opt(held_until) => {}
                () = sleep_opt(release_at) => {
                    stall_release = None;
                    stall_released = true;
                    // Nothing follows a session's FIN, an ACK included (MC-SMP 3.1.5.1.2).
                    for session in sessions.values_mut().filter(|s| !s.fin_sent) {
                        if session.high_water_for_recv != session.last_high_water_for_recv {
                            session.last_high_water_for_recv = session.high_water_for_recv;
                            let ack = SmpHeader::ack(
                                session.sid,
                                session.seq_num_for_send,
                                session.high_water_for_recv,
                            );
                            out.push(None, ack, &[]);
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
                                // closes on a SYN that skips past the next new SID.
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
                                if header.seqnum != session.seq_num_for_recv {
                                    details.protocol_violations.push(format!(
                                        "SMP FIN SEQNUM {} on SID {} is not the last DATA SEQNUM {} \
                                         (MC-SMP 2.2.1, 3.1.5.1.3)",
                                        header.seqnum, header.sid, session.seq_num_for_recv
                                    ));
                                }
                                let active = session.request_pending()
                                    || session.holds_partial_message()
                                    || out.has_data_for(header.sid);
                                out.clear_data_sid(header.sid);
                                session.abort_in_flight();
                                details.smp_fin_count += 1;
                                details.fin_sids.push(header.sid);
                                if active {
                                    details.fins_on_active_requests.push(header.sid);
                                }
                                // Publish before queuing the FIN reply so telemetry shows the FIN
                                // and any FIN-time violation before the reply hits the wire.
                                on_update(details, tx_headers, tm_requests).await;
                                // MC-SMP 3.1.5.1.3 / 3.1.4.4: echo FIN only outside FIN SENT.
                                if !session.fin_sent {
                                    let reply = SmpHeader::fin(
                                        session.sid,
                                        session.seq_num_for_send,
                                        session.high_water_for_recv,
                                    );
                                    out.push(None, reply, &[]);
                                }
                            }
                            SmpFlags::Data => {
                                let requests_pending_elsewhere =
                                    sessions.iter().any(|(&sid, other)| {
                                        sid != header.sid
                                            && (other.request_pending() || out.has_data_for(sid))
                                    });
                                let session = sessions.get_mut(&header.sid).ok_or_else(|| {
                                    ProtocolError::Protocol(format!(
                                        "SMP DATA for unknown SID {}",
                                        header.sid
                                    ))
                                })?;
                                let expected = session.seq_num_for_recv.wrapping_add(1);
                                if header.seqnum != expected {
                                    return Err(ProtocolError::Protocol(format!(
                                        "SMP DATA SEQNUM error on SID {}: expected {expected}, got {}",
                                        header.sid, header.seqnum
                                    )));
                                }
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
                                // MC-SMP 3.1.5.1.1: DATA in FIN SENT is ignored after checks.
                                if session.fin_sent {
                                    continue;
                                }
                                session.tds_buffer.extend_from_slice(payload);
                                session.high_water_for_recv =
                                    session.high_water_for_recv.wrapping_add(1);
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
                                    out.push(None, ack, &[]);
                                }
                                let outbound_data_pending = out.has_data_for(session.sid);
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
                                    outbound_data_pending,
                                )
                                .await?;
                                on_update(details, tx_headers, tm_requests).await;
                            }
                        }
                        if queue_outbound(
                            &mut out,
                            &mut sessions,
                            stalled_sid(&config, stall_released),
                        ) {
                            closing = true;
                            break;
                        }
                    }
                }
                Some(completed) = resp_rx.recv() => {
                    let now = tokio::time::Instant::now();
                    for session in sessions.values_mut() {
                        session.release_held_eom(now);
                    }
                    let current = sessions.get_mut(&completed.sid).filter(|session| {
                        session
                            .in_flight
                            .as_ref()
                            .is_some_and(|in_flight| in_flight.request == completed.request)
                    });
                    if let Some(session) = current {
                        if completed.partial {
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
                    if queue_outbound(
                        &mut out,
                        &mut sessions,
                        stalled_sid(&config, stall_released),
                    ) {
                        closing = true;
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    // Every protocol error is a client's violation and closes the connection,
    // so recording them here keeps `protocol_violations` complete.
    if let Err(ProtocolError::Protocol(message)) = &result {
        warn!("Mock SMP: {message}");
        details.protocol_violations.push(message.clone());
    }
    result
}

async fn sleep_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The SID whose receive window the mock currently withholds, if any.
pub(super) fn stalled_sid(config: &SmpMockConfig, stall_released: bool) -> Option<u16> {
    config.stall_ack_on_sid.filter(|_| !stall_released)
}

/// Encodes all window-eligible outbound SMP frames into `out`, returning `true`
/// once a `closes_connection` session has queued its final payload (so no other
/// session's queued frames or follow-up requests are written afterward).
fn queue_outbound(
    out: &mut OutQueue,
    sessions: &mut HashMap<u16, ServerSmpSession>,
    stalled: Option<u16>,
) -> bool {
    let mut sids: Vec<u16> = sessions.keys().copied().collect();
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
            if stalled != Some(sid) {
                session.last_high_water_for_recv = session.high_water_for_recv;
            }
            let hdr = SmpHeader::data(
                session.sid,
                payload.len(),
                session.seq_num_for_send,
                session.last_high_water_for_recv,
            );
            out.push(Some(sid), hdr, &payload);
        }
        if session.closes_connection && !session.has_unsent_output() {
            return true;
        }
        // Whatever the session still owes goes out before its FIN (MC-SMP 3.1.5.1.1-3).
        if session.pending_server_fin && !session.request_pending() {
            session.pending_server_fin = false;
            session.fin_sent = true;
            if stalled != Some(sid) {
                session.last_high_water_for_recv = session.high_water_for_recv;
            }
            let fin = SmpHeader::fin(
                session.sid,
                session.seq_num_for_send,
                session.last_high_water_for_recv,
            );
            out.push(None, fin, &[]);
        }
    }
    false
}
