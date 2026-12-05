// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Single-task full-duplex `[MC-SMP]` I/O driver (`SmpDriver`).
//!
//! Owns `Box<dyn Stream>` exclusively and progresses inbound reads and outbound
//! writes in one `poll_fn` loop with:
//! - Strict 3-state write machine (`Idle -> Writing -> Flushing`) so `poll_flush`
//!   never interrupts a pending `poll_write` (required by `SchannelTlsStream`),
//! - Bounded per-poll work budget (`MAX_FRAMES_PER_POLL`) for `current_thread` fairness,
//! - Coalesced writes on plaintext streams: frames already queued behind the first
//!   share its write and flush (`MAX_COALESCED_BYTES`); over TLS each frame is
//!   written alone,
//! - Buffered inbound reads (`SMP_READ_CHUNK_SIZE`) that decode and validate each
//!   header in place before reserving room for its payload,
//! - Write-stall watchdog aborting wedged physical streams past active deadlines.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Sleep};
use tracing::{debug, trace, warn};

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
use crate::connection::transport::smp::multiplexer::{
    FatalSmpError, SendCreditGuard, SmpSessionEntry, SmpShared,
};
use crate::connection::transport::smp::session::MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
use crate::core::TdsResult;
use crate::error::Error;

/// Maximum frames processed per direction per `poll_fn` tick before self-waking.
const MAX_FRAMES_PER_POLL: usize = 8;

/// Queued frames gathered into one write and one flush; a batch exceeds it by at
/// most the last frame added.
const MAX_COALESCED_BYTES: usize = 64 * 1024;

/// Free space requested from the stream per inbound read, so one read (or one
/// TLS record drain) yields several frames instead of a header and a payload read
/// per frame. A frame larger than this is read whole once its header validates.
const SMP_READ_CHUNK_SIZE: usize = 64 * 1024;

pub(crate) enum SmpDriverCmd {
    Syn {
        entry: Arc<SmpSessionEntry>,
    },
    Data {
        entry: Arc<SmpSessionEntry>,
        /// The whole frame: a zeroed `SMP_HEADER_SIZE` slot the driver stamps at
        /// wire-commit time, followed by the payload.
        frame: Vec<u8>,
        deadline: Option<Instant>,
        credit: SendCreditGuard,
        /// `None` when the sender does not wait for the write.
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
    Ack {
        entry: Arc<SmpSessionEntry>,
    },
    Fin {
        entry: Arc<SmpSessionEntry>,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    Shutdown {
        graceful: bool,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
}

enum WriteState {
    Idle,
    /// Calling `poll_write` ONLY until `cursor == buf.len()`. Never calls
    /// `poll_flush` in this state (`SchannelTlsStream` duplicate-plaintext invariant)
    /// and never changes `buf`, which the stream may have partially encrypted.
    /// Completions of the frames in `buf` wait in `SmpDriver::batch_done`.
    Writing {
        buf: Vec<u8>,
        cursor: usize,
        deadline: Option<Instant>,
        /// `buf` is the driver's coalescing buffer, kept for reuse once written.
        reusable: bool,
    },
    /// All bytes accepted by `poll_write`; now flushing transport buffers.
    Flushing {
        deadline: Option<Instant>,
    },
    /// Graceful shutdown: all best-effort FINs flushed, calling `poll_shutdown`.
    ShuttingDown {
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
}

/// One outbound frame stamped at wire-commit time.
struct OutFrame {
    bytes: FrameBytes,
    done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    deadline: Option<Instant>,
}

impl OutFrame {
    fn header(hdr: SmpHeader, done_tx: Option<oneshot::Sender<TdsResult<()>>>) -> Self {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        hdr.encode(&mut raw);
        Self {
            bytes: FrameBytes::Header(raw),
            done_tx,
            deadline: None,
        }
    }
}

enum FrameBytes {
    /// A `DATA` frame built by its sender, header stamped in place.
    Data(Vec<u8>),
    /// A header-only `SYN`, `ACK` or `FIN` frame.
    Header([u8; SMP_HEADER_SIZE]),
}

impl FrameBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Data(frame) => frame,
            Self::Header(raw) => raw,
        }
    }
}

enum CmdOutcome {
    Frame(OutFrame),
    /// Handled without a frame: an elided `ACK`, a failed stamp, or graceful shutdown.
    Handled,
    /// The driver must exit.
    Exit,
}

pub(crate) struct SmpDriver {
    stream: Box<dyn Stream>,
    shared: Arc<SmpShared>,
    cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    /// Inbound bytes read from the stream but not yet dispatched as frames.
    rx: BytesMut,
    write_state: WriteState,
    /// Completions of the frames in the current `Writing`/`Flushing` batch.
    batch_done: Vec<oneshot::Sender<TdsResult<()>>>,
    /// Reused for multi-frame batches and header-only frames.
    coalesce_buf: Vec<u8>,
    /// Off for TLS streams: SQL Server parses each TLS record as whole SMP frames
    /// of at most one packet in total (spec-ambiguities.md, MC-SMP 2.1).
    coalesce_writes: bool,
    /// Best-effort FIN frames queued during graceful shutdown before `poll_shutdown`.
    shutdown_fins: VecDeque<[u8; SMP_HEADER_SIZE]>,
    pending_shutdown_done: Option<oneshot::Sender<TdsResult<()>>>,
    stall_sleep: Pin<Box<Sleep>>,
    armed_deadline: Option<Instant>,
}

impl SmpDriver {
    pub(crate) fn new(
        stream: Box<dyn Stream>,
        shared: Arc<SmpShared>,
        cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    ) -> Self {
        Self {
            coalesce_writes: !stream.is_tls(),
            stream,
            shared,
            cmd_rx,
            rx: BytesMut::with_capacity(SMP_READ_CHUNK_SIZE),
            write_state: WriteState::Idle,
            batch_done: Vec::new(),
            coalesce_buf: Vec::new(),
            shutdown_fins: VecDeque::new(),
            pending_shutdown_done: None,
            stall_sleep: Box::pin(tokio::time::sleep(std::time::Duration::from_secs(3600))),
            armed_deadline: None,
        }
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll_loop(cx)).await;
    }

