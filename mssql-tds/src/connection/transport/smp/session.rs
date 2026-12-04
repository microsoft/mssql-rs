// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Per-session `[MC-SMP]` state machine and sliding-window flow control (`MC-SMP 3.1`).

use std::collections::VecDeque;

use bytes::Bytes;

use crate::connection::transport::smp::header::{
    INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH, SmpHeader,
};
use crate::core::TdsResult;
use crate::error::Error;

/// Local cap on concurrently queued/uncommitted outbound `DATA` frames per SID.
///
/// Independent of peer-advertised `WNDW` so a peer advertising a large window
/// cannot induce unbounded outbound queue growth in the driver channel.
pub(crate) const MAX_LOCAL_INFLIGHT_SENDS_PER_SID: u32 = INITIAL_SMP_WINDOW;

/// Largest receive window (`WNDW` credit in packets) a session advertises.
///
/// `MC-SMP 3.1.3.1` initializes `HighWaterForRecv` to 4, which caps a session at
/// roughly two to four packets per round trip. SQL Server honors a larger
/// advertised window; see `docs/protocols/spec-ambiguities.md` (`MC-SMP 3.1.3.1`).
pub(crate) const MAX_SMP_RECV_WINDOW: u32 = 64;

/// `MC-SMP 3.1.5.2`: 32-bit wrapping sequence-number less-than comparison.
#[inline]
pub(crate) fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// `MC-SMP 3.1.5.2`: 32-bit wrapping sequence-number less-than-or-equal comparison.
#[inline]
pub(crate) fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

/// `MC-SMP 3.1.5.2`: 32-bit wrapping sequence-number greater-than-or-equal comparison.
#[inline]
pub(crate) fn seq_ge(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) >= 0
}

/// `MC-SMP 3.1.1.2`: SMP session lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmpSessionState {
    /// Active bidirectional session (`MC-SMP 3.3.2.2`).
    Established,
    /// Client sent `FIN`; awaiting peer `FIN` before SID recycling (`MC-SMP 3.1.4.4`).
    FinSent,
    /// Server sent `FIN`; no further server packets allowed (`MC-SMP 3.1.5.1.3`).
    FinReceived,
    /// Both sides exchanged `FIN` (or shutdown); SID may be recycled (`MC-SMP 3.1.1.2`).
    Closed,
}

/// Outcome of processing an inbound SMP packet on a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RecvOutcome {
    /// True if `high_water_for_send` advanced and blocked senders should wake.
    pub(crate) wake_senders: bool,
    /// True if a `DATA` payload or `FIN` arrived and waiting readers should wake.
    pub(crate) wake_readers: bool,
    /// True if the session transitioned to `Closed` and its SID can be recycled.
    pub(crate) recycle_sid: bool,
}

/// Per-SID `[MC-SMP]` Abstract Data Model (`MC-SMP 3.1.1.1` & `3.1.3.1`).
#[derive(Debug)]
pub(crate) struct SmpSessionCore {
    pub(crate) sid: u16,
    pub(crate) state: SmpSessionState,
    /// Last `DATA` sequence number committed to the wire (`Session.SeqNumForSend`).
    pub(crate) seq_num_for_send: u32,
    /// Count of `DATA` ops reserved by callers and waiting in the driver queue.
    pub(crate) reserved_sends: u32,
    /// Peer receive high-water mark (`Session.HighWaterForSend`).
    pub(crate) high_water_for_send: u32,
    /// Last `DATA` sequence number received from peer (`Session.SeqNumForRecv`).
    pub(crate) seq_num_for_recv: u32,
    /// Local receive high-water mark advertised in `WNDW` (`Session.HighWaterForRecv`).
    pub(crate) high_water_for_recv: u32,
    /// Last `WNDW` value actually emitted to the wire (`Session.LastHighWaterForRecv`,
    /// `MC-SMP Appendix A <3>`).
    pub(crate) last_high_water_for_recv: u32,
    /// True once `FIN` has been enqueued (linearizes `FIN` behind committed `DATA`).
    pub(crate) closing: bool,
    /// Bounded queue of received `DATA` payloads (`Session.ReceivePacketQueue`).
    pub(crate) recv_queue: VecDeque<Bytes>,
    /// Cumulative payload bytes currently held in `recv_queue`.
    pub(crate) recv_buffered_bytes: usize,
    /// Retrieved-packet advance that triggers a standalone `ACK` (`MC-SMP 3.1.5.2.3`).
    ack_threshold: u32,
    /// True while an `ACK` command is queued for the driver. It is stamped with the
    /// latest window when dequeued, so further retrievals need not queue another.
    ack_queued: bool,
    /// Ceiling on `recv_buffered_bytes`: one maximum frame per window credit, so a
    /// peer honoring both `WNDW` and [`MAX_SMP_FRAME_LENGTH`] never trips it.
    /// SQL Server sends one TDS packet per frame, keeping actual use near
    /// `window * packet_size`; a peer coalescing maximum frames can reach
    /// `MAX_SMP_RECV_WINDOW * MAX_SMP_FRAME_LENGTH` (16 MiB) per unread session.
    recv_budget: usize,
}

