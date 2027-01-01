// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Per-session `[MC-SMP]` state machine and sliding-window flow control (`MC-SMP 3.1`).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use tokio::time::Instant;
use tracing::debug;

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

/// Largest receive window (`WNDW` credit in packets) a session advertises in its `SYN`.
///
/// `MC-SMP 3.1.3.1` initializes `HighWaterForRecv` to 4, which caps a session at
/// roughly two to four packets per round trip. SQL Server honors a larger
/// advertised window; see `docs/protocols/spec-ambiguities.md` (`MC-SMP 3.1.3.1`).
pub(crate) const MAX_SMP_RECV_WINDOW: u32 = 64;

/// Largest receive window a session grows to while its reader keeps up.
pub(crate) const MAX_GROWN_SMP_RECV_WINDOW: u32 = 1024;

/// Retrieval rate at which a reader counts as fast enough to grow its window.
///
/// Each client `ACK` costs SQL Server sending time, so at this rate an `ACK` every
/// quarter of a 64-packet window already takes several percent of throughput, and
/// a grown window `ACK`s far less often. See `docs/protocols/spec-ambiguities.md`
/// (`MC-SMP 3.1.3.1`).
const WINDOW_GROWTH_MIN_BYTES_PER_SEC: u128 = 32 * 1024 * 1024;

/// Allocations that received `DATA` payloads of one session are copied into:
/// at most this many bytes, or [`RECV_ARENA_FRAMES`] payloads of the first size.
///
/// Payloads cut from one share it only with the same session's other payloads,
/// so a paused session pins only its own bytes, plus at most two arenas around
/// them. A session keeps its previous arena and copies into it again once its
/// reader has dropped every payload cut from it, so a reader that keeps up
/// alternates between two allocations.
const RECV_ARENA_BYTES: usize = 64 * 1024;
const RECV_ARENA_FRAMES: usize = 8;
/// A shorter payload with no room left in the arena is copied alone: starting
/// an arena costs a second allocation, which a short response never repays.
const RECV_ARENA_MIN_PAYLOAD: usize = 1024;

/// The bytes of an inbound `DATA` payload.
enum RecvPayload<'a> {
    /// Still in the read buffer; copied into the session's arena once valid.
    Copy(&'a [u8]),
    /// Already split off the read buffer by the session's own reader.
    Taken(Bytes),
}

impl RecvPayload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Copy(bytes) => bytes.len(),
            Self::Taken(bytes) => bytes.len(),
        }
    }
}

/// Receive-window bounds, in packets, of every session on one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmpRecvWindow {
    /// Window advertised in `SYN`.
    pub(crate) base: u32,
    /// Largest window a session grows to.
    pub(crate) max: u32,
}

impl SmpRecvWindow {
    /// Clamps `base` to `INITIAL_SMP_WINDOW..=MAX_SMP_RECV_WINDOW` and `max` to
    /// `base..=MAX_GROWN_SMP_RECV_WINDOW`. When `self.max <= self.base` (a fixed
    /// window with no growth requested), `max` stays equal to the clamped `base`
    /// so clamping `base` down never silently enables adaptive growth.
    pub(crate) fn clamped(self) -> Self {
        let base = self.base.clamp(INITIAL_SMP_WINDOW, MAX_SMP_RECV_WINDOW);
        let max = if self.max <= self.base {
            base
        } else {
            self.max.clamp(base, MAX_GROWN_SMP_RECV_WINDOW)
        };
        Self { base, max }
    }

    /// Packets of growth the sessions of one connection share.
    pub(crate) fn growth_pool_size(self) -> u32 {
        let window = self.clamped();
        window.max - window.base
    }
}

impl From<u32> for SmpRecvWindow {
    /// A window that never grows, clamped to `INITIAL_SMP_WINDOW..=MAX_SMP_RECV_WINDOW`.
    fn from(window: u32) -> Self {
        let base = window.clamp(INITIAL_SMP_WINDOW, MAX_SMP_RECV_WINDOW);
        Self { base, max: base }
    }
}

/// Window growth, in packets of credit, shared by the sessions of one connection.
///
/// Credit is never revoked (`WNDW` must not regress, `MC-SMP 3.1.5.1`), so the pool
/// bounds what grown sessions can buffer on top of their base windows.
#[derive(Debug)]
pub(crate) struct SmpRecvGrowthPool {
    available: AtomicU32,
    /// Growth steps granted so far.
    grants: AtomicU64,
}

impl SmpRecvGrowthPool {
    pub(crate) fn new(packets: u32) -> Self {
        Self {
            available: AtomicU32::new(packets),
            grants: AtomicU64::new(0),
        }
    }