    fn poll_loop(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // Checked before any I/O: an abort must preempt a write the stream holds
        // pending, which a queued command would never reach. A retirement turns
        // the error into `Retired` where it is published.
        if self.shared.poll_abort_requested(cx) {
            self.fail_and_abort(FatalSmpError::Closed(
                "SMP transport connection aborted".to_string(),
            ));
            return Poll::Ready(());
        }
        let mut need_self_wake = false;

        // 1. Progress outbound writes (up to MAX_FRAMES_PER_POLL).
        match self.poll_writes(cx) {
            LoopStep::Done => return Poll::Ready(()),
            LoopStep::Pending => {}
            LoopStep::BudgetReached => need_self_wake = true,
        }

        // 2. Progress inbound reads (up to MAX_FRAMES_PER_POLL).
        if !matches!(self.write_state, WriteState::ShuttingDown { .. })
            && self.pending_shutdown_done.is_none()
        {
            match self.poll_reads(cx) {
                LoopStep::Done => return Poll::Ready(()),
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        }

        // 3. Enforce write-stall watchdog when a write or flush is pending with a deadline.
        if let Some(deadline) = self.active_write_deadline() {
            if self.armed_deadline != Some(deadline) {
                self.stall_sleep.as_mut().reset(deadline);
                self.armed_deadline = Some(deadline);
            }
            if self.stall_sleep.as_mut().poll(cx).is_ready() {
                warn!("SMP physical write stalled past deadline; aborting transport");
                // A connection failure to every other session: only the frame
                // whose deadline passed reports a timeout, from its own wait.
                self.fail_and_abort(FatalSmpError::Closed(
                    "SMP physical write stalled past its deadline; the connection was aborted"
                        .to_string(),
                ));
                return Poll::Ready(());
            }
        } else {
            self.armed_deadline = None;
        }

        if need_self_wake {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    fn active_write_deadline(&self) -> Option<Instant> {
        match &self.write_state {
            WriteState::Writing { deadline, .. } | WriteState::Flushing { deadline, .. } => {
                *deadline
            }
            WriteState::Idle | WriteState::ShuttingDown { .. } => None,
        }
    }

    fn poll_writes(&mut self, cx: &mut Context<'_>) -> LoopStep {
        // Every command taken from `cmd_rx` counts, including those that write
        // nothing, so a long queue cannot starve reads or the stall watchdog.
        let mut dequeued = 0usize;
        loop {
            match &mut self.write_state {
                WriteState::Idle => {
                    if !self.shutdown_fins.is_empty() {
                        let mut buf = self.take_coalesce_buf();
                        let count = if self.coalesce_writes {
                            self.shutdown_fins.len()
                        } else {
                            1
                        };
                        for raw in self.shutdown_fins.drain(..count) {
                            buf.extend_from_slice(&raw);
                        }
                        self.write_state = WriteState::Writing {
                            buf,
                            cursor: 0,
                            deadline: None,
                            reusable: true,
                        };
                        continue;
                    }
                    if let Some(done_tx) = self.pending_shutdown_done.take() {
                        self.write_state = WriteState::ShuttingDown {
                            done_tx: Some(done_tx),
                        };
                        continue;
                    }
                    if dequeued >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }

                    match self.cmd_rx.poll_recv(cx) {
                        Poll::Ready(Some(cmd)) => {
                            dequeued += 1;
                            match self.stamp_cmd(cmd) {
                                CmdOutcome::Frame(frame) => {
                                    if self.start_batch(frame, &mut dequeued) {
                                        return LoopStep::Done;
                                    }
                                }
                                CmdOutcome::Handled => {}
                                CmdOutcome::Exit => return LoopStep::Done,
                            }
                        }
                        Poll::Ready(None) => {
                            // All multiplexer/session handles dropped: abort stream cleanly.
                            debug!("SMP command channel closed; aborting physical stream");
                            self.fail_and_abort(FatalSmpError::Closed(
                                "SMP connection dropped".to_string(),
                            ));
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
                WriteState::Writing {
                    buf,
                    cursor,
                    deadline,
                    reusable,
                } => {
                    while *cursor < buf.len() {
                        match Pin::new(&mut *self.stream).poll_write(cx, &buf[*cursor..]) {
                            Poll::Ready(Ok(0)) => {
                                self.fail_and_abort(FatalSmpError::Closed(
                                    "Physical stream accepted zero bytes during SMP write"
                                        .to_string(),
                                ));
                                return LoopStep::Done;
                            }
                            Poll::Ready(Ok(n)) => {
                                *cursor += n;
                            }
                            Poll::Ready(Err(err)) => {
                                self.fail_and_abort(FatalSmpError::io("SMP write failed", err));
                                return LoopStep::Done;
                            }
                            Poll::Pending => return LoopStep::Pending,
                        }
                    }
                    let (written, reusable, deadline) = (std::mem::take(buf), *reusable, *deadline);
                    if reusable {
                        self.coalesce_buf = written;
                    }
                    self.write_state = WriteState::Flushing { deadline };
                }
                WriteState::Flushing { .. } => match Pin::new(&mut *self.stream).poll_flush(cx) {
                    Poll::Ready(Ok(())) => {
                        for tx in self.batch_done.drain(..) {
                            let _ = tx.send(Ok(()));
                        }
                        self.write_state = WriteState::Idle;
                    }
                    Poll::Ready(Err(err)) => {
                        self.fail_and_abort(FatalSmpError::io("SMP flush failed", err));
                        return LoopStep::Done;
                    }
                    Poll::Pending => return LoopStep::Pending,
                },
                WriteState::ShuttingDown { done_tx } => {
                    match Pin::new(&mut *self.stream).poll_shutdown(cx) {
                        Poll::Ready(res) => {
                            self.shared.mark_dead(FatalSmpError::Closed(
                                "SMP connection closed".to_string(),
                            ));
                            if let Some(tx) = done_tx.take() {
                                let _ = tx.send(res.map_err(Error::from));
                            }
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
            }
        }
    }

    /// Starts writing `first` together with the frames already queued behind it,
    /// within `MAX_COALESCED_BYTES` and the per-poll command budget, so they share
    /// one write sequence and one flush. Over TLS every frame is written alone, so
    /// each TLS record holds exactly one whole frame. Returns `true` if
    /// the driver must exit.
    fn start_batch(&mut self, first: OutFrame, dequeued: &mut usize) -> bool {
        let mut deadline = first.deadline;
        self.batch_done.extend(first.done_tx);
        // A lone DATA frame is written from its sender's buffer without a copy.
        let (mut buf, mut reusable) = match first.bytes {
            FrameBytes::Data(frame) => (frame, false),
            FrameBytes::Header(raw) => {
                let mut buf = self.take_coalesce_buf();
                buf.extend_from_slice(&raw);
                (buf, true)
            }
        };
        while self.coalesce_writes
            && *dequeued < MAX_FRAMES_PER_POLL
            && buf.len() < MAX_COALESCED_BYTES
        {
            let Ok(cmd) = self.cmd_rx.try_recv() else {
                break;
            };
            *dequeued += 1;
            // A shutdown's FINs and stream shutdown follow the frames before it.
            let ends_batch = matches!(cmd, SmpDriverCmd::Shutdown { .. });
            match self.stamp_cmd(cmd) {
                CmdOutcome::Frame(next) => {
                    if !reusable {
                        let mut joined = self.take_coalesce_buf();
                        joined.extend_from_slice(&buf);
                        buf = joined;
                        reusable = true;
                    }
                    buf.extend_from_slice(next.bytes.as_slice());
                    self.batch_done.extend(next.done_tx);
                    deadline = earliest(deadline, next.deadline);
                }
                CmdOutcome::Handled => {}
                CmdOutcome::Exit => return true,
            }
            if ends_batch {
                break;
            }
        }
        self.write_state = WriteState::Writing {
            buf,
            cursor: 0,
            deadline,
            reusable,
        };
        false
    }

    fn take_coalesce_buf(&mut self) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.coalesce_buf);
        buf.clear();
        buf
    }

    /// Stamps one command's frame at wire-commit time (`MC-SMP 3.1.5.2.1`), so
    /// `SEQNUM`/`WNDW` follow queue order.
    fn stamp_cmd(&mut self, cmd: SmpDriverCmd) -> CmdOutcome {
        match cmd {
            SmpDriverCmd::Shutdown { graceful, done_tx } => {
                if !graceful {
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return CmdOutcome::Exit;
                }
                // MC-SMP 3.1.1.2: emit best-effort FINs without blocking for peer FIN
                // because the underlying transport is also closing.
                for entry in self.shared.all_sessions() {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.mark_closing();
                    if let Some((hdr, _)) = core.stamp_fin() {
                        let mut raw = [0u8; SMP_HEADER_SIZE];
                        hdr.encode(&mut raw);
                        self.shutdown_fins.push_back(raw);
                    }
                }
                self.pending_shutdown_done = Some(done_tx);
                CmdOutcome::Handled
            }
            SmpDriverCmd::Syn { entry } => {
                let hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_syn()
                };
                trace!(sid = hdr.sid, wndw = hdr.wndw, "SMP TX SYN");
                CmdOutcome::Frame(OutFrame::header(hdr, None))
            }
            SmpDriverCmd::Data {
                entry,
                mut frame,
                deadline,
                mut credit,
                done_tx,
            } => {
                let payload_len = frame.len() - SMP_HEADER_SIZE;
                let (stamped, frees_quota) = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    // Stamping keeps `seq_num_for_send + reserved_sends` constant, so the
                    // only sender it can unblock is one waiting on a full local quota.
                    let frees_quota = core.reserved_sends >= MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
                    // Disarm before stamp_data since stamp_data consumes the reservation.
                    credit.disarm();
                    (core.stamp_data(payload_len), frees_quota)
                };
                if frees_quota {
                    entry.send_window_notify.notify_waiters();
                }

                match stamped {
                    Ok(hdr) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            len = payload_len,
                            "SMP TX DATA"
                        );
                        let header_slot: &mut [u8; SMP_HEADER_SIZE] = (&mut frame
                            [..SMP_HEADER_SIZE])
                            .try_into()
                            .expect("frame starts with a header slot");
                        hdr.encode(header_slot);
                        CmdOutcome::Frame(OutFrame {
                            bytes: FrameBytes::Data(frame),
                            done_tx,
                            deadline,
                        })
                    }
                    Err(err) => {
                        if let Some(tx) = done_tx {
                            let _ = tx.send(Err(err));
                        }
                        CmdOutcome::Handled
                    }
                }
            }
            SmpDriverCmd::Ack { entry } => {
                let maybe_hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_ack_if_needed()
                };
                match maybe_hdr {
                    Some(hdr) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            "SMP TX ACK"
                        );
                        CmdOutcome::Frame(OutFrame::header(hdr, None))
                    }
                    None => CmdOutcome::Handled,
                }
            }
            SmpDriverCmd::Fin { entry, done_tx } => {
                let stamped = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    core.stamp_fin()
                };
                match stamped {
                    Some((hdr, recycle_sid)) => {
                        trace!(
                            sid = hdr.sid,
                            seq = hdr.seqnum,
                            wndw = hdr.wndw,
                            recycle_sid,
                            "SMP TX FIN"
                        );
                        if recycle_sid {
                            self.shared.remove_sid(hdr.sid);
                        }
                        CmdOutcome::Frame(OutFrame::header(hdr, Some(done_tx)))
                    }
                    None => {
                        let _ = done_tx.send(Ok(()));
                        CmdOutcome::Handled
                    }
                }
            }
        }
    }

    fn poll_reads(&mut self, cx: &mut Context<'_>) -> LoopStep {
        let mut frames_completed = 0usize;
        loop {
            // Dispatch every complete buffered frame before reading again, so a
            // later EOF or read error never preempts frames that fully arrived.
            let needed = match self.next_buffered_frame() {
                Ok(BufferedFrame::Complete(header)) => {
                    let payload_len = header.payload_len();
                    // Exact-size copy: a payload shares no allocation with the read
                    // buffer, so a paused session never pins other sessions' bytes.
                    let payload =
                        Bytes::copy_from_slice(&self.rx[SMP_HEADER_SIZE..][..payload_len]);
                    self.rx.advance(SMP_HEADER_SIZE + payload_len);
                    if let Err(err) = self.dispatch_inbound_frame(header, payload) {
                        self.fail_and_abort(FatalSmpError::protocol(err));
                        return LoopStep::Done;
                    }
                    frames_completed += 1;
                    if frames_completed >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }
                    continue;
                }
                Ok(BufferedFrame::Incomplete { needed }) => needed,
                Err(err) => {
                    self.fail_and_abort(FatalSmpError::protocol(err));
                    return LoopStep::Done;
                }
            };

            // `needed` is bounded by MAX_SMP_FRAME_LENGTH once a header validated.
            self.rx.reserve(needed.max(SMP_READ_CHUNK_SIZE));
            match tokio_util::io::poll_read_buf(Pin::new(&mut *self.stream), cx, &mut self.rx) {
                Poll::Ready(Ok(0)) => {
                    let section = if self.rx.len() < SMP_HEADER_SIZE {
                        "header"
                    } else {
                        "DATA payload"
                    };
                    self.fail_and_abort(FatalSmpError::Closed(format!(
                        "Connection closed by server while reading SMP {section}"
                    )));
                    return LoopStep::Done;
                }
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {}
                Poll::Ready(Err(err)) => {
                    self.fail_and_abort(FatalSmpError::io("SMP read failed", err));
                    return LoopStep::Done;
                }
                Poll::Pending => return LoopStep::Pending,
            }
        }
    }

    /// Decodes and validates the header at the front of `rx` (`MC-SMP 2.2.1`),
    /// reporting whether its whole frame is buffered or how many more bytes it needs.
    fn next_buffered_frame(&self) -> TdsResult<BufferedFrame> {
        let Some(raw) = self.rx.first_chunk::<SMP_HEADER_SIZE>() else {
            return Ok(BufferedFrame::Incomplete {
                needed: SMP_HEADER_SIZE - self.rx.len(),
            });
        };
        let header = SmpHeader::decode(raw)?;
        let total = header.length as usize;
        Ok(match total.checked_sub(self.rx.len()) {
            Some(missing) if missing > 0 => BufferedFrame::Incomplete { needed: missing },
            _ => BufferedFrame::Complete(header),
        })
    }

    fn dispatch_inbound_frame(&self, header: SmpHeader, payload: Bytes) -> TdsResult<()> {
        trace!(
            sid = header.sid,
            flags = ?header.flags,
            seq = header.seqnum,
            wndw = header.wndw,
            payload_len = payload.len(),
            "SMP RX"
        );

        // MC-SMP 3.3.3.1: client MUST reject SYN from server.
        if header.flags == SmpFlags::Syn {
            return Err(Error::ProtocolError(format!(
                "Client received unexpected SMP SYN for session {} (MC-SMP 3.3.3.1)",
                header.sid
            )));
        }

        // MC-SMP 3.1.5.1: unknown SID for non-SYN is a fatal protocol error.
        let entry = self.shared.get_session(header.sid).ok_or_else(|| {
            Error::ProtocolError(format!(
                "Received SMP {:?} for unknown session {} (MC-SMP 3.1.5.1)",
                header.flags, header.sid
            ))
        })?;

        let outcome = {
            let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
            match header.flags {
                SmpFlags::Data => core.on_recv_data(&header, payload)?,
                SmpFlags::Ack => core.on_recv_ack(&header)?,
                SmpFlags::Fin => core.on_recv_fin(&header)?,
                SmpFlags::Syn => unreachable!("handled above"),
            }
        };

        if outcome.recycle_sid {
            self.shared.remove_sid(header.sid);
        }
        if outcome.wake_senders {
            entry.send_window_notify.notify_waiters();
        }
        if outcome.wake_readers {
            entry.recv_waker.wake();
        }
        Ok(())
    }

    fn fail_and_abort(&mut self, error: FatalSmpError) {
        let tx = match &mut self.write_state {
            WriteState::ShuttingDown { done_tx } => done_tx.take(),
            WriteState::Idle | WriteState::Writing { .. } | WriteState::Flushing { .. } => None,
        };
        self.fail_and_abort_with_tx(error, tx);
    }

    fn fail_and_abort_with_tx(
        &mut self,
        error: FatalSmpError,
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    ) {
        self.stream.abort();
        let tds_err = error.to_tds_error();
        self.shared.mark_dead(error);
        if let Some(tx) = active_tx {
            let _ = tx.send(Err(tds_err));
        }
        for tx in self.batch_done.drain(..) {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        if let Some(tx) = self.pending_shutdown_done.take() {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        // Drain any remaining queued commands so their SendCreditGuards and waiters
        // fail cleanly immediately rather than lingering until receiver drop.
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                SmpDriverCmd::Data {
                    done_tx: Some(done_tx),
                    ..
                }
                | SmpDriverCmd::Fin { done_tx, .. }
                | SmpDriverCmd::Shutdown { done_tx, .. } => {
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                }
                SmpDriverCmd::Data { done_tx: None, .. }
                | SmpDriverCmd::Syn { .. }
                | SmpDriverCmd::Ack { .. } => {}
            }
        }
    }
}