impl SmpSessionCore {
    /// Initializes a new client SMP session (`MC-SMP 3.1.3.1`) advertising
    /// `recv_window` packets of receive credit, clamped to
    /// `INITIAL_SMP_WINDOW..=MAX_SMP_RECV_WINDOW`.
    pub(crate) fn new(sid: u16, recv_window: u32) -> Self {
        let recv_window = recv_window.clamp(INITIAL_SMP_WINDOW, MAX_SMP_RECV_WINDOW);
        Self {
            sid,
            state: SmpSessionState::Established,
            seq_num_for_send: 0,
            reserved_sends: 0,
            high_water_for_send: INITIAL_SMP_WINDOW,
            seq_num_for_recv: 0,
            high_water_for_recv: recv_window,
            last_high_water_for_recv: recv_window,
            closing: false,
            recv_queue: VecDeque::with_capacity(recv_window as usize),
            recv_buffered_bytes: 0,
            // MC-SMP Appendix A <3>: ACK every other retrieved packet at the default
            // window. Larger windows ACK every quarter window; the threshold never
            // exceeds the window, so retrieving every packet the peer may send
            // always advertises new credit and flow control cannot deadlock.
            ack_threshold: (recv_window / 4).max(2),
            ack_queued: false,
            recv_budget: recv_window as usize * MAX_SMP_FRAME_LENGTH,
        }
    }