    /// Takes up to `want` packets and returns how many were granted.
    fn reserve(&self, want: u32) -> u32 {
        let granted = self
            .available
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |available| {
                (available > 0 && want > 0).then(|| available - want.min(available))
            })
            .map_or(0, |available| want.min(available));
        if granted > 0 {
            self.grants.fetch_add(1, Ordering::Relaxed);
        }
        granted
    }

    fn release(&self, packets: u32) {
        if packets > 0 {
            self.available.fetch_add(packets, Ordering::Relaxed);
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn grants(&self) -> u64 {
        self.grants.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn available(&self) -> u32 {
        self.available.load(Ordering::Relaxed)
    }
}

/// `ACK` threshold for a window: every other packet at the `MC-SMP Appendix A <3>`
/// default of 4, every quarter for larger base windows, and every half once grown,
/// since every `ACK` costs SQL Server sending time. It never exceeds the window, so
/// retrieving every packet the peer may send always advertises new credit and flow
/// control cannot deadlock.
fn ack_threshold(base_window: u32, window: u32) -> u32 {
    let base = (base_window / 4).max(2);
    if window > base_window {
        base.max(window / 2)
    } else {
        base
    }
}

/// One maximum frame per packet of credit, so a peer honoring both `WNDW` and
/// [`MAX_SMP_FRAME_LENGTH`] never exceeds it.
fn recv_budget(window: u32) -> usize {
    window as usize * MAX_SMP_FRAME_LENGTH
}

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
    sid: u16,
    state: SmpSessionState,
    /// Last `DATA` sequence number committed to the wire (`Session.SeqNumForSend`).
    seq_num_for_send: u32,
    /// Count of `DATA` ops reserved by callers and waiting in the driver queue.
    reserved_sends: u32,
    /// Peer receive high-water mark (`Session.HighWaterForSend`).
    high_water_for_send: u32,
    /// Last `DATA` sequence number received from peer (`Session.SeqNumForRecv`).
    seq_num_for_recv: u32,
    /// Local receive high-water mark advertised in `WNDW` (`Session.HighWaterForRecv`).
    high_water_for_recv: u32,
    /// Last `WNDW` value actually emitted to the wire (`Session.LastHighWaterForRecv`,
    /// `MC-SMP Appendix A <3>`).
    last_high_water_for_recv: u32,
    /// True once `FIN` has been enqueued (linearizes `FIN` behind committed `DATA`).
    closing: bool,
    /// The session's `SYN` was stamped for the wire: its `DATA` may be written
    /// without queueing behind it.
    syn_stamped: bool,
    /// Bounded queue of received `DATA` payloads (`Session.ReceivePacketQueue`).
    recv_queue: VecDeque<Bytes>,
    /// Cumulative payload bytes currently held in `recv_queue`.
    recv_buffered_bytes: usize,
    /// The rest of the arena the next payload is copied into ([`RECV_ARENA_BYTES`]).
    recv_arena: BytesMut,
    /// The previous arena, reused once no payload cut from it is left.
    recv_spare_arena: BytesMut,
    /// Arenas allocated, rather than reused, so far.
    #[cfg(test)]
    recv_arenas_allocated: u32,
    /// Retrieved-packet advance that triggers a standalone `ACK` (`MC-SMP 3.1.5.2.3`).
    ack_threshold: u32,
    /// True while an `ACK` command is queued for the driver. It is stamped with the
    /// latest window when dequeued, so further retrievals need not queue another.
    ack_queued: bool,
    /// Ceiling on `recv_buffered_bytes`: one maximum frame per window credit, so a
    /// peer honoring both `WNDW` and [`MAX_SMP_FRAME_LENGTH`] never trips it.
    /// SQL Server sends one TDS packet per frame, keeping actual use near
    /// `window * packet_size`; a peer coalescing maximum frames can reach
    /// `window * MAX_SMP_FRAME_LENGTH` per unread session.
    recv_budget: usize,
    /// Receive window: credit the peer holds once every retrieved packet is
    /// advertised, so `high_water_for_recv` is always packets retrieved plus `window`.
    window: u32,
    base_window: u32,
    max_window: u32,
    /// Growth borrowed from `growth_pool` (`window - base_window`). It is returned
    /// once the session can no longer buffer, while `window` itself never shrinks.
    granted: u32,
    growth_pool: Arc<SmpRecvGrowthPool>,
    /// Rate block: packets of the current response retrieved since `block_start`,
    /// counted until there are `window` of them.
    block_start: Option<Instant>,
    block_packets: u32,
    block_bytes: usize,
    /// The session's reader waits for a packet and counts in the connection's
    /// read demand (`SmpShared::read_waiters`). Changed only under this core's
    /// lock, and the count only on its transitions.
    reader_waiting: bool,
    /// Monotonic count of non-empty inbound `DATA` payloads dequeued by the
    /// session reader. Captured when a `require_drained` request start is
    /// queued so `SmpDriver::stamp_cmd` still refuses it even if the reader
    /// already emptied `recv_queue` before stamping.
    recv_payload_epoch: u64,
    /// `recv_payload_epoch` snapshot recorded when the latest tracked request
    /// start was queued (`SmpSessionEntry::begin_tracked_send`), so `SmpFlags::Fin`
    /// and shutdown teardown still freeze `TRACKED_SEND_REFUSED_DIRTY` if stale
    /// non-empty `DATA` arrived and was drained before `FIN` (ignoring zero-byte
    /// `DATA` frames per `MC-SMP 2.2.5`).
    tracked_send_start_epoch: u64,
}

impl SmpSessionCore {
    /// Initializes a new client SMP session (`MC-SMP 3.1.3.1`) advertising
    /// `window.base` packets of receive credit. While its reader keeps up, the
    /// window grows to `window.max` with credit borrowed from `growth_pool`
    /// (both clamped by [`SmpRecvWindow::clamped`]).
    pub(crate) fn new(
        sid: u16,
        window: SmpRecvWindow,
        growth_pool: Arc<SmpRecvGrowthPool>,
    ) -> Self {
        let SmpRecvWindow { base, max } = window.clamped();
        Self {
            sid,
            state: SmpSessionState::Established,
            seq_num_for_send: 0,
            reserved_sends: 0,
            high_water_for_send: INITIAL_SMP_WINDOW,
            seq_num_for_recv: 0,
            high_water_for_recv: base,
            last_high_water_for_recv: base,
            closing: false,
            syn_stamped: false,
            recv_queue: VecDeque::with_capacity(base as usize),
            recv_buffered_bytes: 0,
            recv_arena: BytesMut::new(),
            recv_spare_arena: BytesMut::new(),
            #[cfg(test)]
            recv_arenas_allocated: 0,
            ack_threshold: ack_threshold(base, base),
            ack_queued: false,
            recv_budget: recv_budget(base),
            window: base,
            base_window: base,
            max_window: max,
            granted: 0,
            growth_pool,
            block_start: None,
            block_packets: 0,
            block_bytes: 0,
            reader_waiting: false,
            recv_payload_epoch: 0,
            tracked_send_start_epoch: 0,
        }
    }

    /// Monotonic count of non-empty inbound `DATA` payloads dequeued so far.
    pub(crate) fn recv_payload_epoch(&self) -> u64 {
        self.recv_payload_epoch
    }

    /// Bumps `recv_payload_epoch` when a non-empty inbound `DATA` frame is
    /// discarded under `entry.core` because physical transport death arrived
    /// mid-dispatch, keeping `tracked_send_saw_payload()` dirty for any queued
    /// tracked start.
    pub(crate) fn note_post_death_rx_payload(&mut self) {
        self.recv_payload_epoch = self.recv_payload_epoch.wrapping_add(1);
    }

    /// Captures the current [`Self::recv_payload_epoch`] for a newly queued
    /// tracked request start.
    pub(crate) fn note_tracked_send_epoch(&mut self) {
        self.tracked_send_start_epoch = self.recv_payload_epoch;
    }

    /// True if non-empty inbound `DATA` payload bytes are currently queued or
    /// were dequeued since the latest tracked request start was queued.
    pub(crate) fn tracked_send_saw_payload(&self) -> bool {
        self.has_queued_recv_bytes() || self.recv_payload_epoch != self.tracked_send_start_epoch
    }

    /// Marks the session's reader as waiting; `true` if it was not.
    pub(crate) fn begin_reader_wait(&mut self) -> bool {
        !std::mem::replace(&mut self.reader_waiting, true)
    }

    /// Ends the session reader's wait; `true` if it was waiting.
    pub(crate) fn end_reader_wait(&mut self) -> bool {
        std::mem::take(&mut self.reader_waiting)
    }

    /// A session whose window never grows.
    #[cfg(test)]
    pub(crate) fn fixed(sid: u16, window: u32) -> Self {
        Self::new(sid, window.into(), Arc::new(SmpRecvGrowthPool::new(0)))
    }

    /// Current session lifecycle state (`MC-SMP 3.1.1.2`).
    pub(crate) fn state(&self) -> SmpSessionState {
        self.state
    }

    /// True once `mark_closing()` has queued `FIN` behind committed `DATA`.
    pub(crate) fn is_closing(&self) -> bool {
        self.closing
    }

    /// True once `stamp_syn()` has committed the session's `SYN` to the wire.
    pub(crate) fn is_syn_stamped(&self) -> bool {
        self.syn_stamped
    }

    /// Count of reserved outbound `DATA` frames not yet stamped.
    pub(crate) fn reserved_sends(&self) -> u32 {
        self.reserved_sends
    }

    /// True when at least one received `DATA` payload is queued for retrieval.
    pub(crate) fn has_recv_data(&self) -> bool {
        !self.recv_queue.is_empty()
    }

    /// True when at least one non-empty received `DATA` payload is queued for
    /// retrieval (`recv_buffered_bytes > 0`), ignoring zero-byte `DATA` frames
    /// (`MC-SMP 2.2.5`) that readers skip transparently.
    pub(crate) fn has_queued_recv_bytes(&self) -> bool {
        self.recv_buffered_bytes > 0
    }

    /// True when the next queued `DATA` payload is zero-byte (`LENGTH == 16`, `MC-SMP 2.2.5`).
    pub(crate) fn front_recv_is_empty(&self) -> bool {
        self.recv_queue.front().is_some_and(Bytes::is_empty)
    }

    /// Read-only view of queued inbound `DATA` payloads.
    pub(crate) fn recv_queue(&self) -> &VecDeque<Bytes> {
        &self.recv_queue
    }

    #[cfg(test)]
    pub(crate) fn recv_queue_len(&self) -> usize {
        self.recv_queue.len()
    }

    #[cfg(test)]
    pub(crate) fn seq_num_for_send(&self) -> u32 {
        self.seq_num_for_send
    }

    #[cfg(test)]
    pub(crate) fn high_water_for_send(&self) -> u32 {
        self.high_water_for_send
    }

    #[cfg(test)]
    pub(crate) fn has_rate_block_started(&self) -> bool {
        self.block_start.is_some()
    }

    /// Window growth this session holds, borrowed from its pool.
    pub(crate) fn granted_growth(&self) -> u32 {
        self.granted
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

    /// No send can be reserved until the peer grants credit (`MC-SMP 3.1.5.2.1`):
    /// the session is open, its peer window is spent, and local quota has room.
    pub(crate) fn awaits_peer_credit(&self) -> bool {
        !self.closing
            && self.state == SmpSessionState::Established
            && self.reserved_sends < MAX_LOCAL_INFLIGHT_SENDS_PER_SID
            && !seq_lt(
                self.seq_num_for_send.wrapping_add(self.reserved_sends),
                self.high_water_for_send,
            )
    }

    /// Releases a previously reserved outbound `DATA` slot on abort/failure.
    pub(crate) fn release_reserved_send(&mut self) {
        debug_assert!(self.reserved_sends > 0);
        self.reserved_sends = self.reserved_sends.saturating_sub(1);
    }

    /// Builds the `SYN` header when opening this session (`MC-SMP 2.2.2`, `3.3.2.2`).
    pub(crate) fn stamp_syn(&mut self) -> SmpHeader {
        self.syn_stamped = true;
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
        let next_seq = self.seq_num_for_send.wrapping_add(1);
        let header = SmpHeader::data(self.sid, payload_len, next_seq, self.high_water_for_recv)?;
        self.seq_num_for_send = next_seq;
        self.last_high_water_for_recv = self.high_water_for_recv;
        // A request or attention starts a new response, so the server's time to
        // answer never counts against the reader's rate.
        self.restart_rate_block();
        Ok(header)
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
        let recycle_sid = match self.state {
            SmpSessionState::Established => {
                self.state = SmpSessionState::FinSent;
                false
            }
            SmpSessionState::FinReceived => {
                self.state = SmpSessionState::Closed;
                true
            }
            SmpSessionState::FinSent | SmpSessionState::Closed => return None,
        };
        self.last_high_water_for_recv = self.high_water_for_recv;
        self.refund_growth_if_drained();
        let hdr = SmpHeader::fin(self.sid, self.seq_num_for_send, self.high_water_for_recv);
        Some((hdr, recycle_sid))
    }

    /// Processes an inbound `DATA` packet (`MC-SMP 3.1.5.1` & `3.1.5.1.1`),
    /// copying `payload` out of the read buffer only once the frame is valid.
    pub(crate) fn on_recv_data(
        &mut self,
        header: &SmpHeader,
        payload: &[u8],
    ) -> TdsResult<RecvOutcome> {
        self.on_recv_payload(header, RecvPayload::Copy(payload))
    }

    /// As [`Self::on_recv_data`], for a payload the session's own reader split off
    /// the connection's read buffer instead of copying it into an arena. The reader
    /// consumes it before reading the stream again, so the buffer can be reused.
    pub(crate) fn on_recv_taken_data(
        &mut self,
        header: &SmpHeader,
        payload: Bytes,
    ) -> TdsResult<RecvOutcome> {
        self.on_recv_payload(header, RecvPayload::Taken(payload))
    }

    fn on_recv_payload(
        &mut self,
        header: &SmpHeader,
        payload: RecvPayload<'_>,
    ) -> TdsResult<RecvOutcome> {
        if matches!(
            self.state,
            SmpSessionState::FinReceived | SmpSessionState::Closed
        ) {
            return Err(Error::ProtocolError(format!(
                "SMP DATA received on session {} in state {:?} (MC-SMP 3.1.5.1.1)",
                self.sid, self.state
            )));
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

        // MC-SMP 3.1.5.1.1 Note: DATA received in FIN SENT is ignored, though it
        // still takes its place in the sequence and sets the peer's window
        // (3.1.5.2.1, 3.1.5.2.2), which the peer's later packets are checked against.
        if self.state == SmpSessionState::FinSent {
            self.seq_num_for_recv = header.seqnum;
            self.high_water_for_send = header.wndw;
            return Ok(RecvOutcome::default());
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
        let payload = match payload {
            RecvPayload::Copy(bytes) => self.copy_out(bytes),
            RecvPayload::Taken(bytes) => bytes,
        };
        self.recv_queue.push_back(payload);

        Ok(RecvOutcome {
            wake_senders,
            wake_readers: true,
            recycle_sid: false,
        })
    }

    /// Copies a received payload into the session's arena ([`RECV_ARENA_BYTES`]).
    fn copy_out(&mut self, payload: &[u8]) -> Bytes {
        if self.recv_arena.capacity() < payload.len() {
            if payload.len() < RECV_ARENA_MIN_PAYLOAD {
                return Bytes::copy_from_slice(payload);
            }
            let size = (payload.len() * RECV_ARENA_FRAMES)
                .min(RECV_ARENA_BYTES)
                .max(payload.len());
            if self.recv_spare_arena.try_reclaim(size) {
                std::mem::swap(&mut self.recv_arena, &mut self.recv_spare_arena);
            } else if !self.recv_arena.try_reclaim(size) {
                let full = std::mem::replace(&mut self.recv_arena, BytesMut::with_capacity(size));
                self.recv_spare_arena = full;
                #[cfg(test)]
                {
                    self.recv_arenas_allocated += 1;
                }
            }
        }
        self.recv_arena.extend_from_slice(payload);
        self.recv_arena.split().freeze()
    }

    /// Frees the arenas once nothing is queued, so an idle cached session holds
    /// no receive memory.
    pub(crate) fn release_recv_arena(&mut self) {
        if self.recv_queue.is_empty() {
            self.recv_arena = BytesMut::new();
            self.recv_spare_arena = BytesMut::new();
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_arena_capacity(&self) -> usize {
        self.recv_arena.capacity() + self.recv_spare_arena.capacity()
    }

    /// Processes an inbound `ACK` packet (`MC-SMP 3.1.5.1` & `3.1.5.1.2`).
    pub(crate) fn on_recv_ack(&mut self, header: &SmpHeader) -> TdsResult<RecvOutcome> {
        // In FinSent too: the DATA ignored there still advanced `seq_num_for_recv`.
        if matches!(
            self.state,
            SmpSessionState::FinReceived | SmpSessionState::Closed
        ) {
            return Err(Error::ProtocolError(format!(
                "SMP ACK received on session {} in state {:?} (MC-SMP 3.1.5.1.2)",
                self.sid, self.state
            )));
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

    /// Processes an inbound `FIN` packet (`MC-SMP 3.1.5.1` & `3.1.5.1.3`). Its
    /// `SEQNUM` may differ from the last `DATA`'s: the sender SHOULD keep it there
    /// (`MC-SMP 2.2.1`), and a mismatch MAY fail the transport, which this does not.
    pub(crate) fn on_recv_fin(&mut self, header: &SmpHeader) -> TdsResult<RecvOutcome> {
        if !seq_ge(header.wndw, self.high_water_for_send) {
            return Err(Error::ProtocolError(format!(
                "SMP FIN WNDW regressed on session {} (got {}, current {})",
                self.sid, header.wndw, self.high_water_for_send
            )));
        }
        if !seq_le(header.seqnum, self.high_water_for_recv) {
            return Err(Error::ProtocolError(format!(
                "SMP FIN SEQNUM {} exceeded receive window {} on session {} in state {:?} (MC-SMP 3.1.5.1)",
                header.seqnum, self.high_water_for_recv, self.sid, self.state
            )));
        }
        match self.state {
            SmpSessionState::Established => {
                self.state = SmpSessionState::FinReceived;
                self.refund_growth_if_drained();
                Ok(RecvOutcome {
                    wake_senders: true,
                    wake_readers: true,
                    recycle_sid: false,
                })
            }
            // MC-SMP 3.1.5.1.3: in FinSent, peer FIN completes close and recycles SID.
            SmpSessionState::FinSent => {
                self.state = SmpSessionState::Closed;
                self.recv_queue.clear();
                self.recv_buffered_bytes = 0;
                self.refund_growth_if_drained();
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
    /// Increments `high_water_for_recv` by 1, grows the window when the reader keeps
    /// up (reading `now` at most once), and returns `(payload, should_enqueue_ack)`.
    pub(crate) fn consume_recv_packet(
        &mut self,
        now: impl FnOnce() -> Instant,
    ) -> Option<(Bytes, bool)> {
        let payload = self.recv_queue.pop_front()?;
        if !payload.is_empty() {
            self.recv_payload_epoch = self.recv_payload_epoch.wrapping_add(1);
        }
        self.recv_buffered_bytes = self.recv_buffered_bytes.saturating_sub(payload.len());
        self.high_water_for_recv = self.high_water_for_recv.wrapping_add(1);

        let open = self.state == SmpSessionState::Established && !self.closing;
        let grew = open && self.count_toward_growth(payload.len(), now);
        // MC-SMP 3.1.5.2.3: delayed ACK once HighWaterForRecv - LastHighWaterForRecv
        // reaches the threshold; DATA sent in between piggybacks the window instead.
        // Growth is advertised at once, even off the threshold schedule.
        let unacked_advance = self
            .high_water_for_recv
            .wrapping_sub(self.last_high_water_for_recv);
        let should_ack =
            open && !self.ack_queued && (grew || unacked_advance >= self.ack_threshold);
        self.ack_queued |= should_ack;
        self.refund_growth_if_drained();
        Some((payload, should_ack))
    }

    /// Counts one retrieved packet toward the current block of `window` packets.
    /// When the block completes at [`WINDOW_GROWTH_MIN_BYTES_PER_SEC`] or faster,
    /// grows the window; returns `true` if it grew.
    fn count_toward_growth(&mut self, payload_len: usize, now: impl FnOnce() -> Instant) -> bool {
        if self.window >= self.max_window {
            return false;
        }
        self.block_packets += 1;
        self.block_bytes += payload_len;
        if self.block_packets == 1 {
            self.block_start = Some(now());
            return false;
        }
        if self.block_packets < self.window {
            return false;
        }
        let bytes = self.block_bytes as u128;
        let elapsed = self
            .block_start
            .map(|start| now().saturating_duration_since(start));
        self.restart_rate_block();
        let fast = elapsed.is_some_and(|elapsed| {
            bytes > 0
                && bytes * 1_000_000_000 >= WINDOW_GROWTH_MIN_BYTES_PER_SEC * elapsed.as_nanos()
        });
        fast && self.grow_window()
    }

    /// Borrows up to three more windows of credit from the pool, capped at
    /// `max_window`, and raises `high_water_for_recv` by the same amount, keeping it
    /// equal to packets retrieved plus `window`.
    fn grow_window(&mut self) -> bool {
        let want = (self.max_window - self.window).min(self.window.saturating_mul(3));
        let delta = self.growth_pool.reserve(want);
        if delta == 0 {
            return false;
        }
        self.window += delta;
        self.granted += delta;
        self.high_water_for_recv = self.high_water_for_recv.wrapping_add(delta);
        self.ack_threshold = ack_threshold(self.base_window, self.window);
        self.recv_budget = recv_budget(self.window);
        debug!(
            sid = self.sid,
            window = self.window,
            ack_threshold = self.ack_threshold,
            "SMP receive window grew"
        );
        true
    }

    fn restart_rate_block(&mut self) {
        self.block_start = None;
        self.block_packets = 0;
        self.block_bytes = 0;
    }

    /// Returns borrowed growth to the pool once the session can no longer buffer:
    /// it is past `FIN` and nothing it received is left.
    fn refund_growth_if_drained(&mut self) {
        if self.granted > 0
            && self.state != SmpSessionState::Established
            && self.recv_queue.is_empty()
        {
            self.growth_pool.release(std::mem::take(&mut self.granted));
        }
    }
}

impl Drop for SmpSessionCore {
    fn drop(&mut self) {
        // Free the queued payloads before their credit is lent to another session.
        self.recv_queue.clear();
        self.recv_arena = BytesMut::new();
        self.recv_spare_arena = BytesMut::new();
        self.growth_pool.release(std::mem::take(&mut self.granted));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::connection::transport::smp::header::SMP_HEADER_SIZE;

    use super::*;

    #[test]
    fn initial_adm_values() {
        let s = SmpSessionCore::fixed(0, INITIAL_SMP_WINDOW);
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
        let mut s = SmpSessionCore::fixed(1, INITIAL_SMP_WINDOW);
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
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: false,
                recycle_sid: false,
            }
        );
        assert_eq!(s.high_water_for_send, 6);
        assert!(s.try_reserve_send());

        for incoming_seq in [u32::MAX, 0, 1, 2] {
            let hdr = SmpHeader::data(1, 3, incoming_seq, 6).unwrap();
            let out = s.on_recv_data(&hdr, b"abc").expect("valid wrapped DATA");
            assert_eq!(
                out,
                RecvOutcome {
                    wake_senders: false,
                    wake_readers: true,
                    recycle_sid: false,
                }
            );
        }
        assert_eq!(s.seq_num_for_recv, 2);

        let overflow = SmpHeader::data(1, 3, 3, 6).unwrap();
        assert!(matches!(
            s.on_recv_data(&overflow, b"abc"),
            Err(Error::ProtocolError(_))
        ));

        let (_, ack1) = s.consume_recv_packet(Instant::now).unwrap();
        assert!(!ack1);
        let (_, ack2) = s.consume_recv_packet(Instant::now).unwrap();
        assert!(ack2);
        assert_eq!(s.high_water_for_recv, 4);
    }

    #[test]
    fn rejects_out_of_order_data() {
        let mut s = SmpSessionCore::fixed(2, INITIAL_SMP_WINDOW);
        let bad = SmpHeader::data(2, 1, 2, 4).unwrap();
        assert!(matches!(
            s.on_recv_data(&bad, b"x"),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn rejects_ack_seqnum_mismatch() {
        let mut s = SmpSessionCore::fixed(2, INITIAL_SMP_WINDOW);
        let bad_ack = SmpHeader::ack(2, 1, 6);
        assert!(matches!(
            s.on_recv_ack(&bad_ack),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn rejects_window_regression() {
        let mut s = SmpSessionCore::fixed(2, INITIAL_SMP_WINDOW);
        let bad_ack = SmpHeader::ack(2, 0, 3);
        assert!(matches!(
            s.on_recv_ack(&bad_ack),
            Err(Error::ProtocolError(_))
        ));

        let bad_data = SmpHeader::data(2, 1, 1, 3).unwrap();
        assert!(matches!(
            s.on_recv_data(&bad_data, b"x"),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn fin_sent_ignores_data_until_peer_fin() {
        let mut s = SmpSessionCore::fixed(3, INITIAL_SMP_WINDOW);
        assert!(s.mark_closing());
        let (fin_hdr, recycle) = s.stamp_fin().expect("emits FIN");
        assert_eq!(fin_hdr.seqnum, 0);
        assert!(!recycle);
        assert_eq!(s.state, SmpSessionState::FinSent);

        let late_data = SmpHeader::data(3, 4, 1, 4).unwrap();
        let out = s
            .on_recv_data(&late_data, b"late")
            .expect("DATA ignored in FinSent");
        assert_eq!(out, RecvOutcome::default());
        assert!(s.recv_queue.is_empty());

        let peer_fin = SmpHeader::fin(3, 1, 4);
        let out = s.on_recv_fin(&peer_fin).expect("FIN closes session");
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: true,
            }
        );
        assert_eq!(s.state, SmpSessionState::Closed);
    }

    #[test]
    fn fin_received_rejects_data_ack_fin() {
        let mut s = SmpSessionCore::fixed(4, INITIAL_SMP_WINDOW);
        let out = s.on_recv_fin(&SmpHeader::fin(4, 0, 4)).unwrap();
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: false,
            }
        );
        assert_eq!(s.state, SmpSessionState::FinReceived);

        assert!(matches!(
            s.on_recv_data(&SmpHeader::data(4, 1, 1, 4).unwrap(), b"a"),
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
        assert_eq!(s.stamp_fin(), Some((SmpHeader::fin(4, 0, 4), true)));
        assert_eq!(s.state, SmpSessionState::Closed);
    }

    /// Multi-frame late `DATA` and `ACK` packets arriving while the session is in
    /// `FinSent` still advance `seq_num_for_recv` and `high_water_for_send` for
    /// later packet validation (`MC-SMP 3.1.5.1.1` Note, `3.1.5.1.2`), and the
    /// peer's closing `FIN` clears any pre-existing queued packets (`3.1.5.1.3`).
    #[test]
    fn fin_sent_tracks_ignored_data_and_acks_for_later_validation() {
        let mut s = SmpSessionCore::fixed(3, INITIAL_SMP_WINDOW);
        // Queue one packet before closing to pin recv_queue / recv_buffered_bytes cleanup.
        s.on_recv_data(&SmpHeader::data(3, 6, 1, 4).unwrap(), b"queued")
            .unwrap();
        assert_eq!((s.recv_queue.len(), s.recv_buffered_bytes), (1, 6));

        assert!(s.mark_closing());
        assert!(!s.mark_closing(), "duplicate mark_closing returns false");
        assert!(!s.can_reserve_send());
        assert!(!s.try_reserve_send());

        let (fin_hdr, recycle) = s.stamp_fin().expect("emits FIN");
        assert_eq!(fin_hdr, SmpHeader::fin(3, 0, 4));
        assert!(!recycle);
        assert_eq!(s.state, SmpSessionState::FinSent);
        assert!(!s.mark_closing());
        assert_eq!(s.stamp_fin(), None, "duplicate stamp_fin in FinSent");
        assert!(!s.can_reserve_send());

        // Multiple late DATA frames with advancing WNDW are ignored without
        // queuing, while still updating sequence and peer window tracking.
        for seq in 2..=4u32 {
            let hdr = SmpHeader::data(3, 4, seq, 4 + seq).unwrap();
            let out = s.on_recv_data(&hdr, b"late").expect("ignored in FinSent");
            assert_eq!(out, RecvOutcome::default());
        }
        assert_eq!((s.seq_num_for_recv, s.high_water_for_send), (4, 8));
        assert_eq!((s.recv_queue.len(), s.recv_buffered_bytes), (1, 6));

        // Out-of-order late DATA and regressed WNDW are still rejected in FinSent.
        assert!(matches!(
            s.on_recv_data(&SmpHeader::data(3, 4, 4, 8).unwrap(), b"dup!"),
            Err(Error::ProtocolError(_))
        ));
        assert!(matches!(
            s.on_recv_data(&SmpHeader::data(3, 4, 5, 7).unwrap(), b"reg!"),
            Err(Error::ProtocolError(_))
        ));
        assert_eq!((s.seq_num_for_recv, s.high_water_for_send), (4, 8));

        // ACK in FinSent must match the updated seq_num_for_recv and not regress WNDW.
        let ack_out = s
            .on_recv_ack(&SmpHeader::ack(3, 4, 9))
            .expect("ACK accepted in FinSent");
        assert_eq!(
            ack_out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: false,
                recycle_sid: false,
            }
        );
        assert_eq!(s.high_water_for_send, 9);
        let noop_ack = s
            .on_recv_ack(&SmpHeader::ack(3, 4, 9))
            .expect("unchanged-WNDW ACK accepted in FinSent");
        assert_eq!(noop_ack, RecvOutcome::default());
        assert!(matches!(
            s.on_recv_ack(&SmpHeader::ack(3, 3, 9)),
            Err(Error::ProtocolError(_))
        ));
        assert!(matches!(
            s.on_recv_ack(&SmpHeader::ack(3, 4, 8)),
            Err(Error::ProtocolError(_))
        ));

        // FIN with regressed WNDW is rejected without closing.
        assert!(matches!(
            s.on_recv_fin(&SmpHeader::fin(3, 4, 8)),
            Err(Error::ProtocolError(_))
        ));
        assert_eq!(s.state, SmpSessionState::FinSent);

        // Valid peer FIN closes the session, recycles the SID, and clears queued payloads.
        let fin_out = s.on_recv_fin(&SmpHeader::fin(3, 4, 9)).unwrap();
        assert_eq!(
            fin_out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: true,
            }
        );
        assert_eq!(s.state, SmpSessionState::Closed);
        assert!(s.recv_queue.is_empty());
        assert_eq!(s.recv_buffered_bytes, 0);
        assert!(!s.mark_closing());
        assert_eq!(s.stamp_fin(), None);
        assert!(!s.can_reserve_send());
    }

    /// `on_recv_fin` rejects regressed `WNDW` in `Established`, `FinReceived`
    /// blocks send reservations, and `on_recv_data` enforces `recv_budget`
    /// without mutating session accounting on rejection.
    #[test]
    fn fin_received_and_recv_budget_enforce_bounds() {
        let mut s = SmpSessionCore::fixed(10, INITIAL_SMP_WINDOW);
        assert!(matches!(
            s.on_recv_fin(&SmpHeader::fin(10, 0, 3)),
            Err(Error::ProtocolError(m)) if m.contains("WNDW regressed")
        ));
        assert_eq!(s.state, SmpSessionState::Established);

        // Exceeding recv_budget rejects without advancing seq_num_for_recv or WNDW.
        s.recv_buffered_bytes = s.recv_budget - 3;
        let hdr = SmpHeader::data(10, 4, 1, 6).unwrap();
        assert!(matches!(
            s.on_recv_data(&hdr, b"over"),
            Err(Error::ProtocolError(m)) if m.contains("budget exceeded")
        ));
        assert_eq!(
            (
                s.seq_num_for_recv,
                s.high_water_for_send,
                s.recv_buffered_bytes
            ),
            (0, INITIAL_SMP_WINDOW, s.recv_budget - 3)
        );

        let fin_out = s.on_recv_fin(&SmpHeader::fin(10, 0, 4)).unwrap();
        assert_eq!(
            fin_out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: false,
            }
        );
        assert_eq!(s.state, SmpSessionState::FinReceived);
        assert!(!s.can_reserve_send());
        assert!(!s.try_reserve_send());
    }

    /// Pins every boolean field of `RecvOutcome` (`wake_senders`, `wake_readers`,
    /// `recycle_sid`) across every inbound handler (`on_recv_data`,
    /// `on_recv_taken_data`, `on_recv_ack`, `on_recv_fin`), state (`Established`,
    /// `Established` + `closing`, `FinSent`), and `WNDW` transition (unchanged,
    /// advancing, and wrapping past `u32::MAX`).
    #[test]
    fn recv_outcome_flags_match_every_state_and_window_transition() {
        let wake_readers_only = RecvOutcome {
            wake_senders: false,
            wake_readers: true,
            recycle_sid: false,
        };
        let wake_both = RecvOutcome {
            wake_senders: true,
            wake_readers: true,
            recycle_sid: false,
        };
        let wake_senders_only = RecvOutcome {
            wake_senders: true,
            wake_readers: false,
            recycle_sid: false,
        };
        let close_and_recycle = RecvOutcome {
            wake_senders: true,
            wake_readers: true,
            recycle_sid: true,
        };

        // 1. Established: DATA and taken DATA with unchanged vs advancing WNDW
        //    (including across u32::MAX wraparound), plus ACK unchanged vs advancing.
        let mut s = SmpSessionCore::fixed(2, 8);
        assert_eq!(
            s.on_recv_data(&SmpHeader::data(2, 1, 1, 4).unwrap(), b"a")
                .unwrap(),
            wake_readers_only
        );
        assert_eq!(
            s.on_recv_data(&SmpHeader::data(2, 1, 2, 6).unwrap(), b"b")
                .unwrap(),
            wake_both
        );
        assert_eq!(s.high_water_for_send, 6);
        assert_eq!(
            s.on_recv_taken_data(
                &SmpHeader::data(2, 1, 3, 6).unwrap(),
                Bytes::from_static(b"c"),
            )
            .unwrap(),
            wake_readers_only
        );
        assert_eq!(
            s.on_recv_taken_data(
                &SmpHeader::data(2, 1, 4, 8).unwrap(),
                Bytes::from_static(b"d"),
            )
            .unwrap(),
            wake_both
        );
        assert_eq!(s.high_water_for_send, 8);
        assert_eq!(
            s.on_recv_ack(&SmpHeader::ack(2, 4, 8)).unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            s.on_recv_ack(&SmpHeader::ack(2, 4, 10)).unwrap(),
            wake_senders_only
        );

        // DATA advancing WNDW across u32::MAX wraparound must wake senders.
        let mut wrapped = SmpSessionCore::fixed(3, INITIAL_SMP_WINDOW);
        wrapped.high_water_for_send = u32::MAX;
        assert_eq!(
            wrapped
                .on_recv_data(&SmpHeader::data(3, 1, 1, 1).unwrap(), b"w")
                .unwrap(),
            wake_both
        );
        assert_eq!(wrapped.high_water_for_send, 1);

        // 2. Established + closing (after mark_closing(), before stamp_fin()):
        //    inbound DATA/ACK still wake readers/senders and peer FIN transitions
        //    to FinReceived with both wakes and recycle_sid == false.
        let mut closing = SmpSessionCore::fixed(4, INITIAL_SMP_WINDOW);
        assert!(closing.mark_closing());
        assert_eq!(
            closing
                .on_recv_data(&SmpHeader::data(4, 1, 1, 4).unwrap(), b"a")
                .unwrap(),
            wake_readers_only
        );
        assert_eq!(
            closing
                .on_recv_data(&SmpHeader::data(4, 1, 2, 6).unwrap(), b"b")
                .unwrap(),
            wake_both
        );
        assert_eq!(
            closing.on_recv_ack(&SmpHeader::ack(4, 2, 6)).unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            closing.on_recv_ack(&SmpHeader::ack(4, 2, 8)).unwrap(),
            wake_senders_only
        );
        assert_eq!(
            closing.on_recv_fin(&SmpHeader::fin(4, 2, 8)).unwrap(),
            wake_both
        );
        assert_eq!(closing.state(), SmpSessionState::FinReceived);

        // 3. FinSent: DATA and taken DATA (unchanged or advancing WNDW) return
        //    RecvOutcome::default(); ACK reflects WNDW delta without waking readers;
        //    peer FIN returns wake_senders, wake_readers, and recycle_sid all true.
        let mut fin_sent = SmpSessionCore::fixed(5, 8);
        assert!(fin_sent.mark_closing());
        assert_eq!(fin_sent.stamp_fin(), Some((SmpHeader::fin(5, 0, 8), false)));
        assert_eq!(
            fin_sent
                .on_recv_data(&SmpHeader::data(5, 1, 1, 4).unwrap(), b"a")
                .unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            fin_sent
                .on_recv_data(&SmpHeader::data(5, 1, 2, 6).unwrap(), b"b")
                .unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            fin_sent
                .on_recv_taken_data(
                    &SmpHeader::data(5, 1, 3, 6).unwrap(),
                    Bytes::from_static(b"c"),
                )
                .unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            fin_sent
                .on_recv_taken_data(
                    &SmpHeader::data(5, 1, 4, 8).unwrap(),
                    Bytes::from_static(b"d"),
                )
                .unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            fin_sent.on_recv_ack(&SmpHeader::ack(5, 4, 8)).unwrap(),
            RecvOutcome::default()
        );
        assert_eq!(
            fin_sent.on_recv_ack(&SmpHeader::ack(5, 4, 10)).unwrap(),
            wake_senders_only
        );
        assert_eq!(
            fin_sent.on_recv_fin(&SmpHeader::fin(5, 4, 10)).unwrap(),
            close_and_recycle
        );
        assert_eq!(fin_sent.state(), SmpSessionState::Closed);
    }

    /// `awaits_peer_credit` distinguishes "open session with peer window
    /// exhausted while local quota has room" (`true`) from "fresh/credit
    /// available", "local quota full", and non-open states (`closing`,
    /// `FinSent`, `FinReceived`, `Closed`) (`false`), including across 32-bit
    /// `SEQNUM` wraparound.
    #[test]
    fn awaits_peer_credit_separates_peer_window_from_local_quota() {
        let cases = [
            // (label, seq_num_for_send, reserved_sends, high_water_for_send, expected_awaits, expected_can_reserve)
            ("fresh session", 0u32, 0u32, INITIAL_SMP_WINDOW, false, true),
            (
                "all 4 local quota slots reserved at default window",
                0,
                INITIAL_SMP_WINDOW,
                INITIAL_SMP_WINDOW,
                false,
                false,
            ),
            (
                "all 4 local quota slots reserved with large peer window",
                0,
                MAX_LOCAL_INFLIGHT_SENDS_PER_SID,
                100,
                false,
                false,
            ),
            (
                "peer window spent after stamping 4 frames, quota free",
                INITIAL_SMP_WINDOW,
                0,
                INITIAL_SMP_WINDOW,
                true,
                false,
            ),
            (
                "peer window spent by stamped + reserved, quota still free",
                2,
                2,
                INITIAL_SMP_WINDOW,
                true,
                false,
            ),
            (
                "peer grants 1 credit while 2 reserved",
                2,
                2,
                INITIAL_SMP_WINDOW + 1,
                false,
                true,
            ),
            (
                "wraparound: credit available across u32::MAX -> 0",
                u32::MAX - 1,
                0,
                1,
                false,
                true,
            ),
            (
                "wraparound: 1 credit left across u32::MAX -> 0",
                u32::MAX - 1,
                2,
                1,
                false,
                true,
            ),
            (
                "wraparound: stamped + reserved reaches wrapped high_water",
                u32::MAX - 1,
                3,
                1,
                true,
                false,
            ),
            (
                "wraparound: seq caught up to wrapped high_water",
                1,
                0,
                1,
                true,
                false,
            ),
            (
                "wraparound: local quota full at wrap boundary",
                u32::MAX - 3,
                MAX_LOCAL_INFLIGHT_SENDS_PER_SID,
                0,
                false,
                false,
            ),
        ];

        for (label, seq, reserved, high_water, expected_awaits, expected_can_reserve) in cases {
            let mut s = SmpSessionCore::fixed(11, INITIAL_SMP_WINDOW);
            s.seq_num_for_send = seq;
            s.reserved_sends = reserved;
            s.high_water_for_send = high_water;
            assert_eq!(s.awaits_peer_credit(), expected_awaits, "{label}");
            assert_eq!(s.can_reserve_send(), expected_can_reserve, "{label}");
        }

        let spent_session = |sid: u16| {
            let mut s = SmpSessionCore::fixed(sid, INITIAL_SMP_WINDOW);
            for _ in 0..INITIAL_SMP_WINDOW {
                assert!(s.try_reserve_send());
                s.stamp_data(1).unwrap();
            }
            assert!(s.awaits_peer_credit(), "baseline spent open session");
            assert!(!s.can_reserve_send());
            s
        };

        // Client-first close: `closing` (still Established) -> FinSent -> Closed.
        let mut client_close = spent_session(12);
        assert!(client_close.mark_closing());
        assert_eq!(client_close.state(), SmpSessionState::Established);
        assert!(!client_close.awaits_peer_credit(), "Established + closing");
        assert!(!client_close.can_reserve_send(), "Established + closing");

        assert!(client_close.stamp_fin().is_some());
        assert_eq!(client_close.state(), SmpSessionState::FinSent);
        assert!(!client_close.awaits_peer_credit(), "FinSent");
        assert!(!client_close.can_reserve_send(), "FinSent");

        client_close
            .on_recv_fin(&SmpHeader::fin(12, 0, INITIAL_SMP_WINDOW))
            .unwrap();
        assert_eq!(client_close.state(), SmpSessionState::Closed);
        assert!(!client_close.awaits_peer_credit(), "Closed (client-first)");
        assert!(!client_close.can_reserve_send(), "Closed (client-first)");

        // Server-first close: FinReceived (closing == false) -> Closed.
        let mut server_close = spent_session(13);
        server_close
            .on_recv_fin(&SmpHeader::fin(13, 0, INITIAL_SMP_WINDOW))
            .unwrap();
        assert_eq!(server_close.state(), SmpSessionState::FinReceived);
        assert!(!server_close.is_closing());
        assert!(!server_close.awaits_peer_credit(), "FinReceived");
        assert!(!server_close.can_reserve_send(), "FinReceived");

        assert!(server_close.mark_closing());
        assert!(server_close.stamp_fin().is_some());
        assert_eq!(server_close.state(), SmpSessionState::Closed);
        assert!(!server_close.awaits_peer_credit(), "Closed (server-first)");
        assert!(!server_close.can_reserve_send(), "Closed (server-first)");
    }

    /// `release_reserved_send` restores a local send slot after abort, and
    /// `stamp_data` rejects an exhausted send window without advancing `SEQNUM`.
    #[test]
    fn send_reservation_release_and_window_exhaustion_accounting() {
        let mut s = SmpSessionCore::fixed(12, INITIAL_SMP_WINDOW);
        for _ in 0..MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            assert!(s.try_reserve_send());
        }
        assert!(!s.can_reserve_send());
        s.release_reserved_send();
        assert_eq!(s.reserved_sends, MAX_LOCAL_INFLIGHT_SENDS_PER_SID - 1);
        assert!(s.can_reserve_send());
        assert!(s.try_reserve_send());

        // Exhaust send window and verify stamp_data refuses to advance past high_water.
        let mut s = SmpSessionCore::fixed(13, INITIAL_SMP_WINDOW);
        s.seq_num_for_send = INITIAL_SMP_WINDOW;
        s.reserved_sends = 1;
        assert!(matches!(
            s.stamp_data(4),
            Err(Error::ProtocolError(m)) if m.contains("send window exhausted")
        ));
        assert_eq!(
            (
                s.reserved_sends,
                s.seq_num_for_send,
                s.last_high_water_for_recv
            ),
            (0, INITIAL_SMP_WINDOW, INITIAL_SMP_WINDOW)
        );
    }

    /// Pins the remaining `pub(crate)` / `test-util` transition helpers:
    /// `begin_reader_wait`/`end_reader_wait`, `syn_stamped`, and
    /// `SmpRecvGrowthPool::grants`.
    #[test]
    fn reader_wait_syn_stamped_and_growth_pool_grants_track_transitions() {
        let pool = Arc::new(SmpRecvGrowthPool::new(20));
        assert_eq!(pool.grants(), 0);

        let mut s = SmpSessionCore::new(14, SmpRecvWindow { base: 4, max: 64 }, pool.clone());
        assert!(!s.syn_stamped);
        assert!(!s.end_reader_wait());
        assert!(s.begin_reader_wait());
        assert!(!s.begin_reader_wait(), "already waiting");
        assert!(s.end_reader_wait());
        assert!(!s.end_reader_wait(), "already cleared");
        assert!(s.begin_reader_wait());

        let syn = s.stamp_syn();
        assert!(s.syn_stamped);
        assert_eq!(syn, SmpHeader::syn(14, 4));
        assert_eq!(s.last_high_water_for_recv, 4);

        // Two fast blocks borrow 12 then 8 (exhausting the 20-packet pool).
        let now = Instant::now();
        deliver(&mut s, 4, 8000);
        retrieve(&mut s, 4, now, Duration::ZERO);
        assert_eq!(
            (s.granted_growth(), pool.grants(), pool.available()),
            (12, 1, 8)
        );

        deliver(&mut s, 16, 8000);
        retrieve(&mut s, 16, now, Duration::ZERO);
        assert_eq!(
            (s.granted_growth(), pool.grants(), pool.available()),
            (20, 2, 0)
        );

        // Exhausted pool records no further grant on another fast block.
        deliver(&mut s, 24, 8000);
        retrieve(&mut s, 24, now, Duration::ZERO);
        assert_eq!(
            (s.granted_growth(), pool.grants(), pool.available()),
            (20, 2, 0)
        );

        // Dropping the session returns credit while retaining cumulative grant count.
        drop(s);
        assert_eq!((pool.grants(), pool.available()), (2, 20));
    }

    /// Pins every read-only `pub(crate)` accessor on `SmpSessionCore` across
    /// `SYN`, send reservation/stamping, zero-byte vs non-empty `DATA` queuing,
    /// `closing` (before `stamp_fin()`), `FinSent`, and `Closed`.
    #[test]
    fn read_only_accessors_reflect_lifecycle_queue_and_closing_data_transitions() {
        let mut s = SmpSessionCore::fixed(17, INITIAL_SMP_WINDOW);
        assert_eq!(s.state(), SmpSessionState::Established);
        assert!(!s.is_closing());
        assert!(!s.is_syn_stamped());
        assert_eq!(s.reserved_sends(), 0);
        assert!(!s.has_recv_data());
        assert!(!s.front_recv_is_empty());

        let _ = s.stamp_syn();
        assert!(s.is_syn_stamped());

        assert!(s.try_reserve_send());
        assert!(s.try_reserve_send());
        assert_eq!(s.reserved_sends(), 2);
        s.stamp_data(4).unwrap();
        assert_eq!(s.reserved_sends(), 1);
        s.release_reserved_send();
        assert_eq!(s.reserved_sends(), 0);

        // Zero-byte DATA at the front sets both `has_recv_data` and `front_recv_is_empty`.
        s.on_recv_data(&SmpHeader::data(17, 0, 1, 4).unwrap(), b"")
            .unwrap();
        s.on_recv_data(&SmpHeader::data(17, 3, 2, 4).unwrap(), b"abc")
            .unwrap();
        assert!(s.has_recv_data());
        assert!(s.front_recv_is_empty());

        let (empty, _) = s.consume_recv_packet(Instant::now).unwrap();
        assert!(empty.is_empty());
        assert!(s.has_recv_data());
        assert!(!s.front_recv_is_empty());

        // While `closing` (after `mark_closing()`, before `stamp_fin()`), state stays
        // `Established` and inbound DATA continues to be validated and buffered, while
        // `consume_recv_packet` suppresses new ACKs.
        assert!(s.mark_closing());
        assert!(s.is_closing());
        assert_eq!(s.state(), SmpSessionState::Established);
        let closing_data_out = s
            .on_recv_data(&SmpHeader::data(17, 2, 3, 4).unwrap(), b"hi")
            .unwrap();
        assert_eq!(
            closing_data_out,
            RecvOutcome {
                wake_senders: false,
                wake_readers: true,
                recycle_sid: false,
            }
        );
        let (second, should_ack) = s.consume_recv_packet(Instant::now).unwrap();
        assert_eq!(second.as_ref(), b"abc");
        assert!(!should_ack, "closing suppresses new ACKs");
        assert!(s.has_recv_data());

        // `stamp_fin()` transitions to `FinSent`; peer FIN clears remaining queued DATA.
        let (_, recycle) = s.stamp_fin().unwrap();
        assert!(!recycle);
        assert_eq!(s.state(), SmpSessionState::FinSent);
        assert!(s.has_recv_data());
        let out = s.on_recv_fin(&SmpHeader::fin(17, 3, 4)).unwrap();
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: true,
            }
        );
        assert_eq!(s.state(), SmpSessionState::Closed);
        assert!(!s.has_recv_data());
        assert!(!s.front_recv_is_empty());
    }

    /// Scalar `From<u32>` and any `SmpRecvWindow` with `max <= base` request a
    /// fixed window that never grows, even when the requested value exceeds
    /// `MAX_SMP_RECV_WINDOW` (`64`), while intentional `max > base` growth
    /// remains preserved.
    #[test]
    fn fixed_recv_window_never_gains_growth_when_clamped() {
        for (input, expected_base) in [
            (0u32, INITIAL_SMP_WINDOW),
            (1, INITIAL_SMP_WINDOW),
            (INITIAL_SMP_WINDOW, INITIAL_SMP_WINDOW),
            (16, 16),
            (MAX_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW),
            (MAX_SMP_RECV_WINDOW + 1, MAX_SMP_RECV_WINDOW),
            (128, MAX_SMP_RECV_WINDOW),
            (u32::MAX, MAX_SMP_RECV_WINDOW),
        ] {
            let expected = SmpRecvWindow {
                base: expected_base,
                max: expected_base,
            };
            let from_u32 = SmpRecvWindow::from(input);
            assert_eq!(from_u32, expected, "From<u32>({input})");
            assert_eq!(from_u32.clamped(), expected, "From<u32>({input}).clamped()");
            assert_eq!(
                from_u32.growth_pool_size(),
                0,
                "From<u32>({input}).growth_pool_size()"
            );

            // Struct literals with max <= base must stay fixed after clamping too.
            let literal = SmpRecvWindow {
                base: input,
                max: input,
            };
            assert_eq!(literal.clamped(), expected, "literal {input}.clamped()");
            assert_eq!(literal.growth_pool_size(), 0, "literal {input} pool size");
        }

        // Inverted bounds (max < base above 64) also request no growth.
        let inverted = SmpRecvWindow {
            base: 128,
            max: 100,
        };
        assert_eq!(
            inverted.clamped(),
            SmpRecvWindow {
                base: MAX_SMP_RECV_WINDOW,
                max: MAX_SMP_RECV_WINDOW,
            }
        );
        assert_eq!(inverted.growth_pool_size(), 0);

        // Intentional growth (max > base) still clamps base to 4..=64 and max to base..=1024.
        for (window, expected_base, expected_max) in [
            (SmpRecvWindow { base: 0, max: 32 }, INITIAL_SMP_WINDOW, 32),
            (
                SmpRecvWindow { base: 64, max: 128 },
                MAX_SMP_RECV_WINDOW,
                128,
            ),
            (
                SmpRecvWindow {
                    base: 64,
                    max: 2048,
                },
                MAX_SMP_RECV_WINDOW,
                MAX_GROWN_SMP_RECV_WINDOW,
            ),
            (
                SmpRecvWindow { base: 65, max: 128 },
                MAX_SMP_RECV_WINDOW,
                128,
            ),
        ] {
            assert_eq!(
                window.clamped(),
                SmpRecvWindow {
                    base: expected_base,
                    max: expected_max,
                },
                "{window:?}"
            );
            assert_eq!(
                window.growth_pool_size(),
                expected_max - expected_base,
                "{window:?}"
            );
        }

        // End-to-end session check with a non-empty pool: From<u32>(128) and
        // `SmpSessionCore::fixed(_, 128)` must never borrow growth on fast reads.
        let pool = Arc::new(SmpRecvGrowthPool::new(512));
        let mut s = SmpSessionCore::new(15, SmpRecvWindow::from(128), pool.clone());
        assert_eq!(
            (s.window, s.max_window),
            (MAX_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW)
        );
        deliver(&mut s, MAX_SMP_RECV_WINDOW, 8000);
        retrieve(&mut s, MAX_SMP_RECV_WINDOW, Instant::now(), Duration::ZERO);
        assert_eq!(s.window, MAX_SMP_RECV_WINDOW);
        assert_eq!(s.granted_growth(), 0);
        assert_eq!((pool.grants(), pool.available()), (0, 512));

        let fixed = SmpSessionCore::fixed(16, 128);
        assert_eq!(
            (fixed.window, fixed.max_window),
            (MAX_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW)
        );
    }

    /// A frame reserved before the peer's `FIN` arrived is not stamped after it
    /// (`MC-SMP 3.1.5.1.3`): it gives up its reservation and uses no `SEQNUM`.
    #[test]
    fn a_frame_reserved_before_the_peer_fin_is_not_stamped_after_it() {
        let mut s = SmpSessionCore::fixed(5, INITIAL_SMP_WINDOW);
        assert!(s.try_reserve_send());
        s.on_recv_fin(&SmpHeader::fin(5, 0, 4)).unwrap();
        assert!(matches!(
            s.stamp_data(3),
            Err(Error::ConnectionClosed(m)) if m.contains("FinReceived")
        ));
        assert_eq!((s.reserved_sends, s.seq_num_for_send), (0, 0));
    }

    /// No `ACK` is stamped once the session left `Established`, though one was
    /// due: the peer may already have recycled the SID.
    #[test]
    fn no_ack_is_stamped_after_the_peer_fin() {
        let mut s = SmpSessionCore::fixed(6, INITIAL_SMP_WINDOW);
        for seq in 1..=2u32 {
            let hdr = SmpHeader::data(6, 1, seq, 4).unwrap();
            s.on_recv_data(&hdr, b"x").unwrap();
        }
        assert!(!s.consume_recv_packet(Instant::now).unwrap().1);
        assert!(
            s.consume_recv_packet(Instant::now).unwrap().1,
            "an ACK is due"
        );
        s.on_recv_fin(&SmpHeader::fin(6, 0, 4)).unwrap();
        assert_eq!(s.stamp_ack_if_needed(), None);
    }

    /// A `FIN`'s `SEQNUM` is checked against the receive window across the wrap
    /// (`MC-SMP 3.1.5.1`, `3.1.5.2`): the window's last `SEQNUM` and the ones behind
    /// it are accepted, and the one past it fails.
    #[test]
    fn a_fin_is_checked_against_the_receive_window_across_the_wrap() {
        let mut s = SmpSessionCore::fixed(7, INITIAL_SMP_WINDOW);
        s.seq_num_for_recv = u32::MAX - 1;
        s.high_water_for_recv = 2;
        assert!(matches!(
            s.on_recv_fin(&SmpHeader::fin(7, 3, 4)),
            Err(Error::ProtocolError(m))
                if m == "SMP FIN SEQNUM 3 exceeded receive window 2 on session 7 in state Established (MC-SMP 3.1.5.1)"
        ));
        s.on_recv_fin(&SmpHeader::fin(7, u32::MAX, 4)).unwrap();
        assert_eq!(s.state, SmpSessionState::FinReceived);
    }
    #[test]
    fn local_send_quota_bounds_large_peer_window() {
        let mut s = SmpSessionCore::fixed(7, INITIAL_SMP_WINDOW);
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
            s.on_recv_data(&hdr, b"x")
                .expect("DATA within the advertised window");
        }
        let mut acked = Vec::new();
        while let Some((_, should_ack)) = s.consume_recv_packet(Instant::now) {
            if should_ack {
                acked.push(s.stamp_ack_if_needed().expect("ACK stamped").wndw);
            }
        }
        acked
    }

    #[test]
    fn wide_window_admits_full_credit_and_acks_every_quarter() {
        let mut s = SmpSessionCore::fixed(9, 64);
        assert_eq!(s.stamp_syn(), SmpHeader::syn(9, 64));

        // The peer may send all 64 packets without hearing back.
        assert_eq!(deliver_and_retrieve(&mut s, 64), vec![80, 96, 112, 128]);

        // Credit beyond the advertised high-water mark is still refused.
        for seq in 65..=128 {
            let hdr = SmpHeader::data(9, 1, seq, 4).unwrap();
            s.on_recv_data(&hdr, b"x").unwrap();
        }
        let over = SmpHeader::data(9, 1, 129, 4).unwrap();
        assert!(matches!(
            s.on_recv_data(&over, b"x"),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn one_queued_ack_per_session_carries_the_latest_window() {
        let mut s = SmpSessionCore::fixed(2, 64);
        for seq in 1..=56u32 {
            let hdr = SmpHeader::data(2, 1, seq, 4).unwrap();
            s.on_recv_data(&hdr, b"x").unwrap();
        }
        // The driver has not dequeued the ACK yet: later retrievals do not queue more.
        let signals: Vec<bool> = (0..40)
            .map(|_| s.consume_recv_packet(Instant::now).unwrap().1)
            .collect();
        assert_eq!(signals.iter().filter(|&&queued| queued).count(), 1);
        assert!(signals[15], "the 16th retrieval reaches the threshold");
        assert_eq!(s.stamp_ack_if_needed(), Some(SmpHeader::ack(2, 0, 104)));

        // A fresh quarter window must be retrieved before the next ACK.
        let signals: Vec<bool> = (0..16)
            .map(|_| s.consume_recv_packet(Instant::now).unwrap().1)
            .collect();
        assert_eq!(signals.iter().filter(|&&queued| queued).count(), 1);
        assert!(signals[15]);
        assert_eq!(s.stamp_ack_if_needed(), Some(SmpHeader::ack(2, 0, 120)));
    }

    /// The delayed-ACK threshold never exceeds the window, so once the client
    /// retrieves everything a compliant peer sent and the signaled ACKs are stamped,
    /// the peer holds at least `window - threshold + 1` packets of credit (no
    /// flow-control deadlock), with or without window growth.
    #[test]
    fn retrieving_everything_sent_always_leaves_peer_credit() {
        for requested in [0, 1, 4, 5, 11, 12, 16, 63, 64, 65, 10_000] {
            for max in [requested, MAX_GROWN_SMP_RECV_WINDOW] {
                let window = SmpRecvWindow {
                    base: requested,
                    max,
                };
                let pool = Arc::new(SmpRecvGrowthPool::new(window.growth_pool_size()));
                let mut s = SmpSessionCore::new(1, window, pool);
                let mut advertised = s.stamp_syn().wndw;
                let mut sent = 0u32;
                // Every retrieval at one instant: a fast reader that grows if it may.
                let at = Instant::now();
                for round in 0..8 {
                    let credit = advertised - sent;
                    let min_credit = s.window - s.ack_threshold + 1;
                    assert!(
                        credit >= min_credit,
                        "{window:?} round {round}: credit {credit} < {min_credit}"
                    );
                    for _ in 0..credit {
                        sent += 1;
                        let hdr = SmpHeader::data(1, 1, sent, 4).unwrap();
                        s.on_recv_data(&hdr, b"x").unwrap();
                    }
                    while let Some((_, should_ack)) = s.consume_recv_packet(|| at) {
                        if should_ack {
                            advertised = s.stamp_ack_if_needed().expect("ACK stamped").wndw;
                        }
                    }
                }
                let grows = window.clamped().max > window.clamped().base;
                assert_eq!(s.window, window.clamped().max, "{window:?} grows: {grows}");
            }
        }
    }

    static PACKET: [u8; 8000] = [0; 8000];

    /// A session with a 64-packet base window that may grow to 1024, sharing `pool`.
    fn growing(sid: u16, pool: &Arc<SmpRecvGrowthPool>) -> SmpSessionCore {
        let window = SmpRecvWindow {
            base: 64,
            max: 1024,
        };
        SmpSessionCore::new(sid, window, Arc::clone(pool))
    }

    /// Receives `count` DATA packets of `len` bytes after `seq_num_for_recv`.
    fn deliver(s: &mut SmpSessionCore, count: u32, len: usize) {
        for _ in 0..count {
            let seq = s.seq_num_for_recv.wrapping_add(1);
            let hdr = SmpHeader::data(s.sid, len, seq, s.high_water_for_send).unwrap();
            s.on_recv_data(&hdr, &PACKET[..len])
                .expect("DATA within the advertised window");
        }
    }

    /// Retrieves `count` packets, one every `gap` from `start`, stamping each
    /// signaled ACK as the driver would. Returns the WNDW values the ACKs advertised.
    fn retrieve(s: &mut SmpSessionCore, count: u32, start: Instant, gap: Duration) -> Vec<u32> {
        let mut acked = Vec::new();
        for i in 0..count {
            let (_, should_ack) = s
                .consume_recv_packet(|| start + gap * i)
                .expect("packet queued");
            if should_ack {
                acked.push(s.stamp_ack_if_needed().expect("ACK stamped").wndw);
            }
        }
        acked
    }

    #[test]
    fn fast_reader_grows_its_window_and_acks_less_often() {
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = growing(1, &pool);
        let t0 = Instant::now();
        let fast = Duration::from_micros(200);
        assert_eq!(s.stamp_syn().wndw, 64);

        // 64 packets of 8000 bytes retrieved in 12.6 ms (39 MiB/s): 64 -> 256 packets,
        // advertised at once, and an ACK every half window from then on.
        deliver(&mut s, 64, 8000);
        assert_eq!(retrieve(&mut s, 64, t0, fast), vec![80, 96, 112, 320]);
        assert_eq!(
            (s.window, s.ack_threshold, s.granted, pool.available()),
            (256, 128, 192, 768)
        );

        // The next block is a whole grown window; it grows to the 1024-packet cap.
        deliver(&mut s, 256, 8000);
        assert_eq!(retrieve(&mut s, 256, t0, fast / 4), vec![448, 1344]);
        assert_eq!(
            (s.window, s.ack_threshold, s.granted, pool.available()),
            (1024, 512, 960, 0)
        );

        deliver(&mut s, 1024, 8000);
        assert_eq!(retrieve(&mut s, 1024, t0, fast / 16), vec![1856, 2368]);
        assert_eq!(s.window, 1024);
    }

    #[test]
    fn growth_needs_32_mib_per_second_of_payload() {
        // 64 x 8000 bytes over 63 gaps: 240 us is 32.3 MiB/s, 245 us is 31.6 MiB/s.
        for (gap_us, grows) in [(240, true), (245, false)] {
            let pool = Arc::new(SmpRecvGrowthPool::new(960));
            let mut s = growing(1, &pool);
            deliver(&mut s, 64, 8000);
            retrieve(&mut s, 64, Instant::now(), Duration::from_micros(gap_us));
            assert_eq!(s.window > 64, grows, "{gap_us} us per packet");
        }

        // The rate counts bytes: half the packets empty at a fast pace is too slow.
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = growing(1, &pool);
        deliver(&mut s, 32, 8000);
        deliver(&mut s, 32, 0);
        retrieve(&mut s, 64, Instant::now(), Duration::from_micros(200));
        assert_eq!(s.window, 64);
    }

    #[test]
    fn rate_blocks_restart_with_each_response_and_include_pauses() {
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = growing(1, &pool);
        let t0 = Instant::now();
        let fast = Duration::from_micros(200);

        // A request between two fast halves restarts the block.
        deliver(&mut s, 32, 8000);
        retrieve(&mut s, 32, t0, fast);
        assert!(s.try_reserve_send());
        s.stamp_data(3).unwrap();
        deliver(&mut s, 32, 8000);
        retrieve(&mut s, 32, t0, fast);
        assert_eq!(s.window, 64);

        // A block that spans a 50 ms pause is slow; the next fast block grows.
        let resume = t0 + Duration::from_millis(50);
        deliver(&mut s, 32, 8000);
        retrieve(&mut s, 32, resume, fast);
        assert_eq!(s.window, 64);
        deliver(&mut s, 64, 8000);
        retrieve(&mut s, 64, resume + Duration::from_millis(10), fast);
        assert_eq!(s.window, 256);
    }

    #[test]
    fn growth_needs_an_open_session_and_payload_bytes() {
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let at = Instant::now();

        // Empty DATA retrieved at once is no evidence of a fast reader.
        let mut empty = growing(1, &pool);
        deliver(&mut empty, 64, 0);
        retrieve(&mut empty, 64, at, Duration::ZERO);

        let mut closing = growing(2, &pool);
        deliver(&mut closing, 64, 8000);
        assert!(closing.mark_closing());
        retrieve(&mut closing, 64, at, Duration::ZERO);

        let mut fin = growing(3, &pool);
        deliver(&mut fin, 64, 8000);
        fin.on_recv_fin(&SmpHeader::fin(3, 0, 4)).unwrap();
        retrieve(&mut fin, 64, at, Duration::ZERO);

        assert_eq!((empty.window, closing.window, fin.window), (64, 64, 64));
        assert_eq!(pool.available(), 960);
    }

    #[test]
    fn partial_grant_sizes_the_window_and_the_next_block() {
        let pool = Arc::new(SmpRecvGrowthPool::new(11));
        let mut s = growing(1, &pool);
        let at = Instant::now();
        deliver(&mut s, 64, 8000);
        retrieve(&mut s, 64, at, Duration::ZERO);
        assert_eq!(
            (s.window, s.ack_threshold, s.granted, pool.available()),
            (75, 37, 11, 0)
        );

        // Credit freed elsewhere is taken by the 75th packet of the next block.
        pool.release(100);
        deliver(&mut s, 74, 8000);
        retrieve(&mut s, 74, at, Duration::ZERO);
        assert_eq!(s.window, 75);
        deliver(&mut s, 1, 8000);
        retrieve(&mut s, 1, at, Duration::ZERO);
        assert_eq!((s.window, s.granted, pool.available()), (175, 111, 0));
    }

    #[test]
    fn growth_is_advertised_at_once_even_off_the_ack_schedule() {
        // A one-packet grant: 64 -> 65 packets, with an ACK every 32 from then on.
        for (pool_size, advertised) in [(1, Some(129)), (0, None)] {
            let pool = Arc::new(SmpRecvGrowthPool::new(pool_size));
            let mut s = growing(1, &pool);
            let at = Instant::now();
            deliver(&mut s, 64, 8000);
            // The driver stamps the first ACK two retrievals late...
            let queued = (0..18)
                .filter(|_| s.consume_recv_packet(|| at).unwrap().1)
                .count();
            assert_eq!(queued, 1);
            assert_eq!(s.stamp_ack_if_needed().unwrap().wndw, 82);
            assert_eq!(retrieve(&mut s, 45, at, Duration::ZERO), vec![98, 114]);
            // ...so the block ends with 15 unadvertised packets, growth included,
            // below the new threshold of 32.
            let (_, should_ack) = s.consume_recv_packet(|| at).unwrap();
            let acked = should_ack.then(|| s.stamp_ack_if_needed().unwrap().wndw);
            assert_eq!(acked, advertised, "pool of {pool_size}");
        }
    }

    #[test]
    fn growth_reaches_the_peer_through_a_queued_ack_data_or_fin() {
        let at = Instant::now();
        // The ACK signaled at the 48th retrieval is still queued when the block grows.
        let grown_with_ack_queued = |pool: &Arc<SmpRecvGrowthPool>| {
            let mut s = growing(1, pool);
            deliver(&mut s, 64, 8000);
            assert_eq!(retrieve(&mut s, 47, at, Duration::ZERO), vec![80, 96]);
            let signals: Vec<bool> = (0..17)
                .map(|_| s.consume_recv_packet(|| at).unwrap().1)
                .collect();
            assert_eq!(signals, [vec![true], vec![false; 16]].concat());
            assert_eq!(s.window, 256);
            s
        };

        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = grown_with_ack_queued(&pool);
        assert_eq!(s.stamp_ack_if_needed().unwrap().wndw, 320);

        // DATA stamped first piggybacks the growth, so the queued ACK is elided and
        // the next one follows a grown threshold later.
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = grown_with_ack_queued(&pool);
        assert!(s.try_reserve_send());
        assert_eq!(s.stamp_data(1).unwrap().wndw, 320);
        assert_eq!(s.stamp_ack_if_needed(), None);
        deliver(&mut s, 128, 8000);
        assert_eq!(retrieve(&mut s, 128, at, Duration::ZERO), vec![448]);

        // So does a FIN, after which the session no longer needs its growth.
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = grown_with_ack_queued(&pool);
        assert!(s.mark_closing());
        assert_eq!(s.stamp_fin().unwrap().0.wndw, 320);
        assert_eq!(s.last_high_water_for_recv, 320);
        assert_eq!(s.stamp_ack_if_needed(), None);
        assert_eq!(pool.available(), 960);
    }

    #[test]
    fn peer_fin_with_nothing_queued_returns_growth_at_once() {
        let at = Instant::now();
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = growing(1, &pool);
        deliver(&mut s, 64, 8000);
        retrieve(&mut s, 64, at, Duration::ZERO);
        assert!(!s.has_recv_data());
        assert_eq!(s.granted_growth(), 192);
        assert_eq!(pool.available(), 768);

        let out = s.on_recv_fin(&SmpHeader::fin(1, 0, 4)).unwrap();
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: true,
                wake_readers: true,
                recycle_sid: false,
            }
        );
        assert_eq!(s.state(), SmpSessionState::FinReceived);
        assert_eq!(s.granted_growth(), 0);
        assert_eq!(pool.available(), 960);
    }

    #[test]
    fn growth_returns_to_the_pool_once_the_session_cannot_buffer() {
        let at = Instant::now();
        // Grown to 256 packets, with ten packets left unread.
        let grown = |pool: &Arc<SmpRecvGrowthPool>| {
            let mut s = growing(1, pool);
            deliver(&mut s, 64, 8000);
            retrieve(&mut s, 64, at, Duration::ZERO);
            deliver(&mut s, 10, 8000);
            assert_eq!(pool.available(), 768);
            s
        };

        // After the peer's FIN the queued packets still belong to the reader, so the
        // growth returns with the last of them, and only once.
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = grown(&pool);
        s.on_recv_fin(&SmpHeader::fin(1, 0, 4)).unwrap();
        retrieve(&mut s, 9, at, Duration::ZERO);
        assert_eq!(pool.available(), 768);
        retrieve(&mut s, 1, at, Duration::ZERO);
        assert_eq!(pool.available(), 960);
        assert!(s.mark_closing());
        s.stamp_fin().unwrap();
        drop(s);
        assert_eq!(pool.available(), 960);

        // After our FIN the unread packets wait for the peer's FIN, which discards them.
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = grown(&pool);
        assert!(s.mark_closing());
        s.stamp_fin().unwrap();
        assert_eq!(pool.available(), 768);
        s.on_recv_fin(&SmpHeader::fin(1, 0, 4)).unwrap();
        assert_eq!(pool.available(), 960);

        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        drop(grown(&pool));
        assert_eq!(pool.available(), 960);
    }

    /// Random interleavings of streaming, FINs and drops across sessions sharing one
    /// pool never lend more than the pool holds, and every grant comes back.
    #[test]
    fn growth_pool_is_conserved_across_sessions() {
        const POOL: u32 = 960;
        let pool = Arc::new(SmpRecvGrowthPool::new(POOL));
        let mut sessions: Vec<SmpSessionCore> = Vec::new();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let (mut grants, mut deferred, mut refunds, mut drop_refunds) = (0, 0, 0, 0);
        let at = Instant::now();
        for step in 0..600u16 {
            let pick = next(sessions.len().max(1));
            match next(6) {
                0 if sessions.len() < 5 => sessions.push(growing(step, &pool)),
                1 | 2 if !sessions.is_empty() => {
                    // Stream the peer's whole credit, then retrieve it fast or slowly.
                    let s = &mut sessions[pick];
                    if s.state == SmpSessionState::Established {
                        let credit = s.last_high_water_for_recv.wrapping_sub(s.seq_num_for_recv);
                        deliver(s, credit, 8000);
                        let gap = Duration::from_micros([0, 1000][next(2)]);
                        let before = s.granted;
                        let queued = s.recv_queue.len() as u32;
                        retrieve(s, queued, at, gap);
                        grants += usize::from(s.granted > before);
                    }
                }
                3 if !sessions.is_empty() => {
                    // The peer ends the response with some packets still unread.
                    let s = &mut sessions[pick];
                    if s.state == SmpSessionState::Established {
                        let credit = s.last_high_water_for_recv.wrapping_sub(s.seq_num_for_recv);
                        deliver(s, credit.min(1 + next(8) as u32), 8000);
                        s.on_recv_fin(&SmpHeader::fin(s.sid, 0, 4)).unwrap();
                        deferred += usize::from(s.granted > 0);
                    }
                }
                4 if !sessions.is_empty() => {
                    let s = &mut sessions[pick];
                    let before = s.granted;
                    let queued = s.recv_queue.len() as u32;
                    retrieve(s, queued, at, Duration::ZERO);
                    if s.mark_closing() {
                        s.stamp_fin();
                    }
                    refunds += usize::from(before > 0 && s.granted == 0);
                }
                5 if !sessions.is_empty() => {
                    let removed = sessions.swap_remove(pick);
                    drop_refunds += usize::from(removed.granted > 0);
                    drop(removed);
                }
                _ => {}
            }
            let lent: u32 = sessions.iter().map(|s| s.granted).sum();
            assert_eq!(pool.available() + lent, POOL, "step {step}");
        }
        sessions.clear();
        assert_eq!(pool.available(), POOL);
        assert!(
            grants > 0 && deferred > 0 && refunds > 0 && drop_refunds > 0,
            "schedule exercised grants {grants}, deferred {deferred}, refunds {refunds}, drop_refunds {drop_refunds}"
        );
    }

    #[test]
    fn growth_wraps_sequence_numbers() {
        let pool = Arc::new(SmpRecvGrowthPool::new(960));
        let mut s = growing(1, &pool);
        let start = u32::MAX - 20;
        s.seq_num_for_recv = start;
        s.high_water_for_recv = start.wrapping_add(64);
        s.last_high_water_for_recv = s.high_water_for_recv;
        deliver(&mut s, 64, 8000);
        let acked = retrieve(&mut s, 64, Instant::now(), Duration::ZERO);
        assert_eq!(acked.last(), Some(&start.wrapping_add(320)));
        // The peer spends the grown credit across the wrap.
        deliver(&mut s, 256, 8000);
        assert_eq!(s.seq_num_for_recv, start.wrapping_add(320));
    }

    /// Growing the receive window must raise `recv_budget` in step with the new
    /// `window` so a paused reader can buffer a full grown window of max-size
    /// frames (`MAX_SMP_FRAME_LENGTH - SMP_HEADER_SIZE`) without tripping
    /// `budget exceeded`. Also pins `wake_senders == false` on unchanged `WNDW`.
    #[test]
    fn a_grown_window_raises_the_receive_budget() {
        let max_payload = MAX_SMP_FRAME_LENGTH - SMP_HEADER_SIZE;
        let payload = vec![0x5Au8; max_payload];

        // 1. Full growth (base 4 -> 16): all 16 max-size frames fit the grown budget.
        let pool = Arc::new(SmpRecvGrowthPool::new(12));
        let mut s = SmpSessionCore::new(1, SmpRecvWindow { base: 4, max: 16 }, Arc::clone(&pool));
        let at = Instant::now();
        deliver(&mut s, 4, 8000);
        retrieve(&mut s, 4, at, Duration::ZERO);
        assert_eq!((s.window, s.ack_threshold), (16, 8));

        for _ in 0..16 {
            let seq = s.seq_num_for_recv.wrapping_add(1);
            let hdr = SmpHeader::data(1, payload.len(), seq, s.high_water_for_send).unwrap();
            let out = s
                .on_recv_data(&hdr, &payload)
                .expect("DATA within the grown window");
            assert_eq!(
                out,
                RecvOutcome {
                    wake_senders: false,
                    wake_readers: true,
                    recycle_sid: false,
                }
            );
        }
        assert_eq!(s.recv_buffered_bytes, 16 * max_payload);

        // An ACK that does not advance WNDW must not spuriously wake senders.
        let noop_ack = s
            .on_recv_ack(&SmpHeader::ack(
                1,
                s.seq_num_for_recv,
                s.high_water_for_send,
            ))
            .unwrap();
        assert_eq!(noop_ack, RecvOutcome::default());

        // Draining all 16 max-size frames frees recv_buffered_bytes and ACKs every half window (8).
        let mut acked = Vec::new();
        for _ in 0..16 {
            let (buf, should_ack) = s.consume_recv_packet(|| at).unwrap();
            assert_eq!(buf.len(), max_payload);
            assert_eq!(buf[0], 0x5A);
            if should_ack {
                acked.push(s.stamp_ack_if_needed().expect("ACK stamped").wndw);
            }
        }
        assert_eq!(s.recv_buffered_bytes, 0);
        assert_eq!(acked, vec![28, 36]);

        // 2. Partial pool grant (base 4, pool 4 -> window 8): budget scales with
        //    actual grown window, not max_window.
        let small_pool = Arc::new(SmpRecvGrowthPool::new(4));
        let mut partial = SmpSessionCore::new(
            2,
            SmpRecvWindow { base: 4, max: 64 },
            Arc::clone(&small_pool),
        );
        deliver(&mut partial, 4, 8000);
        retrieve(&mut partial, 4, at, Duration::ZERO);
        assert_eq!(partial.window, 8);
        for _ in 0..8 {
            let seq = partial.seq_num_for_recv.wrapping_add(1);
            let hdr = SmpHeader::data(2, payload.len(), seq, partial.high_water_for_send).unwrap();
            partial
                .on_recv_data(&hdr, &payload)
                .expect("DATA within partially grown window");
        }
        assert_eq!(partial.recv_buffered_bytes, 8 * max_payload);
        assert_eq!(partial.recv_budget, 8 * MAX_SMP_FRAME_LENGTH);
    }

    fn data(s: &mut SmpSessionCore, payload: &[u8]) {
        let seq = s.seq_num_for_recv.wrapping_add(1);
        let header = SmpHeader::data(s.sid, payload.len(), seq, INITIAL_SMP_WINDOW).unwrap();
        s.on_recv_data(&header, payload).unwrap();
    }

    fn consume(s: &mut SmpSessionCore) -> Bytes {
        s.consume_recv_packet(Instant::now).unwrap().0
    }

    #[test]
    fn payloads_share_their_sessions_arena_but_never_the_read_buffer() {
        let mut s = SmpSessionCore::fixed(0, 8);
        let mut rx = vec![b'a'; 2000];
        data(&mut s, &rx);
        // The driver reads the next frames into the same buffer.
        rx.fill(b'z');
        // A response's short last packet joins the arena.
        data(&mut s, &[b'b'; 50]);
        let (first, second) = (consume(&mut s), consume(&mut s));
        assert!(first.iter().all(|&b| b == b'a') && first.len() == 2000);
        assert!(second.iter().all(|&b| b == b'b') && second.len() == 50);
        assert_eq!(second.as_ptr(), first.as_ptr().wrapping_add(2000));
    }

    #[test]
    fn a_payload_its_reader_took_is_queued_without_an_arena_copy() {
        let mut s = SmpSessionCore::fixed(0, 8);
        let taken = Bytes::from(vec![b't'; 2000]);
        let at = taken.as_ptr();
        let seq = s.seq_num_for_recv.wrapping_add(1);
        let header = SmpHeader::data(s.sid, taken.len(), seq, INITIAL_SMP_WINDOW).unwrap();
        let out = s.on_recv_taken_data(&header, taken).unwrap();
        assert_eq!(
            out,
            RecvOutcome {
                wake_senders: false,
                wake_readers: true,
                recycle_sid: false,
            }
        );
        assert_eq!((s.recv_arenas_allocated, s.recv_arena_capacity()), (0, 0));
        let queued = consume(&mut s);
        assert_eq!((queued.as_ptr(), queued.len()), (at, 2000));
    }

    #[test]
    fn a_taken_payload_is_validated_like_a_copied_one() {
        let mut s = SmpSessionCore::fixed(0, 8);
        let skipped = s.seq_num_for_recv.wrapping_add(2);
        let header = SmpHeader::data(s.sid, 3, skipped, INITIAL_SMP_WINDOW).unwrap();
        assert!(matches!(
            s.on_recv_taken_data(&header, Bytes::from_static(b"abc")),
            Err(Error::ProtocolError(message)) if message.contains("out of order")
        ));
        assert!(s.recv_queue.is_empty());
    }

    #[test]
    fn a_reader_one_frame_behind_alternates_between_two_arenas() {
        let mut s = SmpSessionCore::fixed(0, 64);
        // Too long for two to share an arena.
        let frame = vec![b'x'; RECV_ARENA_BYTES / 2 + 1];
        data(&mut s, &frame);
        let mut starts = Vec::new();
        for _ in 0..20 {
            data(&mut s, &frame);
            let payload = consume(&mut s);
            assert_eq!(payload.as_ref(), &frame[..]);
            starts.push(payload.as_ptr());
        }
        // Each payload is copied to the start of the arena its reader dropped the
        // one before last from: the arenas themselves are reused, not re-created.
        assert_ne!(starts[0], starts[1]);
        for (i, start) in starts.iter().enumerate().skip(2) {
            assert_eq!(*start, starts[i - 2], "payload {i}");
        }
        assert_eq!(s.recv_arenas_allocated, 2);
    }

    #[test]
    fn a_reader_caught_up_reuses_one_arena() {
        let mut s = SmpSessionCore::fixed(0, 64);
        let frame = vec![b'x'; RECV_ARENA_BYTES / 2 + 1];
        let mut starts = Vec::new();
        for _ in 0..20 {
            data(&mut s, &frame);
            let payload = consume(&mut s);
            assert_eq!(payload.as_ref(), &frame[..]);
            starts.push(payload.as_ptr());
        }
        assert!(
            starts.iter().all(|&start| start == starts[0]),
            "every payload starts the same arena: {starts:?}"
        );
        assert_eq!(s.recv_arenas_allocated, 1);
    }

    #[test]
    fn payloads_still_held_keep_their_arenas() {
        let mut s = SmpSessionCore::fixed(0, 8);
        let held: Vec<Bytes> = b"abc"
            .iter()
            .map(|&fill| {
                data(&mut s, &vec![fill; RECV_ARENA_BYTES / 2 + 1]);
                consume(&mut s)
            })
            .collect();
        assert_eq!(s.recv_arenas_allocated, 3);
        for (payload, &fill) in held.iter().zip(b"abc") {
            assert!(payload.iter().all(|&b| b == fill));
        }
    }

    #[test]
    fn arenas_are_sized_for_eight_payloads_and_short_ones_start_none() {
        let mut s = SmpSessionCore::fixed(0, 8);
        data(&mut s, &[7; 50]);
        assert_eq!(consume(&mut s).as_ref(), &[7; 50]);
        assert_eq!((s.recv_arenas_allocated, s.recv_arena_capacity()), (0, 0));
        data(&mut s, &[8; 2000]);
        assert_eq!(s.recv_arena_capacity(), 2000 * (RECV_ARENA_FRAMES - 1));
    }

    #[test]
    fn releasing_the_arenas_waits_until_nothing_is_queued() {
        let mut s = SmpSessionCore::fixed(0, 8);
        // The second payload needs a second arena; the first becomes the spare.
        let frame = vec![b'q'; RECV_ARENA_BYTES / 2 + 1];
        data(&mut s, &frame);
        data(&mut s, &frame);
        s.release_recv_arena();
        assert!(s.recv_arena.capacity() > 0 && s.recv_spare_arena.capacity() > 0);
        consume(&mut s);
        consume(&mut s);
        s.release_recv_arena();
        assert_eq!(s.recv_arena_capacity(), 0);
    }

    /// Rejecting an unencodable `DATA` payload length must not advance `SEQNUM`,
    /// record unadvertised receive credit, or wipe the active growth rate block.
    #[test]
    fn stamp_data_rejecting_an_unencodable_length_preserves_session_accounting() {
        let now = Instant::now();
        let pool = Arc::new(SmpRecvGrowthPool::new(12));
        let mut s = SmpSessionCore::new(9, SmpRecvWindow { base: 4, max: 16 }, pool);
        for seq in 1..=2u32 {
            let hdr = SmpHeader::data(9, 100, seq, 4).unwrap();
            s.on_recv_data(&hdr, &[0xAB; 100]).unwrap();
        }
        assert!(!s.consume_recv_packet(|| now).unwrap().1);
        assert!(s.consume_recv_packet(|| now).unwrap().1);
        assert_eq!(
            (s.high_water_for_recv, s.last_high_water_for_recv),
            (6, 4),
            "receive credit is owed before the failed stamp"
        );
        assert_eq!((s.block_packets, s.block_bytes), (2, 200));
        assert!(s.block_start.is_some());

        let min_overflow =
            (u32::MAX as usize) - crate::connection::transport::smp::header::SMP_HEADER_SIZE + 1;
        for bad_len in [min_overflow, usize::MAX] {
            assert!(s.try_reserve_send());
            assert!(matches!(
                s.stamp_data(bad_len),
                Err(Error::ProtocolError(_))
            ));
            assert_eq!(s.reserved_sends, 0, "bad_len={bad_len}");
            assert_eq!(s.seq_num_for_send, 0, "bad_len={bad_len}");
            assert_eq!(s.last_high_water_for_recv, 4, "bad_len={bad_len}");
            assert_eq!(
                (s.block_packets, s.block_bytes),
                (2, 200),
                "bad_len={bad_len}"
            );
            assert!(s.block_start.is_some(), "bad_len={bad_len}");
        }

        // An ACK for the unadvertised credit is still due, and the next valid DATA
        // frame starts at SEQNUM 1 rather than skipping ahead.
        assert!(s.try_reserve_send());
        let hdr = s.stamp_data(4).unwrap();
        assert_eq!(hdr.seqnum, 1);
        assert_eq!(hdr.wndw, 6);
        assert_eq!(s.seq_num_for_send, 1);
        assert_eq!(s.last_high_water_for_recv, 6);
        assert_eq!((s.block_packets, s.block_bytes), (0, 0));
        assert!(s.block_start.is_none());
    }

    /// Interleaved multi-session traffic crossing `u32::MAX -> 0` wraparound on
    /// both send and receive sides preserves every `SmpSessionCore` invariant:
    /// `SmpRecvGrowthPool` conservation, monotonic `WNDW`, contiguous `SEQNUM`
    /// (including across rejected `stamp_data` calls), `ack_threshold <= window`
    /// liveness, and exact receive byte accounting.
    #[test]
    fn state_machine_invariants_hold_under_interleaved_traffic_and_wraparound() {
        struct SessionHarness {
            core: SmpSessionCore,
            last_sent_seq: u32,
            last_advertised_wndw: u32,
            peer_sent_seq: u32,
            peer_high_water: u32,
            now: Instant,
        }

        impl SessionHarness {
            fn open(sid: u16, pool: &Arc<SmpRecvGrowthPool>, base_seq: u32, now: Instant) -> Self {
                let mut core =
                    SmpSessionCore::new(sid, SmpRecvWindow { base: 4, max: 32 }, pool.clone());
                let syn = core.stamp_syn();
                // Position both send and receive counters just below u32::MAX so
                // every session exercises 32-bit wraparound across DATA/ACK/FIN.
                core.seq_num_for_send = base_seq;
                core.high_water_for_send = base_seq.wrapping_add(INITIAL_SMP_WINDOW);
                core.seq_num_for_recv = base_seq;
                core.high_water_for_recv = base_seq.wrapping_add(syn.wndw);
                core.last_high_water_for_recv = core.high_water_for_recv;
                let advertised = core.high_water_for_recv;
                let peer_hw = core.high_water_for_send;
                Self {
                    core,
                    last_sent_seq: base_seq,
                    last_advertised_wndw: advertised,
                    peer_sent_seq: base_seq,
                    peer_high_water: peer_hw,
                    now,
                }
            }

            fn check_header(&mut self, hdr: &SmpHeader) {
                assert!(
                    seq_ge(hdr.wndw, self.last_advertised_wndw),
                    "sid {}: WNDW regressed from {} to {}",
                    self.core.sid,
                    self.last_advertised_wndw,
                    hdr.wndw
                );
                self.last_advertised_wndw = hdr.wndw;
                match hdr.flags {
                    crate::connection::transport::smp::header::SmpFlags::Data => {
                        let expected = self.last_sent_seq.wrapping_add(1);
                        assert_eq!(
                            hdr.seqnum, expected,
                            "sid {}: DATA SEQNUM gap",
                            self.core.sid
                        );
                        self.last_sent_seq = hdr.seqnum;
                    }
                    crate::connection::transport::smp::header::SmpFlags::Ack
                    | crate::connection::transport::smp::header::SmpFlags::Fin => {
                        assert_eq!(
                            hdr.seqnum, self.last_sent_seq,
                            "sid {}: {:?} SEQNUM mismatch",
                            self.core.sid, hdr.flags
                        );
                    }
                    crate::connection::transport::smp::header::SmpFlags::Syn => {}
                }
            }

            fn check_invariants(&self) {
                assert!(self.core.ack_threshold <= self.core.window);
                let queued_bytes: usize = self.core.recv_queue.iter().map(Bytes::len).sum();
                assert_eq!(self.core.recv_buffered_bytes, queued_bytes);
                assert!(self.core.recv_buffered_bytes <= self.core.recv_budget);
                assert!(seq_ge(
                    self.core.high_water_for_recv,
                    self.core.last_high_water_for_recv
                ));
            }
        }

        // Deterministic xorshift64 PRNG so failures are 100% reproducible.
        let mut rng: u64 = 0x5EED_C0DE_0005_A11Eu64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let pool_total = 28;
        let pool = Arc::new(SmpRecvGrowthPool::new(pool_total));
        let start = Instant::now();
        let mut sessions = vec![
            SessionHarness::open(0, &pool, u32::MAX - 5, start),
            SessionHarness::open(1, &pool, u32::MAX - 2, start),
            SessionHarness::open(2, &pool, u32::MAX - 10, start),
        ];

        let payload_buf = vec![0x5Au8; 4096];
        let mut valid_sends = 0u32;
        let mut rejected_sends = 0u32;
        let mut recv_copied = 0u32;
        let mut recv_taken = 0u32;
        let mut recv_empty = 0u32;
        let mut consumed_packets = 0u32;
        let mut acks_sent = 0u32;
        let mut peer_acks = 0u32;
        let mut growth_events = 0u32;
        let mut growth_reclaims = 0u32;
        let mut send_wraps = 0u32;
        let mut recv_wraps = 0u32;
        let mut client_first_closes = 0u32;
        let mut server_first_closes = 0u32;

        for step in 0..600u32 {
            let idx = (next_u64() as usize) % sessions.len();
            let h = &mut sessions[idx];
            if step > 0 && step % 60 == 0 {
                // Periodic close & recycle overrides the random op so both FIN
                // orderings are guaranteed to run across wraparound sessions.
                let sid = h.core.sid;
                let had_growth = h.core.granted_growth() > 0;
                if (step / 60) % 2 == 0 {
                    assert!(h.core.mark_closing());
                    let (fin, recycle) = h.core.stamp_fin().unwrap();
                    h.check_header(&fin);
                    assert!(!recycle);
                    let peer_fin = SmpHeader::fin(sid, h.peer_sent_seq, h.peer_high_water);
                    let out = h.core.on_recv_fin(&peer_fin).unwrap();
                    assert_eq!(
                        out,
                        RecvOutcome {
                            wake_senders: true,
                            wake_readers: true,
                            recycle_sid: true,
                        }
                    );
                    assert_eq!(h.core.state, SmpSessionState::Closed);
                    client_first_closes += 1;
                } else {
                    let peer_fin = SmpHeader::fin(sid, h.peer_sent_seq, h.peer_high_water);
                    let out = h.core.on_recv_fin(&peer_fin).unwrap();
                    assert_eq!(
                        out,
                        RecvOutcome {
                            wake_senders: true,
                            wake_readers: true,
                            recycle_sid: false,
                        }
                    );
                    while h.core.consume_recv_packet(|| h.now).is_some() {}
                    assert!(h.core.mark_closing());
                    let (fin, recycle) = h.core.stamp_fin().unwrap();
                    h.check_header(&fin);
                    assert!(recycle);
                    assert_eq!(h.core.state, SmpSessionState::Closed);
                    server_first_closes += 1;
                }
                assert_eq!(h.core.granted_growth(), 0);
                if had_growth {
                    growth_reclaims += 1;
                }
                *h = SessionHarness::open(sid, &pool, u32::MAX - 3, h.now);
            } else {
                let op = next_u64() % 9;
                match op {
                    // Valid outbound DATA
                    0..=1 => {
                        if h.core.try_reserve_send() {
                            let prev_seq = h.last_sent_seq;
                            let len = ((next_u64() % 512) as usize) + 1;
                            let hdr = h.core.stamp_data(len).unwrap();
                            h.check_header(&hdr);
                            if prev_seq == u32::MAX && hdr.seqnum == 0 {
                                send_wraps += 1;
                            }
                            valid_sends += 1;
                        }
                    }
                    // Rejected outbound DATA (unencodable payload_len) must not perturb state
                    2 => {
                        if h.core.try_reserve_send() {
                            let before = (
                                h.core.seq_num_for_send,
                                h.core.last_high_water_for_recv,
                                h.core.block_packets,
                                h.core.block_bytes,
                                h.core.block_start,
                            );
                            assert!(matches!(
                                h.core.stamp_data(usize::MAX),
                                Err(Error::ProtocolError(_))
                            ));
                            assert_eq!(
                                (
                                    h.core.seq_num_for_send,
                                    h.core.last_high_water_for_recv,
                                    h.core.block_packets,
                                    h.core.block_bytes,
                                    h.core.block_start,
                                ),
                                before,
                                "step {step}: rejected stamp_data mutated state"
                            );
                            rejected_sends += 1;
                        }
                    }
                    // Inbound DATA (alternating copied arena vs taken read-buffer payload)
                    3..=5 => {
                        let prev_recv = h.peer_sent_seq;
                        let next_recv = prev_recv.wrapping_add(1);
                        if h.core.state == SmpSessionState::Established
                            && seq_le(next_recv, h.last_advertised_wndw)
                        {
                            let len = if next_u64() % 5 == 0 {
                                0
                            } else {
                                ((next_u64() % 4) as usize + 1) * 1024
                            };
                            let hdr =
                                SmpHeader::data(h.core.sid, len, next_recv, h.peer_high_water)
                                    .unwrap();
                            let res = if step % 2 == 0 {
                                recv_copied += 1;
                                h.core.on_recv_data(&hdr, &payload_buf[..len])
                            } else {
                                recv_taken += 1;
                                h.core.on_recv_taken_data(
                                    &hdr,
                                    Bytes::copy_from_slice(&payload_buf[..len]),
                                )
                            };
                            res.unwrap();
                            if len == 0 {
                                recv_empty += 1;
                            }
                            if prev_recv == u32::MAX && next_recv == 0 {
                                recv_wraps += 1;
                            }
                            h.peer_sent_seq = next_recv;
                        }
                    }
                    // Consume received packet (fast or slow clock) + emit ACK if due
                    6..=7 => {
                        let gap = if next_u64() % 3 == 0 {
                            Duration::from_millis(50)
                        } else {
                            Duration::from_micros(5)
                        };
                        h.now += gap;
                        let now = h.now;
                        let granted_before = h.core.granted_growth();
                        if let Some((_, should_ack)) = h.core.consume_recv_packet(|| now) {
                            consumed_packets += 1;
                            if h.core.granted_growth() > granted_before {
                                growth_events += 1;
                            }
                            if should_ack && let Some(ack) = h.core.stamp_ack_if_needed() {
                                h.check_header(&ack);
                                acks_sent += 1;
                            }
                        }
                    }
                    // Peer ACK granting send credit
                    _ => {
                        if h.core.state == SmpSessionState::Established {
                            h.peer_high_water = h.peer_high_water.wrapping_add(2);
                            let ack =
                                SmpHeader::ack(h.core.sid, h.peer_sent_seq, h.peer_high_water);
                            let out = h.core.on_recv_ack(&ack).unwrap();
                            assert_eq!(
                                out,
                                RecvOutcome {
                                    wake_senders: true,
                                    wake_readers: false,
                                    recycle_sid: false,
                                }
                            );
                            peer_acks += 1;
                        }
                    }
                }
            }

            sessions[idx].check_invariants();
            let granted_sum: u32 = sessions.iter().map(|s| s.core.granted_growth()).sum();
            assert_eq!(
                pool.available() + granted_sum,
                pool_total,
                "step {step}: growth pool conservation violated"
            );
        }

        // Verify every arm of the seeded schedule actually executed (no vacuous branches).
        assert!(valid_sends > 0, "expected outbound DATA sends");
        assert!(rejected_sends > 0, "expected rejected stamp_data calls");
        assert!(recv_copied > 0, "expected arena-copied inbound DATA");
        assert!(recv_taken > 0, "expected taken-buffer inbound DATA");
        assert!(recv_empty > 0, "expected zero-byte inbound DATA");
        assert!(consumed_packets > 0, "expected consumed inbound packets");
        assert!(acks_sent > 0, "expected outbound ACKs");
        assert!(peer_acks > 0, "expected inbound peer ACKs");
        assert!(growth_events > 0, "expected window growth events");
        assert!(growth_reclaims > 0, "expected growth reclaims on close");
        assert_eq!(
            client_first_closes, 4,
            "expected client-first FIN closes at steps 120, 240, 360, 480"
        );
        assert_eq!(
            server_first_closes, 5,
            "expected server-first FIN closes at steps 60, 180, 300, 420, 540"
        );
        assert!(send_wraps > 0, "expected send SEQNUM to wrap past u32::MAX");
        assert!(
            recv_wraps > 0,
            "expected receive SEQNUM to wrap past u32::MAX"
        );

        // Verify wraparound actually occurred on both send and receive counters.
        assert!(
            sessions.iter().any(|s| s.last_sent_seq < 1_000_000),
            "expected send SEQNUM to wrap past u32::MAX"
        );
        assert!(
            sessions.iter().any(|s| s.peer_sent_seq < 1_000_000),
            "expected receive SEQNUM to wrap past u32::MAX"
        );

        drop(sessions);
        assert_eq!(pool.available(), pool_total);
    }
}