/// The earlier of two optional deadlines, where `None` sets no deadline.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

enum LoopStep {
    Done,
    Pending,
    BudgetReached,
}

/// Progress of the frame at the front of the driver's inbound buffer.
enum BufferedFrame {
    /// Header validated and the whole frame (header + payload) is buffered.
    Complete(SmpHeader),
    /// More bytes are required before the frame can be dispatched.
    Incomplete { needed: usize },
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

    use super::*;
    use crate::connection::transport::smp::header::{INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH};
    use crate::connection::transport::smp::multiplexer::SmpMultiplexer;
    use crate::connection::transport::smp::session::{
        MAX_LOCAL_INFLIGHT_SENDS_PER_SID, SmpRecvGrowthPool, SmpRecvWindow,
    };
    use crate::core::CancelHandle;

    async fn read_smp_frame(stream: &mut DuplexStream) -> (SmpHeader, Vec<u8>) {
        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
        stream.read_exact(&mut raw_hdr).await.expect("read SMP hdr");
        let hdr = SmpHeader::decode(&raw_hdr).expect("valid SMP hdr");
        let mut payload = vec![0u8; hdr.payload_len()];
        if !payload.is_empty() {
            stream
                .read_exact(&mut payload)
                .await
                .expect("read SMP payload");
        }
        (hdr, payload)
    }