    /// True if a caller can reserve a new outbound `DATA` send slot without blocking.
    pub(crate) fn can_reserve_send(&self) -> bool {
        if self.closing || self.state != SmpSessionState::Established {
            return false;
        }
        if self.reserved_sends >= MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            return false;
        }
        let next_reserved_seq = self.seq_num_for_send.wrapping_add(self.reserved_sends);
        seq_lt(next_reserved_seq, self.high_water_for_send)
    }

    /// Reserves one outbound `DATA` slot (`MC-SMP 3.1.4.3`, local quota enforced).
    pub(crate) fn try_reserve_send(&mut self) -> bool {
        if !self.can_reserve_send() {
            return false;
        }
        self.reserved_sends += 1;
        true
    }

    /// Releases a previously reserved outbound `DATA` slot on abort/failure.
    pub(crate) fn release_reserved_send(&mut self) {
        debug_assert!(self.reserved_sends > 0);
        self.reserved_sends = self.reserved_sends.saturating_sub(1);
    }

    /// Builds the `SYN` header when opening this session (`MC-SMP 2.2.2`, `3.3.2.2`).
    pub(crate) fn stamp_syn(&mut self) -> SmpHeader {
        self.last_high_water_for_recv = self.high_water_for_recv;
        SmpHeader::syn(self.sid, self.high_water_for_recv)
    }

    /// Stamps a `DATA` header at wire-commit time inside `SmpDriver` (`MC-SMP 3.1.5.2.1`).
    ///
    /// Consumes one reserved send slot, advances `seq_num_for_send`, and piggybacks
    /// the current `high_water_for_recv` (updating `last_high_water_for_recv`).
    pub(crate) fn stamp_data(&mut self, payload_len: usize) -> TdsResult<SmpHeader> {
        debug_assert!(self.reserved_sends > 0);
        self.reserved_sends = self.reserved_sends.saturating_sub(1);
        if self.state != SmpSessionState::Established {
            return Err(Error::ConnectionClosed(format!(
                "Cannot send SMP DATA on session {} in state {:?}",
                self.sid, self.state
            )));
        }
        if !seq_lt(self.seq_num_for_send, self.high_water_for_send) {
            return Err(Error::ProtocolError(format!(
                "SMP send window exhausted on session {} (seq={}, high_water={})",
                self.sid, self.seq_num_for_send, self.high_water_for_send
            )));
        }
        self.seq_num_for_send = self.seq_num_for_send.wrapping_add(1);
        self.last_high_water_for_recv = self.high_water_for_recv;
        SmpHeader::data(
            self.sid,
            payload_len,
            self.seq_num_for_send,
            self.high_water_for_recv,
        )
    }

    /// Stamps an `ACK` header if `high_water_for_recv` has advanced past
    /// `last_high_water_for_recv`; returns `None` if an intervening `DATA`
    /// already piggybacked the latest window (`MC-SMP 3.1.5.2.3`, `Appendix A <3>`).
    pub(crate) fn stamp_ack_if_needed(&mut self) -> Option<SmpHeader> {
        self.ack_queued = false;
        if self.state != SmpSessionState::Established {
            return None;
        }
        if self.high_water_for_recv == self.last_high_water_for_recv {
            return None;
        }
        self.last_high_water_for_recv = self.high_water_for_recv;
        Some(SmpHeader::ack(
            self.sid,
            self.seq_num_for_send,
            self.high_water_for_recv,
        ))
    }

    /// Marks the session as closing under lock before enqueueing `FIN`.
    /// Returns `false` if `FIN` was already queued or session is already closed.
    pub(crate) fn mark_closing(&mut self) -> bool {
        if self.closing
            || matches!(
                self.state,
                SmpSessionState::FinSent | SmpSessionState::Closed
            )
        {
            return false;
        }
        self.closing = true;
        true
    }

    /// Stamps `FIN` at wire-commit time inside `SmpDriver` (`MC-SMP 3.1.4.4`).
    /// Returns `(header, recycle_sid)` where `recycle_sid` is true when transitioning
    /// `FinReceived -> Closed`.
    pub(crate) fn stamp_fin(&mut self) -> Option<(SmpHeader, bool)> {
        match self.state {
            SmpSessionState::Established => {
                self.state = SmpSessionState::FinSent;
                self.last_high_water_for_recv = self.high_water_for_recv;
                let hdr = SmpHeader::fin(self.sid, self.seq_num_for_send, self.high_water_for_recv);
                Some((hdr, false))
            }
            SmpSessionState::FinReceived => {
                self.state = SmpSessionState::Closed;
                self.last_high_water_for_recv = self.high_water_for_recv;
                let hdr = SmpHeader::fin(self.sid, self.seq_num_for_send, self.high_water_for_recv);
                Some((hdr, true))
            }
            SmpSessionState::FinSent | SmpSessionState::Closed => None,
        }
    }

    /// Processes an inbound `DATA` packet (`MC-SMP 3.1.5.1` & `3.1.5.1.1`).
    pub(crate) fn on_recv_data(
        &mut self,
        header: &SmpHeader,
        payload: Bytes,
    ) -> TdsResult<RecvOutcome> {
        match self.state {
            // MC-SMP 3.1.5.1.1 Note: DATA received in FIN_SENT is ignored until peer FIN.
            SmpSessionState::FinSent => {
                if !seq_ge(header.wndw, self.high_water_for_send) {
                    return Err(Error::ProtocolError(format!(
                        "SMP WNDW regressed in FinSent on session {} ({} < {})",
                        self.sid, header.wndw, self.high_water_for_send
                    )));
                }
                return Ok(RecvOutcome::default());
            }
            SmpSessionState::FinReceived | SmpSessionState::Closed => {
                return Err(Error::ProtocolError(format!(
                    "SMP DATA received on session {} in state {:?} (MC-SMP 3.1.5.1.1)",
                    self.sid, self.state
                )));
            }
            SmpSessionState::Established => {}
        }

        if !seq_ge(header.wndw, self.high_water_for_send) {
            return Err(Error::ProtocolError(format!(
                "SMP DATA WNDW regressed on session {} (got {}, current {})",
                self.sid, header.wndw, self.high_water_for_send
            )));
        }

        let expected_seq = self.seq_num_for_recv.wrapping_add(1);
        if header.seqnum != expected_seq {
            return Err(Error::ProtocolError(format!(
                "SMP DATA SEQNUM out of order on session {}: expected {expected_seq}, got {}",
                self.sid, header.seqnum
            )));
        }
        if !seq_le(header.seqnum, self.high_water_for_recv) {
            return Err(Error::ProtocolError(format!(
                "SMP DATA SEQNUM {} exceeded receive window {} on session {}",
                header.seqnum, self.high_water_for_recv, self.sid
            )));
        }

        let next_buffered = self.recv_buffered_bytes.saturating_add(payload.len());
        if next_buffered > self.recv_budget {
            return Err(Error::ProtocolError(format!(
                "SMP receive buffer budget exceeded on session {} ({next_buffered} > {})",
                self.sid, self.recv_budget
            )));
        }

        self.seq_num_for_recv = header.seqnum;
        let wake_senders = header.wndw != self.high_water_for_send;
        self.high_water_for_send = header.wndw;
        self.recv_buffered_bytes = next_buffered;
        self.recv_queue.push_back(payload);

        Ok(RecvOutcome {
            wake_senders,
            wake_readers: true,
            recycle_sid: false,
        })
    }

    /// Processes an inbound `ACK` packet (`MC-SMP 3.1.5.1.2`).
    pub(crate) fn on_recv_ack(&mut self, header: &SmpHeader) -> TdsResult<RecvOutcome> {
        match self.state {
            SmpSessionState::FinReceived | SmpSessionState::Closed => {
                return Err(Error::ProtocolError(format!(
                    "SMP ACK received on session {} in state {:?} (MC-SMP 3.1.5.1.2)",
                    self.sid, self.state
                )));
            }
            // In FinSent, peer may have sent an ACK after DATA we ignored; only reject WNDW regression.
            SmpSessionState::FinSent => {
                if !seq_ge(header.wndw, self.high_water_for_send) {
                    return Err(Error::ProtocolError(format!(
                        "SMP ACK WNDW regressed in FinSent on session {} (got {}, current {})",
                        self.sid, header.wndw, self.high_water_for_send
                    )));
                }
                return Ok(RecvOutcome::default());
            }
            SmpSessionState::Established => {}
        }

        if header.seqnum != self.seq_num_for_recv {
            return Err(Error::ProtocolError(format!(
                "SMP ACK SEQNUM mismatch on session {}: expected {}, got {} (MC-SMP 3.1.5.1.2)",
                self.sid, self.seq_num_for_recv, header.seqnum
            )));
        }
        if !seq_ge(header.wndw, self.high_water_for_send) {
            return Err(Error::ProtocolError(format!(
                "SMP ACK WNDW regressed on session {} (got {}, current {})",
                self.sid, header.wndw, self.high_water_for_send
            )));
        }

        let wake_senders = header.wndw != self.high_water_for_send;
        self.high_water_for_send = header.wndw;
        Ok(RecvOutcome {
            wake_senders,
            wake_readers: false,
            recycle_sid: false,
        })
    }

    /// Processes an inbound `FIN` packet (`MC-SMP 3.1.5.1.3`).
    pub(crate) fn on_recv_fin(&mut self, header: &SmpHeader) -> TdsResult<RecvOutcome> {
        if !seq_ge(header.wndw, self.high_water_for_send) {
            return Err(Error::ProtocolError(format!(
                "SMP FIN WNDW regressed on session {} (got {}, current {})",
                self.sid, header.wndw, self.high_water_for_send
            )));
        }
        match self.state {
            SmpSessionState::Established => {
                self.state = SmpSessionState::FinReceived;
                Ok(RecvOutcome {
                    wake_senders: true,
                    wake_readers: true,
                    recycle_sid: false,
                })
            }
            // MC-SMP 3.1.5.1.3: in FinSent, peer FIN completes close and recycles SID.
            // SEQNUM check is optional (MAY) because peer may have sent DATA ignored in FinSent.
            SmpSessionState::FinSent => {
                self.state = SmpSessionState::Closed;
                self.recv_queue.clear();
                self.recv_buffered_bytes = 0;
                Ok(RecvOutcome {
                    wake_senders: true,
                    wake_readers: true,
                    recycle_sid: true,
                })
            }
            SmpSessionState::FinReceived | SmpSessionState::Closed => {
                Err(Error::ProtocolError(format!(
                    "Duplicate SMP FIN received on session {} in state {:?} (MC-SMP 3.1.5.1.3)",
                    self.sid, self.state
                )))
            }
        }
    }

    /// Pops one received `DATA` payload for the higher layer (`MC-SMP 3.1.4.2`,
    /// `3.1.5.2.2`, `Appendix A <3>`).
    ///
    /// Increments `high_water_for_recv` by 1 and returns `(payload, should_enqueue_ack)`.
    pub(crate) fn consume_recv_packet(&mut self) -> Option<(Bytes, bool)> {
        let payload = self.recv_queue.pop_front()?;
        self.recv_buffered_bytes = self.recv_buffered_bytes.saturating_sub(payload.len());
        self.high_water_for_recv = self.high_water_for_recv.wrapping_add(1);

        // MC-SMP 3.1.5.2.3: delayed ACK once HighWaterForRecv - LastHighWaterForRecv
        // reaches the threshold; DATA sent in between piggybacks the window instead.
        let unacked_advance = self
            .high_water_for_recv
            .wrapping_sub(self.last_high_water_for_recv);
        let should_ack = self.state == SmpSessionState::Established
            && !self.closing
            && !self.ack_queued
            && unacked_advance >= self.ack_threshold;
        self.ack_queued |= should_ack;
        Some((payload, should_ack))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_adm_values() {
        let s = SmpSessionCore::new(0, INITIAL_SMP_WINDOW);
        assert_eq!(s.state, SmpSessionState::Established);
        assert_eq!(s.seq_num_for_send, 0);
        assert_eq!(s.high_water_for_send, 4);
        assert_eq!(s.seq_num_for_recv, 0);
        assert_eq!(s.high_water_for_recv, 4);
        assert_eq!(s.last_high_water_for_recv, 4);
        assert!(s.recv_queue.is_empty());
    }

    #[test]
    fn seqnum_32bit_wraparound() {
        let mut s = SmpSessionCore::new(1, INITIAL_SMP_WINDOW);
        s.seq_num_for_send = u32::MAX - 1;
        s.high_water_for_send = 2; // 4 credits across wrap: FFFF_FFFF, 0, 1, 2
        s.seq_num_for_recv = u32::MAX - 1;
        s.high_water_for_recv = 2;
        s.last_high_water_for_recv = 2;

        for expected_seq in [u32::MAX, 0, 1, 2] {
            assert!(s.try_reserve_send());
            let hdr = s.stamp_data(10).expect("within wrapped send window");
            assert_eq!(hdr.seqnum, expected_seq);
        }
        assert!(!s.try_reserve_send());

        let ack = SmpHeader::ack(1, u32::MAX - 1, 6);
        let out = s.on_recv_ack(&ack).expect("valid wrapped ACK");
        assert!(out.wake_senders);
        assert_eq!(s.high_water_for_send, 6);
        assert!(s.try_reserve_send());

        for incoming_seq in [u32::MAX, 0, 1, 2] {
            let hdr = SmpHeader::data(1, 3, incoming_seq, 6).unwrap();
            s.on_recv_data(&hdr, Bytes::from_static(b"abc"))
                .expect("valid wrapped DATA");
        }
        assert_eq!(s.seq_num_for_recv, 2);

        let overflow = SmpHeader::data(1, 3, 3, 6).unwrap();
        assert!(matches!(
            s.on_recv_data(&overflow, Bytes::from_static(b"abc")),
            Err(Error::ProtocolError(_))
        ));

        let (_, ack1) = s.consume_recv_packet().unwrap();
        assert!(!ack1);
        let (_, ack2) = s.consume_recv_packet().unwrap();
        assert!(ack2);
        assert_eq!(s.high_water_for_recv, 4);
    }

    #[test]
    fn rejects_out_of_order_data() {
        let mut s = SmpSessionCore::new(2, INITIAL_SMP_WINDOW);
        let bad = SmpHeader::data(2, 1, 2, 4).unwrap();
        assert!(matches!(
            s.on_recv_data(&bad, Bytes::from_static(b"x")),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn rejects_ack_seqnum_mismatch() {
        let mut s = SmpSessionCore::new(2, INITIAL_SMP_WINDOW);
        let bad_ack = SmpHeader::ack(2, 1, 6);
        assert!(matches!(
            s.on_recv_ack(&bad_ack),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn rejects_window_regression() {
        let mut s = SmpSessionCore::new(2, INITIAL_SMP_WINDOW);
        let bad_ack = SmpHeader::ack(2, 0, 3);
        assert!(matches!(
            s.on_recv_ack(&bad_ack),
            Err(Error::ProtocolError(_))
        ));

        let bad_data = SmpHeader::data(2, 1, 1, 3).unwrap();
        assert!(matches!(
            s.on_recv_data(&bad_data, Bytes::from_static(b"x")),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn fin_sent_ignores_data_until_peer_fin() {
        let mut s = SmpSessionCore::new(3, INITIAL_SMP_WINDOW);
        assert!(s.mark_closing());
        let (fin_hdr, recycle) = s.stamp_fin().expect("emits FIN");
        assert_eq!(fin_hdr.seqnum, 0);
        assert!(!recycle);
        assert_eq!(s.state, SmpSessionState::FinSent);

        let late_data = SmpHeader::data(3, 4, 1, 4).unwrap();
        let out = s
            .on_recv_data(&late_data, Bytes::from_static(b"late"))
            .expect("DATA ignored in FinSent");
        assert!(!out.wake_readers);
        assert!(s.recv_queue.is_empty());

        let peer_fin = SmpHeader::fin(3, 1, 4);
        let out = s.on_recv_fin(&peer_fin).expect("FIN closes session");
        assert!(out.recycle_sid);
        assert_eq!(s.state, SmpSessionState::Closed);
    }

    #[test]
    fn fin_received_rejects_data_ack_fin() {
        let mut s = SmpSessionCore::new(4, INITIAL_SMP_WINDOW);
        let out = s.on_recv_fin(&SmpHeader::fin(4, 0, 4)).unwrap();
        assert!(!out.recycle_sid);
        assert_eq!(s.state, SmpSessionState::FinReceived);

        assert!(matches!(
            s.on_recv_data(
                &SmpHeader::data(4, 1, 1, 4).unwrap(),
                Bytes::from_static(b"a")
            ),
            Err(Error::ProtocolError(_))
        ));
        assert!(matches!(
            s.on_recv_ack(&SmpHeader::ack(4, 0, 6)),
            Err(Error::ProtocolError(_))
        ));
        assert!(matches!(
            s.on_recv_fin(&SmpHeader::fin(4, 0, 4)),
            Err(Error::ProtocolError(_))
        ));

        assert!(s.mark_closing());
        let (_, recycle) = s.stamp_fin().expect("reply FIN");
        assert!(recycle);
        assert_eq!(s.state, SmpSessionState::Closed);
    }

    #[test]
    fn local_send_quota_bounds_large_peer_window() {
        let mut s = SmpSessionCore::new(7, INITIAL_SMP_WINDOW);
        s.on_recv_ack(&SmpHeader::ack(7, 0, 100)).unwrap();
        for _ in 0..MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            assert!(s.try_reserve_send());
        }
        assert!(!s.try_reserve_send());
    }

    /// Receives `count` DATA packets after `seq_num_for_recv`, then retrieves them
    /// all, stamping each signaled ACK as the driver would. Returns the WNDW
    /// values the ACKs advertised.
    fn deliver_and_retrieve(s: &mut SmpSessionCore, count: u32) -> Vec<u32> {
        let sid = s.sid;
        for _ in 0..count {
            let seq = s.seq_num_for_recv.wrapping_add(1);
            let hdr = SmpHeader::data(sid, 1, seq, s.high_water_for_send).unwrap();
            s.on_recv_data(&hdr, Bytes::from_static(b"x"))
                .expect("DATA within the advertised window");
        }
        let mut acked = Vec::new();
        while let Some((_, should_ack)) = s.consume_recv_packet() {
            if should_ack {
                acked.push(s.stamp_ack_if_needed().expect("ACK stamped").wndw);
            }
        }
        acked
    }

    #[test]
    fn wide_window_admits_full_credit_and_acks_every_quarter() {
        let mut s = SmpSessionCore::new(9, 64);
        assert_eq!(s.stamp_syn(), SmpHeader::syn(9, 64));

        // The peer may send all 64 packets without hearing back.
        assert_eq!(deliver_and_retrieve(&mut s, 64), vec![80, 96, 112, 128]);

        // Credit beyond the advertised high-water mark is still refused.
        for seq in 65..=128 {
            let hdr = SmpHeader::data(9, 1, seq, 4).unwrap();
            s.on_recv_data(&hdr, Bytes::from_static(b"x")).unwrap();
        }
        let over = SmpHeader::data(9, 1, 129, 4).unwrap();
        assert!(matches!(
            s.on_recv_data(&over, Bytes::from_static(b"x")),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn one_queued_ack_per_session_carries_the_latest_window() {
        let mut s = SmpSessionCore::new(2, 64);
        for seq in 1..=56u32 {
            let hdr = SmpHeader::data(2, 1, seq, 4).unwrap();
            s.on_recv_data(&hdr, Bytes::from_static(b"x")).unwrap();
        }
        // The driver has not dequeued the ACK yet: later retrievals do not queue more.
        let signals: Vec<bool> = (0..40)
            .map(|_| s.consume_recv_packet().unwrap().1)
            .collect();
        assert_eq!(signals.iter().filter(|&&queued| queued).count(), 1);
        assert!(signals[15], "the 16th retrieval reaches the threshold");
        assert_eq!(s.stamp_ack_if_needed(), Some(SmpHeader::ack(2, 0, 104)));

        // A fresh quarter window must be retrieved before the next ACK.
        let signals: Vec<bool> = (0..16)
            .map(|_| s.consume_recv_packet().unwrap().1)
            .collect();
        assert_eq!(signals.iter().filter(|&&queued| queued).count(), 1);
        assert!(signals[15]);
        assert_eq!(s.stamp_ack_if_needed(), Some(SmpHeader::ack(2, 0, 120)));
    }

    /// The delayed-ACK threshold never exceeds the window, so once the client
    /// retrieves everything a compliant peer sent, the peer always holds at least
    /// `window - threshold + 1` packets of credit (no flow-control deadlock).
    #[test]
    fn retrieving_everything_sent_always_leaves_peer_credit() {
        for requested in [0, 1, 4, 5, 11, 12, 16, 63, 64, 65, 10_000] {
            let mut s = SmpSessionCore::new(1, requested);
            let window = s.high_water_for_recv;
            assert!((INITIAL_SMP_WINDOW..=MAX_SMP_RECV_WINDOW).contains(&window));
            let min_credit = window - s.ack_threshold + 1;
            let mut advertised = s.stamp_syn().wndw;
            let mut sent = 0u32;
            for round in 0..8 {
                let credit = advertised - sent;
                assert!(
                    credit >= min_credit,
                    "window {window} round {round}: credit {credit} < {min_credit}"
                );
                for _ in 0..credit {
                    sent += 1;
                    let hdr = SmpHeader::data(1, 1, sent, 4).unwrap();
                    s.on_recv_data(&hdr, Bytes::from_static(b"x")).unwrap();
                }
                while let Some((_, should_ack)) = s.consume_recv_packet() {
                    if should_ack {
                        advertised = s.stamp_ack_if_needed().expect("ACK stamped").wndw;
                    }
                }
            }
        }
    }
}