    async fn write_smp_frame(stream: &mut DuplexStream, hdr: SmpHeader, payload: &[u8]) {
        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
        hdr.encode(&mut raw_hdr);
        stream.write_all(&raw_hdr).await.expect("write SMP hdr");
        if !payload.is_empty() {
            stream.write_all(payload).await.expect("write SMP payload");
        }
        stream.flush().await.expect("flush SMP frame");
    }

    #[tokio::test]
    async fn delayed_ack_sent_every_two_consumed_packets() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().expect("open sid 0");

        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 4));

        // Server sends 4 DATA packets filling initial window (seq 1..=4).
        for seq in 1..=4u32 {
            let payload = format!("pkt-{seq}");
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, payload.len(), seq, 4).unwrap(),
                payload.as_bytes(),
            )
            .await;
        }

        // Wait until all 4 are buffered in recv_queue; NO ACK should be sent before consumption.
        tokio::time::timeout(Duration::from_secs(2), async {
            while session.recv_queue_len() < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("4 packets buffered");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err(),
            "driver must not eagerly ACK before higher layer consumes"
        );

        // Consume packet 1: diff = 1 (< 2), no ACK yet.
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-1"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err(),
            "delayed ACK should wait for 2nd consumed packet"
        );

        // Consume packet 2: diff = 2 -> ACK(seq=0, wndw=6) emitted (MC-SMP Appendix A <3>).
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-2"
        );
        let (ack1, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(ack1, SmpHeader::ack(0, 0, 6));

        // Consume packets 3 & 4 -> ACK(seq=0, wndw=8).
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-3"
        );
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"pkt-4"
        );
        let (ack2, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(ack2, SmpHeader::ack(0, 0, 8));
    }

    #[tokio::test]
    async fn wide_receive_window_streams_without_acks_and_acks_every_quarter() {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), 64);
        let session = mux.open_session().expect("open sid 0");
        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 64));

        // The peer spends all 64 credits before hearing anything back.
        for seq in 1..=64u32 {
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, 4, seq, 4).unwrap(),
                &seq.to_le_bytes(),
            )
            .await;
        }
        for seq in 1..=64u32 {
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &seq.to_le_bytes()
            );
        }
        // ACKs are stamped when the driver dequeues them, so ACKs queued while the
        // reader raced ahead coalesce into fewer frames carrying the latest window.
        let mut windows = Vec::new();
        while let Ok((ack, _)) =
            tokio::time::timeout(Duration::from_millis(50), read_smp_frame(&mut server_io)).await
        {
            assert_eq!((ack.flags, ack.sid, ack.seqnum), (SmpFlags::Ack, 0, 0));
            windows.push(ack.wndw);
        }
        assert!(
            (1..=4).contains(&windows.len()),
            "at most one ACK per quarter window: {windows:?}"
        );
        assert!(windows.windows(2).all(|w| w[0] < w[1]), "{windows:?}");
        // All 64 retrieved: at most threshold - 1 = 15 packets of credit stay unadvertised.
        assert!((113..=128).contains(windows.last().unwrap()), "{windows:?}");
    }

    const GROWING: SmpRecvWindow = SmpRecvWindow {
        base: 64,
        max: 1024,
    };

    /// Writes DATA frames `seqs` on SID 0, each with `len` payload bytes.
    async fn write_data_frames(
        server_io: &mut DuplexStream,
        seqs: std::ops::RangeInclusive<u32>,
        len: usize,
    ) {
        let payload = vec![7u8; len];
        for seq in seqs {
            write_smp_frame(
                server_io,
                SmpHeader::data(0, len, seq, 4).unwrap(),
                &payload,
            )
            .await;
        }
    }

    /// Reads the client's ACKs until none arrives for 50 ms and returns their WNDW.
    async fn drain_acks(server_io: &mut DuplexStream) -> Vec<u32> {
        let mut windows = Vec::new();
        while let Ok((ack, _)) =
            tokio::time::timeout(Duration::from_millis(50), read_smp_frame(server_io)).await
        {
            assert_eq!(ack.flags, SmpFlags::Ack);
            windows.push(ack.wndw);
        }
        windows
    }

    /// A reader that retrieves a whole base window at once grows it: the next ACK
    /// advertises three more windows, and the peer may spend all of them.
    #[tokio::test(start_paused = true)]
    async fn fast_reader_advertises_a_grown_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        assert_eq!(
            read_smp_frame(&mut server_io).await.0,
            SmpHeader::syn(0, 64)
        );

        write_data_frames(&mut server_io, 1..=64, 8000).await;
        for _ in 0..64 {
            session.recv_data().await.unwrap().unwrap();
        }
        assert_eq!(drain_acks(&mut server_io).await.last(), Some(&320));

        write_data_frames(&mut server_io, 65..=320, 8000).await;
        for _ in 65..=320 {
            session.recv_data().await.unwrap().unwrap();
        }
    }

    /// A reader taking 1 ms per 8000-byte packet (8 MB/s) keeps its base window
    /// over whole blocks: every ACK stays within 64 packets of what it retrieved.
    #[tokio::test(start_paused = true)]
    async fn slow_reader_keeps_its_base_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await;

        for (seqs, advertised) in [(1..=64, 128), (65..=128, 192)] {
            write_data_frames(&mut server_io, seqs, 8000).await;
            for _ in 0..64 {
                tokio::time::advance(Duration::from_millis(1)).await;
                session.recv_data().await.unwrap().unwrap();
            }
            assert_eq!(drain_acks(&mut server_io).await.last(), Some(&advertised));
        }
    }

    /// A reader polling from a thread outside any runtime reads the standard clock.
    #[tokio::test]
    async fn reader_outside_a_runtime_grows_its_window() {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), GROWING);
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await;
        write_data_frames(&mut server_io, 1..=64, 8000).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.recv_queue_len() < 64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all 64 packets queued");

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..64 {
                    session.try_recv_data().unwrap().expect("packet queued");
                }
            });
        });
        assert_eq!(drain_acks(&mut server_io).await.last(), Some(&320));
    }

    #[tokio::test]
    async fn data_piggybacks_wndw_and_elides_redundant_ack() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().expect("open sid 0");
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Receive 1 packet and consume it (high_water_for_recv = 5, no standalone ACK).
        write_smp_frame(&mut server_io, SmpHeader::data(0, 2, 1, 4).unwrap(), b"hi").await;
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"hi");

        // Sending DATA piggybacks WNDW = 5 (updating last_high_water_for_recv = 5).
        session.send_data(b"req", None, None).await.unwrap();
        let (data_hdr, data_body) = read_smp_frame(&mut server_io).await;
        assert_eq!(data_hdr, SmpHeader::data(0, 3, 1, 5).unwrap());
        assert_eq!(data_body, b"req");

        // Next consumed packet brings high_water_for_recv to 6 (diff from 5 is 1 -> no ACK).
        write_smp_frame(&mut server_io, SmpHeader::data(0, 2, 2, 4).unwrap(), b"ok").await;
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"ok");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), read_smp_frame(&mut server_io))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn paused_session_does_not_starve_sibling() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        assert_eq!(s0.sid(), 0);
        assert_eq!(s1.sid(), 1);
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1

        // Fill s0's receive window (4 packets) and pause reading s0.
        for seq in 1..=4u32 {
            write_smp_frame(
                &mut server_io,
                SmpHeader::data(0, 4, seq, 4).unwrap(),
                b"hold",
            )
            .await;
        }

        // Meanwhile exchange 10 packets on s1 unimpeded (well past s1's initial window of 4).
        let server_task = tokio::spawn(async move {
            let mut s1_wndw = INITIAL_SMP_WINDOW;
            for seq in 1..=10u32 {
                while seq > s1_wndw {
                    let (ack, _) = read_smp_frame(&mut server_io).await;
                    assert_eq!(ack.flags, SmpFlags::Ack);
                    assert_eq!(ack.sid, 1);
                    s1_wndw = ack.wndw;
                }
                let msg = format!("s1-{seq:02}");
                write_smp_frame(
                    &mut server_io,
                    SmpHeader::data(1, msg.len(), seq, 4).unwrap(),
                    msg.as_bytes(),
                )
                .await;
            }
            server_io
        });

        for seq in 1..=10u32 {
            let got = s1.recv_data().await.unwrap().unwrap();
            assert_eq!(got.as_ref(), format!("s1-{seq:02}").as_bytes());
        }
        let _server_io = server_task.await.unwrap();

        // Now resume s0 and verify all 4 held packets arrive intact.
        for _ in 0..4 {
            assert_eq!(s0.recv_data().await.unwrap().unwrap().as_ref(), b"hold");
        }
    }

    #[tokio::test]
    async fn send_blocks_at_window_and_wakes_on_ack_and_cancel_writes_zero_bytes() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Send 4 DATA packets to exhaust initial send window (4).
        for i in 1..=4u32 {
            session.send_data(&[i as u8; 8], None, None).await.unwrap();
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(hdr.seqnum, i);
            assert_eq!(body, vec![i as u8; 8]);
        }

        // 5th send with CancelHandle blocks on window; cancel writes 0 bytes & leaks 0 credit.
        let cancel = CancelHandle::new();
        let cancel_clone = cancel.child_handle();
        let s_clone = Arc::clone(&session);
        let cancelled_send = tokio::spawn(async move {
            s_clone
                .send_data(b"cancelled", None, Some(&cancel_clone))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        assert!(matches!(
            cancelled_send.await.unwrap(),
            Err(Error::OperationCancelledError(_))
        ));

        // 5th send without cancel blocks until server sends ACK(seq=0, wndw=6).
        let s_clone2 = Arc::clone(&session);
        let blocked_send =
            tokio::spawn(async move { s_clone2.send_data(b"fifth", None, None).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked_send.is_finished());

        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 6), &[]).await;
        blocked_send
            .await
            .unwrap()
            .expect("5th send succeeds after ACK");

        let (hdr5, body5) = read_smp_frame(&mut server_io).await;
        assert_eq!(hdr5.seqnum, 5);
        assert_eq!(body5, b"fifth");
    }

    #[tokio::test]
    async fn zero_byte_data_and_coalesced_over_32k_and_split_payloads() {
        let (client_io, mut server_io) = tokio::io::duplex(512 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // 0-byte DATA packet (LENGTH=16) followed by real DATA packet must NOT report EOF.
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 5, 2, 4).unwrap(),
            b"after",
        )
        .await;
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            b"after"
        );

        // Coalesced DATA frame > 32,768 bytes (e.g. 64 KiB) streams in bounded chunks cleanly.
        let big = vec![0xABu8; 64 * 1024];
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, big.len(), 3, 4).unwrap(),
            &big,
        )
        .await;
        let got = session.recv_data().await.unwrap().unwrap();
        assert_eq!(got.len(), big.len());
        assert!(got.iter().all(|&b| b == 0xAB));
        assert!(big.len() + SMP_HEADER_SIZE <= MAX_SMP_FRAME_LENGTH);
    }

    #[tokio::test]
    async fn fin_never_overtakes_committed_data_and_sid_not_reused_before_peer_fin() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        assert_eq!(s0.sid(), 0);
        let _ = read_smp_frame(&mut server_io).await; // SYN 0

        s0.send_data(b"one", None, None).await.unwrap();
        s0.close().await.unwrap();
        drop(s0);

        let (f1, p1) = read_smp_frame(&mut server_io).await;
        let (f2, p2) = read_smp_frame(&mut server_io).await;
        assert_eq!(f1, SmpHeader::data(0, 3, 1, 4).unwrap());
        assert_eq!(p1, b"one");
        assert_eq!(f2, SmpHeader::fin(0, 1, 4));
        assert!(p2.is_empty());

        // Before server sends FIN for SID 0, SID 0 stays in table (FinSent) -> not recycled!
        assert_eq!(mux.active_sid_count(), 1);

        // Server replies FIN for SID 0 -> SID 0 transitions to Closed and is removed.
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 0, 4), &[]).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while mux.active_sid_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("SID 0 recycled after peer FIN");
    }

    #[tokio::test]
    async fn client_rejects_server_syn_and_unknown_sid() {
        // Case 1: Server sends SYN (MC-SMP 3.3.3.1)
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::syn(9, 4), &[]).await;
        let error = s0.recv_data().await.unwrap_err();
        assert!(matches!(error, Error::ProtocolError(_)));
        assert_eq!(
            error.to_string().matches("Protocol Error").count(),
            1,
            "{error}"
        );
        assert!(mux.is_dead());

        // Case 2: Server sends DATA for unknown SID (MC-SMP 3.1.5.1)
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await;
        write_smp_frame(&mut server_io, SmpHeader::data(42, 1, 1, 4).unwrap(), b"x").await;
        assert!(matches!(s0.recv_data().await, Err(Error::ProtocolError(_))));
        assert!(mux.is_dead());
    }

    #[tokio::test]
    async fn transport_eof_fires_failure_hook_and_wakes_all_sessions() {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let hook_fired = Arc::new(AtomicUsize::new(0));
        let hook_clone = Arc::clone(&hook_fired);
        mux.set_on_physical_failure(move |_| {
            hook_clone.fetch_add(1, Ordering::SeqCst);
        });

        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        drop(server_io);

        // The queued SYNs meet the closed peer as a write error or an end of
        // stream, whichever the driver reaches first.
        for session in [&s0, &s1] {
            let error = session.recv_data().await;
            assert!(
                matches!(error, Err(Error::ConnectionClosed(_) | Error::Io(_))),
                "{error:?}"
            );
        }
        assert!(mux.is_dead());
        assert_eq!(hook_fired.load(Ordering::SeqCst), 1);
    }

    /// A session that retires the connection, because its request may still run,
    /// keeps it from recovering however the failure is published (here by the
    /// peer's end of stream): the failure hook's probe answers that it was
    /// retired, also when the retirement lands after the failure was published,
    /// while the hook decides. A retirement requested first is also the failure
    /// reported.
    #[tokio::test]
    async fn a_requested_retirement_is_the_failure_reported() {
        for retired_first in [true, false] {
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
            let s0 = Arc::new(mux.open_session().unwrap());
            let reported = Arc::new(std::sync::Mutex::new(None));
            let (slot, session) = (Arc::clone(&reported), Arc::clone(&s0));
            mux.set_on_physical_failure(move |retired| {
                session.retire_connection();
                *slot.lock().unwrap() = Some(retired());
            });

            if retired_first {
                s0.retire_connection();
                assert!(mux.is_dead(), "dead as soon as the retirement is requested");
            }
            drop(server_io);
            mux.shared.mark_dead(FatalSmpError::Closed(
                "the peer ended the stream".to_string(),
            ));
            assert_eq!(
                *reported.lock().unwrap(),
                Some(true),
                "retired first: {retired_first}"
            );
            let error = s0.recv_data().await;
            assert!(
                matches!(
                    &error,
                    Err(Error::ConnectionClosed(message))
                        if message.contains("retired") == retired_first
                ),
                "retired first: {retired_first}: {error:?}"
            );
        }
    }

    /// Custom Stream simulating Windows `SchannelTlsStream`: returns partial writes
    /// and `Poll::Pending` mid-frame, and PANICS/FAILS if `poll_flush` is ever called
    /// between a pending `poll_write` and its completion retry.
    struct StrictSchannelMockStream {
        inner: DuplexStream,
        max_chunk: usize,
        pending_every: usize,
        write_calls: usize,
        write_in_progress: bool,
        flush_during_pending_write: Arc<AtomicBool>,
    }

    impl AsyncRead for StrictSchannelMockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for StrictSchannelMockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.write_calls += 1;
            if self.write_calls % self.pending_every == 1 {
                self.write_in_progress = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.write_in_progress = false;
            let len = buf.len().min(self.max_chunk);
            Pin::new(&mut self.inner).poll_write(cx, &buf[..len])
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.write_in_progress {
                self.flush_during_pending_write
                    .store(true, Ordering::SeqCst);
                return Poll::Ready(Err(io::Error::other(
                    "poll_flush called during pending poll_write (SchannelTlsStream hazard)",
                )));
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for StrictSchannelMockStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
    }

    #[tokio::test]
    async fn never_flushes_during_pending_write() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7, // force multiple partial writes across header + payload
            pending_every: 2,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
        s.send_data(payload, None, None).await.unwrap();

        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!(syn, SmpHeader::syn(0, 4));
        let (data_hdr, data_body) = read_smp_frame(&mut server_io).await;
        assert_eq!(data_hdr, SmpHeader::data(0, payload.len(), 1, 4).unwrap());
        assert_eq!(data_body, payload);
        assert!(!violation.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn wedged_write_aborts_on_deadline() {
        struct WedgeAfterSyn {
            syn_written: usize,
            aborted: Arc<AtomicBool>,
        }
        impl AsyncRead for WedgeAfterSyn {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }
        impl AsyncWrite for WedgeAfterSyn {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.syn_written < SMP_HEADER_SIZE {
                    let take = (SMP_HEADER_SIZE - self.syn_written).min(buf.len());
                    self.syn_written += take;
                    Poll::Ready(Ok(take))
                } else {
                    Poll::Pending
                }
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for WedgeAfterSyn {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn abort(&mut self) {
                self.aborted.store(true, Ordering::SeqCst);
            }
        }

        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfterSyn {
                syn_written: 0,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let s = mux.open_session().unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);
        let res = s.send_data(b"wedged", Some(deadline), None).await;
        assert!(matches!(res, Err(Error::TimeoutError(_))));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !aborted.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("wedged physical stream must be aborted on deadline");
        assert!(mux.is_dead());
    }

    /// The frame whose deadline aborted a stalled connection reports its own
    /// timeout; every other session reports the connection failing, as ODBC's
    /// 08S01 rather than HYT00.
    #[tokio::test]
    async fn a_stall_abort_fails_other_sessions_as_a_lost_connection() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfter {
                accepted: 0,
                limit: 2 * SMP_HEADER_SIZE,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let late = mux.open_session().unwrap();
        let sibling = mux.open_session().unwrap();
        let deadline = Instant::now() + Duration::from_millis(50);
        let res = late.send_data(b"wedged", Some(deadline), None).await;
        assert!(matches!(res, Err(Error::TimeoutError(_))), "{res:?}");
        let sibling_error = sibling.recv_data().await;
        assert!(
            matches!(sibling_error, Err(Error::ConnectionClosed(_))),
            "{sibling_error:?}"
        );
        assert!(aborted.load(Ordering::SeqCst));
    }

    /// Fails every write with `kind`.
    struct FailingWrites {
        kind: io::ErrorKind,
    }

    impl AsyncRead for FailingWrites {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for FailingWrites {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(self.kind, "peer reset")))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for FailingWrites {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
    }

    /// A stream failure reaches every session as an I/O error of its kind, with
    /// the original error as its source, as on a plain connection.
    #[tokio::test]
    async fn a_stream_failure_keeps_its_kind_and_source_for_every_session() {
        let mux = SmpMultiplexer::start(
            Box::new(FailingWrites {
                kind: io::ErrorKind::ConnectionReset,
            }),
            INITIAL_SMP_WINDOW,
        );
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        for session in [&s0, &s1] {
            let Err(Error::Io(error)) = session.recv_data().await else {
                panic!("an I/O error");
            };
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(error.to_string(), "SMP write failed: peer reset");
            let source = std::error::Error::source(&error).expect("the original error");
            assert_eq!(source.to_string(), "peer reset");
        }
    }

    /// Accepts `limit` bytes, then holds every further write pending forever
    /// without waking: a peer that stopped reading mid-frame.
    struct WedgeAfter {
        accepted: usize,
        limit: usize,
        aborted: Arc<AtomicBool>,
    }

    impl AsyncRead for WedgeAfter {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for WedgeAfter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let room = self.limit - self.accepted;
            if room == 0 {
                return Poll::Pending;
            }
            let take = room.min(buf.len());
            self.accepted += take;
            Poll::Ready(Ok(take))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for WedgeAfter {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn abort(&mut self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
    }

    /// `abort` reaches a driver blocked mid-frame on a stream that stopped
    /// accepting bytes, even though no deadline arms the stall watchdog.
    #[tokio::test]
    async fn abort_preempts_a_write_wedged_without_a_deadline() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgeAfter {
                accepted: 0,
                limit: SMP_HEADER_SIZE + 10,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = Arc::new(mux.open_session().unwrap());
        let sender = Arc::clone(&session);
        let send =
            tokio::spawn(async move { sender.send_data(b"wedged mid-frame", None, None).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !send.is_finished(),
            "the frame is wedged after a partial write"
        );

        mux.abort();
        let sent = tokio::time::timeout(Duration::from_secs(1), send)
            .await
            .expect("abort must fail the wedged send")
            .unwrap();
        assert!(matches!(sent, Err(Error::ConnectionClosed(_))));
        assert!(aborted.load(Ordering::SeqCst), "physical stream aborted");
        assert!(matches!(
            session.recv_data().await,
            Err(Error::ConnectionClosed(_))
        ));
        tokio::time::timeout(Duration::from_secs(1), mux.shutdown(true))
            .await
            .expect("shutdown after abort returns at once")
            .unwrap();
    }

    /// Delegates to a duplex stream, counting reads that delivered bytes and
    /// handing out at most `max_read` bytes per read.
    struct ChunkedReads {
        inner: DuplexStream,
        max_read: usize,
        reads: Arc<AtomicUsize>,
    }

    impl AsyncRead for ChunkedReads {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut chunk = vec![0u8; self.max_read.min(buf.remaining())];
            let mut limited = ReadBuf::new(&mut chunk);
            let polled = Pin::new(&mut self.inner).poll_read(cx, &mut limited);
            if let Poll::Ready(Ok(())) = polled
                && !limited.filled().is_empty()
            {
                self.reads.fetch_add(1, Ordering::SeqCst);
                buf.put_slice(limited.filled());
            }
            polled
        }
    }

    impl AsyncWrite for ChunkedReads {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for ChunkedReads {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
    }

    fn chunked_mux(
        max_read: usize,
        recv_window: u32,
    ) -> (Arc<SmpMultiplexer>, DuplexStream, Arc<AtomicUsize>) {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let reads = Arc::new(AtomicUsize::new(0));
        let stream = ChunkedReads {
            inner: client_io,
            max_read,
            reads: Arc::clone(&reads),
        };
        (
            SmpMultiplexer::start(Box::new(stream), recv_window),
            server_io,
            reads,
        )
    }

    /// Frames that arrive together are decoded from one buffered read rather
    /// than one read for each header and another for each payload.
    #[tokio::test]
    async fn frames_arriving_together_need_few_stream_reads() {
        let (mux, mut server_io, reads) = chunked_mux(usize::MAX, 64);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let mut burst = Vec::new();
        for seq in 1..=32u32 {
            let payload = [seq as u8; 100];
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(0, payload.len(), seq, 4)
                .unwrap()
                .encode(&mut raw);
            burst.extend_from_slice(&raw);
            burst.extend_from_slice(&payload);
        }
        server_io.write_all(&burst).await.unwrap();

        for seq in 1..=32u32 {
            assert_eq!(
                session.recv_data().await.unwrap().unwrap().as_ref(),
                &[seq as u8; 100]
            );
        }
        let reads = reads.load(Ordering::SeqCst);
        assert!(reads <= 4, "{reads} reads for 32 frames sent together");
    }

    /// Headers and payloads split at every byte boundary still reassemble,
    /// including zero-length DATA, a payload larger than one read chunk, an ACK,
    /// and a FIN that ends the session.
    #[tokio::test]
    async fn frames_reassemble_across_arbitrary_read_boundaries() {
        let (mux, mut server_io, _reads) = chunked_mux(7, 64);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(&mut server_io, SmpHeader::data(0, 3, 2, 4).unwrap(), b"abc").await;
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 2, 6), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, big.len(), 3, 6).unwrap(),
            &big,
        )
        .await;
        write_smp_frame(&mut server_io, SmpHeader::data(0, 1, 4, 6).unwrap(), b"z").await;
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 4, 6), &[]).await;

        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"abc");
        assert_eq!(
            session.recv_data().await.unwrap().unwrap().as_ref(),
            &big[..]
        );
        assert_eq!(session.recv_data().await.unwrap().unwrap().as_ref(), b"z");
        assert!(session.recv_data().await.unwrap().is_none(), "FIN is EOF");
        assert!(!mux.is_dead());
    }

    #[tokio::test]
    async fn oversized_frame_length_fails_the_transport() {
        let (mux, mut server_io, _reads) = chunked_mux(usize::MAX, 4);
        let session = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 0, 1, 4).unwrap().encode(&mut raw);
        raw[4..8].copy_from_slice(&((MAX_SMP_FRAME_LENGTH + 1) as u32).to_le_bytes());
        server_io.write_all(&raw).await.unwrap();

        assert!(matches!(
            session.recv_data().await,
            Err(Error::ProtocolError(_))
        ));
        assert!(mux.is_dead());
    }

    /// Counts the stream calls coalescing saves: writes that accepted bytes and flushes.
    struct CountingWrites {
        inner: DuplexStream,
        tls: bool,
        writes: Arc<AtomicUsize>,
        flushes: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountingWrites {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CountingWrites {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
            if matches!(polled, Poll::Ready(Ok(n)) if n > 0) {
                self.writes.fetch_add(1, Ordering::SeqCst);
            }
            polled
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for CountingWrites {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn is_tls(&self) -> bool {
            self.tls
        }
    }

    /// Queues one DATA frame on each of four sessions before the driver runs and
    /// returns the `(writes, flushes)` that sent them, after checking the frames
    /// arrived byte-exact and in queue order.
    async fn write_four_queued_frames(tls: bool) -> (usize, usize) {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let stream = CountingWrites {
            inner: client_io,
            tls,
            writes: Arc::clone(&writes),
            flushes: Arc::clone(&flushes),
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let sessions: Vec<_> = (0..4).map(|_| mux.open_session().unwrap()).collect();
        for sid in 0..4u16 {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(syn, SmpHeader::syn(sid, INITIAL_SMP_WINDOW));
        }
        let writes_before = writes.load(Ordering::SeqCst);
        let flushes_before = flushes.load(Ordering::SeqCst);

        // Polled together, all four sends are queued before the driver runs again.
        let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 100 + usize::from(i)]).collect();
        let sends = sessions
            .iter()
            .zip(&payloads)
            .map(|(session, payload)| session.send_data(payload, None, None));
        for sent in futures::future::join_all(sends).await {
            sent.unwrap();
        }

        for (sid, payload) in (0u16..).zip(&payloads) {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                hdr,
                SmpHeader::data(sid, payload.len(), 1, INITIAL_SMP_WINDOW).unwrap()
            );
            assert_eq!(&body, payload);
        }
        (
            writes.load(Ordering::SeqCst) - writes_before,
            flushes.load(Ordering::SeqCst) - flushes_before,
        )
    }

    /// Frames queued while the driver was busy leave in one write and one flush.
    #[tokio::test]
    async fn queued_frames_share_one_write_and_one_flush() {
        assert_eq!(write_four_queued_frames(false).await, (1, 1));
    }

    /// SQL Server closes the connection on a SYN that skips ahead of a lower new
    /// SID (spec-ambiguities.md, MC-SMP 3.3.2.2), so contended opens must reach
    /// the wire in SID order.
    #[tokio::test]
    async fn contended_opens_send_their_syns_in_sid_order() {
        const THREADS: usize = 8;
        const OPENS: usize = 250;
        let (client_io, mut server_io) = tokio::io::duplex(THREADS * OPENS * SMP_HEADER_SIZE);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let start = std::sync::Barrier::new(THREADS);
        let sessions: Vec<_> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        (0..OPENS)
                            .map(|_| mux.open_session().unwrap())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            openers
                .into_iter()
                .flat_map(|opener| opener.join().unwrap())
                .collect()
        });

        for sid in 0..sessions.len() {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!((syn.flags, usize::from(syn.sid)), (SmpFlags::Syn, sid));
        }
    }

    /// SQL Server rejects a TLS record holding part of a frame or more than one
    /// packet's worth of SMP frames, so over TLS every queued frame keeps a write
    /// of its own.
    #[tokio::test]
    async fn tls_streams_never_share_a_write_between_frames() {
        assert_eq!(write_four_queued_frames(true).await, (4, 4));
    }

    /// Graceful shutdown over TLS also writes each session's FIN on its own.
    #[tokio::test]
    async fn tls_shutdown_writes_each_fin_alone() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let writes = Arc::new(AtomicUsize::new(0));
        let stream = CountingWrites {
            inner: client_io,
            tls: true,
            writes: Arc::clone(&writes),
            flushes: Arc::new(AtomicUsize::new(0)),
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let _sessions: Vec<_> = (0..3).map(|_| mux.open_session().unwrap()).collect();
        for _ in 0..3 {
            let _ = read_smp_frame(&mut server_io).await; // SYN
        }
        let writes_before = writes.load(Ordering::SeqCst);

        mux.shutdown(true).await.unwrap();

        assert_eq!(writes.load(Ordering::SeqCst) - writes_before, 3);
        let mut fin_sids = Vec::new();
        for _ in 0..3 {
            let (fin, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(fin.flags, SmpFlags::Fin);
            fin_sids.push(fin.sid);
        }
        fin_sids.sort_unstable();
        assert_eq!(fin_sids, [0, 1, 2]);
    }

    /// A coalesced batch is retried byte for byte across partial and pending
    /// writes, and is never flushed while a write is pending.
    #[tokio::test]
    async fn coalesced_batch_never_flushes_during_a_pending_write() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let violation = Arc::new(AtomicBool::new(false));
        let mock = StrictSchannelMockStream {
            inner: client_io,
            max_chunk: 7,
            pending_every: 2,
            write_calls: 0,
            write_in_progress: false,
            flush_during_pending_write: Arc::clone(&violation),
        };
        let mux = SmpMultiplexer::start(Box::new(mock), INITIAL_SMP_WINDOW);
        let sessions: Vec<_> = (0..3).map(|_| mux.open_session().unwrap()).collect();
        let payloads: Vec<Vec<u8>> = (0..3u8).map(|i| vec![b'a' + i; 20]).collect();
        let sends = sessions
            .iter()
            .zip(&payloads)
            .map(|(session, payload)| session.send_data(payload, None, None));
        for sent in futures::future::join_all(sends).await {
            sent.unwrap();
        }

        for sid in 0..3u16 {
            let (syn, _) = read_smp_frame(&mut server_io).await;
            assert_eq!(syn, SmpHeader::syn(sid, INITIAL_SMP_WINDOW));
        }
        for (sid, payload) in (0u16..).zip(&payloads) {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                hdr,
                SmpHeader::data(sid, payload.len(), 1, INITIAL_SMP_WINDOW).unwrap()
            );
            assert_eq!(&body, payload);
        }
        assert!(!violation.load(Ordering::SeqCst));
    }

    /// A backlog of commands that write nothing still hands the poll back to
    /// reads and the stall watchdog after the per-poll budget.
    #[tokio::test]
    async fn command_backlog_yields_after_the_per_poll_budget() {
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(client_io), Arc::new(SmpShared::new()), cmd_rx);
        // Nothing has been received yet, so every ACK is elided at stamp time.
        let entry = Arc::new(SmpSessionEntry::new(
            0,
            INITIAL_SMP_WINDOW.into(),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ));
        for _ in 0..3 * MAX_FRAMES_PER_POLL {
            cmd_tx
                .send(SmpDriverCmd::Ack {
                    entry: Arc::clone(&entry),
                })
                .unwrap();
        }
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(
            driver.poll_writes(&mut cx),
            LoopStep::BudgetReached
        ));
        assert_eq!(driver.cmd_rx.len(), 2 * MAX_FRAMES_PER_POLL);
    }

    /// A sender blocked only on the full local quota wakes once the driver commits
    /// one of the queued frames; nothing else would wake it here.
    #[tokio::test]
    async fn sender_blocked_on_the_local_quota_wakes_when_a_frame_is_committed() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Polled together, the first sends fill the quota before the driver runs.
        let count = MAX_LOCAL_INFLIGHT_SENDS_PER_SID + 1;
        let payloads: Vec<[u8; 1]> = (1..=count).map(|i| [i as u8]).collect();
        let sends = payloads.iter().map(|p| s.send_data(p, None, None));
        let sent = tokio::time::timeout(Duration::from_secs(5), futures::future::join_all(sends))
            .await
            .expect("the sender over the quota must wake");
        assert!(sent.iter().all(Result::is_ok));
        for seq in 1..=count {
            let (hdr, body) = read_smp_frame(&mut server_io).await;
            assert_eq!((hdr.seqnum, body), (seq, vec![seq as u8]));
        }
    }

    #[tokio::test]
    async fn local_send_quota_bounds_large_peer_wndw() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Peer advertises WNDW = 100.
        write_smp_frame(&mut server_io, SmpHeader::ack(0, 0, 100), &[]).await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Verify local send quota prevents > MAX_LOCAL_INFLIGHT_SENDS_PER_SID queued at once
        // while still allowing sequential sends up to 20 packets.
        assert_eq!(MAX_LOCAL_INFLIGHT_SENDS_PER_SID, 4);
        let reader_task = tokio::spawn(async move {
            for seq in 1..=20u32 {
                let (hdr, body) = read_smp_frame(&mut server_io).await;
                assert_eq!(hdr.seqnum, seq);
                assert_eq!(body, vec![seq as u8; 4]);
            }
        });
        for seq in 1..=20u32 {
            s.send_data(&[seq as u8; 4], None, None).await.unwrap();
        }
        reader_task.await.unwrap();
    }

    #[tokio::test]
    async fn current_thread_read_write_fairness() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s = Arc::new(mux.open_session().unwrap());
        let _ = read_smp_frame(&mut server_io).await; // SYN

        // Echo server that simultaneously feeds inbound packets and reads outbound packets,
        // keeping window open to stress MAX_FRAMES_PER_POLL fairness on current_thread runtime.
        let server = tokio::spawn(async move {
            let mut rx_seq = 0u32;
            let mut tx_seq = 0u32;
            let mut peer_wndw = INITIAL_SMP_WINDOW;
            let mut pending_echo: VecDeque<Vec<u8>> = VecDeque::new();

            while tx_seq < 24 {
                while pending_echo.is_empty() || tx_seq >= peer_wndw {
                    let (h, b) = read_smp_frame(&mut server_io).await;
                    peer_wndw = h.wndw;
                    if h.flags == SmpFlags::Data {
                        rx_seq += 1;
                        assert_eq!(h.seqnum, rx_seq);
                        pending_echo.push_back(b);
                        if rx_seq.is_multiple_of(2) {
                            write_smp_frame(
                                &mut server_io,
                                SmpHeader::ack(0, tx_seq, rx_seq + INITIAL_SMP_WINDOW),
                                &[],
                            )
                            .await;
                        }
                    } else {
                        assert_eq!(h.flags, SmpFlags::Ack);
                    }
                }
                while tx_seq < peer_wndw {
                    let Some(body) = pending_echo.pop_front() else {
                        break;
                    };
                    tx_seq += 1;
                    write_smp_frame(
                        &mut server_io,
                        SmpHeader::data(0, body.len(), tx_seq, rx_seq + INITIAL_SMP_WINDOW)
                            .unwrap(),
                        &body,
                    )
                    .await;
                }
            }
        });

        let s_tx = Arc::clone(&s);
        let sender = tokio::spawn(async move {
            for i in 1..=24u32 {
                s_tx.send_data(&i.to_le_bytes(), None, None).await.unwrap();
            }
        });

        for i in 1..=24u32 {
            let got = s.recv_data().await.unwrap().unwrap();
            assert_eq!(got.as_ref(), &i.to_le_bytes());
        }
        sender.await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_all_sessions_and_try_recv_data_skips_empty() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let s1 = mux.open_session().unwrap();
        assert_eq!(
            s0.state(),
            crate::connection::transport::smp::SmpSessionState::Established
        );
        assert!(!s0.is_dead());
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        let _ = read_smp_frame(&mut server_io).await; // SYN 1

        // Queue empty DATA then real DATA and verify non-blocking try_recv_data skips empty.
        write_smp_frame(&mut server_io, SmpHeader::data(0, 0, 1, 4).unwrap(), &[]).await;
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 2, 4).unwrap(),
            b"fast",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while s0.recv_queue_len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(s0.try_recv_data().unwrap().unwrap().as_ref(), b"fast");
        assert!(s0.try_recv_data().unwrap().is_none());

        // Graceful shutdown emits FINs for open sessions and marks multiplexer dead.
        let mux_clone = Arc::clone(&mux);
        let shutdown_task = tokio::spawn(async move { mux_clone.shutdown(true).await });
        let (f1, _) = read_smp_frame(&mut server_io).await;
        let (f2, _) = read_smp_frame(&mut server_io).await;
        // Consume any delayed ACK before FINs if emitted
        let mut fins = Vec::new();
        for f in [f1, f2] {
            if f.flags == SmpFlags::Fin {
                fins.push(f.sid);
            }
        }
        while fins.len() < 2 {
            let (f, _) = read_smp_frame(&mut server_io).await;
            if f.flags == SmpFlags::Fin {
                fins.push(f.sid);
            }
        }
        fins.sort_unstable();
        assert_eq!(fins, vec![0, 1]);
        shutdown_task.await.unwrap().unwrap();
        assert!(mux.is_dead());
        assert!(s1.is_dead());
    }

    /// A session the server closed has ended only once every packet sent before
    /// its FIN was taken: a payload still queued is not certified read.
    #[tokio::test]
    async fn a_session_ends_by_its_peer_only_once_its_queue_is_read() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let s0 = mux.open_session().unwrap();
        let _ = read_smp_frame(&mut server_io).await; // SYN 0
        write_smp_frame(
            &mut server_io,
            SmpHeader::data(0, 4, 1, 4).unwrap(),
            b"tail",
        )
        .await;
        write_smp_frame(&mut server_io, SmpHeader::fin(0, 1, 4), &[]).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while s0.state() != crate::connection::transport::smp::SmpSessionState::FinReceived {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert!(!s0.ended_by_peer());
        assert_eq!(s0.try_recv_data().unwrap().unwrap().as_ref(), b"tail");
        assert!(s0.ended_by_peer());
    }

    #[tokio::test]
    async fn abort_and_enqueue_failure_rolls_back_without_deadlock() {
        let (client_io, _server_io) = tokio::io::duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_io), INITIAL_SMP_WINDOW);
        let _ = mux.runtime_handle();
        let s = mux.open_session().unwrap();
        mux.abort();
        // Yield so driver exits and drops cmd_rx, forcing cmd_tx.send failure path.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            s.send_data(b"after-abort", None, None).await,
            Err(Error::ConnectionClosed(_))
        ));
    }
}
