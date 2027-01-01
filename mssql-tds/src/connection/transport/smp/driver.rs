// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Full-duplex background `[MC-SMP]` I/O driver task ([`SmpDriver`]).
//!
//! Owns the strong reference to [`SmpReadCell`] (which wraps the physical
//! [`Stream`], inbound read buffer, and 3-state [`WriteState`] machine) so the
//! stream closes whenever the driver task ends. Drives outbound commands
//! (`SYN`, `DATA`, `ACK`, `FIN`, `Shutdown`) and inbound frame dispatch in one
//! cooperative `poll_fn` loop with:
//! - Strict `Idle -> Writing -> Flushing` write progression (`SchannelTlsStream`
//!   never sees `poll_flush` during a pending `poll_write`),
//! - Plaintext write coalescing up to [`MAX_COALESCED_BYTES`] while keeping
//!   delimited-write streams (TLS records, message-mode named pipes —
//!   `MC-SMP 2.1`, `docs/protocols/spec-ambiguities.md`) strictly one frame per
//!   write,
//! - Wire-commit-time header stamping (`MC-SMP 3.1.5.2.1`) and serialized `SYN`
//!   ordering (`MC-SMP 3.3.2.2`, `docs/protocols/spec-ambiguities.md`),
//! - Per-poll fairness cap ([`MAX_FRAMES_PER_POLL`]) with self-wake,
//! - Demand-driven inbound reads ([`SmpShared::demand_mode`]),
//! - Write-stall watchdog enforcing the earliest active batch deadline and
//!   out-of-band abort preemption.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io::ErrorKind;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, Weak};
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Sleep};
use tracing::{debug, trace, warn};

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpHeader};
use crate::connection::transport::smp::io::{
    BufferedFrame, FramePayload, MAX_COALESCED_BYTES, MAX_FRAMES_PER_POLL, SMP_READ_CHUNK_SIZE,
    ShutdownRxDiscardScanner, SmpIo, SmpReadCell, WriteState, closed_while_reading, dispatch_frame,
    holds_payload_for, next_buffered_frame, poll_read_rx, read_would_block, reserve_rx,
    take_coalesce_buf,
};
use crate::connection::transport::smp::session::MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
use crate::connection::transport::smp::shared::{
    FatalSmpError, SendCreditGuard, SmpSessionEntry, SmpShared,
};
use crate::core::TdsResult;
use crate::error::Error;

pub(crate) enum SmpDriverCmd {
    Syn {
        entry: Arc<SmpSessionEntry>,
    },
    Data {
        entry: Arc<SmpSessionEntry>,
        /// The whole frame: an `SMP_HEADER_SIZE` slot the driver stamps at
        /// wire-commit time, followed by the payload.
        frame: Vec<u8>,
        deadline: Option<Instant>,
        credit: SendCreditGuard,
        /// `None` when the sender does not wait for the write.
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
        /// When `Some(epoch)`, refused if the session holds queued/buffered
        /// inbound payload bytes or dequeued any non-empty inbound payload
        /// since `epoch` before stamping.
        require_drained_epoch: Option<u64>,
        /// Non-zero generation when the sender wants stamp-time refusal
        /// recorded on `entry` even if its future is dropped before `done_tx`.
        stamp_track: Option<NonZeroU64>,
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

/// One outbound frame stamped at wire-commit time.
struct OutFrame {
    bytes: FrameBytes,
    done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    deadline: Option<Instant>,
    /// `Some(Arc::as_ptr(&entry) as usize)` when this frame is a `FIN` stamped
    /// for that session instance, so any duplicate `FIN` coalesced into the same
    /// batch matches by session identity rather than recycled numeric SID.
    fin_entry: Option<usize>,
}

impl OutFrame {
    fn header(hdr: SmpHeader, done_tx: Option<oneshot::Sender<TdsResult<()>>>) -> Self {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        hdr.encode(&mut raw);
        Self {
            bytes: FrameBytes::Header(raw),
            done_tx,
            deadline: None,
            fin_entry: None,
        }
    }

    fn fin(
        hdr: SmpHeader,
        entry: &Arc<SmpSessionEntry>,
        done_tx: oneshot::Sender<TdsResult<()>>,
    ) -> Self {
        let mut frame = Self::header(hdr, Some(done_tx));
        frame.fin_entry = Some(Arc::as_ptr(entry) as usize);
        frame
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
    /// Duplicate `FIN` for `entry_ptr` (already `FinSent`/`Closed`): attached to
    /// `io.batch_done` if that exact session instance's `FIN` is still unflushed
    /// in the current coalesced batch, or completed with `Ok(())` immediately
    /// otherwise.
    DuplicateFin {
        entry_ptr: usize,
        done_tx: oneshot::Sender<TdsResult<()>>,
    },
    /// Handled without a frame: an elided `ACK`, a failed stamp, or graceful shutdown.
    Handled,
    /// The driver must exit.
    Exit,
}

/// How the driver task ends, published once it released the stream.
enum Terminal {
    Failed {
        error: FatalSmpError,
        /// The waiter of the command being executed, given the failure itself.
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
    ShutDown {
        result: std::io::Result<()>,
        done_tx: Option<oneshot::Sender<TdsResult<()>>>,
    },
}

pub(crate) struct SmpDriver {
    /// Held strongly only here, so the stream closes when the task ends.
    cell: Arc<SmpReadCell>,
    shared: Arc<SmpShared>,
    cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    /// Commands staged out of `cmd_rx` while polling for channel closure during
    /// an active `Writing`/`Flushing` state; replayed first in strict FIFO order.
    /// The boolean marks whether a graceful `Shutdown` was staged pre-EOF (and
    /// thus counted in `staged_graceful_shutdowns`).
    staged_cmds: VecDeque<(SmpDriverCmd, bool)>,
    /// Number of `Shutdown { graceful: true }` commands currently in `staged_cmds`,
    /// keeping `has_staged_graceful_shutdown` strictly O(1) under the stream lock.
    staged_graceful_shutdowns: usize,
    /// Sessions snapshotted at graceful shutdown whose best-effort `FIN` frames
    /// are stamped and emitted under the per-poll budget before `poll_shutdown`.
    shutdown_sessions: VecDeque<Arc<SmpSessionEntry>>,
    pending_shutdown_done: Option<oneshot::Sender<TdsResult<()>>>,
    /// Peer sent read EOF (`Ok(0)`): treated as half-close during graceful
    /// shutdown, and deferred across command-budget boundaries for at most
    /// [`Self::eof_grace_cmds`] commands already queued in `cmd_rx` at EOF so a
    /// queued graceful `Shutdown` past the per-poll cap still finishes teardown
    /// while continuous non-shutdown traffic cannot defer EOF indefinitely.
    peer_read_eof: bool,
    eof_grace_cmds: usize,
    /// Pre-EOF commands still uninspected in `cmd_rx` when `poll_reads`
    /// observed peer EOF: while the writer is wedged (`!WriteState::Idle`),
    /// EOF defers only until these are inspected by `poll_cmd_closure` (in case
    /// a pre-EOF graceful `Shutdown` sits behind `MAX_FRAMES_PER_POLL`), never
    /// livelocking on already-staged non-shutdown commands.
    eof_uninspected_cmds: usize,
    stall_sleep: Pin<Box<Sleep>>,
    armed_deadline: Option<Instant>,
    terminal: Option<Terminal>,
    /// The write waiters left in the cell when the task ended, failed as it
    /// publishes why.
    orphaned_done: Vec<oneshot::Sender<TdsResult<()>>>,
    /// How the task ended was published; see `Drop`.
    /// Residual undispatched bytes captured from `io.rx` at terminal failure
    /// finalization (empty in the common case) so `drain_remaining_cmds`
    /// preserves same-SID `io.rx` prefix dirty-refusal parity with `stamp_cmd`.
    terminal_rx: Vec<u8>,
    /// True when `SmpDriver::drop` could not acquire `SmpReadCell` to inspect
    /// `io.rx`, so `drain_remaining_cmds` fails closed and marks drained
    /// tracked starts refused-dirty.
    terminal_rx_uninspected: bool,
    /// Stateful SMP header/payload cursor across graceful-shutdown `io.rx`
    /// discards so header splits across chunks preserve per-SID dirty refusal
    /// without misparsing payload continuations as headers, and complete
    /// control frames (`ACK`/`FIN`/0-byte `DATA`) do not falsely set `TRUNCATED_RX`.
    shutdown_rx_scanner: ShutdownRxDiscardScanner,
    published: bool,
}

impl SmpDriver {
    pub(crate) fn new(
        stream: Box<dyn Stream>,
        shared: Arc<SmpShared>,
        cmd_rx: mpsc::UnboundedReceiver<SmpDriverCmd>,
    ) -> Self {
        Self {
            cell: Arc::new(SmpReadCell::with_shared(stream, Arc::downgrade(&shared))),
            shared,
            cmd_rx,
            staged_cmds: VecDeque::new(),
            staged_graceful_shutdowns: 0,
            shutdown_sessions: VecDeque::new(),
            pending_shutdown_done: None,
            peer_read_eof: false,
            eof_grace_cmds: 0,
            eof_uninspected_cmds: 0,
            stall_sleep: Box::pin(tokio::time::sleep(std::time::Duration::from_secs(3600))),
            armed_deadline: None,
            terminal: None,
            orphaned_done: Vec::new(),
            terminal_rx: Vec::new(),
            terminal_rx_uninspected: false,
            shutdown_rx_scanner: ShutdownRxDiscardScanner::default(),
            published: false,
        }
    }

    /// The stream, for session readers; it lives only as long as this task.
    pub(crate) fn read_cell(&self) -> Weak<SmpReadCell> {
        Arc::downgrade(&self.cell)
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll_loop(cx)).await;
    }

    fn poll_loop(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // Registers this task's waker before anything else, so every later wake
        // (an abort, a reader, the stream) reaches this poll or the next.
        let abort = self.shared.poll_abort_requested(cx);
        let cell = Arc::clone(&self.cell);
        #[cfg(test)]
        cell.run_before_driver_cell_lock();
        let Some(mut io) = cell.lock_for_driver() else {
            // Its holder wakes this task once it lets go.
            return Poll::Pending;
        };
        // Recheck abort/death AFTER acquiring the cell so a `mux.abort()` that
        // published while we waited on the cell cannot be followed by queued
        // writes or shutdown-drain reads.
        let abort = abort || self.shared.poll_abort_requested(cx) || self.shared.is_dead();
        let need_self_wake = self.poll_io(cx, &mut io, abort);
        if let Some(terminal) = &mut self.terminal {
            io.stopped = true;
            // When active graceful shutdown ends before `poll_drain_shutdown_reads`
            // ran — either via first-turn `poll_shutdown` (`Poll::Ready`, `#12`)
            // or via an immediate `FIN` write/flush failure (`Round-20 #9`) —
            // classify buffered `io.rx` with the same bounded
            // `ShutdownRxDiscardScanner` policy so 2/4-byte partial headers obey
            // identical per-SID refusal rules across all teardown exits.
            let in_graceful_shutdown = matches!(terminal, Terminal::ShutDown { .. })
                || self.pending_shutdown_done.is_some()
                || !self.shutdown_sessions.is_empty()
                || matches!(io.write, WriteState::ShuttingDown { .. });
            if in_graceful_shutdown && !io.rx().is_empty() && !self.shutdown_rx_scanner.was_used() {
                let mut budget = MAX_FRAMES_PER_POLL;
                let consumed =
                    self.shutdown_rx_scanner
                        .feed_budgeted(&self.shared, io.rx(), &mut budget);
                io.advance_rx(consumed);
                io.shutdown_rx_partial = self.shutdown_rx_scanner.has_partial_frame();
            }
            let truncated = self
                .shutdown_rx_scanner
                .had_truncated_or_payload_rx(io.rx());
            if !io.rx().is_empty() {
                self.terminal_rx = io.rx().to_vec();
            }
            // Stage the original fatal error FIRST (preserving `Io(ErrorKind)`
            // / `Protocol` over any concurrent `mux.abort()` generic `Closed`)
            // and atomically publish `FAILURE_PENDING | TERMINAL_RX_FINALIZED`
            // (+ `TRUNCATED_RX` iff `truncated`) BEFORE `io.stream.abort()` or
            // cell unlock across EVERY terminal arm (`Failed` AND `ShutDown`).
            match terminal {
                Terminal::Failed { error, .. } => {
                    self.shared
                        .stage_fatal_failure_with_rx(error.clone(), truncated);
                    self.shared.request_abort();
                    // Any graceful shutdown under way when the task failed hears why,
                    // even when an explicit ungraceful Shutdown owns `active_tx`.
                    if let WriteState::ShuttingDown { done_tx } = &mut io.write {
                        self.orphaned_done.extend(done_tx.take());
                    }
                    io.stream.abort();
                }
                Terminal::ShutDown { .. } => {
                    self.shared.stage_fatal_failure_with_rx(
                        FatalSmpError::Closed("SMP connection closed".to_string()),
                        truncated,
                    );
                    self.shared.request_abort();
                }
            }
            self.orphaned_done.append(&mut io.batch_done);
        }
        drop(io);
        // Published with the stream released: the failure hook it runs may drop
        // sessions, which must not wait on a lock their own readers take.
        if let Some(terminal) = self.terminal.take() {
            self.publish(terminal);
            return Poll::Ready(());
        }
        if need_self_wake {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// One turn with the stream held. Returns whether to poll again at once; a
    /// turn that ends the task records why in `terminal`.
    fn poll_io(&mut self, cx: &mut Context<'_>, io: &mut SmpIo, abort: bool) -> bool {
        // Prefer an already-recorded inline `io.fatal` over a later `abort` so
        // physical `Io(ErrorKind)` / `Protocol` causes are preserved (`publish`
        // still upgrades to `Retired` when `retire_requested()` is true).
        if let Some(error) = io.fatal.take() {
            self.fail_and_abort(error);
            return false;
        }
        // Checked before any I/O: an abort must preempt a write the stream holds
        // pending, which a queued command would never reach. A retirement turns
        // the error into `Retired` where it is published.
        if abort {
            self.fail_and_abort(FatalSmpError::Closed(
                "SMP transport connection aborted".to_string(),
            ));
            return false;
        }
        let mut need_self_wake = false;

        // 1. Progress outbound writes (up to MAX_FRAMES_PER_POLL).
        let write_stalled = match self.poll_writes(cx, io) {
            LoopStep::Done => return false,
            LoopStep::Pending => true,
            LoopStep::BudgetReached => {
                need_self_wake = true;
                false
            }
        };

        let in_graceful_teardown = matches!(io.write, WriteState::ShuttingDown { .. })
            || self.pending_shutdown_done.is_some()
            || !self.shutdown_sessions.is_empty();

        // Observe command-channel closure (and immediate ungraceful shutdown)
        // during pending writes/flushes, and keep watching `cmd_rx` throughout
        // graceful teardown so an explicit ungraceful `Shutdown` preempts a
        // wedged `FIN` write/flush or `poll_shutdown` (while ignoring channel
        // closure so graceful teardown completes if all senders drop).
        let mut shutdown_rx_budget = MAX_FRAMES_PER_POLL;
        if in_graceful_teardown {
            io.stopped = true;
            // Drain/scan inbound RX (sharing the 8-frame per-poll budget)
            // BEFORE `poll_teardown_cmds` refuses queued tracked starts so
            // ready socket frames cannot be bypassed and any uninspected
            // suffix (`!io.rx().is_empty()`) fails closed!
            if !self.peer_read_eof && !matches!(io.write, WriteState::Idle) {
                match self.poll_drain_shutdown_reads(cx, io, true, &mut shutdown_rx_budget) {
                    LoopStep::Done => return false,
                    LoopStep::Pending => {}
                    LoopStep::BudgetReached => need_self_wake = true,
                }
            } else if !io.rx().is_empty() {
                let consumed = self.shutdown_rx_scanner.feed_budgeted(
                    &self.shared,
                    io.rx(),
                    &mut shutdown_rx_budget,
                );
                io.advance_rx(consumed);
                io.shutdown_rx_partial = self.shutdown_rx_scanner.has_partial_frame();
                if !io.rx().is_empty() {
                    need_self_wake = true;
                }
            }
            match self.poll_teardown_cmds(cx, io.rx()) {
                LoopStep::Done => return false,
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        } else if matches!(
            io.write,
            WriteState::Writing { .. } | WriteState::Flushing { .. }
        ) {
            match self.poll_cmd_closure(cx) {
                LoopStep::Done => return false,
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        }

        // 2. Progress inbound reads (up to MAX_FRAMES_PER_POLL). Once a graceful
        // shutdown is active (handled above before `poll_teardown_cmds`) or
        // staged behind a pending write/flush, inline I/O stays stopped
        // (`io.stopped = true`), while any pending outbound write/flush/shutdown
        // continues budgeted physical read draining (treating peer EOF as
        // half-close) so a backpressured or half-closing peer cannot deadlock
        // or abort outbound teardown.
        if in_graceful_teardown {
            // Already drained above before `poll_teardown_cmds`.
        } else if self.has_staged_graceful_shutdown() {
            io.stopped = true;
            if !self.peer_read_eof && !matches!(io.write, WriteState::Idle) {
                match self.poll_drain_shutdown_reads(cx, io, false, &mut shutdown_rx_budget) {
                    LoopStep::Done => return false,
                    LoopStep::Pending => {}
                    LoopStep::BudgetReached => need_self_wake = true,
                }
            }
        } else {
            match self.poll_reads(cx, io) {
                LoopStep::Done => return false,
                LoopStep::Pending => {}
                LoopStep::BudgetReached => need_self_wake = true,
            }
        }

        // 3. Enforce write-stall watchdog only when a write or flush actually
        // stalled (`Poll::Pending`) with a deadline — never when fairness
        // (`BudgetReached`) forced a yield on an immediately-ready stream.
        if write_stalled && let Some(deadline) = active_write_deadline(&io.write) {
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
                return false;
            }
        } else {
            self.armed_deadline = None;
        }
        need_self_wake
    }

    fn poll_writes(&mut self, cx: &mut Context<'_>, io: &mut SmpIo) -> LoopStep {
        // Every command taken from `cmd_rx` and every partial `poll_write` call
        // share one per-poll budget across all frames/batches in this turn, so a
        // long queue or slow-drip stream cannot starve reads or the watchdog.
        let mut dequeued = 0usize;
        let mut write_ops = 0usize;
        loop {
            match &mut io.write {
                WriteState::Idle => {
                    // Recheck shared abort/death at `Idle` entry BEFORE
                    // graceful FIN fan-out, `poll_shutdown` transition, or
                    // command dequeue so a concurrent `mux.abort()` during an
                    // earlier frame's flush never stamps a second frame or
                    // enters `poll_shutdown`.
                    if self.shared.is_dead() || self.shared.poll_abort_requested(cx) {
                        self.fail_and_abort(FatalSmpError::Closed(
                            "SMP transport connection aborted".to_string(),
                        ));
                        return LoopStep::Done;
                    }
                    if dequeued >= MAX_FRAMES_PER_POLL || write_ops >= MAX_FRAMES_PER_POLL {
                        return LoopStep::BudgetReached;
                    }
                    if !self.shutdown_sessions.is_empty() {
                        let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
                        // MC-SMP 2.1: over TLS records and message-type named pipes
                        // (`delimits_writes`), each FIN must be written alone — see
                        // docs/protocols/spec-ambiguities.md. On plaintext, at most
                        // `MAX_FRAMES_PER_POLL` (8) 16-byte FINs (128 B << MAX_COALESCED_BYTES)
                        // share one write per poll, bounding lock hold time and allowing
                        // out-of-band abort/retire between polls.
                        while dequeued < MAX_FRAMES_PER_POLL
                            && (buf.is_empty() || self.cell.coalesce_writes())
                        {
                            if self.shared.is_dead() || self.shared.poll_abort_requested(cx) {
                                io.coalesce_buf = buf;
                                self.fail_and_abort(FatalSmpError::Closed(
                                    "SMP transport connection aborted".to_string(),
                                ));
                                return LoopStep::Done;
                            }
                            let Some(entry) = self.shutdown_sessions.pop_front() else {
                                break;
                            };
                            dequeued += 1;
                            let (aborted, stamped, drop_unstamped) = {
                                let mut core =
                                    entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                                if self.shared.is_dead() {
                                    (true, None, false)
                                } else {
                                    core.mark_closing();
                                    // MC-SMP 3.1.5.1: never emit FIN for a session whose SYN
                                    // never reached the wire (e.g., opened behind Shutdown).
                                    if core.is_syn_stamped() {
                                        (false, core.stamp_fin(), false)
                                    } else {
                                        (false, None, true)
                                    }
                                }
                            };
                            if aborted {
                                io.coalesce_buf = buf;
                                self.fail_and_abort(FatalSmpError::Closed(
                                    "SMP transport connection aborted".to_string(),
                                ));
                                return LoopStep::Done;
                            }
                            if drop_unstamped {
                                self.remove_and_wake_sid(&entry);
                            }
                            if let Some((hdr, _)) = stamped {
                                let mut raw = [0u8; SMP_HEADER_SIZE];
                                hdr.encode(&mut raw);
                                buf.extend_from_slice(&raw);
                            }
                        }
                        debug_assert!(buf.len() <= MAX_COALESCED_BYTES);
                        if buf.is_empty() {
                            io.coalesce_buf = buf;
                            continue;
                        }
                        io.write = WriteState::Writing {
                            buf,
                            cursor: 0,
                            deadline: None,
                            reusable: true,
                        };
                        continue;
                    }
                    if let Some(done_tx) = self.pending_shutdown_done.take() {
                        io.write = WriteState::ShuttingDown {
                            done_tx: Some(done_tx),
                        };
                        continue;
                    }

                    match self.poll_next_cmd(cx) {
                        Poll::Ready(Some(cmd)) => {
                            dequeued += 1;
                            match self.stamp_cmd(cmd, io.rx()) {
                                CmdOutcome::Frame(frame) => {
                                    if self.start_batch(io, frame, &mut dequeued) {
                                        return LoopStep::Done;
                                    }
                                }
                                CmdOutcome::DuplicateFin { done_tx, .. } => {
                                    let _ = done_tx.send(Ok(()));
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
                        if self.shared.is_dead() || self.shared.poll_abort_requested(cx) {
                            self.fail_and_abort(FatalSmpError::Closed(
                                "SMP transport connection aborted".to_string(),
                            ));
                            return LoopStep::Done;
                        }
                        if write_ops >= MAX_FRAMES_PER_POLL {
                            return LoopStep::BudgetReached;
                        }
                        match Pin::new(&mut *io.stream).poll_write(cx, &buf[*cursor..]) {
                            Poll::Ready(Ok(0)) => {
                                self.fail_and_abort(FatalSmpError::Closed(
                                    "Physical stream accepted zero bytes during SMP write"
                                        .to_string(),
                                ));
                                return LoopStep::Done;
                            }
                            Poll::Ready(Ok(n)) => {
                                *cursor += n;
                                write_ops += 1;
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
                        io.coalesce_buf = written;
                    } else {
                        self.shared.recycle_frame(written);
                    }
                    io.write = WriteState::Flushing { deadline };
                }
                WriteState::Flushing { .. } => {
                    if self.shared.is_dead() || self.shared.poll_abort_requested(cx) {
                        self.fail_and_abort(FatalSmpError::Closed(
                            "SMP transport connection aborted".to_string(),
                        ));
                        return LoopStep::Done;
                    }
                    match Pin::new(&mut *io.stream).poll_flush(cx) {
                        Poll::Ready(Ok(())) => {
                            for tx in io.batch_done.drain(..) {
                                let _ = tx.send(Ok(()));
                            }
                            io.write = WriteState::Idle;
                        }
                        Poll::Ready(Err(err)) => {
                            self.fail_and_abort(FatalSmpError::io("SMP flush failed", err));
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
                WriteState::ShuttingDown { done_tx } => {
                    if self.shared.is_dead() || self.shared.poll_abort_requested(cx) {
                        self.fail_and_abort(FatalSmpError::Closed(
                            "SMP transport connection aborted".to_string(),
                        ));
                        return LoopStep::Done;
                    }
                    match Pin::new(&mut *io.stream).poll_shutdown(cx) {
                        Poll::Ready(result) => {
                            self.terminal = Some(Terminal::ShutDown {
                                result,
                                done_tx: done_tx.take(),
                            });
                            return LoopStep::Done;
                        }
                        Poll::Pending => return LoopStep::Pending,
                    }
                }
            }
        }
    }

    /// Starts writing `first` together with the frames already queued behind it,
    /// within [`MAX_COALESCED_BYTES`] and the per-poll command budget, so they share
    /// one write sequence and one flush. Where SQL Server reads each write on its
    /// own (TLS records and message-type named pipes — `MC-SMP 2.1`,
    /// `docs/protocols/spec-ambiguities.md`) every frame is written alone. Returns
    /// `true` if the driver must exit.
    fn start_batch(&mut self, io: &mut SmpIo, first: OutFrame, dequeued: &mut usize) -> bool {
        let mut deadline = first.deadline;
        let mut batch_fin_entries = [0usize; MAX_FRAMES_PER_POLL];
        let mut batch_fin_count = 0usize;
        if let Some(entry_ptr) = first.fin_entry {
            batch_fin_entries[batch_fin_count] = entry_ptr;
            batch_fin_count += 1;
        }
        io.batch_done.extend(first.done_tx);
        // A lone DATA frame is written from its sender's buffer without a copy.
        let (mut buf, mut reusable) = match first.bytes {
            FrameBytes::Data(frame) => (frame, false),
            FrameBytes::Header(raw) => {
                let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
                buf.extend_from_slice(&raw);
                (buf, true)
            }
        };
        // Recheck unconditionally (including write-delimiting / non-coalescing
        // streams!) so an abort landing during `stamp_cmd` never writes `buf`.
        if self.shared.is_dead() {
            if reusable {
                io.coalesce_buf = buf;
            } else {
                self.shared.recycle_frame(buf);
            }
            self.fail_and_abort(FatalSmpError::Closed(
                "SMP transport connection aborted".to_string(),
            ));
            return true;
        }
        while self.cell.coalesce_writes()
            && *dequeued < MAX_FRAMES_PER_POLL
            && buf.len() < MAX_COALESCED_BYTES
        {
            if self.shared.is_dead() {
                if reusable {
                    io.coalesce_buf = buf;
                } else {
                    self.shared.recycle_frame(buf);
                }
                self.fail_and_abort(FatalSmpError::Closed(
                    "SMP transport connection aborted".to_string(),
                ));
                return true;
            }
            let Some(cmd) = self.try_next_cmd() else {
                break;
            };
            *dequeued += 1;
            // A shutdown's FINs and stream shutdown follow the frames before it.
            let ends_batch = matches!(cmd, SmpDriverCmd::Shutdown { .. });
            match self.stamp_cmd(cmd, io.rx()) {
                CmdOutcome::Frame(next) => {
                    if let Some(entry_ptr) = next.fin_entry {
                        batch_fin_entries[batch_fin_count] = entry_ptr;
                        batch_fin_count += 1;
                    }
                    if !reusable {
                        let mut joined = take_coalesce_buf(&mut io.coalesce_buf);
                        joined.extend_from_slice(&buf);
                        self.shared
                            .recycle_frame(std::mem::replace(&mut buf, joined));
                        reusable = true;
                    }
                    buf.extend_from_slice(next.bytes.as_slice());
                    if let FrameBytes::Data(frame) = next.bytes {
                        self.shared.recycle_frame(frame);
                    }
                    io.batch_done.extend(next.done_tx);
                    deadline = earliest(deadline, next.deadline);
                }
                CmdOutcome::DuplicateFin { entry_ptr, done_tx } => {
                    // If this exact session instance's first FIN is still unflushed
                    // in this batch, tie the duplicate waiter to the batch flush
                    // outcome instead of reporting success prematurely or colliding
                    // across recycled numeric SIDs.
                    if batch_fin_entries[..batch_fin_count].contains(&entry_ptr) {
                        io.batch_done.push(done_tx);
                    } else {
                        let _ = done_tx.send(Ok(()));
                    }
                }
                CmdOutcome::Handled => {}
                CmdOutcome::Exit => return true,
            }
            if ends_batch {
                break;
            }
        }
        io.write = WriteState::Writing {
            buf,
            cursor: 0,
            deadline,
            reusable,
        };
        false
    }

    fn push_staged_cmd(&mut self, cmd: SmpDriverCmd, pre_eof: bool) {
        let counts_graceful =
            pre_eof && matches!(cmd, SmpDriverCmd::Shutdown { graceful: true, .. });
        if counts_graceful {
            self.staged_graceful_shutdowns += 1;
        }
        self.staged_cmds.push_back((cmd, counts_graceful));
    }

    fn pop_staged_cmd(&mut self) -> Option<SmpDriverCmd> {
        let (cmd, counts_graceful) = self.staged_cmds.pop_front()?;
        if counts_graceful {
            debug_assert!(self.staged_graceful_shutdowns > 0);
            self.staged_graceful_shutdowns -= 1;
        }
        Some(cmd)
    }

    fn poll_next_cmd(&mut self, cx: &mut Context<'_>) -> Poll<Option<SmpDriverCmd>> {
        // Once peer EOF has been observed and the pre-EOF grace snapshot has
        // been drained, stop dequeuing ANY further normal commands (whether
        // staged by `poll_cmd_closure` or still in `cmd_rx`) so post-EOF work
        // never hits the wire before `poll_reads` publishes EOF.
        if self.peer_read_eof && self.eof_grace_cmds == 0 {
            return Poll::Pending;
        }
        if let Some(cmd) = self.pop_staged_cmd() {
            self.eof_grace_cmds = self.eof_grace_cmds.saturating_sub(1);
            return Poll::Ready(Some(cmd));
        }
        let polled = self.cmd_rx.poll_recv(cx);
        if matches!(polled, Poll::Ready(Some(_))) {
            self.eof_grace_cmds = self.eof_grace_cmds.saturating_sub(1);
            self.eof_uninspected_cmds = self.eof_uninspected_cmds.saturating_sub(1);
        }
        polled
    }

    fn try_next_cmd(&mut self) -> Option<SmpDriverCmd> {
        if self.peer_read_eof && self.eof_grace_cmds == 0 {
            return None;
        }
        if let Some(cmd) = self.pop_staged_cmd() {
            self.eof_grace_cmds = self.eof_grace_cmds.saturating_sub(1);
            return Some(cmd);
        }
        let cmd = self.cmd_rx.try_recv().ok()?;
        self.eof_grace_cmds = self.eof_grace_cmds.saturating_sub(1);
        self.eof_uninspected_cmds = self.eof_uninspected_cmds.saturating_sub(1);
        Some(cmd)
    }

    fn should_defer_eof(&self, io: &SmpIo) -> bool {
        if matches!(io.write, WriteState::Idle) {
            self.eof_grace_cmds > 0 && (!self.staged_cmds.is_empty() || !self.cmd_rx.is_empty())
        } else {
            self.eof_uninspected_cmds > 0 && !self.cmd_rx.is_empty()
        }
    }

    fn has_staged_graceful_shutdown(&self) -> bool {
        self.staged_graceful_shutdowns > 0
    }

    /// Registers `cx.waker()` on `cmd_rx` during active writes/flushes by staging
    /// up to `MAX_FRAMES_PER_POLL` queued commands per poll until `Pending` or
    /// closure, aborting immediately if all senders drop (unless a pre-EOF graceful
    /// `Shutdown` is already staged) or if an ungraceful `Shutdown` arrives.
    fn poll_cmd_closure(&mut self, cx: &mut Context<'_>) -> LoopStep {
        let mut staged = 0usize;
        while staged < MAX_FRAMES_PER_POLL {
            match self.cmd_rx.poll_recv(cx) {
                Poll::Ready(Some(SmpDriverCmd::Shutdown {
                    graceful: false,
                    done_tx,
                })) => {
                    self.eof_uninspected_cmds = self.eof_uninspected_cmds.saturating_sub(1);
                    self.shared.cmd_taken();
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return LoopStep::Done;
                }
                Poll::Ready(Some(cmd)) => {
                    // Only commands within the pre-EOF grace budget count as
                    // pre-EOF staged graceful shutdowns; late post-EOF commands
                    // (including late `Shutdown(true)`) are held for cleanup
                    // without suppressing EOF publication or bypassing `eof_grace_cmds`.
                    self.eof_uninspected_cmds = self.eof_uninspected_cmds.saturating_sub(1);
                    let pre_eof =
                        !self.peer_read_eof || self.staged_cmds.len() < self.eof_grace_cmds;
                    self.push_staged_cmd(cmd, pre_eof);
                    staged += 1;
                }
                Poll::Ready(None) => {
                    if self.has_staged_graceful_shutdown() {
                        return LoopStep::Pending;
                    }
                    debug!(
                        "SMP command channel closed during active write; aborting physical stream"
                    );
                    self.fail_and_abort(FatalSmpError::Closed(
                        "SMP connection dropped".to_string(),
                    ));
                    return LoopStep::Done;
                }
                Poll::Pending => return LoopStep::Pending,
            }
        }
        LoopStep::BudgetReached
    }

    /// Watches `staged_cmds` and `cmd_rx` directly during graceful teardown (up
    /// to `MAX_FRAMES_PER_POLL` commands per poll), independently of the normal
    /// write-path EOF fence so an explicit ungraceful `Shutdown` ALWAYS preempts
    /// a wedged `FIN` write/flush or `poll_shutdown` even after peer half-close
    /// EOF, and trailing commands are rejected as closed (releasing credits)
    /// while channel closure (`None`) is ignored.
    fn poll_teardown_cmds(&mut self, cx: &mut Context<'_>, io_rx: &[u8]) -> LoopStep {
        let mut drained = 0usize;
        while drained < MAX_FRAMES_PER_POLL {
            let cmd = match self.pop_staged_cmd() {
                Some(cmd) => cmd,
                None => match self.cmd_rx.poll_recv(cx) {
                    Poll::Ready(Some(cmd)) => cmd,
                    Poll::Ready(None) | Poll::Pending => return LoopStep::Pending,
                },
            };
            self.shared.cmd_taken();
            match cmd {
                SmpDriverCmd::Shutdown {
                    graceful: false,
                    done_tx,
                } => {
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return LoopStep::Done;
                }
                SmpDriverCmd::Data {
                    entry,
                    done_tx,
                    stamp_track,
                    ..
                } => {
                    if let Some(generation) = stamp_track {
                        let core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                        if core.tracked_send_saw_payload()
                            || self
                                .shutdown_rx_scanner
                                .is_ambiguous_or_dirty_for_sid(io_rx, entry.sid)
                        {
                            entry.finish_tracked_send_dirty(generation);
                        } else {
                            entry.finish_tracked_send(generation, true);
                        }
                    }
                    if let Some(done_tx) = done_tx {
                        let _ = done_tx.send(Err(Error::ConnectionClosed(
                            "SMP connection closed".to_string(),
                        )));
                    }
                }
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx,
                } => {
                    let _ = done_tx.send(Err(Error::ConnectionClosed(
                        "SMP connection closed".to_string(),
                    )));
                }
                SmpDriverCmd::Fin { entry, done_tx } => {
                    self.drop_unstamped_session(&entry);
                    let _ = done_tx.send(Err(Error::ConnectionClosed(
                        "SMP connection closed".to_string(),
                    )));
                }
                SmpDriverCmd::Syn { entry } => {
                    self.drop_unstamped_session(&entry);
                }
                SmpDriverCmd::Ack { .. } => {}
            }
            drained += 1;
        }
        LoopStep::BudgetReached
    }

    /// Stamps one command's frame at wire-commit time (`MC-SMP 3.1.5.2.1`), so
    /// `SEQNUM`/`WNDW` follow queue order. `rx` holds the bytes read but not yet
    /// dispatched.
    fn stamp_cmd(&mut self, cmd: SmpDriverCmd, rx: &[u8]) -> CmdOutcome {
        self.shared.cmd_taken();
        match cmd {
            SmpDriverCmd::Shutdown { graceful, done_tx } => {
                if !graceful {
                    self.fail_and_abort_with_tx(
                        FatalSmpError::Closed("SMP connection shut down".to_string()),
                        Some(done_tx),
                    );
                    return CmdOutcome::Exit;
                }
                // MC-SMP 3.1.1.2 / 3.1.4.5: snapshot sessions for best-effort FIN
                // emission under `poll_writes`'s per-poll budget without blocking
                // for peer FIN because the underlying transport is also closing.
                self.shutdown_sessions.extend(self.shared.all_sessions());
                self.pending_shutdown_done = Some(done_tx);
                CmdOutcome::Handled
            }
            SmpDriverCmd::Syn { entry } => {
                let hdr = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    if self.shared.is_dead() {
                        None
                    } else {
                        Some(core.stamp_syn())
                    }
                };
                let Some(hdr) = hdr else {
                    self.drop_unstamped_session(&entry);
                    self.fail_and_abort(FatalSmpError::Closed(
                        "SMP transport connection aborted".to_string(),
                    ));
                    return CmdOutcome::Exit;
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
                require_drained_epoch,
                stamp_track,
            } => {
                let payload_len = frame.len() - SMP_HEADER_SIZE;
                #[cfg(test)]
                self.cell.run_before_stamp_cmd_core_lock();
                let (stamped, frees_quota, aborted) = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    // Stamping keeps `seq_num_for_send + reserved_sends` constant, so on
                    // success the only sender it can unblock is one waiting on a full
                    // local quota; an error frees the reservation without advancing seq.
                    let frees_quota = core.reserved_sends() >= MAX_LOCAL_INFLIGHT_SENDS_PER_SID;
                    // Disarm before consuming the reservation so Drop cannot double-release.
                    credit.disarm();
                    // Evaluate dirty-refusal evidence under `entry.core` BEFORE
                    // the abort branch so a tracked start aborted with queued,
                    // dequeued, or buffered `io.rx` inbound bytes preserves
                    // `was_refused_dirty()` in parity with `drain_remaining_cmds`.
                    let dirty_refusal = require_drained_epoch.is_some_and(|epoch| {
                        core.recv_payload_epoch() != epoch
                            || core.has_queued_recv_bytes()
                            || holds_payload_for(rx, entry.sid)
                    });
                    if self.shared.is_dead() {
                        core.release_reserved_send();
                        if let Some(generation) = stamp_track {
                            if dirty_refusal {
                                entry.finish_tracked_send_dirty(generation);
                            } else {
                                entry.finish_tracked_send(generation, true);
                            }
                        }
                        (Err(self.shared.dead_error()), frees_quota, true)
                    } else {
                        let stamped = if dirty_refusal {
                            core.release_reserved_send();
                            Err(Error::ProtocolError(format!(
                                "SMP session {} received payload bytes before its next request was sent",
                                entry.sid
                            )))
                        } else if core.is_syn_stamped() {
                            core.stamp_data(payload_len)
                        } else {
                            core.release_reserved_send();
                            Err(Error::ProtocolError(format!(
                                "Cannot send SMP DATA on session {} before SYN (MC-SMP 3.1.5.1)",
                                entry.sid
                            )))
                        };
                        if let Some(generation) = stamp_track {
                            if dirty_refusal {
                                entry.finish_tracked_send_dirty(generation);
                            } else {
                                entry.finish_tracked_send(generation, stamped.is_err());
                            }
                        }
                        (stamped, frees_quota, false)
                    }
                };
                if frees_quota || stamped.is_err() {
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
                            fin_entry: None,
                        })
                    }
                    Err(err) => {
                        self.shared.recycle_frame(frame);
                        if let Some(tx) = done_tx {
                            let _ = tx.send(Err(err));
                        }
                        if aborted {
                            self.fail_and_abort(FatalSmpError::Closed(
                                "SMP transport connection aborted".to_string(),
                            ));
                            CmdOutcome::Exit
                        } else {
                            CmdOutcome::Handled
                        }
                    }
                }
            }
            SmpDriverCmd::Ack { entry } => {
                let (aborted, maybe_hdr) = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    if self.shared.is_dead() {
                        (true, None)
                    } else if core.is_syn_stamped() {
                        (false, core.stamp_ack_if_needed())
                    } else {
                        (false, None)
                    }
                };
                if aborted {
                    self.fail_and_abort(FatalSmpError::Closed(
                        "SMP transport connection aborted".to_string(),
                    ));
                    return CmdOutcome::Exit;
                }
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
                let (aborted, stamped, drop_unstamped_sid) = {
                    let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                    if self.shared.is_dead() {
                        (true, None, false)
                    } else {
                        core.mark_closing();
                        // MC-SMP 3.1.5.1: never emit FIN for a session whose SYN never
                        // reached the wire.
                        if core.is_syn_stamped() {
                            (false, core.stamp_fin(), false)
                        } else {
                            (false, None, true)
                        }
                    }
                };
                if aborted {
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                    self.fail_and_abort(FatalSmpError::Closed(
                        "SMP transport connection aborted".to_string(),
                    ));
                    return CmdOutcome::Exit;
                }
                if drop_unstamped_sid {
                    self.remove_and_wake_sid(&entry);
                }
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
                            self.remove_and_wake_sid(&entry);
                        }
                        CmdOutcome::Frame(OutFrame::fin(hdr, &entry, done_tx))
                    }
                    None if drop_unstamped_sid => {
                        let _ = done_tx.send(Ok(()));
                        CmdOutcome::Handled
                    }
                    None => CmdOutcome::DuplicateFin {
                        entry_ptr: Arc::as_ptr(&entry) as usize,
                        done_tx,
                    },
                }
            }
        }
    }

    /// Drains and discards inbound physical bytes during graceful shutdown while
    /// outbound writes, flushes, or stream shutdown remain pending, so a peer
    /// blocked sending its response before reading ours cannot deadlock teardown.
    fn poll_drain_shutdown_reads(
        &mut self,
        cx: &mut Context<'_>,
        io: &mut SmpIo,
        in_graceful_teardown: bool,
        frame_budget: &mut usize,
    ) -> LoopStep {
        if self.shared.is_dead() {
            return LoopStep::Done;
        }
        if !io.rx().is_empty() {
            let consumed =
                self.shutdown_rx_scanner
                    .feed_budgeted(&self.shared, io.rx(), frame_budget);
            io.advance_rx(consumed);
            io.shutdown_rx_partial = self.shutdown_rx_scanner.has_partial_frame();
            if !io.rx().is_empty() {
                return LoopStep::BudgetReached;
            }
        }
        let mut reads = 0usize;
        loop {
            if reads >= MAX_FRAMES_PER_POLL || *frame_budget == 0 {
                return LoopStep::BudgetReached;
            }
            reserve_rx(io, SMP_READ_CHUNK_SIZE);
            match poll_read_rx(io, cx) {
                Poll::Ready(Ok(0)) => {
                    self.peer_read_eof = true;
                    let truncated = self
                        .shutdown_rx_scanner
                        .had_truncated_or_payload_rx(io.rx());
                    let _ = self
                        .shared
                        .note_peer_eof_and_snapshot_cmd_rx(truncated, || 0);
                    if !in_graceful_teardown {
                        self.eof_grace_cmds = self.staged_cmds.len();
                    }
                    return LoopStep::Pending;
                }
                Poll::Ready(Ok(_)) => {
                    if !io.rx().is_empty() {
                        let consumed = self.shutdown_rx_scanner.feed_budgeted(
                            &self.shared,
                            io.rx(),
                            frame_budget,
                        );
                        io.advance_rx(consumed);
                        io.shutdown_rx_partial = self.shutdown_rx_scanner.has_partial_frame();
                        if !io.rx().is_empty() {
                            return LoopStep::BudgetReached;
                        }
                    }
                    reads += 1;
                }
                Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {
                    reads += 1;
                }
                Poll::Ready(Err(err)) => {
                    self.fail_and_abort(FatalSmpError::io("SMP read failed", err));
                    return LoopStep::Done;
                }
                Poll::Pending => return LoopStep::Pending,
            }
        }
    }

    fn poll_reads(&mut self, cx: &mut Context<'_>, io: &mut SmpIo) -> LoopStep {
        let epoch = self.shared.catch_up_epoch();
        let mut frames_completed = 0usize;
        let mut read_ops = 0usize;
        loop {
            // Stop before dispatching newly read frames if physical abort/death
            // landed while `poll_read_rx` was running, leaving those bytes in
            // `io.rx` so terminal finalization records non-empty RX rather than
            // dispatching them into a dropped/detached SID and publishing `BrokenIdle`.
            // Keep `self.peer_read_eof` reachable across bounded `eof_grace_cmds` yields.
            if self.shared.is_dead() || (io.stopped && !self.peer_read_eof) {
                return LoopStep::Pending;
            }
            // Dispatch every complete buffered frame before reading again, so a
            // later EOF or read error never preempts frames that fully arrived.
            let needed = match next_buffered_frame(io.rx()) {
                Ok(BufferedFrame::Complete(header)) => {
                    let frame_len = SMP_HEADER_SIZE + header.payload_len();
                    // The session copies a valid DATA payload out of `rx` into its own
                    // arena, so no other session's bytes are pinned by it.
                    let dispatched = dispatch_frame(
                        &self.shared,
                        header,
                        FramePayload::Buffered(&io.rx()[SMP_HEADER_SIZE..frame_len]),
                        None,
                    );
                    io.advance_rx(frame_len);
                    if let Err(err) = dispatched {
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
            if self.peer_read_eof {
                // Defer EOF across command-budget boundaries only while an idle
                // writer still has pre-EOF commands to drain OR while a wedged
                // writer still has uninspected pre-EOF commands in `cmd_rx`
                // (never livelocking on already-staged non-shutdown commands).
                if self.should_defer_eof(io) {
                    return LoopStep::BudgetReached;
                }
                self.fail_and_abort(closed_while_reading(io.rx()));
                return LoopStep::Done;
            }
            if io.stopped || self.shared.is_dead() {
                return LoopStep::Pending;
            }
            if !self.should_read(&io.write) {
                // Leaves the stream unpolled; on Windows its next data then wakes
                // no thread.
                return LoopStep::Pending;
            }
            if read_ops >= MAX_FRAMES_PER_POLL {
                return LoopStep::BudgetReached;
            }

            // `needed` is bounded by MAX_SMP_FRAME_LENGTH once a header validated.
            reserve_rx(io, needed);
            match poll_read_rx(io, cx) {
                Poll::Ready(Ok(0)) => {
                    self.peer_read_eof = true;
                    // Stop inline readers/writers from observing persistent EOF and
                    // setting `io.fatal` before a queued graceful `Shutdown` runs.
                    io.stopped = true;
                    // Atomically snapshot `cmd_rx.len()` ONCE and publish
                    // `PEER_EOF_OBSERVED | TERMINAL_RX_FINALIZED` (+ `TRUNCATED_RX`
                    // iff `!io.rx().is_empty()`) under `cmd_gate` so both EOF
                    // budgets derive from one cutoff and no post-EOF `FIN` or
                    // graceful `Shutdown(true)` can sneak into pre-EOF grace.
                    let rx_len = self
                        .shared
                        .note_peer_eof_and_snapshot_cmd_rx(!io.rx().is_empty(), || {
                            self.cmd_rx.len()
                        });
                    self.eof_grace_cmds = self.staged_cmds.len() + rx_len;
                    self.eof_uninspected_cmds = rx_len;
                    if self.should_defer_eof(io) {
                        return LoopStep::BudgetReached;
                    }
                    self.fail_and_abort(closed_while_reading(io.rx()));
                    return LoopStep::Done;
                }
                Poll::Ready(Ok(_)) => {
                    read_ops += 1;
                }
                Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {
                    read_ops += 1;
                }
                Poll::Ready(Err(err)) => {
                    self.fail_and_abort(FatalSmpError::io("SMP read failed", err));
                    return LoopStep::Done;
                }
                Poll::Pending => {
                    // Out of cooperative budget, tokio has already woken this task.
                    // Only acknowledge catch-up at a clean frame boundary (`rx` empty)
                    // so a half-received frame (e.g., an incomplete `FIN`) never
                    // certifies cached sessions as safe to reuse.
                    if io.rx().is_empty() {
                        read_would_block(&self.shared, epoch);
                    }
                    return LoopStep::Pending;
                }
            }
        }
    }

    /// Whether the task polls the stream for more. Always, unless a response
    /// streams on the connection ([`SmpShared::demand_mode`]): then only while a
    /// reader or a sender waiting for credit needs a frame, or a write is stalled
    /// (the peer may be waiting for its sends to drain before it reads ours). On
    /// Windows a socket poll that finds nothing re-arms its AFD poll, and each
    /// send of the response would then wake this task for one packet.
    fn should_read(&self, write: &WriteState) -> bool {
        !self.shared.demand_mode()
            || self.shared.has_read_waiters()
            || matches!(
                write,
                WriteState::Writing { .. } | WriteState::Flushing { .. }
            )
    }

    /// Records that the task ends with `error`. The stream is aborted with the
    /// cell still held, and the failure published once it is released.
    fn fail_and_abort(&mut self, error: FatalSmpError) {
        self.fail_and_abort_with_tx(error, None);
    }

    fn fail_and_abort_with_tx(
        &mut self,
        error: FatalSmpError,
        active_tx: Option<oneshot::Sender<TdsResult<()>>>,
    ) {
        if self.terminal.is_none() {
            self.terminal = Some(Terminal::Failed { error, active_tx });
        }
    }

    /// Publishes how the task ended: marks the connection dead, which runs the
    /// failure hook and wakes every session, and fails whatever still waits on
    /// the task.
    fn publish(&mut self, terminal: Terminal) {
        self.published = true;
        let (error, active_tx) = match terminal {
            Terminal::ShutDown { result, done_tx } => {
                self.shared.mark_dead_with_cell(
                    FatalSmpError::Closed("SMP connection closed".to_string()),
                    Some(&self.cell),
                );
                for tx in self.orphaned_done.drain(..) {
                    let _ = tx.send(Err(self.shared.dead_error()));
                }
                if let Some(tx) = done_tx {
                    let _ = tx.send(result.map_err(Error::from));
                }
                self.drain_remaining_cmds();
                return;
            }
            Terminal::Failed { error, active_tx } => (error, active_tx),
        };
        self.shared.mark_dead_with_cell(error, Some(&self.cell));
        if let Some(tx) = active_tx {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        for tx in self.orphaned_done.drain(..) {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        if let Some(tx) = self.pending_shutdown_done.take() {
            let _ = tx.send(Err(self.shared.dead_error()));
        }
        self.drain_remaining_cmds();
    }

    /// Removes `entry.sid` from the shared session table only if that exact
    /// `Arc` instance still occupies the slot, and wakes its reader and
    /// send-window waiters so no waiter can remain parked after table removal
    /// (later `mark_dead` cannot reach an entry already removed from the table).
    fn remove_and_wake_sid(&self, entry: &Arc<SmpSessionEntry>) {
        if self
            .shared
            .get_session(entry.sid)
            .is_some_and(|cur| Arc::ptr_eq(&cur, entry))
        {
            self.shared.remove_sid(entry.sid);
        }
        entry.recv_waker.wake();
        entry.send_window_notify.notify_waiters();
    }

    /// Closes a rejected or drained session whose `SYN` never reached the wire
    /// and releases its table registration using instance-identity discipline.
    fn drop_unstamped_session(&self, entry: &Arc<SmpSessionEntry>) {
        let unstamped = {
            let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
            if core.is_syn_stamped() {
                false
            } else {
                core.mark_closing();
                true
            }
        };
        if unstamped {
            self.remove_and_wake_sid(entry);
        }
    }

    /// Drains any remaining queued commands so their [`SendCreditGuard`]s,
    /// unstamped `SYN` registrations, and waiters fail cleanly immediately
    /// rather than lingering until receiver drop.
    fn drain_remaining_cmds(&mut self) {
        // Close the leaf `cmd_gate` FIRST so every in-flight two-phase Tokio
        // mpsc `send()` finishes pushing before `cmd_rx.close()` + `try_recv()`,
        // and every subsequent sender fails immediately without stranding
        // `Pending` trackers, `done_tx`, or `queued_cmds`.
        self.shared.close_cmd_gate();
        self.cmd_rx.close();
        while let Some(cmd) = self
            .pop_staged_cmd()
            .or_else(|| self.cmd_rx.try_recv().ok())
        {
            self.shared.cmd_taken();
            match cmd {
                SmpDriverCmd::Data {
                    entry,
                    done_tx,
                    stamp_track,
                    ..
                } => {
                    if let Some(generation) = stamp_track {
                        let core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                        let rx_dirty = if self.shutdown_rx_scanner.was_used() {
                            self.shutdown_rx_scanner
                                .is_ambiguous_or_dirty_for_sid(&self.terminal_rx, entry.sid)
                        } else {
                            holds_payload_for(&self.terminal_rx, entry.sid)
                        };
                        if core.tracked_send_saw_payload()
                            || self.terminal_rx_uninspected
                            || rx_dirty
                        {
                            entry.finish_tracked_send_dirty(generation);
                        } else {
                            entry.finish_tracked_send(generation, true);
                        }
                    }
                    if let Some(done_tx) = done_tx {
                        let _ = done_tx.send(Err(self.shared.dead_error()));
                    }
                }
                SmpDriverCmd::Shutdown { done_tx, .. } => {
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                }
                SmpDriverCmd::Fin { entry, done_tx } => {
                    self.drop_unstamped_session(&entry);
                    let _ = done_tx.send(Err(self.shared.dead_error()));
                }
                SmpDriverCmd::Syn { entry } => {
                    self.drop_unstamped_session(&entry);
                }
                SmpDriverCmd::Ack { .. } => {}
            }
        }
    }
}

/// A task dropped before it ended (its runtime shut down) never published why:
/// without this, sessions waiting on it, and session readers relying on it to
/// read for them, would wait forever. Write and shutdown waiters left in the
/// cell are failed with it; if a session holds the cell this instant, they fail
/// as it lets go and the cell, which only this task holds for longer, is dropped.
impl Drop for SmpDriver {
    fn drop(&mut self) {
        if !self.published {
            let staged_error = match &self.terminal {
                Some(Terminal::Failed { error, .. }) => error.clone(),
                Some(Terminal::ShutDown { .. }) => {
                    FatalSmpError::Closed("SMP connection closed".to_string())
                }
                None => FatalSmpError::Closed("SMP driver task stopped".to_string()),
            };
            // Stage the original fatal error FIRST and publish the stop gate
            // atomically with `TERMINAL_RX_FINALIZED` when `SmpReadCell` is
            // acquired (or fail closed with `terminal_rx_uninspected = true`
            // if an inline holder currently owns the cell).
            if let Some(mut io) = self.cell.try_lock_io() {
                io.stopped = true;
                if (matches!(self.terminal, Some(Terminal::ShutDown { .. }))
                    || matches!(io.write, WriteState::ShuttingDown { .. })
                    || self.pending_shutdown_done.is_some()
                    || !self.shutdown_sessions.is_empty())
                    && !io.rx().is_empty()
                    && !self.shutdown_rx_scanner.was_used()
                {
                    let mut budget = MAX_FRAMES_PER_POLL;
                    let consumed =
                        self.shutdown_rx_scanner
                            .feed_budgeted(&self.shared, io.rx(), &mut budget);
                    io.advance_rx(consumed);
                    io.shutdown_rx_partial = self.shutdown_rx_scanner.has_partial_frame();
                }
                let truncated = self
                    .shutdown_rx_scanner
                    .had_truncated_or_payload_rx(io.rx());
                if !io.rx().is_empty() {
                    self.terminal_rx = io.rx().to_vec();
                }
                self.shared
                    .stage_fatal_failure_with_rx(staged_error, truncated);
                self.shared.request_abort();
                if !matches!(self.terminal, Some(Terminal::ShutDown { .. })) {
                    io.stream.abort();
                }
                self.orphaned_done.append(&mut io.batch_done);
                if let WriteState::ShuttingDown { done_tx } = &mut io.write {
                    self.orphaned_done.extend(done_tx.take());
                }
            } else {
                self.terminal_rx_uninspected = true;
                self.shared.stage_fatal_failure(staged_error);
                self.shared.request_abort();
            }
            let terminal = self.terminal.take().unwrap_or(Terminal::Failed {
                error: FatalSmpError::Closed("SMP driver task stopped".to_string()),
                active_tx: None,
            });
            self.publish(terminal);
        }
    }
}

/// The deadline of the write or flush in progress, which the stall watchdog
/// enforces.
fn active_write_deadline(write: &WriteState) -> Option<Instant> {
    match write {
        WriteState::Writing { deadline, .. } | WriteState::Flushing { deadline, .. } => *deadline,
        WriteState::Idle | WriteState::ShuttingDown { .. } => None,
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

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Wake, Waker};
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream, ReadBuf};

    use super::*;
    use crate::connection::transport::smp::header::{
        INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH, SMP_ID, SmpFlags,
    };
    use crate::connection::transport::smp::io::{
        InlineRead, InlineWrite, WriteGate, read_inline, write_inline,
    };
    use crate::connection::transport::smp::session::{
        SmpRecvGrowthPool, SmpRecvWindow, SmpSessionState,
    };
    use crate::connection::transport::smp::shared::SPARE_FRAMES;

    struct WakeCounter(AtomicUsize);

    impl WakeCounter {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicUsize::new(0)))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }

        fn reset(&self) {
            self.0.store(0, Ordering::SeqCst);
        }
    }

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    enum ReadAction {
        Bytes(Vec<u8>),
        Eof,
        Pending,
        Err(ErrorKind),
    }

    enum WriteAction {
        Accept(usize),
        AcceptAll,
        Zero,
        Pending,
        Err(ErrorKind),
    }

    enum FlushAction {
        Ok,
        Pending,
        Err(ErrorKind),
    }

    enum ShutdownAction {
        Ok,
        Pending,
        Err(ErrorKind),
    }

    #[derive(Default)]
    struct ScriptedLog {
        writes: Vec<Vec<u8>>,
        written: Vec<u8>,
        flush_calls: usize,
        flushed_during_pending_write: bool,
        pending_slice_changed: bool,
        shutdown_calls: usize,
        abort_calls: usize,
        read_polls: usize,
    }

    struct ScriptedStream {
        delimits_writes: bool,
        reads: VecDeque<ReadAction>,
        writes: VecDeque<WriteAction>,
        flushes: VecDeque<FlushAction>,
        shutdowns: VecDeque<ShutdownAction>,
        pending_write_expected: Option<Vec<u8>>,
        log: Arc<Mutex<ScriptedLog>>,
    }

    impl ScriptedStream {
        fn new(delimits_writes: bool) -> (Self, Arc<Mutex<ScriptedLog>>) {
            let log = Arc::new(Mutex::new(ScriptedLog::default()));
            let stream = Self {
                delimits_writes,
                reads: VecDeque::new(),
                writes: VecDeque::new(),
                flushes: VecDeque::new(),
                shutdowns: VecDeque::new(),
                pending_write_expected: None,
                log: Arc::clone(&log),
            };
            (stream, log)
        }
    }

    impl AsyncRead for ScriptedStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.log.lock().unwrap().read_polls += 1;
            match self.reads.pop_front() {
                Some(ReadAction::Bytes(mut bytes)) => {
                    let take = bytes.len().min(buf.remaining());
                    buf.put_slice(&bytes[..take]);
                    if take < bytes.len() {
                        bytes.drain(..take);
                        self.reads.push_front(ReadAction::Bytes(bytes));
                    }
                    Poll::Ready(Ok(()))
                }
                Some(ReadAction::Eof) => Poll::Ready(Ok(())),
                Some(ReadAction::Err(kind)) => {
                    Poll::Ready(Err(io::Error::new(kind, "scripted read error")))
                }
                Some(ReadAction::Pending) | None => Poll::Pending,
            }
        }
    }

    impl AsyncWrite for ScriptedStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if let Some(expected) = &self.pending_write_expected
                && expected.as_slice() != buf
            {
                self.log.lock().unwrap().pending_slice_changed = true;
            }
            match self.writes.pop_front().unwrap_or(WriteAction::AcceptAll) {
                WriteAction::Accept(n) => {
                    let taken = n.min(buf.len());
                    {
                        let mut log = self.log.lock().unwrap();
                        log.writes.push(buf[..taken].to_vec());
                        log.written.extend_from_slice(&buf[..taken]);
                    }
                    self.pending_write_expected = if taken < buf.len() {
                        Some(buf[taken..].to_vec())
                    } else {
                        None
                    };
                    Poll::Ready(Ok(taken))
                }
                WriteAction::AcceptAll => {
                    {
                        let mut log = self.log.lock().unwrap();
                        log.writes.push(buf.to_vec());
                        log.written.extend_from_slice(buf);
                    }
                    self.pending_write_expected = None;
                    Poll::Ready(Ok(buf.len()))
                }
                WriteAction::Zero => {
                    self.pending_write_expected = None;
                    Poll::Ready(Ok(0))
                }
                WriteAction::Pending => {
                    self.pending_write_expected = Some(buf.to_vec());
                    Poll::Pending
                }
                WriteAction::Err(kind) => {
                    self.pending_write_expected = None;
                    Poll::Ready(Err(io::Error::new(kind, "scripted write error")))
                }
            }
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let mut log = self.log.lock().unwrap();
            log.flush_calls += 1;
            if self.pending_write_expected.is_some() {
                log.flushed_during_pending_write = true;
            }
            drop(log);
            match self.flushes.pop_front().unwrap_or(FlushAction::Ok) {
                FlushAction::Ok => Poll::Ready(Ok(())),
                FlushAction::Pending => Poll::Pending,
                FlushAction::Err(kind) => {
                    Poll::Ready(Err(io::Error::new(kind, "scripted flush error")))
                }
            }
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.log.lock().unwrap().shutdown_calls += 1;
            match self.shutdowns.pop_front().unwrap_or(ShutdownAction::Ok) {
                ShutdownAction::Ok => Poll::Ready(Ok(())),
                ShutdownAction::Pending => Poll::Pending,
                ShutdownAction::Err(kind) => {
                    Poll::Ready(Err(io::Error::new(kind, "scripted shutdown error")))
                }
            }
        }
    }

    impl Stream for ScriptedStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn abort(&mut self) {
            self.log.lock().unwrap().abort_calls += 1;
        }
        fn delimits_writes(&self) -> bool {
            self.delimits_writes
        }
    }

    #[derive(Default)]
    struct CountingLog {
        write_calls: usize,
        flush_calls: usize,
        write_sizes: Vec<usize>,
        abort_calls: usize,
    }

    struct CountingStream {
        inner: DuplexStream,
        delimits: bool,
        log: Arc<Mutex<CountingLog>>,
    }

    impl CountingStream {
        fn new(inner: DuplexStream, delimits: bool) -> (Self, Arc<Mutex<CountingLog>>) {
            let log = Arc::new(Mutex::new(CountingLog::default()));
            (
                Self {
                    inner,
                    delimits,
                    log: Arc::clone(&log),
                },
                log,
            )
        }
    }

    impl AsyncRead for CountingStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CountingStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let res = Pin::new(&mut self.inner).poll_write(cx, buf);
            if let Poll::Ready(Ok(n)) = res {
                let mut log = self.log.lock().unwrap();
                log.write_calls += 1;
                log.write_sizes.push(n);
            }
            res
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let res = Pin::new(&mut self.inner).poll_flush(cx);
            if let Poll::Ready(Ok(())) = res {
                self.log.lock().unwrap().flush_calls += 1;
            }
            res
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl Stream for CountingStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn abort(&mut self) {
            self.log.lock().unwrap().abort_calls += 1;
        }
        fn delimits_writes(&self) -> bool {
            self.delimits
        }
    }

    fn raw_header(flags: u8, sid: u16, length: u32, seq: u32, wndw: u32) -> [u8; SMP_HEADER_SIZE] {
        let mut buf = [0u8; SMP_HEADER_SIZE];
        buf[0] = SMP_ID;
        buf[1] = flags;
        buf[2..4].copy_from_slice(&sid.to_le_bytes());
        buf[4..8].copy_from_slice(&length.to_le_bytes());
        buf[8..12].copy_from_slice(&seq.to_le_bytes());
        buf[12..16].copy_from_slice(&wndw.to_le_bytes());
        buf
    }

    fn raw_frame(flags: u8, sid: u16, seq: u32, wndw: u32, payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(SMP_HEADER_SIZE + payload.len()).unwrap();
        let mut buf = Vec::with_capacity(length as usize);
        buf.extend_from_slice(&raw_header(flags, sid, length, seq, wndw));
        buf.extend_from_slice(payload);
        buf
    }

    fn decode_all_frames(bytes: &[u8]) -> Vec<(SmpHeader, Vec<u8>)> {
        let mut frames = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let hdr_bytes: &[u8; SMP_HEADER_SIZE] = bytes[offset..offset + SMP_HEADER_SIZE]
                .try_into()
                .expect("complete header");
            let hdr = SmpHeader::decode(hdr_bytes).expect("valid header");
            let end = offset + hdr.length as usize;
            let payload = bytes[offset + SMP_HEADER_SIZE..end].to_vec();
            frames.push((hdr, payload));
            offset = end;
        }
        frames
    }

    async fn read_smp_frame(stream: &mut DuplexStream) -> (SmpHeader, Vec<u8>) {
        let mut hdr_buf = [0u8; SMP_HEADER_SIZE];
        stream.read_exact(&mut hdr_buf).await.unwrap();
        let hdr = SmpHeader::decode(&hdr_buf).unwrap();
        let mut payload = vec![0u8; hdr.payload_len()];
        if !payload.is_empty() {
            stream.read_exact(&mut payload).await.unwrap();
        }
        (hdr, payload)
    }

    fn send_cmd(
        shared: &SmpShared,
        cmd_tx: &mpsc::UnboundedSender<SmpDriverCmd>,
        cmd: SmpDriverCmd,
    ) -> bool {
        shared.try_send_cmd(cmd_tx, cmd).is_ok()
    }

    fn open_session(
        shared: &SmpShared,
        cmd_tx: &mpsc::UnboundedSender<SmpDriverCmd>,
        window: u32,
    ) -> Arc<SmpSessionEntry> {
        let pool = Arc::new(SmpRecvGrowthPool::new(0));
        shared
            .open_session_entry(SmpRecvWindow::from(window), pool, |entry| {
                send_cmd(
                    shared,
                    cmd_tx,
                    SmpDriverCmd::Syn {
                        entry: Arc::clone(entry),
                    },
                )
            })
            .expect("open session")
    }

    fn enqueue_data(
        shared: &SmpShared,
        cmd_tx: &mpsc::UnboundedSender<SmpDriverCmd>,
        entry: &Arc<SmpSessionEntry>,
        payload: &[u8],
        deadline: Option<Instant>,
        await_done: bool,
    ) -> Option<oneshot::Receiver<TdsResult<()>>> {
        let mut core = entry.core.lock().unwrap();
        assert!(core.try_reserve_send(), "send credit available");
        let mut frame = shared.frame_buffer(SMP_HEADER_SIZE + payload.len());
        frame.resize(SMP_HEADER_SIZE, 0);
        frame.extend_from_slice(payload);
        let (done_tx, done_rx) = if await_done {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let cmd = SmpDriverCmd::Data {
            entry: Arc::clone(entry),
            frame,
            deadline,
            credit: SendCreditGuard::new(Arc::clone(entry)),
            done_tx,
            require_drained_epoch: None,
            stamp_track: None,
        };
        assert!(send_cmd(shared, cmd_tx, cmd), "driver channel open");
        drop(core);
        done_rx
    }

    async fn write_four_queued_frames(delimits: bool) -> (usize, usize, Vec<usize>) {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
        let (stream, log) = CountingStream::new(client_io, delimits);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

        // Queue 4 SYNs and 4 DATAs (8 commands = MAX_FRAMES_PER_POLL) before spawning.
        let sessions: Vec<_> = (0..4)
            .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
            .collect();
        let payloads: Vec<Vec<u8>> = (0..4u8)
            .map(|i| vec![0x40 + i; 64 + usize::from(i)])
            .collect();
        let mut waiters = Vec::new();
        for (entry, payload) in sessions.iter().zip(&payloads) {
            waiters.push(enqueue_data(&shared, &cmd_tx, entry, payload, None, true).unwrap());
        }

        let handle = tokio::spawn(driver.run());

        for rx in waiters {
            rx.await.unwrap().unwrap();
        }
        for sid in 0..4u16 {
            let (syn, payload) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                (syn.flags, syn.sid, syn.seqnum, syn.wndw),
                (SmpFlags::Syn, sid, 0, INITIAL_SMP_WINDOW)
            );
            assert!(payload.is_empty());
        }
        for (sid, expected) in payloads.iter().enumerate() {
            let (data, payload) = read_smp_frame(&mut server_io).await;
            assert_eq!(
                (data.flags, data.sid, data.seqnum, data.wndw),
                (SmpFlags::Data, sid as u16, 1, INITIAL_SMP_WINDOW)
            );
            assert_eq!(&payload, expected);
        }

        let snapshot = {
            let guard = log.lock().unwrap();
            (
                guard.write_calls,
                guard.flush_calls,
                guard.write_sizes.clone(),
            )
        };
        drop(cmd_tx);
        handle.await.unwrap();
        snapshot
    }

    /// Plaintext frames queued before the driver runs leave in one write and one
    /// flush, and written DATA buffers are recycled into the spare pool.
    #[tokio::test]
    async fn queued_frames_share_one_write_and_one_flush() {
        let (writes, flushes, sizes) = write_four_queued_frames(false).await;
        assert_eq!((writes, flushes), (1, 1));
        assert_eq!(
            sizes,
            vec![4 * SMP_HEADER_SIZE + (0..4).map(|i| SMP_HEADER_SIZE + 64 + i).sum::<usize>()]
        );
    }

    /// Plaintext coalescing caps a batch once `buf.len() >= MAX_COALESCED_BYTES`
    /// (exceeding the cap by at most the last frame added).
    #[tokio::test]
    async fn coalescing_stops_at_max_coalesced_bytes_cap() {
        let (stream, log) = ScriptedStream::new(false);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        // Drain SYN first so the next batch contains only the 4 DATA frames.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().writes.len(), 1);
        log.lock().unwrap().writes.clear();
        log.lock().unwrap().written.clear();
        log.lock().unwrap().flush_calls = 0;

        // 4 DATA frames of 24 KiB each: frames 1..=3 push len to 72 KiB >= 64 KiB,
        // stopping the first batch; frame 4 runs in the second batch (still within
        // MAX_FRAMES_PER_POLL = 8).
        let chunk = 24 * 1024;
        let mut rxs = Vec::new();
        for i in 0..4u8 {
            let payload = vec![i + 1; chunk];
            rxs.push(enqueue_data(&shared, &cmd_tx, &entry, &payload, None, true).unwrap());
        }

        assert!(driver.poll_loop(&mut cx).is_pending());
        for rx in rxs {
            rx.await.unwrap().unwrap();
        }
        let guard = log.lock().unwrap();
        let frame_len = SMP_HEADER_SIZE + chunk;
        assert_eq!(guard.flush_calls, 2);
        let write_lens: Vec<usize> = guard.writes.iter().map(Vec::len).collect();
        assert_eq!(write_lens, vec![3 * frame_len, frame_len]);
        let decoded = decode_all_frames(&guard.written);
        assert_eq!(decoded.len(), 4);
        for (i, (hdr, payload)) in decoded.iter().enumerate() {
            assert_eq!((hdr.flags, hdr.seqnum), (SmpFlags::Data, (i + 1) as u32));
            assert_eq!(payload.len(), chunk);
            assert!(payload.iter().all(|&b| b == (i as u8) + 1));
        }
        // Coalesced frames recycled up to SPARE_FRAMES buffers without leaking.
        let (allocated, spare) = shared.frame_buffers();
        assert_eq!(allocated, 4);
        assert_eq!(spare, SPARE_FRAMES);
    }

    /// Strict 3-state write machine: a coalesced batch across partial writes and
    /// `Poll::Pending` never calls `poll_flush` until `cursor == buf.len()`,
    /// re-offers the exact unchanged slice across `Pending`, and completes
    /// `batch_done` waiters only after `poll_flush` returns `Ready(Ok(()))`.
    #[tokio::test]
    async fn coalesced_batch_never_flushes_during_a_pending_write() {
        let (mut stream, log) = ScriptedStream::new(false);
        stream.writes.extend([
            WriteAction::Accept(7),
            WriteAction::Pending,
            WriteAction::Accept(13),
            WriteAction::Pending,
            WriteAction::AcceptAll,
        ]);
        stream
            .flushes
            .extend([FlushAction::Pending, FlushAction::Ok]);

        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let mut rx1 = enqueue_data(&shared, &cmd_tx, &entry, b"alpha", None, true).unwrap();
        let mut rx2 = enqueue_data(&shared, &cmd_tx, &entry, b"beta-payload", None, true).unwrap();

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Poll 1: accepts 7 bytes, then hits Pending; zero flushes.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().flush_calls, 0);
        assert!(rx1.try_recv().is_err());

        // Poll 2: accepts 13 more bytes, then hits Pending; still zero flushes.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().flush_calls, 0);
        assert!(rx1.try_recv().is_err());

        // Poll 3: finishes writing all bytes, enters Flushing, poll_flush -> Pending.
        // Waiters must NOT resolve yet because flush is still pending.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().flush_calls, 1);
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());

        // Poll 4: poll_flush -> Ok(()), completing both batch_done waiters.
        assert!(driver.poll_loop(&mut cx).is_pending());
        rx1.try_recv().unwrap().unwrap();
        rx2.try_recv().unwrap().unwrap();

        let guard = log.lock().unwrap();
        assert!(!guard.flushed_during_pending_write);
        assert!(!guard.pending_slice_changed);
        assert_eq!(guard.flush_calls, 2);
        let frames = decode_all_frames(&guard.written);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].0.flags, SmpFlags::Syn);
        assert_eq!(
            (
                frames[1].0.flags,
                frames[1].0.seqnum,
                frames[1].1.as_slice()
            ),
            (SmpFlags::Data, 1, b"alpha".as_slice())
        );
        assert_eq!(
            (
                frames[2].0.flags,
                frames[2].0.seqnum,
                frames[2].1.as_slice()
            ),
            (SmpFlags::Data, 2, b"beta-payload".as_slice())
        );
    }

    /// Over a delimited-write stream (TLS / message-mode named pipe, MC-SMP 2.1),
    /// every queued frame gets its own `poll_write` and `poll_flush`.
    #[tokio::test]
    async fn tls_streams_never_share_a_write_between_frames() {
        let (writes, flushes, sizes) = write_four_queued_frames(true).await;
        assert_eq!((writes, flushes), (8, 8));
        assert_eq!(
            sizes,
            vec![
                SMP_HEADER_SIZE,
                SMP_HEADER_SIZE,
                SMP_HEADER_SIZE,
                SMP_HEADER_SIZE,
                SMP_HEADER_SIZE + 64,
                SMP_HEADER_SIZE + 65,
                SMP_HEADER_SIZE + 66,
                SMP_HEADER_SIZE + 67,
            ]
        );
    }

    /// Graceful shutdown writes each session's FIN alone over delimited streams
    /// (`MC-SMP 2.1`) and coalesces all FINs into one write over plaintext TCP.
    #[tokio::test]
    async fn tls_shutdown_writes_each_fin_alone() {
        for (delimits, expected_fin_writes) in [(true, 3usize), (false, 1usize)] {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let (stream, log) = CountingStream::new(client_io, delimits);
            let shared = Arc::new(SmpShared::new());
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
            let handle = tokio::spawn(driver.run());

            let _sessions: Vec<_> = (0..3)
                .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
                .collect();
            for _ in 0..3 {
                let (syn, _) = read_smp_frame(&mut server_io).await;
                assert_eq!(syn.flags, SmpFlags::Syn);
            }
            let writes_before = log.lock().unwrap().write_calls;

            let (done_tx, done_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx,
                }
            ));
            done_rx.await.unwrap().unwrap();
            handle.await.unwrap();

            {
                let guard = log.lock().unwrap();
                assert_eq!(guard.write_calls - writes_before, expected_fin_writes);
                if delimits {
                    assert_eq!(
                        &guard.write_sizes[writes_before..],
                        &[SMP_HEADER_SIZE, SMP_HEADER_SIZE, SMP_HEADER_SIZE]
                    );
                } else {
                    assert_eq!(&guard.write_sizes[writes_before..], &[3 * SMP_HEADER_SIZE]);
                }
            }

            let mut fin_sids = Vec::new();
            for _ in 0..3 {
                let (fin, payload) = read_smp_frame(&mut server_io).await;
                assert_eq!(fin.flags, SmpFlags::Fin);
                assert!(payload.is_empty());
                fin_sids.push(fin.sid);
            }
            fin_sids.sort_unstable();
            assert_eq!(fin_sids, [0, 1, 2]);
            assert!(shared.is_dead());
        }
    }

    /// Over a real Windows message-mode named pipe (bare and wrapped in
    /// `TlsOverTdsStream`, as login-only TLS leaves it), every queued frame and
    /// every graceful-shutdown FIN arrives as its own single-frame message
    /// (`MC-SMP 2.1`, `docs/protocols/spec-ambiguities.md`).
    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipes_never_share_a_message_between_frames() {
        use crate::connection::transport::named_pipes::open_named_pipe_with_retry;
        use crate::connection::transport::ssl_handler::TlsOverTdsStream;
        use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

        for after_login_only_tls in [false, true] {
            let name = format!(
                r"\\.\pipe\mssql-tds-smp-driver-messages-{}-{after_login_only_tls}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .pipe_mode(PipeMode::Message)
                .create(&name)
                .unwrap();
            let pipe: Box<dyn Stream> = Box::new(open_named_pipe_with_retry(&name).await.unwrap());
            let client: Box<dyn Stream> = if after_login_only_tls {
                Box::new(TlsOverTdsStream::new(pipe))
            } else {
                pipe
            };
            server.connect().await.unwrap();

            let shared = Arc::new(SmpShared::new());
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let driver = SmpDriver::new(client, Arc::clone(&shared), cmd_rx);

            let sessions: Vec<_> = (0..4)
                .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
                .collect();
            let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 100 + usize::from(i)]).collect();
            let mut waiters = Vec::new();
            for (entry, payload) in sessions.iter().zip(&payloads) {
                waiters.push(enqueue_data(&shared, &cmd_tx, entry, payload, None, true).unwrap());
            }
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: shutdown_tx,
                }
            ));

            let handle = tokio::spawn(driver.run());
            for rx in waiters {
                rx.await.unwrap().unwrap();
            }
            shutdown_rx.await.unwrap().unwrap();
            handle.await.unwrap();

            let mut frames = Vec::new();
            let mut message = vec![0u8; 64 * 1024];
            loop {
                let len = match server.read(&mut message).await {
                    Ok(0) => break,
                    Ok(len) => len,
                    Err(error) if error.kind() == ErrorKind::BrokenPipe => break,
                    Err(error) => panic!("{error}"),
                };
                assert!(len >= SMP_HEADER_SIZE, "a message of {len} bytes");
                let header =
                    SmpHeader::decode(message[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
                assert_eq!(
                    header.length as usize, len,
                    "one whole frame per message (after login-only TLS: {after_login_only_tls}), \
                     not {header:?} and more"
                );
                frames.push((header.flags, header.sid));
            }
            let (mut fins, opened): (Vec<_>, Vec<_>) = frames
                .into_iter()
                .partition(|(flags, _)| *flags == SmpFlags::Fin);
            assert_eq!(
                opened,
                [SmpFlags::Syn, SmpFlags::Data]
                    .into_iter()
                    .flat_map(|flags| (0..4).map(move |sid| (flags, sid)))
                    .collect::<Vec<_>>()
            );
            fins.sort_unstable_by_key(|&(_, sid)| sid);
            assert_eq!(
                fins,
                (0..4).map(|sid| (SmpFlags::Fin, sid)).collect::<Vec<_>>()
            );
        }
    }

    /// A lone DATA frame is written directly from its sender's buffer and recycled
    /// back into `spare_frames`; a zero-byte write return aborts the stream and
    /// fails active and queued waiters while releasing queued `SendCreditGuard`s.
    #[tokio::test]
    async fn lone_data_recycles_buffer_and_zero_write_aborts_and_drains_waiters() {
        // Part 1: lone DATA frame written directly and recycled.
        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll,  // SYN
            WriteAction::Accept(10), // partial DATA
            WriteAction::AcceptAll,  // remainder of DATA
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let mut done_rx = enqueue_data(&shared, &cmd_tx, &entry, &[0xAB; 40], None, true).unwrap();

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        assert!(driver.poll_loop(&mut cx).is_pending());
        done_rx.try_recv().unwrap().unwrap();
        assert_eq!(shared.frame_buffers(), (1, 1));
        assert_eq!(shared.kept_frame_capacities(), vec![SMP_HEADER_SIZE + 40]);
        assert_eq!(log.lock().unwrap().abort_calls, 0);

        // Part 2: poll_write returning Ok(0) fails transport and drains queued cmds.
        let (mut stream2, log2) = ScriptedStream::new(true);
        stream2.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Zero,      // DATA 1 fails with Ok(0)
        ]);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let entry2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        let rx_active = enqueue_data(&shared2, &cmd_tx2, &entry2, b"first", None, true).unwrap();
        let rx_queued_data =
            enqueue_data(&shared2, &cmd_tx2, &entry2, b"second", None, true).unwrap();
        // Also queue fire-and-forget DATA + ACK + FIN + Shutdown to cover all drain arms.
        let _ = enqueue_data(&shared2, &cmd_tx2, &entry2, b"third", None, false);
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Ack {
                entry: Arc::clone(&entry2)
            }
        ));
        let (fin_tx, fin_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&entry2),
                done_tx: fin_tx,
            }
        ));
        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));

        assert!(driver2.poll_loop(&mut cx).is_ready());
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert!(shared2.is_dead());
        assert!(!shared2.has_queued_cmds());
        assert_eq!(entry2.core.lock().unwrap().reserved_sends(), 0);

        for res in [
            rx_active.await.unwrap(),
            rx_queued_data.await.unwrap(),
            fin_rx.await.unwrap(),
            shut_rx.await.unwrap(),
        ] {
            assert!(
                matches!(
                    &res,
                    Err(Error::ConnectionClosed(msg))
                        if msg == "Physical stream accepted zero bytes during SMP write"
                ),
                "{res:?}"
            );
        }
    }

    /// Write and flush I/O errors abort the stream, preserve `ErrorKind`, and fail
    /// all active and queued waiters.
    #[tokio::test]
    async fn write_error_and_flush_error_abort_stream_and_preserve_io_error_kind() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Case 1: write error (BrokenPipe).
        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Err(ErrorKind::BrokenPipe),
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let rx_active = enqueue_data(&shared, &cmd_tx, &entry, b"a", None, true).unwrap();
        let rx_queued = enqueue_data(&shared, &cmd_tx, &entry, b"b", None, true).unwrap();

        assert!(driver.poll_loop(&mut cx).is_ready());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);
        for res in [rx_active.await.unwrap(), rx_queued.await.unwrap()] {
            assert!(
                matches!(&res, Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe),
                "{res:?}"
            );
        }

        // Case 2: flush error (ConnectionReset).
        let (mut stream2, log2) = ScriptedStream::new(true);
        stream2.flushes.extend([
            FlushAction::Ok, // SYN flush
            FlushAction::Err(ErrorKind::ConnectionReset),
        ]);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let entry2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        let rx_flush = enqueue_data(&shared2, &cmd_tx2, &entry2, b"c", None, true).unwrap();

        assert!(driver2.poll_loop(&mut cx).is_ready());
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        let err = rx_flush.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, Error::Io(e) if e.kind() == ErrorKind::ConnectionReset),
            "{err:?}"
        );
    }

    /// Driver finishes an inline write that returned `Pending` and publishes an
    /// `io.fatal` recorded by an inline operation.
    #[tokio::test]
    async fn inline_write_handoff_and_inline_fatal_error_published_by_driver() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Part 1: write_inline hits Pending mid-write; driver finishes and notifies waiter.
        let (mut stream, log) = ScriptedStream::new(false);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN via driver
            WriteAction::Accept(6), // inline write partial
            WriteAction::Pending,   // inline write hands off to driver
            WriteAction::AcceptAll, // driver finishes remaining bytes
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let cell = driver.read_cell();
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(driver.poll_loop(&mut cx).is_pending());

        let driver_waker = Waker::from(Arc::clone(&shared));
        let handed = write_inline(
            &cell,
            &shared,
            &driver_waker,
            &entry,
            b"inline-msg",
            WriteGate::default(),
        );
        let mut rx = match handed {
            InlineWrite::HandedOver(rx) => rx,
            _ => panic!("expected HandedOver"),
        };
        assert!(rx.try_recv().is_err());

        assert!(driver.poll_loop(&mut cx).is_pending());
        rx.try_recv().unwrap().unwrap();
        let frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].1, b"inline-msg");

        // Part 2: inline write hits write error, setting io.fatal; driver publishes it.
        let (mut stream2, log2) = ScriptedStream::new(false);
        stream2.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Err(ErrorKind::WriteZero),
        ]);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let cell2 = driver2.read_cell();
        let entry2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        assert!(driver2.poll_loop(&mut cx).is_pending());

        let driver_waker2 = Waker::from(Arc::clone(&shared2));
        let handed2 = write_inline(
            &cell2,
            &shared2,
            &driver_waker2,
            &entry2,
            b"fail",
            WriteGate::default(),
        );
        let rx2 = match handed2 {
            InlineWrite::HandedOver(rx) => rx,
            _ => panic!("expected HandedOver on inline failure"),
        };
        assert!(
            !shared2.is_dead(),
            "driver publishes the failure, not inline"
        );

        assert!(driver2.poll_loop(&mut cx).is_ready());
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert!(shared2.is_dead());
        let err = rx2.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, Error::Io(e) if e.kind() == ErrorKind::WriteZero),
            "{err:?}"
        );
    }

    /// Outbound command backlog yields after `MAX_FRAMES_PER_POLL` (8) dequeued
    /// commands, self-wakes, and still runs inbound reads in the same poll.
    #[tokio::test]
    async fn command_backlog_yields_after_per_poll_budget_and_self_wakes() {
        for delimits in [true, false] {
            let (mut stream, log) = ScriptedStream::new(delimits);
            // Queue one inbound DATA frame for SID 0 so we prove reads run on the
            // same poll that writes hit BudgetReached.
            stream.reads.push_back(ReadAction::Bytes(raw_frame(
                SmpFlags::Data as u8,
                0,
                1,
                INITIAL_SMP_WINDOW,
                b"interleaved-read",
            )));
            let shared = Arc::new(SmpShared::new());
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

            // Open 12 sessions (12 SYNs > MAX_FRAMES_PER_POLL = 8).
            let sessions: Vec<_> = (0..12)
                .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
                .collect();

            let counter = WakeCounter::new();
            let waker = Waker::from(Arc::clone(&counter));
            let mut cx = Context::from_waker(&waker);

            // Poll 1: writes exactly 8 SYNs, hits BudgetReached, runs poll_reads
            // (dispatching the inbound frame for SID 0), and self-wakes.
            assert!(driver.poll_loop(&mut cx).is_pending());
            assert_eq!(
                decode_all_frames(&log.lock().unwrap().written).len(),
                MAX_FRAMES_PER_POLL
            );
            assert!(
                counter.count() >= 1,
                "must self-wake on write BudgetReached"
            );
            assert!(
                sessions[0].core.lock().unwrap().has_recv_data(),
                "inbound read must not be starved by write backlog"
            );

            // Poll 2: drains remaining 4 SYNs and does not self-wake.
            counter.reset();
            assert!(driver.poll_loop(&mut cx).is_pending());
            assert_eq!(decode_all_frames(&log.lock().unwrap().written).len(), 12);
            assert_eq!(counter.count(), 0);
        }

        // Also verify elided ACK commands count toward MAX_FRAMES_PER_POLL.
        let (stream, _) = ScriptedStream::new(false);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        assert!(driver.poll_loop(&mut cx).is_pending());

        for _ in 0..10 {
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Ack {
                    entry: Arc::clone(&entry),
                }
            ));
        }
        counter.reset();
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(
            counter.count() >= 1,
            "elided ACKs count toward per-poll budget"
        );
        assert!(shared.has_queued_cmds(), "2 ACKs remain for next poll");

        counter.reset();
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        assert!(!shared.has_queued_cmds());
    }

    /// Inbound frame burst yields after `MAX_FRAMES_PER_POLL` (8) dispatched
    /// frames and self-wakes so remaining frames drain on the next poll.
    #[tokio::test]
    async fn arrived_frames_yield_after_per_poll_budget_and_self_wakes() {
        let (mut stream, _) = ScriptedStream::new(false);
        let mut burst = Vec::new();
        for seq in 1..=12u32 {
            burst.extend_from_slice(&raw_frame(
                SmpFlags::Data as u8,
                0,
                seq,
                INITIAL_SMP_WINDOW,
                &[seq as u8; 8],
            ));
        }
        stream.reads.push_back(ReadAction::Bytes(burst));

        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, 16);

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Poll 1 dispatches exactly 8 frames and self-wakes.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(counter.count() >= 1, "must self-wake on read BudgetReached");
        let mut got = 0usize;
        {
            let mut core = entry.core.lock().unwrap();
            while let Some((payload, _)) = core.consume_recv_packet(Instant::now) {
                got += 1;
                assert_eq!(payload.as_ref(), &[got as u8; 8]);
            }
        }
        assert_eq!(got, MAX_FRAMES_PER_POLL);

        // Poll 2 dispatches the remaining 4 frames without self-waking.
        counter.reset();
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        {
            let mut core = entry.core.lock().unwrap();
            while let Some((payload, _)) = core.consume_recv_packet(Instant::now) {
                got += 1;
                assert_eq!(payload.as_ref(), &[got as u8; 8]);
            }
        }
        assert_eq!(got, 12);
    }

    /// Write-stall watchdog aborts wedged `poll_write` and `poll_flush` at the
    /// active write deadline, picks the earliest deadline across coalesced frames,
    /// and notifies sibling sessions.
    #[tokio::test(start_paused = true)]
    async fn write_stall_watchdog_aborts_wedged_write_and_wedged_flush_at_deadline() {
        // Unit check `earliest` and `active_write_deadline` directly.
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(50);
        let t2 = t0 + Duration::from_millis(150);
        assert_eq!(earliest(Some(t2), Some(t1)), Some(t1));
        assert_eq!(earliest(Some(t1), Some(t2)), Some(t1));
        assert_eq!(earliest(Some(t1), None), Some(t1));
        assert_eq!(earliest(None, Some(t2)), Some(t2));
        assert_eq!(earliest(None, None), None);
        assert_eq!(active_write_deadline(&WriteState::Idle), None);
        assert_eq!(
            active_write_deadline(&WriteState::ShuttingDown { done_tx: None }),
            None
        );

        // Subcase 1: wedged write with coalesced frames picking earliest deadline (100ms).
        let (mut stream, log) = ScriptedStream::new(false);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN 0 + SYN 1
            WriteAction::Pending,   // DATA batch wedged
            WriteAction::Pending,
            WriteAction::Pending,
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let e1 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);

        let reader_wake = WakeCounter::new();
        e1.recv_waker
            .register(&Waker::from(Arc::clone(&reader_wake)));

        let handle = tokio::spawn(driver.run());
        tokio::task::yield_now().await; // let SYNs flush

        let start = Instant::now();
        let mut rx_none = enqueue_data(&shared, &cmd_tx, &e0, b"a", None, true).unwrap();
        let mut rx_late = enqueue_data(
            &shared,
            &cmd_tx,
            &e0,
            b"b",
            Some(start + Duration::from_millis(500)),
            true,
        )
        .unwrap();
        let mut rx_early = enqueue_data(
            &shared,
            &cmd_tx,
            &e0,
            b"c",
            Some(start + Duration::from_millis(100)),
            true,
        )
        .unwrap();

        tokio::time::advance(Duration::from_millis(99)).await;
        tokio::task::yield_now().await;
        assert!(!shared.is_dead());
        assert_eq!(log.lock().unwrap().abort_calls, 0);
        assert!(rx_early.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(1)).await;
        handle.await.unwrap();
        assert_eq!(
            Instant::now().duration_since(start),
            Duration::from_millis(100),
            "watchdog must fire at earliest coalesced deadline (100ms), not auto-advance to 500ms"
        );
        assert!(shared.is_dead());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert!(
            reader_wake.count() >= 1,
            "sibling session woken on stall abort"
        );
        for rx in [&mut rx_none, &mut rx_late, &mut rx_early] {
            let err = rx.try_recv().unwrap().unwrap_err();
            assert!(
                matches!(&err, Error::ConnectionClosed(msg) if msg.contains("stalled past its deadline")),
                "{err:?}"
            );
        }

        // Subcase 2: wedged flush triggers watchdog in Flushing state.
        let (mut stream2, log2) = ScriptedStream::new(true);
        stream2.flushes.extend([
            FlushAction::Ok,      // SYN flush
            FlushAction::Pending, // DATA flush wedged
            FlushAction::Pending,
            FlushAction::Pending,
        ]);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let e2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        let handle2 = tokio::spawn(driver2.run());
        tokio::task::yield_now().await;

        let flush_start = Instant::now();
        let dl = flush_start + Duration::from_millis(80);
        let mut rx_flush =
            enqueue_data(&shared2, &cmd_tx2, &e2, b"flush-me", Some(dl), true).unwrap();

        tokio::time::advance(Duration::from_millis(79)).await;
        tokio::task::yield_now().await;
        assert!(!shared2.is_dead());

        tokio::time::advance(Duration::from_millis(1)).await;
        handle2.await.unwrap();
        assert_eq!(
            Instant::now().duration_since(flush_start),
            Duration::from_millis(80),
            "flush watchdog must fire right at 80ms"
        );
        assert!(shared2.is_dead());
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        let err = rx_flush.try_recv().unwrap().unwrap_err();
        assert!(
            matches!(&err, Error::ConnectionClosed(msg) if msg.contains("stalled past its deadline")),
            "{err:?}"
        );
    }

    /// Out-of-band `request_abort` and `request_retire` preempt a wedged write
    /// without a deadline as well as a pending `poll_shutdown`.
    #[tokio::test]
    async fn abort_and_retire_preempt_wedged_write_and_pending_shutdown() {
        // Subcase 1: abort preempts wedged write with deadline = None.
        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA wedged
            WriteAction::Pending,
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let rx = enqueue_data(&shared, &cmd_tx, &entry, b"wedged", None, true).unwrap();
        let handle = tokio::spawn(driver.run());
        tokio::task::yield_now().await;

        shared.request_abort();
        handle.await.unwrap();
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        let err = rx.await.unwrap().unwrap_err();
        assert!(
            matches!(&err, Error::ConnectionClosed(msg) if msg == "SMP transport connection aborted"),
            "{err:?}"
        );

        // Subcase 2: retire publishes FatalSmpError::Retired and reports retired=true to hook.
        let (mut stream2, log2) = ScriptedStream::new(true);
        stream2.writes.extend([
            WriteAction::AcceptAll,
            WriteAction::Pending,
            WriteAction::Pending,
        ]);
        let shared2 = Arc::new(SmpShared::new());
        let hook_saw_retired = Arc::new(AtomicBool::new(false));
        shared2.set_on_physical_failure({
            let hook_saw_retired = Arc::clone(&hook_saw_retired);
            move |is_retired| {
                hook_saw_retired.store(is_retired(), Ordering::SeqCst);
            }
        });
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let entry2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        let rx2 = enqueue_data(&shared2, &cmd_tx2, &entry2, b"wedged", None, true).unwrap();
        let handle2 = tokio::spawn(driver2.run());
        tokio::task::yield_now().await;

        shared2.request_retire();
        handle2.await.unwrap();
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert!(hook_saw_retired.load(Ordering::SeqCst));
        let err2 = rx2.await.unwrap().unwrap_err();
        assert!(
            matches!(&err2, Error::ConnectionClosed(msg) if msg.contains("MARS connection retired")),
            "{err2:?}"
        );

        // Subcase 3: abort during pending `poll_shutdown` fails shutdown `done_tx`.
        let (mut stream3, log3) = ScriptedStream::new(true);
        stream3.shutdowns.push_back(ShutdownAction::Pending);
        let shared3 = Arc::new(SmpShared::new());
        let (cmd_tx3, cmd_rx3) = mpsc::unbounded_channel();
        let driver3 = SmpDriver::new(Box::new(stream3), Arc::clone(&shared3), cmd_rx3);
        let _entry3 = open_session(&shared3, &cmd_tx3, INITIAL_SMP_WINDOW);
        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared3,
            &cmd_tx3,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));
        let handle3 = tokio::spawn(driver3.run());
        tokio::task::yield_now().await;
        assert_eq!(log3.lock().unwrap().shutdown_calls, 1);

        shared3.request_abort();
        handle3.await.unwrap();
        assert_eq!(log3.lock().unwrap().abort_calls, 1);
        let err3 = shut_rx.await.unwrap().unwrap_err();
        assert!(
            matches!(&err3, Error::ConnectionClosed(msg) if msg == "SMP transport connection aborted"),
            "{err3:?}"
        );
    }

    /// In demand mode (`set_session_streaming`), the driver skips polling the
    /// stream when idle with no read waiters, still dispatches buffered frames,
    /// polls when a read waiter or active write exists, and catches up once the
    /// last streaming session stops.
    #[tokio::test]
    async fn demand_mode_skips_stream_poll_until_waiter_or_active_write_or_stream_end() {
        let (mut stream, log) = ScriptedStream::new(false);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA holds writer in Writing state
            WriteAction::AcceptAll, // DATA finishes write -> enters Flushing
        ]);
        stream.flushes.extend([
            FlushAction::Ok,      // SYN flush
            FlushAction::Pending, // DATA holds writer in Flushing state
            FlushAction::Ok,      // DATA flush finishes -> Idle
        ]);
        stream.reads.extend([
            ReadAction::Pending, // Poll 1 (eager)
            ReadAction::Bytes(raw_frame(
                SmpFlags::Data as u8,
                0,
                1,
                INITIAL_SMP_WINDOW,
                b"waiter-frame",
            )),
            ReadAction::Pending, // after waiter-frame
            ReadAction::Bytes(raw_frame(
                SmpFlags::Data as u8,
                0,
                2,
                INITIAL_SMP_WINDOW,
                b"write-active-frame",
            )),
            ReadAction::Pending, // after write-active-frame
            ReadAction::Bytes(raw_frame(
                SmpFlags::Data as u8,
                0,
                3,
                INITIAL_SMP_WINDOW,
                b"flush-active-frame",
            )),
            ReadAction::Pending, // after flush-active-frame
            ReadAction::Pending, // catch-up pass after stream ends
        ]);

        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Initial eager poll drains SYN and reads once -> Pending.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().read_polls, 1);

        // Enter demand mode with no waiters and Idle writer -> zero read polls.
        assert!(!shared.set_session_streaming(&entry, true));
        assert!(shared.demand_mode());
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().read_polls, 1);

        // Adding a read waiter causes driver to poll and dispatch frame 1.
        shared.add_read_waiter();
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().read_polls, 3); // Bytes + Pending
        shared.remove_read_waiter();
        {
            let mut core = entry.core.lock().unwrap();
            let (p, _) = core.consume_recv_packet(Instant::now).expect("frame 1");
            assert_eq!(p.as_ref(), b"waiter-frame");
        }

        // Still in demand mode with no waiters, but an active pending write must
        // allow reads so the peer can drain before reading ours.
        let mut done_rx = enqueue_data(&shared, &cmd_tx, &entry, b"out", None, true).unwrap();
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().read_polls, 5); // Bytes + Pending
        {
            let mut core = entry.core.lock().unwrap();
            let (p, _) = core.consume_recv_packet(Instant::now).expect("frame 2");
            assert_eq!(p.as_ref(), b"write-active-frame");
        }

        // Finish the pending write, entering Flushing (pending) -> must STILL poll
        // reads while Flushing in demand mode!
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(done_rx.try_recv().is_err());
        assert_eq!(log.lock().unwrap().read_polls, 7); // Bytes + Pending
        {
            let mut core = entry.core.lock().unwrap();
            let (p, _) = core.consume_recv_packet(Instant::now).expect("frame 3");
            assert_eq!(p.as_ref(), b"flush-active-frame");
        }

        // Finish the pending flush, returning to Idle in demand mode -> no read poll.
        assert!(driver.poll_loop(&mut cx).is_pending());
        done_rx.try_recv().unwrap().unwrap();
        assert_eq!(log.lock().unwrap().read_polls, 7);

        // End streaming -> epoch bumps, idle_catch_up_pending becomes true; next
        // poll reads eagerly until Pending and marks caught_up.
        assert!(shared.set_session_streaming(&entry, false));
        let epoch = shared.catch_up_epoch();
        assert!(shared.idle_catch_up_pending());
        assert!(!shared.caught_up_to(epoch));
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().read_polls, 8);
        assert!(shared.caught_up_to(epoch));
        assert!(!shared.idle_catch_up_pending());
    }

    /// When a session thread holds `SmpReadCell`, `poll_loop` yields `Pending`
    /// without blocking and resumes cleanly once the cell is released.
    #[tokio::test]
    async fn driver_yields_when_cell_contended_and_resumes_on_release() {
        let (stream, log) = ScriptedStream::new(false);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let cell = driver.read_cell().upgrade().unwrap();
        let _entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let held = cell.try_lock_io().expect("acquire cell");
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(
            log.lock().unwrap().written.is_empty(),
            "driver must not touch stream while cell is held"
        );
        drop(held);

        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(decode_all_frames(&log.lock().unwrap().written).len(), 1);
    }

    /// Contended multi-threaded session opens enqueue `SYN` under the session-table
    /// lock so `SmpDriver` sends `SYN`s to the wire in strictly monotonic SID order
    /// (`MC-SMP 3.3.2.2`, `docs/protocols/spec-ambiguities.md`).
    #[tokio::test]
    async fn contended_opens_send_their_syns_in_sid_order() {
        const THREADS: usize = 8;
        const OPENS: usize = 250;
        let (client_io, mut server_io) = tokio::io::duplex(THREADS * OPENS * SMP_HEADER_SIZE);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(Box::new(client_io), Arc::clone(&shared), cmd_rx);
        let handle = tokio::spawn(driver.run());

        let start = std::sync::Barrier::new(THREADS);
        let sessions: Vec<_> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        (0..OPENS)
                            .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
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

        drop(cmd_tx);
        handle.await.unwrap();
    }

    /// Covers `DATA` local-quota wake, `stamp_data` error handling without killing
    /// the transport, stamped vs elided `ACK`, and `FIN` lifecycle + SID recycling.
    #[tokio::test]
    async fn data_quota_wake_stamp_error_ack_elision_and_fin_recycling() {
        let (mut stream, log) = ScriptedStream::new(true);
        // Polls 1..=6 stay Pending on read; Poll 7 delivers peer FIN for SID 0 to
        // complete FinSent -> Closed SID recycling.
        stream.reads.extend([
            ReadAction::Pending,
            ReadAction::Pending,
            ReadAction::Pending,
            ReadAction::Pending,
            ReadAction::Pending,
            ReadAction::Pending,
            ReadAction::Bytes(raw_frame(SmpFlags::Fin as u8, 0, 4, 16, &[])),
            ReadAction::Pending,
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Open SID 0 with wide peer window (via ACK) so local quota (4) is the limit.
        let e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let e1 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(driver.poll_loop(&mut cx).is_pending());

        // Receive peer ACK expanding high_water_for_send to 16 on e0.
        {
            let mut core = e0.core.lock().unwrap();
            let ack = SmpHeader::ack(0, 0, 16);
            core.on_recv_ack(&ack).unwrap();
        }

        // Fill local send quota (MAX_LOCAL_INFLIGHT_SENDS_PER_SID = 4) and park waiter.
        let mut rxs = Vec::new();
        for i in 0..MAX_LOCAL_INFLIGHT_SENDS_PER_SID {
            rxs.push(enqueue_data(&shared, &cmd_tx, &e0, &[i as u8], None, true).unwrap());
        }
        assert!(!e0.core.lock().unwrap().can_reserve_send());
        let notified = e0.send_window_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let quota_wake = WakeCounter::new();
        let quota_waker = Waker::from(Arc::clone(&quota_wake));
        let mut quota_cx = Context::from_waker(&quota_waker);
        assert!(notified.as_mut().poll(&mut quota_cx).is_pending());

        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(
            quota_wake.count() >= 1,
            "stamping full-quota DATA wakes waiter"
        );
        assert!(matches!(
            notified.as_mut().poll(&mut quota_cx),
            Poll::Ready(())
        ));
        for rx in rxs {
            rx.await.unwrap().unwrap();
        }

        // Stamp error on e1: queue DATA while Established, then receive peer FIN
        // before driver stamps it -> stamp_data returns ConnectionClosed, credit is
        // released, waiter gets the error, and transport stays ALIVE.
        let rx_err = enqueue_data(&shared, &cmd_tx, &e1, b"late", None, true).unwrap();
        {
            let mut core = e1.core.lock().unwrap();
            let peer_fin = SmpHeader::fin(1, 0, INITIAL_SMP_WINDOW);
            core.on_recv_fin(&peer_fin).unwrap();
            assert_eq!(core.state(), SmpSessionState::FinReceived);
        }
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(
            !shared.is_dead(),
            "per-session stamp error must not kill transport"
        );
        assert_eq!(e1.core.lock().unwrap().reserved_sends(), 0);
        assert!(matches!(
            rx_err.await.unwrap(),
            Err(Error::ConnectionClosed(_))
        ));

        // ACK stamped when window advanced, then elided when DATA piggybacks it.
        log.lock().unwrap().written.clear();
        for seq in 1..=2u32 {
            let mut core = e0.core.lock().unwrap();
            let hdr = SmpHeader::data(0, 1, seq, 16).unwrap();
            core.on_recv_data(&hdr, b"x").unwrap();
            let (_, should_ack) = core.consume_recv_packet(Instant::now).unwrap();
            if seq == 2 {
                assert!(should_ack);
            }
        }
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Ack {
                entry: Arc::clone(&e0),
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_pending());
        let ack_frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(ack_frames.len(), 1);
        assert_eq!(
            (ack_frames[0].0.flags, ack_frames[0].0.wndw),
            (SmpFlags::Ack, INITIAL_SMP_WINDOW + 2)
        );

        // Advance window again, then queue DATA before ACK -> DATA piggybacks WNDW
        // and ACK is elided (only 1 frame written).
        log.lock().unwrap().written.clear();
        for seq in 3..=4u32 {
            let mut core = e0.core.lock().unwrap();
            let hdr = SmpHeader::data(0, 1, seq, 16).unwrap();
            core.on_recv_data(&hdr, b"y").unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        let rx_piggy = enqueue_data(&shared, &cmd_tx, &e0, b"piggy", None, true).unwrap();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Ack {
                entry: Arc::clone(&e0),
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_pending());
        rx_piggy.await.unwrap().unwrap();
        let piggy_frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(piggy_frames.len(), 1);
        assert_eq!(
            (piggy_frames[0].0.flags, piggy_frames[0].0.wndw),
            (SmpFlags::Data, INITIAL_SMP_WINDOW + 4)
        );

        // FIN on Established e0 -> writes FIN, keeps SID until peer FIN.
        // Duplicate FIN on e0 -> stamp_fin returns None, done_tx gets Ok(()) with no frame.
        // FIN on FinReceived e1 -> writes FIN AND recycles SID immediately.
        log.lock().unwrap().written.clear();
        let (fin0_tx, fin0_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin0_tx,
            }
        ));
        let (fin0_dup_tx, fin0_dup_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin0_dup_tx,
            }
        ));
        let (fin1_tx, fin1_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e1),
                done_tx: fin1_tx,
            }
        ));

        assert!(driver.poll_loop(&mut cx).is_pending());
        fin0_rx.await.unwrap().unwrap();
        fin0_dup_rx.await.unwrap().unwrap();
        fin1_rx.await.unwrap().unwrap();
        let fin_frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(fin_frames.len(), 2);
        assert_eq!(
            (fin_frames[0].0.flags, fin_frames[0].0.sid),
            (SmpFlags::Fin, 0)
        );
        assert_eq!(
            (fin_frames[1].0.flags, fin_frames[1].0.sid),
            (SmpFlags::Fin, 1)
        );
        assert!(
            shared.get_session(0).is_some(),
            "FinSent keeps SID until peer FIN"
        );
        assert!(
            shared.get_session(1).is_none(),
            "FinReceived->Closed recycles SID"
        );

        // Poll 7 delivers peer FIN for SID 0 -> transitions FinSent -> Closed and recycles SID 0.
        assert_eq!(e0.core.lock().unwrap().state(), SmpSessionState::FinSent);
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(e0.core.lock().unwrap().state(), SmpSessionState::Closed);
        assert!(shared.get_session(0).is_none(), "peer FIN recycles SID 0");
        drop(cmd_tx);
        assert!(driver.poll_loop(&mut cx).is_ready());
    }

    /// Covers ungraceful shutdown (alone and coalesced behind DATA), graceful
    /// shutdown behind DATA with stray trailing commands, `poll_shutdown` error,
    /// and command channel closure.
    #[tokio::test]
    async fn shutdown_variants_and_channel_close() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Ungraceful shutdown alone.
        let (stream, log) = ScriptedStream::new(false);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let (tx, rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Shutdown {
                graceful: false,
                done_tx: tx,
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_ready());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert!(
            matches!(rx.await.unwrap(), Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down")
        );

        // 2. DATA coalesced with ungraceful Shutdown in start_batch fails both waiters.
        let (stream2, log2) = ScriptedStream::new(false);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let e2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        assert!(driver2.poll_loop(&mut cx).is_pending());
        let rx_data = enqueue_data(&shared2, &cmd_tx2, &e2, b"before-abort", None, true).unwrap();
        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Shutdown {
                graceful: false,
                done_tx: shut_tx,
            }
        ));
        assert!(driver2.poll_loop(&mut cx).is_ready());
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            rx_data.await.unwrap(),
            Err(Error::ConnectionClosed(_))
        ));
        assert!(matches!(
            shut_rx.await.unwrap(),
            Err(Error::ConnectionClosed(_))
        ));

        // 3. DATA followed by graceful Shutdown followed by stray DATA in plaintext
        // batch: DATA #1 writes first, then FIN, then poll_shutdown -> Ok(()), and
        // stray DATA #2 is drained with ConnectionClosed & credit released.
        let (stream3, log3) = ScriptedStream::new(false);
        let shared3 = Arc::new(SmpShared::new());
        let (cmd_tx3, cmd_rx3) = mpsc::unbounded_channel();
        let mut driver3 = SmpDriver::new(Box::new(stream3), Arc::clone(&shared3), cmd_rx3);
        let e3 = open_session(&shared3, &cmd_tx3, INITIAL_SMP_WINDOW);
        assert!(driver3.poll_loop(&mut cx).is_pending());
        log3.lock().unwrap().written.clear();

        let rx_first =
            enqueue_data(&shared3, &cmd_tx3, &e3, b"flush-before-fin", None, true).unwrap();
        let (shut3_tx, shut3_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared3,
            &cmd_tx3,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut3_tx,
            }
        ));
        let rx_stray = enqueue_data(&shared3, &cmd_tx3, &e3, b"stray", None, true).unwrap();

        assert!(driver3.poll_loop(&mut cx).is_ready());
        rx_first.await.unwrap().unwrap();
        shut3_rx.await.unwrap().unwrap();
        assert!(
            matches!(rx_stray.await.unwrap(), Err(Error::ConnectionClosed(m)) if m == "SMP connection closed")
        );
        assert_eq!(e3.core.lock().unwrap().reserved_sends(), 0);
        assert!(!shared3.has_queued_cmds());
        let frames3 = decode_all_frames(&log3.lock().unwrap().written);
        assert_eq!(frames3.len(), 2);
        assert_eq!(
            (
                frames3[0].0.flags,
                frames3[0].0.seqnum,
                frames3[0].1.as_slice()
            ),
            (SmpFlags::Data, 1, b"flush-before-fin".as_slice())
        );
        assert_eq!(
            (frames3[1].0.flags, frames3[1].0.seqnum),
            (SmpFlags::Fin, 1)
        );
        assert_eq!(log3.lock().unwrap().shutdown_calls, 1);
        assert_eq!(log3.lock().unwrap().abort_calls, 0);

        // 4. `poll_shutdown` error propagates to shutdown waiter.
        let (mut stream4, _) = ScriptedStream::new(true);
        stream4
            .shutdowns
            .push_back(ShutdownAction::Err(ErrorKind::BrokenPipe));
        let shared4 = Arc::new(SmpShared::new());
        let (cmd_tx4, cmd_rx4) = mpsc::unbounded_channel();
        let mut driver4 = SmpDriver::new(Box::new(stream4), Arc::clone(&shared4), cmd_rx4);
        let (shut4_tx, shut4_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared4,
            &cmd_tx4,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut4_tx,
            }
        ));
        assert!(driver4.poll_loop(&mut cx).is_ready());
        assert!(matches!(
            shut4_rx.await.unwrap(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe
        ));
        assert!(shared4.is_dead());

        // 5. Write error while flushing graceful-shutdown FINs fails `pending_shutdown_done`.
        let (mut stream5, log5) = ScriptedStream::new(true);
        stream5.writes.extend([
            WriteAction::AcceptAll,                  // SYN
            WriteAction::Err(ErrorKind::BrokenPipe), // FIN fails before ShuttingDown
        ]);
        let shared5 = Arc::new(SmpShared::new());
        let (cmd_tx5, cmd_rx5) = mpsc::unbounded_channel();
        let mut driver5 = SmpDriver::new(Box::new(stream5), Arc::clone(&shared5), cmd_rx5);
        let _e5 = open_session(&shared5, &cmd_tx5, INITIAL_SMP_WINDOW);
        let (shut5_tx, shut5_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared5,
            &cmd_tx5,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut5_tx,
            }
        ));
        assert!(driver5.poll_loop(&mut cx).is_ready());
        assert_eq!(log5.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            shut5_rx.await.unwrap(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe
        ));

        // 6. Dropping all command senders aborts stream with "SMP connection dropped".
        let (stream6, log6) = ScriptedStream::new(false);
        let shared6 = Arc::new(SmpShared::new());
        let (cmd_tx6, cmd_rx6) = mpsc::unbounded_channel();
        let mut driver6 = SmpDriver::new(Box::new(stream6), Arc::clone(&shared6), cmd_rx6);
        drop(cmd_tx6);
        assert!(driver6.poll_loop(&mut cx).is_ready());
        assert_eq!(log6.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            shared6.dead_error(),
            Error::ConnectionClosed(m) if m == "SMP connection dropped"
        ));
    }

    /// Dropping `SmpDriver` before it publishes aborts the stream, marks `shared`
    /// dead, wakes session readers, and fails `batch_done`, `ShuttingDown`, and
    /// queued command waiters (releasing queued `SendCreditGuard`s).
    #[tokio::test]
    async fn drop_driver_before_completion_aborts_stream_and_fails_pending_waiters() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // Case 1: dropped mid-Writing with active batch_done + queued cmd + waiting reader.
        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA 1 stays in Writing
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let reader_wake = WakeCounter::new();
        entry
            .recv_waker
            .register(&Waker::from(Arc::clone(&reader_wake)));
        let rx_active = enqueue_data(&shared, &cmd_tx, &entry, b"in-flight", None, true).unwrap();
        let rx_queued = enqueue_data(&shared, &cmd_tx, &entry, b"queued", None, true).unwrap();
        let weak_cell = driver.read_cell();

        assert!(driver.poll_loop(&mut cx).is_pending());
        drop(driver);

        assert!(weak_cell.upgrade().is_none(), "cell dropped with driver");
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert!(shared.is_dead());
        assert!(reader_wake.count() >= 1);
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);
        assert!(!shared.has_queued_cmds());
        for res in [rx_active.await.unwrap(), rx_queued.await.unwrap()] {
            assert!(
                matches!(&res, Err(Error::ConnectionClosed(m)) if m == "SMP driver task stopped"),
                "{res:?}"
            );
        }

        // Case 2: dropped mid-ShuttingDown fails the shutdown waiter and aborts stream.
        let (mut stream2, log2) = ScriptedStream::new(true);
        stream2.shutdowns.push_back(ShutdownAction::Pending);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));
        assert!(driver2.poll_loop(&mut cx).is_pending());
        drop(driver2);

        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert!(
            matches!(shut_rx.await.unwrap(), Err(Error::ConnectionClosed(m)) if m == "SMP driver task stopped")
        );
    }

    /// Inbound frame reassembly across arbitrary byte boundaries, `Interrupted`
    /// retries, clean vs mid-header vs mid-payload EOF, and stream read errors.
    #[tokio::test]
    async fn inbound_reassembly_interrupted_eof_and_read_error() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Arbitrary chunks + Interrupted + clean frame-boundary EOF (after dispatching both frames).
        let f1 = raw_frame(
            SmpFlags::Data as u8,
            0,
            1,
            INITIAL_SMP_WINDOW,
            b"hello-world",
        );
        let f2 = raw_frame(SmpFlags::Data as u8, 0, 2, INITIAL_SMP_WINDOW, b"second");
        let mut wire = Vec::new();
        wire.extend_from_slice(&f1);
        wire.extend_from_slice(&f2);

        let (mut stream, log) = ScriptedStream::new(false);
        stream.reads.extend([
            ReadAction::Bytes(wire[..1].to_vec()),
            ReadAction::Err(ErrorKind::Interrupted),
            ReadAction::Bytes(wire[1..5].to_vec()),
            ReadAction::Bytes(wire[5..19].to_vec()),
            ReadAction::Err(ErrorKind::Interrupted),
            ReadAction::Bytes(wire[19..].to_vec()),
            ReadAction::Eof,
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);

        assert!(driver.poll_loop(&mut cx).is_ready());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        {
            let mut core = e0.core.lock().unwrap();
            assert_eq!(
                core.consume_recv_packet(Instant::now).unwrap().0.as_ref(),
                b"hello-world"
            );
            assert_eq!(
                core.consume_recv_packet(Instant::now).unwrap().0.as_ref(),
                b"second"
            );
            assert!(core.consume_recv_packet(Instant::now).is_none());
        }
        assert!(matches!(
            shared.dead_error(),
            Error::ConnectionClosed(m) if m == "Connection closed by server while reading SMP header"
        ));

        // 2. Mid-header EOF (5 bytes).
        let (mut stream2, _) = ScriptedStream::new(false);
        stream2
            .reads
            .extend([ReadAction::Bytes(f1[..5].to_vec()), ReadAction::Eof]);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);
        let _e2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        assert!(driver2.poll_loop(&mut cx).is_ready());
        assert!(matches!(
            shared2.dead_error(),
            Error::ConnectionClosed(m) if m == "Connection closed by server while reading SMP header"
        ));

        // 3. Mid-payload EOF (full 16-byte header + partial payload).
        let (mut stream3, _) = ScriptedStream::new(false);
        stream3.reads.extend([
            ReadAction::Bytes(f1[..SMP_HEADER_SIZE + 3].to_vec()),
            ReadAction::Eof,
        ]);
        let shared3 = Arc::new(SmpShared::new());
        let (cmd_tx3, cmd_rx3) = mpsc::unbounded_channel();
        let mut driver3 = SmpDriver::new(Box::new(stream3), Arc::clone(&shared3), cmd_rx3);
        let _e3 = open_session(&shared3, &cmd_tx3, INITIAL_SMP_WINDOW);
        assert!(driver3.poll_loop(&mut cx).is_ready());
        assert!(matches!(
            shared3.dead_error(),
            Error::ConnectionClosed(m) if m == "Connection closed by server while reading SMP DATA payload"
        ));

        // 4. Stream read error preserves ErrorKind and aborts stream.
        let (mut stream4, log4) = ScriptedStream::new(false);
        stream4
            .reads
            .push_back(ReadAction::Err(ErrorKind::ConnectionReset));
        let shared4 = Arc::new(SmpShared::new());
        let (cmd_tx4, cmd_rx4) = mpsc::unbounded_channel();
        let mut driver4 = SmpDriver::new(Box::new(stream4), Arc::clone(&shared4), cmd_rx4);
        let _e4 = open_session(&shared4, &cmd_tx4, INITIAL_SMP_WINDOW);
        assert!(driver4.poll_loop(&mut cx).is_ready());
        assert_eq!(log4.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            shared4.dead_error(),
            Error::Io(e) if e.kind() == ErrorKind::ConnectionReset
        ));
    }

    /// Oversized frame header fails closed before allocating payload room;
    /// server `SYN`, unknown `SID`, and out-of-order `SEQNUM` fail the transport
    /// with `Error::ProtocolError` and abort the stream.
    #[tokio::test]
    async fn inbound_oversized_frame_and_protocol_errors_fail_closed() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Oversized LENGTH > MAX_SMP_FRAME_LENGTH fails before reserving payload.
        let oversized = raw_header(
            SmpFlags::Data as u8,
            0,
            u32::try_from(MAX_SMP_FRAME_LENGTH + 1).unwrap(),
            1,
            INITIAL_SMP_WINDOW,
        );
        let (mut stream, log) = ScriptedStream::new(false);
        stream
            .reads
            .push_back(ReadAction::Bytes(oversized.to_vec()));
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let _e = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);

        assert!(driver.poll_loop(&mut cx).is_ready());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert!(
            driver.cell.try_lock_io().unwrap().rx().capacity() < MAX_SMP_FRAME_LENGTH,
            "oversized frame must reject before allocating payload buffer"
        );
        assert!(matches!(shared.dead_error(), Error::ProtocolError(_)));

        // 2. Server SYN (MC-SMP 3.3.3.1), unknown SID (3.1.5.1), bad SEQNUM (3.1.5.1.1).
        let bad_frames = [
            raw_frame(SmpFlags::Syn as u8, 0, 0, INITIAL_SMP_WINDOW, &[]),
            raw_frame(SmpFlags::Data as u8, 99, 1, INITIAL_SMP_WINDOW, b"ghost"),
            raw_frame(SmpFlags::Data as u8, 0, 2, INITIAL_SMP_WINDOW, b"skip-seq"),
        ];
        for frame in bad_frames {
            let (mut s, l) = ScriptedStream::new(false);
            s.reads.push_back(ReadAction::Bytes(frame));
            let sh = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&sh), rx);
            let _entry = open_session(&sh, &tx, INITIAL_SMP_WINDOW);

            assert!(drv.poll_loop(&mut cx).is_ready());
            assert_eq!(l.lock().unwrap().abort_calls, 1);
            assert!(matches!(sh.dead_error(), Error::ProtocolError(_)));
        }
    }

    /// Graceful shutdown charges FIN generation and emission to
    /// `MAX_FRAMES_PER_POLL` on both delimited and plaintext streams, self-wakes
    /// between polls, allows out-of-band abort preemption between polls, and
    /// budgets skipped (unstamped) sessions without issuing empty writes.
    #[tokio::test]
    async fn graceful_shutdown_budgets_fin_generation_and_emission_and_allows_abort() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        for delimits in [true, false] {
            let (stream, log) = ScriptedStream::new(delimits);
            let shared = Arc::new(SmpShared::new());
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

            // Open 20 sessions and drain all 20 SYNs first (3 polls of 8+8+4).
            let _sessions: Vec<_> = (0..20)
                .map(|_| open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW))
                .collect();
            for _ in 0..3 {
                assert!(driver.poll_loop(&mut cx).is_pending());
            }
            assert_eq!(decode_all_frames(&log.lock().unwrap().written).len(), 20);
            {
                let mut guard = log.lock().unwrap();
                guard.writes.clear();
                guard.written.clear();
                guard.flush_calls = 0;
            }

            let (shut_tx, shut_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: shut_tx,
                }
            ));

            // Poll 1: Shutdown cmd (1) + 7 FINs = 8 = MAX_FRAMES_PER_POLL -> Pending + self-wake.
            counter.reset();
            assert!(driver.poll_loop(&mut cx).is_pending());
            assert!(
                counter.count() >= 1,
                "must self-wake when shutdown FINs remain"
            );
            {
                let guard = log.lock().unwrap();
                assert_eq!(guard.shutdown_calls, 0);
                assert_eq!(decode_all_frames(&guard.written).len(), 7);
                assert_eq!(guard.writes.len(), if delimits { 7 } else { 1 });
                assert_eq!(guard.flush_calls, if delimits { 7 } else { 1 });
            }

            // Poll 2: next 8 FINs = MAX_FRAMES_PER_POLL -> Pending + self-wake.
            counter.reset();
            assert!(driver.poll_loop(&mut cx).is_pending());
            assert!(counter.count() >= 1);
            {
                let guard = log.lock().unwrap();
                assert_eq!(guard.shutdown_calls, 0);
                assert_eq!(decode_all_frames(&guard.written).len(), 15);
                assert_eq!(guard.writes.len(), if delimits { 15 } else { 2 });
                assert_eq!(guard.flush_calls, if delimits { 15 } else { 2 });
            }

            // Poll 3: remaining 5 FINs + poll_shutdown -> Ready(()).
            counter.reset();
            assert!(driver.poll_loop(&mut cx).is_ready());
            shut_rx.await.unwrap().unwrap();
            let guard = log.lock().unwrap();
            assert_eq!(guard.shutdown_calls, 1);
            assert_eq!(guard.writes.len(), if delimits { 20 } else { 3 });
            let mut fin_sids: Vec<u16> = decode_all_frames(&guard.written)
                .into_iter()
                .map(|(h, p)| {
                    assert_eq!(h.flags, SmpFlags::Fin);
                    assert!(p.is_empty());
                    h.sid
                })
                .collect();
            fin_sids.sort_unstable();
            assert_eq!(fin_sids, (0..20u16).collect::<Vec<_>>());
        }

        // Out-of-band abort arriving between budgeted shutdown polls preempts
        // remaining FINs and fails the shutdown waiter.
        let (stream_abort, log_abort) = ScriptedStream::new(true);
        let shared_abort = Arc::new(SmpShared::new());
        let (cmd_tx_abort, cmd_rx_abort) = mpsc::unbounded_channel();
        let mut driver_abort = SmpDriver::new(
            Box::new(stream_abort),
            Arc::clone(&shared_abort),
            cmd_rx_abort,
        );
        let _sessions: Vec<_> = (0..12)
            .map(|_| open_session(&shared_abort, &cmd_tx_abort, INITIAL_SMP_WINDOW))
            .collect();
        for _ in 0..2 {
            assert!(driver_abort.poll_loop(&mut cx).is_pending());
        }
        log_abort.lock().unwrap().written.clear();

        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared_abort,
            &cmd_tx_abort,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));
        assert!(driver_abort.poll_loop(&mut cx).is_pending());
        assert_eq!(
            decode_all_frames(&log_abort.lock().unwrap().written).len(),
            7
        );

        shared_abort.request_abort();
        assert!(driver_abort.poll_loop(&mut cx).is_ready());
        assert_eq!(log_abort.lock().unwrap().abort_calls, 1);
        assert_eq!(log_abort.lock().unwrap().shutdown_calls, 0);
        assert_eq!(
            decode_all_frames(&log_abort.lock().unwrap().written).len(),
            7,
            "remaining 5 FINs must not run after out-of-band abort"
        );
        assert!(matches!(
            shut_rx.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP transport connection aborted"
        ));

        // 12 unstamped sessions in graceful shutdown still honor the per-poll
        // budget and never emit empty writes.
        let (stream_skip, log_skip) = ScriptedStream::new(true);
        let shared_skip = Arc::new(SmpShared::new());
        let (cmd_tx_skip, cmd_rx_skip) = mpsc::unbounded_channel();
        let mut driver_skip =
            SmpDriver::new(Box::new(stream_skip), Arc::clone(&shared_skip), cmd_rx_skip);
        let (shut_skip_tx, shut_skip_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared_skip,
            &cmd_tx_skip,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_skip_tx,
            }
        ));
        let _unstamped: Vec<_> = (0..12)
            .map(|_| open_session(&shared_skip, &cmd_tx_skip, INITIAL_SMP_WINDOW))
            .collect();
        counter.reset();
        assert!(driver_skip.poll_loop(&mut cx).is_pending());
        assert!(counter.count() >= 1);
        assert!(log_skip.lock().unwrap().writes.is_empty());
        assert_eq!(log_skip.lock().unwrap().shutdown_calls, 0);

        assert!(driver_skip.poll_loop(&mut cx).is_ready());
        shut_skip_rx.await.unwrap().unwrap();
        assert!(log_skip.lock().unwrap().writes.is_empty());
        assert_eq!(log_skip.lock().unwrap().shutdown_calls, 1);
    }

    /// Graceful shutdown and direct `FIN`/`DATA`/`ACK` commands never emit wire
    /// frames for a session whose `SYN` was never wire-stamped (`MC-SMP 3.1.5.1`).
    #[tokio::test]
    async fn shutdown_and_control_cmds_never_emit_frames_before_syn_is_stamped() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Concurrent open queues SYN behind graceful Shutdown: only SID 0
        // (whose SYN reached the wire) gets a FIN; SID 1 gets neither SYN nor FIN.
        let (stream, log) = ScriptedStream::new(false);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

        let _e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(driver.poll_loop(&mut cx).is_pending());
        log.lock().unwrap().written.clear();

        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));
        // Concurrent open inserts SID 1 into `shared` and queues SYN behind Shutdown.
        let e1 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(!e1.core.lock().unwrap().is_syn_stamped());

        assert!(driver.poll_loop(&mut cx).is_ready());
        shut_rx.await.unwrap().unwrap();
        assert!(!shared.has_queued_cmds());
        let frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(frames.len(), 1, "only SID 0 may receive a shutdown FIN");
        assert_eq!((frames[0].0.flags, frames[0].0.sid), (SmpFlags::Fin, 0));

        // 2. Direct DATA, ACK, and FIN on an unstamped session emit zero wire
        // frames, release DATA credit with ProtocolError, and remove the SID on FIN.
        let (stream2, log2) = ScriptedStream::new(true);
        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream2), Arc::clone(&shared2), cmd_rx2);

        // Register SID 0 in `shared2` without enqueuing SYN.
        let unstamped = shared2
            .open_session_entry(
                SmpRecvWindow::from(INITIAL_SMP_WINDOW),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .unwrap();
        assert!(!unstamped.core.lock().unwrap().is_syn_stamped());

        let rx_data = enqueue_data(&shared2, &cmd_tx2, &unstamped, b"no-syn", None, true).unwrap();
        // Advance high_water_for_recv past last_high_water_for_recv so `stamp_ack_if_needed`
        // would emit an ACK unless `is_syn_stamped()` guards the Ack arm.
        for seq in 1..=2u32 {
            let mut core = unstamped.core.lock().unwrap();
            let hdr = SmpHeader::data(0, 1, seq, INITIAL_SMP_WINDOW).unwrap();
            core.on_recv_data(&hdr, b"x").unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Ack {
                entry: Arc::clone(&unstamped),
            }
        ));
        let (fin_tx, fin_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&unstamped),
                done_tx: fin_tx,
            }
        ));

        assert!(driver2.poll_loop(&mut cx).is_pending());
        assert!(log2.lock().unwrap().writes.is_empty());
        assert!(!shared2.is_dead());
        assert_eq!(unstamped.core.lock().unwrap().reserved_sends(), 0);
        assert!(matches!(
            rx_data.await.unwrap(),
            Err(Error::ProtocolError(msg)) if msg.contains("before SYN")
        ));
        fin_rx.await.unwrap().unwrap();
        assert!(
            shared2.get_session(0).is_none(),
            "FIN on unstamped session removes SID without emitting wire FIN"
        );

        // 3. Direct pre-SYN FIN alone (no preceding failing DATA to mask
        // send-window wakes) wakes both pre-registered reader and send-window
        // waiters while removing the SID without writing wire bytes.
        let unstamped_solo = shared2
            .open_session_entry(
                SmpRecvWindow::from(INITIAL_SMP_WINDOW),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .unwrap();
        let solo_sid = unstamped_solo.sid;
        assert!(!unstamped_solo.core.lock().unwrap().is_syn_stamped());

        let solo_recv_wake = WakeCounter::new();
        unstamped_solo
            .recv_waker
            .register(&Waker::from(Arc::clone(&solo_recv_wake)));
        let solo_send_notified = unstamped_solo.send_window_notify.notified();
        tokio::pin!(solo_send_notified);
        solo_send_notified.as_mut().enable();
        let solo_send_wake = WakeCounter::new();
        let solo_send_waker = Waker::from(Arc::clone(&solo_send_wake));
        let mut solo_send_cx = Context::from_waker(&solo_send_waker);
        assert!(
            solo_send_notified
                .as_mut()
                .poll(&mut solo_send_cx)
                .is_pending()
        );

        let (solo_fin_tx, solo_fin_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&unstamped_solo),
                done_tx: solo_fin_tx,
            }
        ));
        assert!(driver2.poll_loop(&mut cx).is_pending());
        solo_fin_rx.await.unwrap().unwrap();
        assert!(log2.lock().unwrap().writes.is_empty());
        assert!(shared2.get_session(solo_sid).is_none());
        assert!(unstamped_solo.core.lock().unwrap().is_closing());
        assert_eq!(
            solo_recv_wake.count(),
            1,
            "pre-SYN FIN must wake pre-registered reader waiter"
        );
        assert_eq!(
            solo_send_wake.count(),
            1,
            "pre-SYN FIN must wake pre-registered send-window waiter"
        );
        assert!(matches!(
            solo_send_notified.as_mut().poll(&mut solo_send_cx),
            Poll::Ready(())
        ));
    }

    /// Graceful shutdown drains inbound bytes from a backpressured peer while
    /// outbound writes/flushes/shutdown remain pending, honors the per-poll
    /// drain budget, treats peer EOF as half-close, and aborts on read error.
    #[tokio::test]
    async fn graceful_shutdown_drains_backpressured_peer_without_deadlock() {
        // 1. Real backpressured duplex peer: peer writes 2 KiB into a 64-byte
        // duplex before reading client's 512-byte DATA + FIN + EOF.
        let (client_io, mut server_io) = tokio::io::duplex(64);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(Box::new(client_io), Arc::clone(&shared), cmd_rx);
        let handle = tokio::spawn(driver.run());

        let e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let (syn, _) = read_smp_frame(&mut server_io).await;
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, 0));

        let payload = vec![0x5Au8; 512];
        let server_task = tokio::spawn({
            let expected = payload.clone();
            async move {
                use tokio::io::AsyncWriteExt;
                // Fill the client<-server buffer completely before reading client frames.
                server_io.write_all(&[0xCCu8; 2048]).await.unwrap();
                server_io.flush().await.unwrap();
                let (data, got) = read_smp_frame(&mut server_io).await;
                assert_eq!((data.flags, data.sid, data.seqnum), (SmpFlags::Data, 0, 1));
                assert_eq!(got, expected);
                let (fin, fin_payload) = read_smp_frame(&mut server_io).await;
                assert_eq!((fin.flags, fin.sid, fin.seqnum), (SmpFlags::Fin, 0, 1));
                assert!(fin_payload.is_empty());
            }
        });

        let data_rx = enqueue_data(&shared, &cmd_tx, &e0, &payload, None, true).unwrap();
        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            data_rx.await.unwrap().unwrap();
            shut_rx.await.unwrap().unwrap();
            handle.await.unwrap();
            server_task.await.unwrap();
        })
        .await
        .expect("backpressured graceful shutdown must not deadlock");

        // 2. Budgeted shutdown drain (> MAX_FRAMES_PER_POLL reads), Interrupted
        // retry, and peer half-close EOF (does not abort outbound FIN/shutdown).
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // FIN pending on poll 1
            WriteAction::Pending,   // FIN pending on poll 2
            WriteAction::AcceptAll, // FIN completes on poll 3
        ]);
        stream.reads.push_back(ReadAction::Pending); // after SYN
        for i in 0..10u8 {
            if i == 3 {
                stream
                    .reads
                    .push_back(ReadAction::Err(ErrorKind::Interrupted));
            }
            stream.reads.push_back(ReadAction::Bytes(vec![i; 4]));
        }
        stream.reads.push_back(ReadAction::Eof);

        let shared2 = Arc::new(SmpShared::new());
        let (cmd_tx2, cmd_rx2) = mpsc::unbounded_channel();
        let mut driver2 = SmpDriver::new(Box::new(stream), Arc::clone(&shared2), cmd_rx2);
        let _e2 = open_session(&shared2, &cmd_tx2, INITIAL_SMP_WINDOW);
        assert!(driver2.poll_loop(&mut cx).is_pending());

        // Pre-fill rx with unread bytes to confirm shutdown drain discards them too.
        {
            let mut io = driver2.cell.try_lock_io().unwrap();
            reserve_rx(&mut io, 4);
        }

        let (shut2_tx, shut2_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared2,
            &cmd_tx2,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut2_tx,
            }
        ));

        // Poll 1: FIN pending, drains MAX_FRAMES_PER_POLL (8) chunks + 1 Interrupted -> self-wake.
        counter.reset();
        assert!(driver2.poll_loop(&mut cx).is_pending());
        assert!(
            counter.count() >= 1,
            "shutdown read drain must self-wake on budget"
        );
        assert_eq!(log.lock().unwrap().abort_calls, 0);

        // Poll 2: FIN still pending, drains last 2 chunks + peer EOF (half-close, no abort).
        counter.reset();
        assert!(driver2.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().abort_calls, 0);

        // Poll 3: FIN + poll_shutdown finish cleanly with Ok(()).
        assert!(driver2.poll_loop(&mut cx).is_ready());
        shut2_rx.await.unwrap().unwrap();
        assert_eq!(log.lock().unwrap().shutdown_calls, 1);
        assert_eq!(log.lock().unwrap().abort_calls, 0);

        // 3. Read I/O error during shutdown drain fails and aborts shutdown.
        let (mut stream3, log3) = ScriptedStream::new(true);
        stream3.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // FIN pending
        ]);
        stream3.reads.extend([
            ReadAction::Pending, // after SYN
            ReadAction::Err(ErrorKind::ConnectionReset),
        ]);
        let shared3 = Arc::new(SmpShared::new());
        let (cmd_tx3, cmd_rx3) = mpsc::unbounded_channel();
        let mut driver3 = SmpDriver::new(Box::new(stream3), Arc::clone(&shared3), cmd_rx3);
        let _e3 = open_session(&shared3, &cmd_tx3, INITIAL_SMP_WINDOW);
        assert!(driver3.poll_loop(&mut cx).is_pending());

        let (shut3_tx, shut3_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared3,
            &cmd_tx3,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut3_tx,
            }
        ));
        assert!(driver3.poll_loop(&mut cx).is_ready());
        assert_eq!(log3.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            shut3_rx.await.unwrap(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::ConnectionReset
        ));

        // 4. Staged graceful Shutdown behind a pending DATA write OR pending
        // DATA flush enters teardown-read mode so peer half-close EOF does not
        // abort outbound DATA/FIN and FIFO order is preserved.
        for pending_in_flush in [false, true] {
            let (mut s, l) = ScriptedStream::new(true);
            if pending_in_flush {
                s.writes.extend([
                    WriteAction::AcceptAll, // SYN
                    WriteAction::AcceptAll, // DATA 1 writes
                    WriteAction::AcceptAll, // DATA 2 writes
                    WriteAction::AcceptAll, // FIN writes
                ]);
                s.flushes.extend([
                    FlushAction::Ok,      // SYN flush
                    FlushAction::Pending, // DATA 1 flush pending when Shutdown stages + peer EOF
                    FlushAction::Ok,      // DATA 1 flush finishes
                    FlushAction::Ok,      // DATA 2 flush
                    FlushAction::Ok,      // FIN flush
                ]);
            } else {
                s.writes.extend([
                    WriteAction::AcceptAll, // SYN
                    WriteAction::Pending,   // DATA 1 write pending when Shutdown stages + peer EOF
                    WriteAction::AcceptAll, // DATA 1 finishes
                    WriteAction::AcceptAll, // DATA 2 writes
                    WriteAction::AcceptAll, // FIN writes
                ]);
            }
            s.reads.extend([
                ReadAction::Bytes(vec![0x01, 0x02]), // partial pre-buffered bytes before shutdown
                ReadAction::Pending,                 // after SYN
                ReadAction::Eof,                     // peer half-closes while DATA 1 pending
            ]);
            let sh = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&sh), rx);
            let e = open_session(&sh, &tx, INITIAL_SMP_WINDOW);
            assert!(drv.poll_loop(&mut cx).is_pending());
            l.lock().unwrap().written.clear();

            // Queue DATA 1 -> DATA 2 -> graceful Shutdown on a delimited stream so
            // DATA 2 and Shutdown are staged while DATA 1 is pending.
            let d1 = enqueue_data(&sh, &tx, &e, b"first-data", None, true).unwrap();
            let d2 = enqueue_data(&sh, &tx, &e, b"second-data", None, true).unwrap();
            let (stx, srx) = oneshot::channel();
            assert!(send_cmd(
                &sh,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: stx,
                }
            ));

            // Poll 1: DATA 1 pending (Writing or Flushing), Shutdown staged, peer
            // sends EOF -> treated as half-close, NOT fatal!
            assert!(drv.poll_loop(&mut cx).is_pending());
            assert_eq!(l.lock().unwrap().abort_calls, 0);
            assert!(!sh.is_dead());

            // Poll 2: DATA 1, DATA 2, FIN, and poll_shutdown all finish in FIFO order.
            assert!(drv.poll_loop(&mut cx).is_ready());
            d1.await.unwrap().unwrap();
            d2.await.unwrap().unwrap();
            srx.await.unwrap().unwrap();
            let guard = l.lock().unwrap();
            assert_eq!(guard.abort_calls, 0);
            assert_eq!(guard.shutdown_calls, 1);
            let frames = decode_all_frames(&guard.written);
            assert_eq!(frames.len(), 3);
            assert_eq!(
                (
                    frames[0].0.flags,
                    frames[0].0.seqnum,
                    frames[0].1.as_slice()
                ),
                (SmpFlags::Data, 1, b"first-data".as_slice())
            );
            assert_eq!(
                (
                    frames[1].0.flags,
                    frames[1].0.seqnum,
                    frames[1].1.as_slice()
                ),
                (SmpFlags::Data, 2, b"second-data".as_slice())
            );
            assert_eq!((frames[2].0.flags, frames[2].0.seqnum), (SmpFlags::Fin, 2));
        }
    }

    /// Dropping the last command sender during a wedged `Writing` or `Flushing`
    /// state (with empty or non-empty trailing queue) wakes and aborts the driver,
    /// while a staged graceful `Shutdown` still completes and an ungraceful
    /// `Shutdown` preempts immediately.
    #[tokio::test]
    async fn last_sender_drop_during_wedged_write_or_flush_aborts_driver() {
        // 1. Last sender drops during wedged Writing (deadline: None).
        let (mut s1, l1) = ScriptedStream::new(true);
        s1.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA wedged
            WriteAction::Pending,
        ]);
        let sh1 = Arc::new(SmpShared::new());
        let (tx1, rx1) = mpsc::unbounded_channel();
        let drv1 = SmpDriver::new(Box::new(s1), Arc::clone(&sh1), rx1);
        let e1 = open_session(&sh1, &tx1, INITIAL_SMP_WINDOW);
        let done1 = enqueue_data(&sh1, &tx1, &e1, b"wedged-write", None, true).unwrap();
        let h1 = tokio::spawn(drv1.run());
        tokio::task::yield_now().await;
        assert!(!sh1.is_dead());

        drop(tx1);
        tokio::time::timeout(Duration::from_secs(2), h1)
            .await
            .expect("driver must exit when last sender drops during wedged Writing")
            .unwrap();
        assert_eq!(l1.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            done1.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection dropped"
        ));

        // 2. Last sender drops during wedged Flushing (deadline: None).
        let (mut s2, l2) = ScriptedStream::new(true);
        s2.flushes.extend([
            FlushAction::Ok,      // SYN flush
            FlushAction::Pending, // DATA flush wedged
            FlushAction::Pending,
        ]);
        let sh2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&sh2), rx2);
        let e2 = open_session(&sh2, &tx2, INITIAL_SMP_WINDOW);
        let done2 = enqueue_data(&sh2, &tx2, &e2, b"wedged-flush", None, true).unwrap();
        let h2 = tokio::spawn(drv2.run());
        tokio::task::yield_now().await;
        assert!(!sh2.is_dead());

        drop(tx2);
        tokio::time::timeout(Duration::from_secs(2), h2)
            .await
            .expect("driver must exit when last sender drops during wedged Flushing")
            .unwrap();
        assert_eq!(l2.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            done2.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection dropped"
        ));

        // 3. Trailing DATA queued while Writing is wedged, then last sender drops:
        // staged command is drained, its SendCreditGuard released, both waiters fail.
        let (mut s3, l3) = ScriptedStream::new(true);
        s3.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA 1 wedged
            WriteAction::Pending,
        ]);
        let sh3 = Arc::new(SmpShared::new());
        let (tx3, rx3) = mpsc::unbounded_channel();
        let drv3 = SmpDriver::new(Box::new(s3), Arc::clone(&sh3), rx3);
        let e3 = open_session(&sh3, &tx3, INITIAL_SMP_WINDOW);
        let done3a = enqueue_data(&sh3, &tx3, &e3, b"first", None, true).unwrap();
        let done3b = enqueue_data(&sh3, &tx3, &e3, b"second-staged", None, true).unwrap();
        let h3 = tokio::spawn(drv3.run());
        tokio::task::yield_now().await;

        drop(tx3);
        tokio::time::timeout(Duration::from_secs(2), h3)
            .await
            .expect("driver must exit when last sender drops with staged commands")
            .unwrap();
        assert_eq!(l3.lock().unwrap().abort_calls, 1);
        assert_eq!(e3.core.lock().unwrap().reserved_sends(), 0);
        assert!(!sh3.has_queued_cmds());
        for res in [done3a.await.unwrap(), done3b.await.unwrap()] {
            assert!(
                matches!(&res, Err(Error::ConnectionClosed(m)) if m == "SMP connection dropped"),
                "{res:?}"
            );
        }

        // 4. Staged graceful Shutdown + immediate sender drop completes gracefully;
        // ungraceful Shutdown preempts a wedged write; >8 staged commands preserve FIFO order.
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let (mut s4, l4) = ScriptedStream::new(true);
        s4.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA pending on poll 1
            WriteAction::AcceptAll, // DATA finishes on poll 2
            WriteAction::AcceptAll, // shutdown FIN
        ]);
        let sh4 = Arc::new(SmpShared::new());
        let (tx4, rx4) = mpsc::unbounded_channel();
        let mut drv4 = SmpDriver::new(Box::new(s4), Arc::clone(&sh4), rx4);
        let e4 = open_session(&sh4, &tx4, INITIAL_SMP_WINDOW);
        let done4 = enqueue_data(&sh4, &tx4, &e4, b"finish-me", None, true).unwrap();
        let (shut4_tx, shut4_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh4,
            &tx4,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut4_tx,
            }
        ));
        drop(tx4);
        // Poll 1: DATA pending, graceful Shutdown staged, cmd_rx closed -> stays Pending.
        assert!(drv4.poll_loop(&mut cx).is_pending());
        assert_eq!(l4.lock().unwrap().abort_calls, 0);
        // Poll 2: DATA finishes, staged graceful Shutdown runs and succeeds.
        assert!(drv4.poll_loop(&mut cx).is_ready());
        done4.await.unwrap().unwrap();
        shut4_rx.await.unwrap().unwrap();
        assert_eq!(l4.lock().unwrap().shutdown_calls, 1);

        // 5. Ungraceful Shutdown preempts a wedged write immediately.
        let (mut s5, l5) = ScriptedStream::new(true);
        s5.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // DATA wedged
        ]);
        let sh5 = Arc::new(SmpShared::new());
        let (tx5, rx5) = mpsc::unbounded_channel();
        let mut drv5 = SmpDriver::new(Box::new(s5), Arc::clone(&sh5), rx5);
        let e5 = open_session(&sh5, &tx5, INITIAL_SMP_WINDOW);
        let done5 = enqueue_data(&sh5, &tx5, &e5, b"wedged", None, true).unwrap();
        let (shut5_tx, shut5_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh5,
            &tx5,
            SmpDriverCmd::Shutdown {
                graceful: false,
                done_tx: shut5_tx,
            }
        ));
        assert!(drv5.poll_loop(&mut cx).is_ready());
        assert_eq!(l5.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            done5.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
        ));
        assert!(matches!(
            shut5_rx.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
        ));

        // 6. Staging > MAX_FRAMES_PER_POLL commands during a pending write self-wakes
        // and replays all commands in exact FIFO SID order once the write finishes.
        let (mut s6, l6) = ScriptedStream::new(true);
        s6.writes.extend([
            WriteAction::Pending, // SYN 0 pending on poll 1
            WriteAction::Pending, // SYN 0 pending on poll 2
        ]);
        let sh6 = Arc::new(SmpShared::new());
        let (tx6, rx6) = mpsc::unbounded_channel();
        let mut drv6 = SmpDriver::new(Box::new(s6), Arc::clone(&sh6), rx6);
        let _sids: Vec<_> = (0..11)
            .map(|_| open_session(&sh6, &tx6, INITIAL_SMP_WINDOW))
            .collect();
        counter.reset();
        assert!(drv6.poll_loop(&mut cx).is_pending());
        assert!(counter.count() >= 1, "staging >8 commands must self-wake");
        assert!(drv6.poll_loop(&mut cx).is_pending());
        // Poll 3 & 4 drain SYN 0 + all 10 staged SYNs in strict FIFO order.
        assert!(drv6.poll_loop(&mut cx).is_pending());
        assert!(drv6.poll_loop(&mut cx).is_pending());
        let syn_sids: Vec<u16> = decode_all_frames(&l6.lock().unwrap().written)
            .into_iter()
            .map(|(h, _)| h.sid)
            .collect();
        assert_eq!(syn_sids, (0..11u16).collect::<Vec<_>>());
    }

    /// A duplicate `FIN` coalesced in the same plaintext batch as the first `FIN`
    /// waits for that batch's flush (never succeeding prematurely while `Pending`)
    /// and receives the exact write/flush error on failure, while a post-flush
    /// duplicate `FIN` still resolves `Ok(())` immediately.
    #[tokio::test]
    async fn coalesced_duplicate_fin_waits_for_batch_flush_and_propagates_errors() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Coalesced duplicate FIN waits across Pending write & Pending flush,
        // then succeeds on flush; a later duplicate FIN behind a Pending DATA for
        // a sibling session succeeds immediately.
        let (mut stream, log) = ScriptedStream::new(false);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN 0 + SYN 1
            WriteAction::Pending,   // coalesced FIN batch pending write
            WriteAction::AcceptAll, // coalesced FIN batch writes
            WriteAction::Pending,   // later DATA for SID 1 pending write
        ]);
        stream.flushes.extend([
            FlushAction::Ok,      // SYN batch flush
            FlushAction::Pending, // coalesced FIN batch pending flush
            FlushAction::Ok,      // coalesced FIN batch flushes
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let e0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let e1 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(driver.poll_loop(&mut cx).is_pending());
        log.lock().unwrap().written.clear();

        let (fin1_tx, mut fin1_rx) = oneshot::channel();
        let (fin2_tx, mut fin2_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin1_tx,
            }
        ));
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin2_tx,
            }
        ));

        // Poll 1: Writing Pending -> neither FIN waiter may resolve yet.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(fin1_rx.try_recv().is_err());
        assert!(fin2_rx.try_recv().is_err());

        // Poll 2: Writing done, Flushing Pending -> still neither waiter resolves.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(fin1_rx.try_recv().is_err());
        assert!(fin2_rx.try_recv().is_err());

        // Poll 3: Flush Ok -> both FIN waiters resolve Ok(()), only 1 FIN written.
        assert!(driver.poll_loop(&mut cx).is_pending());
        fin1_rx.try_recv().unwrap().unwrap();
        fin2_rx.try_recv().unwrap().unwrap();
        let frames = decode_all_frames(&log.lock().unwrap().written);
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].0.flags, frames[0].0.sid), (SmpFlags::Fin, 0));

        // Post-flush duplicate FIN coalesced behind a Pending DATA for SID 1
        // resolves Ok(()) immediately (no FIN for SID 0 is outstanding).
        let mut data1_rx = enqueue_data(&shared, &cmd_tx, &e1, b"pending", None, true).unwrap();
        let (fin3_tx, mut fin3_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin3_tx,
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(data1_rx.try_recv().is_err());
        fin3_rx.try_recv().unwrap().unwrap();

        // 2. Write error on coalesced duplicate FIN fails BOTH waiters.
        let (mut s2, _) = ScriptedStream::new(false);
        s2.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Err(ErrorKind::BrokenPipe),
        ]);
        let sh2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let mut drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&sh2), rx2);
        let e2 = open_session(&sh2, &tx2, INITIAL_SMP_WINDOW);
        assert!(drv2.poll_loop(&mut cx).is_pending());

        let (f2a_tx, f2a_rx) = oneshot::channel();
        let (f2b_tx, f2b_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e2),
                done_tx: f2a_tx,
            }
        ));
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e2),
                done_tx: f2b_tx,
            }
        ));
        assert!(drv2.poll_loop(&mut cx).is_ready());
        for res in [f2a_rx.await.unwrap(), f2b_rx.await.unwrap()] {
            assert!(
                matches!(&res, Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe),
                "{res:?}"
            );
        }

        // 3. Flush error on coalesced duplicate FIN fails BOTH waiters (also
        // testing FIN as a non-first frame in a batch behind DATA).
        let (mut s3, _) = ScriptedStream::new(false);
        s3.flushes.extend([
            FlushAction::Ok, // SYN flush
            FlushAction::Err(ErrorKind::ConnectionReset),
        ]);
        let sh3 = Arc::new(SmpShared::new());
        let (tx3, rx3) = mpsc::unbounded_channel();
        let mut drv3 = SmpDriver::new(Box::new(s3), Arc::clone(&sh3), rx3);
        let e3 = open_session(&sh3, &tx3, INITIAL_SMP_WINDOW);
        assert!(drv3.poll_loop(&mut cx).is_pending());

        let d3_rx = enqueue_data(&sh3, &tx3, &e3, b"tail", None, true).unwrap();
        let (f3a_tx, f3a_rx) = oneshot::channel();
        let (f3b_tx, f3b_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh3,
            &tx3,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e3),
                done_tx: f3a_tx,
            }
        ));
        assert!(send_cmd(
            &sh3,
            &tx3,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e3),
                done_tx: f3b_tx,
            }
        ));
        assert!(drv3.poll_loop(&mut cx).is_ready());
        for res in [
            d3_rx.await.unwrap(),
            f3a_rx.await.unwrap(),
            f3b_rx.await.unwrap(),
        ] {
            assert!(
                matches!(&res, Err(Error::Io(e)) if e.kind() == ErrorKind::ConnectionReset),
                "{res:?}"
            );
        }
    }

    /// Graceful `Shutdown` queued past `MAX_FRAMES_PER_POLL` (both behind
    /// ready commands and behind a pending write) survives peer half-close EOF
    /// across command-budget boundaries, while a >8-command queue *without*
    /// graceful `Shutdown` still reports peer EOF once `cmd_rx` is inspected.
    #[tokio::test]
    async fn graceful_shutdown_past_command_budget_survives_peer_eof_and_non_shutdown_reports_eof()
    {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. 9 SYNs + graceful Shutdown (cmd #10 > MAX_FRAMES_PER_POLL = 8) on a
        // delimited stream where peer half-closes during Poll 1.
        let (mut s1, l1) = ScriptedStream::new(true);
        s1.reads.push_back(ReadAction::Eof);
        let sh1 = Arc::new(SmpShared::new());
        let (tx1, rx1) = mpsc::unbounded_channel();
        let mut drv1 = SmpDriver::new(Box::new(s1), Arc::clone(&sh1), rx1);
        let _sids1: Vec<_> = (0..9)
            .map(|_| open_session(&sh1, &tx1, INITIAL_SMP_WINDOW))
            .collect();
        let (shut1_tx, shut1_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh1,
            &tx1,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut1_tx,
            }
        ));

        // Poll 1: writes 8 SYNs (budget), poll_reads observes EOF while Shutdown is
        // still in cmd_rx -> defers EOF and self-wakes without aborting.
        counter.reset();
        assert!(drv1.poll_loop(&mut cx).is_pending());
        assert!(counter.count() >= 1);
        assert_eq!(l1.lock().unwrap().abort_calls, 0);
        assert!(!sh1.is_dead());

        // Remaining polls finish SYN #9, emit all 9 FINs across budget polls, and
        // complete poll_shutdown cleanly with Ok(()).
        for _ in 0..4 {
            if drv1.poll_loop(&mut cx).is_ready() {
                break;
            }
        }
        shut1_rx.await.unwrap().unwrap();
        assert_eq!(l1.lock().unwrap().abort_calls, 0);
        assert_eq!(l1.lock().unwrap().shutdown_calls, 1);
        let frames1 = decode_all_frames(&l1.lock().unwrap().written);
        assert_eq!(
            frames1
                .iter()
                .filter(|(h, _)| h.flags == SmpFlags::Syn)
                .count(),
            9
        );
        assert_eq!(
            frames1
                .iter()
                .filter(|(h, _)| h.flags == SmpFlags::Fin)
                .count(),
            9
        );

        // 2. Pending write + 9 trailing SYNs + graceful Shutdown (cmd #11) + peer EOF
        // on Poll 1 (while Shutdown is still past poll_cmd_closure's 8-cmd budget).
        let (mut s2, l2) = ScriptedStream::new(true);
        s2.writes.extend([
            WriteAction::Pending, // SYN 0 pending on poll 1
            WriteAction::Pending, // SYN 0 pending on poll 2 (Shutdown stages here)
            WriteAction::AcceptAll,
        ]);
        s2.reads.push_back(ReadAction::Eof);
        let sh2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let mut drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&sh2), rx2);
        let _sids2: Vec<_> = (0..10)
            .map(|_| open_session(&sh2, &tx2, INITIAL_SMP_WINDOW))
            .collect();
        let (shut2_tx, shut2_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut2_tx,
            }
        ));

        // Poll 1: SYN 0 pending, stages 8 SYNs, EOF deferred while Shutdown remains in cmd_rx.
        assert!(drv2.poll_loop(&mut cx).is_pending());
        assert_eq!(l2.lock().unwrap().abort_calls, 0);
        // Poll 2: SYN 0 pending, stages SYN 9 + Shutdown -> teardown-read mode sees peer_read_eof.
        assert!(drv2.poll_loop(&mut cx).is_pending());
        assert_eq!(l2.lock().unwrap().abort_calls, 0);
        // Finish all writes, FINs, and shutdown cleanly.
        for _ in 0..8 {
            if drv2.poll_loop(&mut cx).is_ready() {
                break;
            }
        }
        shut2_rx.await.unwrap().unwrap();
        assert_eq!(l2.lock().unwrap().abort_calls, 0);
        assert_eq!(l2.lock().unwrap().shutdown_calls, 1);

        // 3. Control: >8 queued commands *without* graceful Shutdown still fail
        // with ConnectionClosed once cmd_rx has been inspected.
        let (mut s3, l3) = ScriptedStream::new(true);
        s3.reads.push_back(ReadAction::Eof);
        let sh3 = Arc::new(SmpShared::new());
        let (tx3, rx3) = mpsc::unbounded_channel();
        let mut drv3 = SmpDriver::new(Box::new(s3), Arc::clone(&sh3), rx3);
        let _sids3: Vec<_> = (0..18)
            .map(|_| open_session(&sh3, &tx3, INITIAL_SMP_WINDOW))
            .collect();
        // Poll 1 (8 SYNs, 10 left -> EOF deferred), Poll 2 (8 SYNs, 2 left -> still deferred),
        // Poll 3 (last 2 SYNs, cmd_rx empty -> EOF fires!).
        assert!(drv3.poll_loop(&mut cx).is_pending());
        assert!(drv3.poll_loop(&mut cx).is_pending());
        assert!(drv3.poll_loop(&mut cx).is_ready());
        assert_eq!(l3.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            sh3.dead_error(),
            Error::ConnectionClosed(m) if m == "Connection closed by server while reading SMP header"
        ));
    }

    /// Partial reads (1 byte per `poll_read`), repeated `Interrupted` errors, and
    /// partial writes (1 byte per `poll_write`) each yield after
    /// `MAX_FRAMES_PER_POLL` operations and self-wake rather than monopolizing
    /// one poll while holding `SmpReadCell`.
    #[tokio::test(start_paused = true)]
    async fn partial_read_and_write_ops_yield_at_per_poll_budget_and_self_wake() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. 1-byte-at-a-time partial reads for a 20-byte DATA frame (header 16 + 4 payload)
        // plus Interrupted: each poll executes at most MAX_FRAMES_PER_POLL (8) read ops.
        let frame = raw_frame(SmpFlags::Data as u8, 0, 1, INITIAL_SMP_WINDOW, b"slow");
        let (mut s_read, l_read) = ScriptedStream::new(false);
        s_read.reads.push_back(ReadAction::Pending); // after SYN
        for (idx, &byte) in frame.iter().enumerate() {
            if idx == 2 {
                s_read
                    .reads
                    .push_back(ReadAction::Err(ErrorKind::Interrupted));
            }
            s_read.reads.push_back(ReadAction::Bytes(vec![byte]));
        }
        s_read.reads.push_back(ReadAction::Pending);

        let sh_r = Arc::new(SmpShared::new());
        let (tx_r, rx_r) = mpsc::unbounded_channel();
        let mut drv_r = SmpDriver::new(Box::new(s_read), Arc::clone(&sh_r), rx_r);
        let e_r = open_session(&sh_r, &tx_r, INITIAL_SMP_WINDOW);
        assert!(drv_r.poll_loop(&mut cx).is_pending());
        assert_eq!(l_read.lock().unwrap().read_polls, 1);

        // Poll 1: exactly 8 read ops (7 bytes + 1 Interrupted), self-wakes, frame incomplete.
        counter.reset();
        assert!(drv_r.poll_loop(&mut cx).is_pending());
        assert_eq!(l_read.lock().unwrap().read_polls, 1 + MAX_FRAMES_PER_POLL);
        assert!(counter.count() >= 1);
        assert!(!e_r.core.lock().unwrap().has_recv_data());

        // Poll 2: next 8 read ops (total 15 bytes), self-wakes, still incomplete.
        counter.reset();
        assert!(drv_r.poll_loop(&mut cx).is_pending());
        assert_eq!(
            l_read.lock().unwrap().read_polls,
            1 + 2 * MAX_FRAMES_PER_POLL
        );
        assert!(counter.count() >= 1);
        assert!(!e_r.core.lock().unwrap().has_recv_data());

        // Poll 3: remaining 5 bytes complete the frame, dispatches it, then hits Pending.
        counter.reset();
        assert!(drv_r.poll_loop(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        let (payload, _) = e_r
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .expect("reassembled slow frame");
        assert_eq!(payload.as_ref(), b"slow");

        // 2. 1-byte-at-a-time partial writes for a 20-byte DATA frame: each poll
        // executes at most MAX_FRAMES_PER_POLL (8) write ops without flushing early.
        let (mut s_write, l_write) = ScriptedStream::new(true);
        s_write.writes.push_back(WriteAction::AcceptAll); // SYN
        for _ in 0..20 {
            s_write.writes.push_back(WriteAction::Accept(1));
        }
        let sh_w = Arc::new(SmpShared::new());
        let (tx_w, rx_w) = mpsc::unbounded_channel();
        let mut drv_w = SmpDriver::new(Box::new(s_write), Arc::clone(&sh_w), rx_w);
        let e_w = open_session(&sh_w, &tx_w, INITIAL_SMP_WINDOW);
        assert!(drv_w.poll_loop(&mut cx).is_pending());
        {
            let mut g = l_write.lock().unwrap();
            g.writes.clear();
            g.written.clear();
            g.flush_calls = 0;
        }

        let mut done_w = enqueue_data(&sh_w, &tx_w, &e_w, b"drip", None, true).unwrap();

        // Poll 1: 8 x 1-byte writes, 0 flushes, self-wakes.
        counter.reset();
        assert!(drv_w.poll_loop(&mut cx).is_pending());
        assert_eq!(l_write.lock().unwrap().writes.len(), MAX_FRAMES_PER_POLL);
        assert_eq!(l_write.lock().unwrap().flush_calls, 0);
        assert!(counter.count() >= 1);
        assert!(done_w.try_recv().is_err());

        // Poll 2: next 8 x 1-byte writes (16 total), 0 flushes, self-wakes.
        counter.reset();
        assert!(drv_w.poll_loop(&mut cx).is_pending());
        assert_eq!(
            l_write.lock().unwrap().writes.len(),
            2 * MAX_FRAMES_PER_POLL
        );
        assert_eq!(l_write.lock().unwrap().flush_calls, 0);
        assert!(counter.count() >= 1);

        // Poll 3: final 4 x 1-byte writes + flush -> completes cleanly.
        counter.reset();
        assert!(drv_w.poll_loop(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        done_w.try_recv().unwrap().unwrap();
        {
            let g = l_write.lock().unwrap();
            assert!(!g.flushed_during_pending_write);
            assert_eq!(g.writes.len(), 20);
            assert_eq!(g.flush_calls, 1);
            assert_eq!(decode_all_frames(&g.written)[0].1, b"drip");
        }

        // 3. Multiple consecutive frames share ONE per-poll `write_ops` budget
        // (4 x 20-byte DATA frames accepting 4 bytes per write = 5 writes/frame;
        // 20 total writes must span 3 polls of 8 + 8 + 4, never all 20 in one poll).
        let (mut s_multi, l_multi) = ScriptedStream::new(true);
        s_multi.writes.push_back(WriteAction::AcceptAll); // SYN
        for _ in 0..20 {
            s_multi.writes.push_back(WriteAction::Accept(4));
        }
        let sh_m = Arc::new(SmpShared::new());
        let (tx_m, rx_m) = mpsc::unbounded_channel();
        let mut drv_m = SmpDriver::new(Box::new(s_multi), Arc::clone(&sh_m), rx_m);
        let e_m = open_session(&sh_m, &tx_m, INITIAL_SMP_WINDOW);
        assert!(drv_m.poll_loop(&mut cx).is_pending());
        {
            let mut g = l_multi.lock().unwrap();
            g.writes.clear();
            g.written.clear();
            g.flush_calls = 0;
        }
        let mut rxs: Vec<_> = (0..4u8)
            .map(|i| enqueue_data(&sh_m, &tx_m, &e_m, &[0x30 + i; 4], None, true).unwrap())
            .collect();

        // Poll 1: Frame 1 (5 writes + flush) + 3 writes of Frame 2 = 8 writes total.
        counter.reset();
        assert!(drv_m.poll_loop(&mut cx).is_pending());
        assert_eq!(l_multi.lock().unwrap().writes.len(), MAX_FRAMES_PER_POLL);
        assert_eq!(l_multi.lock().unwrap().flush_calls, 1);
        assert!(counter.count() >= 1);
        rxs[0].try_recv().unwrap().unwrap();
        assert!(rxs[1].try_recv().is_err());

        // Poll 2: Frame 2 tail (2 writes + flush) + Frame 3 (5 writes + flush) + 1 write of Frame 4 = 16 writes total.
        counter.reset();
        assert!(drv_m.poll_loop(&mut cx).is_pending());
        assert_eq!(
            l_multi.lock().unwrap().writes.len(),
            2 * MAX_FRAMES_PER_POLL
        );
        assert_eq!(l_multi.lock().unwrap().flush_calls, 3);
        assert!(counter.count() >= 1);
        rxs[1].try_recv().unwrap().unwrap();
        rxs[2].try_recv().unwrap().unwrap();
        assert!(rxs[3].try_recv().is_err());

        // Poll 3: Frame 4 tail (4 writes + flush) = 20 writes total.
        counter.reset();
        assert!(drv_m.poll_loop(&mut cx).is_pending());
        assert_eq!(counter.count(), 0);
        rxs[3].try_recv().unwrap().unwrap();
        assert_eq!(l_multi.lock().unwrap().writes.len(), 20);
        assert_eq!(l_multi.lock().unwrap().flush_calls, 4);

        // 4. Exact-boundary Idle check: 2 x 20-byte frames accepting 5 bytes/write
        // = 4 writes/frame (8 writes total) + Frame 3 queued -> Poll 1 yields at Idle
        // without prematurely stamping Frame 3 (reserved_sends stays 1).
        let (mut s_exact, l_exact) = ScriptedStream::new(true);
        s_exact.writes.push_back(WriteAction::AcceptAll); // SYN
        for _ in 0..12 {
            s_exact.writes.push_back(WriteAction::Accept(5));
        }
        let sh_e = Arc::new(SmpShared::new());
        let (tx_e, rx_e) = mpsc::unbounded_channel();
        let mut drv_e = SmpDriver::new(Box::new(s_exact), Arc::clone(&sh_e), rx_e);
        let e_e = open_session(&sh_e, &tx_e, INITIAL_SMP_WINDOW);
        assert!(drv_e.poll_loop(&mut cx).is_pending());
        l_exact.lock().unwrap().writes.clear();
        let mut erxs: Vec<_> = (0..3u8)
            .map(|i| enqueue_data(&sh_e, &tx_e, &e_e, &[0x40 + i; 4], None, true).unwrap())
            .collect();

        counter.reset();
        assert!(drv_e.poll_loop(&mut cx).is_pending());
        assert_eq!(l_exact.lock().unwrap().writes.len(), MAX_FRAMES_PER_POLL);
        assert!(counter.count() >= 1);
        erxs[0].try_recv().unwrap().unwrap();
        erxs[1].try_recv().unwrap().unwrap();
        assert_eq!(
            e_e.core.lock().unwrap().reserved_sends(),
            1,
            "Frame 3 must not be stamped until next poll once write_ops hits budget"
        );
        assert!(drv_e.poll_loop(&mut cx).is_pending());
        erxs[2].try_recv().unwrap().unwrap();
        assert_eq!(e_e.core.lock().unwrap().reserved_sends(), 0);

        // 5. Expired-deadline immediately-ready partial writes hitting
        // `BudgetReached` must NOT trip the write-stall watchdog; a subsequent
        // actual `Poll::Pending` with an expired deadline DOES trip it.
        // Advance paused time so Tokio's timer wheel is deterministically past
        // `expired` before synchronous `poll_loop` calls reset `stall_sleep`.
        let expired = Instant::now();
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(Instant::now() > expired);
        let (mut s_exp, l_exp) = ScriptedStream::new(true);
        s_exp.writes.push_back(WriteAction::AcceptAll); // SYN
        for _ in 0..20 {
            s_exp.writes.push_back(WriteAction::Accept(1));
        }
        let sh_exp = Arc::new(SmpShared::new());
        let (tx_exp, rx_exp) = mpsc::unbounded_channel();
        let mut drv_exp = SmpDriver::new(Box::new(s_exp), Arc::clone(&sh_exp), rx_exp);
        let e_exp = open_session(&sh_exp, &tx_exp, INITIAL_SMP_WINDOW);
        assert!(drv_exp.poll_loop(&mut cx).is_pending());
        l_exp.lock().unwrap().writes.clear();

        let mut done_exp =
            enqueue_data(&sh_exp, &tx_exp, &e_exp, b"fast", Some(expired), true).unwrap();
        // Polls 1 & 2 yield on `BudgetReached` with zero aborts despite expired deadline.
        assert!(drv_exp.poll_loop(&mut cx).is_pending());
        assert_eq!(l_exp.lock().unwrap().abort_calls, 0);
        assert!(!sh_exp.is_dead());
        assert!(drv_exp.poll_loop(&mut cx).is_pending());
        assert_eq!(l_exp.lock().unwrap().abort_calls, 0);
        assert!(!sh_exp.is_dead());
        // Poll 3 finishes the frame cleanly.
        assert!(drv_exp.poll_loop(&mut cx).is_pending());
        done_exp.try_recv().unwrap().unwrap();
        assert_eq!(l_exp.lock().unwrap().abort_calls, 0);

        // Control: 8 immediately-ready 1-byte writes (BudgetReached, no abort)
        // followed by a real Pending on Poll 2 -> watchdog aborts on Poll 2.
        let (mut s_stall, l_stall) = ScriptedStream::new(true);
        s_stall.writes.push_back(WriteAction::AcceptAll); // SYN
        for _ in 0..MAX_FRAMES_PER_POLL {
            s_stall.writes.push_back(WriteAction::Accept(1));
        }
        s_stall.writes.push_back(WriteAction::Pending);
        let sh_stall = Arc::new(SmpShared::new());
        let (tx_stall, rx_stall) = mpsc::unbounded_channel();
        let mut drv_stall = SmpDriver::new(Box::new(s_stall), Arc::clone(&sh_stall), rx_stall);
        let e_stall = open_session(&sh_stall, &tx_stall, INITIAL_SMP_WINDOW);
        assert!(drv_stall.poll_loop(&mut cx).is_pending());

        let done_stall =
            enqueue_data(&sh_stall, &tx_stall, &e_stall, b"hang", Some(expired), true).unwrap();
        assert!(drv_stall.poll_loop(&mut cx).is_pending());
        assert_eq!(l_stall.lock().unwrap().abort_calls, 0);
        assert!(drv_stall.poll_loop(&mut cx).is_ready());
        assert_eq!(l_stall.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            done_stall.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m.contains("stalled past its deadline")
        ));
    }

    /// Reusing a numeric SID never lets a stale unstamped `FIN` evict the new
    /// session or lets a stale session's duplicate `FIN` inherit the new
    /// session's batch write/flush error; and continuous non-shutdown traffic
    /// queued after peer EOF cannot defer EOF past the initial `cmd_rx` snapshot.
    #[tokio::test]
    async fn sid_reuse_preserves_session_identity_and_eof_grace_is_bounded() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Duplicate unstamped FIN for stale Session A (SID 0) must NOT evict
        // Session B that now owns recycled SID 0.
        let (s1, _) = ScriptedStream::new(true);
        let sh1 = Arc::new(SmpShared::new());
        let (tx1, rx1) = mpsc::unbounded_channel();
        let mut drv1 = SmpDriver::new(Box::new(s1), Arc::clone(&sh1), rx1);

        let stale_a = sh1
            .open_session_entry(
                SmpRecvWindow::from(INITIAL_SMP_WINDOW),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .unwrap();
        assert_eq!(stale_a.sid, 0);
        let (fa1_tx, fa1_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh1,
            &tx1,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&stale_a),
                done_tx: fa1_tx,
            }
        ));
        assert!(drv1.poll_loop(&mut cx).is_pending());
        fa1_rx.await.unwrap().unwrap();
        assert!(sh1.get_session(0).is_none());

        // A new driver/table now assigns SID 0 to live Session B; delivering a
        // duplicate unstamped FIN for `stale_a` (same numeric sid == 0, different
        // Arc instance) must NOT evict `live_b`.
        let (mut s1b, _) = ScriptedStream::new(true);
        s1b.reads.extend([
            ReadAction::Pending, // after Session B SYN
            ReadAction::Bytes(raw_frame(
                SmpFlags::Data as u8,
                0,
                1,
                INITIAL_SMP_WINDOW,
                b"for-session-b",
            )),
            ReadAction::Pending,
        ]);
        let sh1b = Arc::new(SmpShared::new());
        let (tx1b, rx1b) = mpsc::unbounded_channel();
        let mut drv1b = SmpDriver::new(Box::new(s1b), Arc::clone(&sh1b), rx1b);
        let live_b = open_session(&sh1b, &tx1b, INITIAL_SMP_WINDOW);
        assert_eq!(live_b.sid, 0);
        assert!(drv1b.poll_loop(&mut cx).is_pending());

        // Now deliver a duplicate unstamped FIN for `stale_a` (same numeric sid == 0,
        // different Arc instance): must NOT evict `live_b`!
        let (fa2_tx, fa2_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh1b,
            &tx1b,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&stale_a),
                done_tx: fa2_tx,
            }
        ));
        assert!(drv1b.poll_loop(&mut cx).is_pending());
        fa2_rx.await.unwrap().unwrap();
        assert!(
            !sh1b.is_dead(),
            "stale unstamped FIN must not evict live SID 0"
        );
        assert!(Arc::ptr_eq(
            &sh1b.get_session(0).expect("live_b still registered"),
            &live_b
        ));
        let (got, _) = live_b
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .expect("live_b received DATA");
        assert_eq!(got.as_ref(), b"for-session-b");

        // 2. Coalesced plaintext batch with `live_b` (SID 0) stamping its FIN
        // followed by a duplicate FIN for an already-Closed `stale_closed` (ALSO
        // SID 0, different Arc instance) on a failing write: `stale_closed`'s
        // duplicate FIN resolves `Ok(())` immediately and does NOT inherit
        // `live_b`'s BrokenPipe write error!
        let (mut s2, _) = ScriptedStream::new(false);
        s2.writes.extend([
            WriteAction::AcceptAll, // live_b SYN
            WriteAction::Err(ErrorKind::BrokenPipe),
        ]);
        let sh2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let mut drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&sh2), rx2);
        let live2 = open_session(&sh2, &tx2, INITIAL_SMP_WINDOW);
        assert_eq!(live2.sid, 0);
        assert!(drv2.poll_loop(&mut cx).is_pending());

        // Construct `stale_closed` with same numeric SID 0, already SYN-stamped & FinSent.
        let stale_closed = Arc::new(SmpSessionEntry::new(
            0,
            SmpRecvWindow::from(INITIAL_SMP_WINDOW),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ));
        {
            let mut core = stale_closed.core.lock().unwrap();
            let _ = core.stamp_syn();
            let _ = core.stamp_fin();
            assert_eq!(core.state(), SmpSessionState::FinSent);
        }

        let (live_fin_tx, live_fin_rx) = oneshot::channel();
        let (stale_fin_tx, stale_fin_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&live2),
                done_tx: live_fin_tx,
            }
        ));
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&stale_closed),
                done_tx: stale_fin_tx,
            }
        ));
        assert!(drv2.poll_loop(&mut cx).is_ready());
        assert!(matches!(
            live_fin_rx.await.unwrap(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe
        ));
        stale_fin_rx
            .await
            .unwrap()
            .expect("stale SID 0 duplicate FIN must not inherit live SID 0 batch error");

        // 3. Bounded `eof_grace_cmds`: continuous non-shutdown traffic queued
        // after peer EOF cannot defer EOF indefinitely past the initial snapshot.
        let (mut s3, l3) = ScriptedStream::new(true);
        s3.reads.push_back(ReadAction::Eof);
        let sh3 = Arc::new(SmpShared::new());
        let (tx3, rx3) = mpsc::unbounded_channel();
        let mut drv3 = SmpDriver::new(Box::new(s3), Arc::clone(&sh3), rx3);
        let _initial: Vec<_> = (0..10)
            .map(|_| open_session(&sh3, &tx3, INITIAL_SMP_WINDOW))
            .collect();
        // Poll 1: writes 8 SYNs, observes EOF with `eof_grace_cmds = 2` (SYNs 8..10).
        assert!(drv3.poll_loop(&mut cx).is_pending());
        assert_eq!(l3.lock().unwrap().abort_calls, 0);

        // Post-EOF `FIN` commands are now rejected immediately under `cmd_gate`
        // once `FLAG_PEER_EOF_OBSERVED` published atomically with `cmd_rx.len()`!
        for entry in &_initial {
            assert!(
                !send_cmd(
                    &sh3,
                    &tx3,
                    SmpDriverCmd::Fin {
                        entry: Arc::clone(entry),
                        done_tx: oneshot::channel().0,
                    }
                ),
                "post-EOF FIN must be rejected at cmd_gate"
            );
        }
        // Public `open_session_entry` itself refuses new opens immediately!
        assert!(
            sh3.open_session_entry(
                SmpRecvWindow::from(INITIAL_SMP_WINDOW),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .is_err()
        );

        // Poll 2 drains ONLY the 2 pre-EOF SYNs (`eof_grace_cmds = 2`) and
        // stops dequeuing before any post-EOF DATA hits the wire -> aborts on
        // EOF with strictly 10 SYNs written (zero `"post-eof"` bytes)!
        assert!(drv3.poll_loop(&mut cx).is_ready());
        assert_eq!(l3.lock().unwrap().abort_calls, 1);
        assert_eq!(
            l3.lock().unwrap().written.len(),
            10 * SMP_HEADER_SIZE,
            "post-EOF DATA commands must never be dequeued or written to the wire"
        );
        assert!(matches!(
            sh3.dead_error(),
            Error::ConnectionClosed(m) if m == "Connection closed by server while reading SMP header"
        ));

        // 4. Intervening `read_inline` between driver polls on a half-closed
        // duplex peer must see `InlineRead::Stopped` (without setting `io.fatal`)
        // so graceful Shutdown queued past MAX_FRAMES_PER_POLL still completes.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut server_read, mut server_write) = tokio::io::split(server_io);
        tokio::io::AsyncWriteExt::shutdown(&mut server_write)
            .await
            .unwrap();
        let (stream4, _) = CountingStream::new(client_io, true);
        let sh4 = Arc::new(SmpShared::new());
        let (tx4, rx4) = mpsc::unbounded_channel();
        let mut drv4 = SmpDriver::new(Box::new(stream4), Arc::clone(&sh4), rx4);
        let cell4 = drv4.read_cell();
        let _sids4: Vec<_> = (0..9)
            .map(|_| open_session(&sh4, &tx4, INITIAL_SMP_WINDOW))
            .collect();
        let (shut4_tx, shut4_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh4,
            &tx4,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut4_tx,
            }
        ));

        // Driver Poll 1: writes 8 SYNs, observes persistent duplex EOF, defers EOF
        // and sets `io.stopped = true`.
        assert!(drv4.poll_loop(&mut cx).is_pending());
        assert!(!sh4.is_dead());

        // Intervening inline read on the half-closed duplex must see Stopped and
        // leave `io.fatal` None so Shutdown is not aborted on Poll 2.
        let driver_waker4 = Waker::from(Arc::clone(&sh4));
        let mut budget = MAX_FRAMES_PER_POLL;
        assert_eq!(
            read_inline(&cell4, &sh4, &driver_waker4, Some(0), &mut budget),
            InlineRead::Stopped
        );
        assert!(drv4.cell.try_lock_io().unwrap().fatal.is_none());

        // Remaining driver polls finish SYN #9, all 9 FINs, and poll_shutdown -> Ok(()).
        for _ in 0..4 {
            if drv4.poll_loop(&mut cx).is_ready() {
                break;
            }
        }
        shut4_rx.await.unwrap().unwrap();
        let mut server_bytes = Vec::new();
        server_read.read_to_end(&mut server_bytes).await.unwrap();
        let server_frames = decode_all_frames(&server_bytes);
        assert_eq!(
            server_frames
                .iter()
                .filter(|(h, _)| h.flags == SmpFlags::Syn)
                .count(),
            9
        );
        assert_eq!(
            server_frames
                .iter()
                .filter(|(h, _)| h.flags == SmpFlags::Fin)
                .count(),
            9
        );

        // 5. O(1) `staged_graceful_shutdowns` counter stays exact across multiple
        // pushes and pops.
        let (s5, _) = ScriptedStream::new(true);
        let sh5 = Arc::new(SmpShared::new());
        let (_tx5, rx5) = mpsc::unbounded_channel();
        let mut drv5 = SmpDriver::new(Box::new(s5), Arc::clone(&sh5), rx5);
        assert!(!drv5.has_staged_graceful_shutdown());
        let (a_tx, _a_rx) = oneshot::channel();
        let (b_tx, _b_rx) = oneshot::channel();
        drv5.push_staged_cmd(
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: a_tx,
            },
            true,
        );
        drv5.push_staged_cmd(
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: b_tx,
            },
            true,
        );
        assert_eq!(drv5.staged_graceful_shutdowns, 2);
        assert!(drv5.has_staged_graceful_shutdown());
        assert!(drv5.pop_staged_cmd().is_some());
        assert_eq!(drv5.staged_graceful_shutdowns, 1);
        assert!(drv5.has_staged_graceful_shutdown());
        assert!(drv5.pop_staged_cmd().is_some());
        assert_eq!(drv5.staged_graceful_shutdowns, 0);
        assert!(!drv5.has_staged_graceful_shutdown());
    }

    /// An explicit `Shutdown { graceful: false }` sent during a wedged graceful
    /// teardown — whether pending in `FIN` `Writing`, `FIN` `Flushing`, or
    /// `WriteState::ShuttingDown` — immediately wakes and aborts the stream and
    /// fails both shutdown waiters, while rejecting trailing non-abort commands
    /// (releasing their `SendCreditGuard`s) and still allowing graceful teardown
    /// to succeed when all senders drop without an explicit ungraceful `Shutdown`.
    #[tokio::test]
    async fn ungraceful_shutdown_preempts_wedged_graceful_teardown_and_rejects_trailing_cmds() {
        #[derive(Clone, Copy)]
        enum TeardownStage {
            FinWriting,
            FinFlushing,
            ShuttingDown,
        }

        for stage in [
            TeardownStage::FinWriting,
            TeardownStage::FinFlushing,
            TeardownStage::ShuttingDown,
        ] {
            let (mut stream, log) = ScriptedStream::new(true);
            match stage {
                TeardownStage::FinWriting => {
                    stream.writes.push_back(WriteAction::AcceptAll); // SYN
                    stream
                        .writes
                        .extend(std::iter::repeat_with(|| WriteAction::Pending).take(10));
                }
                TeardownStage::FinFlushing => {
                    stream.writes.extend([
                        WriteAction::AcceptAll, // SYN
                        WriteAction::AcceptAll, // FIN writes
                    ]);
                    stream.flushes.push_back(FlushAction::Ok); // SYN flush
                    stream
                        .flushes
                        .extend(std::iter::repeat_with(|| FlushAction::Pending).take(10));
                }
                TeardownStage::ShuttingDown => {
                    stream.writes.extend([
                        WriteAction::AcceptAll, // SYN
                        WriteAction::AcceptAll, // FIN writes
                    ]);
                    stream
                        .shutdowns
                        .extend(std::iter::repeat_with(|| ShutdownAction::Pending).take(10));
                }
            }

            let shared = Arc::new(SmpShared::new());
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
            let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
            let handle = tokio::spawn(driver.run());
            tokio::task::yield_now().await;

            // Start graceful shutdown together with a racing trailing DATA that
            // reserved credit before `FIN` marked the session closing.
            let (graceful_tx, mut graceful_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: graceful_tx,
                }
            ));
            let trailing_data_rx =
                enqueue_data(&shared, &cmd_tx, &entry, b"late-data", None, true).unwrap();
            tokio::task::yield_now().await;
            assert!(!shared.is_dead());
            assert_eq!(log.lock().unwrap().abort_calls, 0);
            assert!(graceful_rx.try_recv().is_err());

            // The racing DATA must already be rejected while graceful teardown
            // stays wedged, releasing its SendCreditGuard immediately.
            assert!(matches!(
                trailing_data_rx.await.unwrap(),
                Err(Error::ConnectionClosed(m)) if m == "SMP connection closed"
            ));
            assert_eq!(
                entry.core.lock().unwrap().reserved_sends(),
                0,
                "rejected trailing DATA must immediately release SendCreditGuard"
            );

            // Queue additional trailing commands while graceful teardown is
            // parked: an extra graceful Shutdown, a Fin, and an Ack must also
            // be rejected promptly without aborting graceful teardown.
            let (extra_g_tx, extra_g_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: extra_g_tx,
                }
            ));
            let (extra_fin_tx, extra_fin_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Fin {
                    entry: Arc::clone(&entry),
                    done_tx: extra_fin_tx,
                }
            ));
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Ack {
                    entry: Arc::clone(&entry),
                }
            ));
            tokio::task::yield_now().await;

            assert!(matches!(
                extra_g_rx.await.unwrap(),
                Err(Error::ConnectionClosed(m)) if m == "SMP connection closed"
            ));
            assert!(matches!(
                extra_fin_rx.await.unwrap(),
                Err(Error::ConnectionClosed(m)) if m == "SMP connection closed"
            ));
            assert!(!shared.is_dead());
            assert_eq!(log.lock().unwrap().abort_calls, 0);

            // Now escalate with Shutdown { graceful: false } and drop cmd_tx:
            // driver wakes from cmd_rx, aborts the stream, and fails BOTH waiters.
            let (ungraceful_tx, ungraceful_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &cmd_tx,
                SmpDriverCmd::Shutdown {
                    graceful: false,
                    done_tx: ungraceful_tx,
                }
            ));
            drop(cmd_tx);

            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("ungraceful Shutdown must wake and exit wedged graceful teardown")
                .unwrap();
            assert!(shared.is_dead());
            assert_eq!(log.lock().unwrap().abort_calls, 1);
            assert!(!shared.has_queued_cmds());
            assert!(matches!(
                ungraceful_rx.await.unwrap(),
                Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
            ));
            assert!(matches!(
                graceful_rx.await.unwrap(),
                Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
            ));
        }

        // Control: dropping all senders during pending FIN write/flush or
        // poll_shutdown WITHOUT an ungraceful Shutdown still lets graceful
        // teardown complete cleanly (0 aborts, Ok(())).
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        let (mut s_ctrl, l_ctrl) = ScriptedStream::new(true);
        s_ctrl.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // FIN pending on poll 1
            WriteAction::AcceptAll, // FIN finishes on poll 2
        ]);
        s_ctrl.shutdowns.extend([
            ShutdownAction::Pending, // poll_shutdown pending on poll 2
            ShutdownAction::Ok,      // poll_shutdown finishes on poll 3
        ]);
        let sh_ctrl = Arc::new(SmpShared::new());
        let (tx_ctrl, rx_ctrl) = mpsc::unbounded_channel();
        let mut drv_ctrl = SmpDriver::new(Box::new(s_ctrl), Arc::clone(&sh_ctrl), rx_ctrl);
        let _e_ctrl = open_session(&sh_ctrl, &tx_ctrl, INITIAL_SMP_WINDOW);
        assert!(drv_ctrl.poll_loop(&mut cx).is_pending());

        let (g_tx, g_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh_ctrl,
            &tx_ctrl,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: g_tx,
            }
        ));
        drop(tx_ctrl);

        assert!(drv_ctrl.poll_loop(&mut cx).is_pending());
        assert_eq!(l_ctrl.lock().unwrap().abort_calls, 0);
        assert!(drv_ctrl.poll_loop(&mut cx).is_pending());
        assert_eq!(l_ctrl.lock().unwrap().abort_calls, 0);
        assert!(drv_ctrl.poll_loop(&mut cx).is_ready());
        g_rx.await.unwrap().unwrap();
        assert_eq!(l_ctrl.lock().unwrap().abort_calls, 0);
        assert_eq!(l_ctrl.lock().unwrap().shutdown_calls, 2);

        // Budget check: > MAX_FRAMES_PER_POLL trailing commands during wedged
        // graceful teardown drain at most 8 per poll and self-wake before
        // reaching the ungraceful Shutdown behind them.
        let (mut s_b, l_b) = ScriptedStream::new(true);
        s_b.writes.extend([
            WriteAction::AcceptAll, // SYN
            WriteAction::Pending,   // FIN wedged
            WriteAction::Pending,
        ]);
        let sh_b = Arc::new(SmpShared::new());
        let (tx_b, rx_b) = mpsc::unbounded_channel();
        let mut drv_b = SmpDriver::new(Box::new(s_b), Arc::clone(&sh_b), rx_b);
        let e_b = open_session(&sh_b, &tx_b, INITIAL_SMP_WINDOW);
        assert!(drv_b.poll_loop(&mut cx).is_pending());

        let (gb_tx, gb_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh_b,
            &tx_b,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: gb_tx,
            }
        ));
        for _ in 0..9 {
            assert!(send_cmd(
                &sh_b,
                &tx_b,
                SmpDriverCmd::Ack {
                    entry: Arc::clone(&e_b),
                }
            ));
        }
        let (ub_tx, ub_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh_b,
            &tx_b,
            SmpDriverCmd::Shutdown {
                graceful: false,
                done_tx: ub_tx,
            }
        ));

        counter.reset();
        assert!(drv_b.poll_loop(&mut cx).is_pending());
        assert!(
            counter.count() >= 1,
            "teardown cmd drain must self-wake on budget"
        );
        assert_eq!(l_b.lock().unwrap().abort_calls, 0);

        assert!(drv_b.poll_loop(&mut cx).is_ready());
        assert_eq!(l_b.lock().unwrap().abort_calls, 1);
        assert!(matches!(
            ub_rx.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
        ));
        assert!(matches!(
            gb_rx.await.unwrap(),
            Err(Error::ConnectionClosed(m)) if m == "SMP connection shut down"
        ));
    }

    /// Rejecting or draining an unstamped `Syn` (during pending graceful
    /// `poll_shutdown`, multi-poll `shutdown_sessions`, or terminal
    /// `drain_remaining_cmds`) marks the session closing, wakes any waiters, and
    /// removes its session-table registration immediately using `Arc::ptr_eq`
    /// instance identity so a stale `Syn` sharing a recycled SID never evicts a
    /// live session.
    #[tokio::test]
    async fn late_syn_during_teardown_and_drain_releases_registration_without_evicting_live_sid() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Successive late opens after graceful-shutdown snapshot while
        // `poll_shutdown` is pending: rejected SYNs release their table entries
        // immediately with zero extra wire bytes, plus a stale-SID control.
        let (mut stream, log) = ScriptedStream::new(true);
        stream.writes.extend([
            WriteAction::AcceptAll, // SYN 0
            WriteAction::AcceptAll, // FIN 0
        ]);
        stream.shutdowns.extend([
            ShutdownAction::Pending, // Poll 1: enter ShuttingDown
            ShutdownAction::Pending, // Poll 2: drain late SYNs 1 & 2
            ShutdownAction::Pending, // Poll 3: stale-SID 0 SYN control
            ShutdownAction::Ok,      // Poll 4: finish shutdown
        ]);
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);

        let live_0 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert_eq!(shared.active_sid_count(), 1);

        let (shut_tx, shut_rx) = oneshot::channel();
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut_tx,
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_pending());
        let writes_at_shutdown = log.lock().unwrap().written.len();
        assert_eq!(shared.active_sid_count(), 1);

        // Two successive late opens after graceful shutdown already snapshotted
        // `all_sessions()` and entered `WriteState::ShuttingDown`.
        let late_1 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let late_2 = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        assert_eq!((late_1.sid, late_2.sid), (1, 2));
        assert_eq!(shared.active_sid_count(), 3);

        let recv_wake = WakeCounter::new();
        late_1
            .recv_waker
            .register(&Waker::from(Arc::clone(&recv_wake)));
        let send_notified = late_1.send_window_notify.notified();
        tokio::pin!(send_notified);
        send_notified.as_mut().enable();
        let send_wake = WakeCounter::new();
        let send_waker = Waker::from(Arc::clone(&send_wake));
        let mut send_cx = Context::from_waker(&send_waker);
        assert!(send_notified.as_mut().poll(&mut send_cx).is_pending());

        // Driver poll drains both late SYNs while shutdown remains pending.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(!shared.has_queued_cmds());
        assert_eq!(shared.active_sid_count(), 1);
        assert!(shared.get_session(1).is_none());
        assert!(shared.get_session(2).is_none());
        assert!(late_1.core.lock().unwrap().is_closing());
        assert!(late_2.core.lock().unwrap().is_closing());
        assert!(!late_1.core.lock().unwrap().can_reserve_send());
        assert!(recv_wake.count() >= 1);
        assert!(send_wake.count() >= 1);
        assert_eq!(
            log.lock().unwrap().written.len(),
            writes_at_shutdown,
            "rejecting late SYNs must write zero extra wire bytes"
        );

        // Stale-SID control: an unstamped `Syn` for a different Arc with sid == 0
        // must NOT evict `live_0`, and a stamped `Syn` for `live_0` itself is a no-op.
        let stale_0 = Arc::new(SmpSessionEntry::new(
            0,
            SmpRecvWindow::from(INITIAL_SMP_WINDOW),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ));
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Syn {
                entry: Arc::clone(&stale_0),
            }
        ));
        assert!(send_cmd(
            &shared,
            &cmd_tx,
            SmpDriverCmd::Syn {
                entry: Arc::clone(&live_0),
            }
        ));
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(stale_0.core.lock().unwrap().is_closing());
        assert_eq!(shared.active_sid_count(), 1);
        assert!(Arc::ptr_eq(
            &shared
                .get_session(0)
                .expect("live_0 must remain registered"),
            &live_0
        ));
        assert_eq!(log.lock().unwrap().written.len(), writes_at_shutdown);

        // Finish graceful shutdown cleanly.
        assert!(driver.poll_loop(&mut cx).is_ready());
        shut_rx.await.unwrap().unwrap();

        // 2. Variant: `drain_remaining_cmds` on fatal write error also removes
        // queued unstamped `Syn` registrations without evicting a live SID.
        let (mut s2, _) = ScriptedStream::new(true);
        s2.writes.extend([
            WriteAction::AcceptAll, // SYN 0
            WriteAction::Err(ErrorKind::BrokenPipe),
        ]);
        let sh2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let mut drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&sh2), rx2);
        let live2_0 = open_session(&sh2, &tx2, INITIAL_SMP_WINDOW);
        assert!(drv2.poll_loop(&mut cx).is_pending());

        let data_rx = enqueue_data(&sh2, &tx2, &live2_0, b"boom", None, true).unwrap();
        let drained_late = open_session(&sh2, &tx2, INITIAL_SMP_WINDOW);
        assert_eq!(drained_late.sid, 1);
        let stale2_0 = Arc::new(SmpSessionEntry::new(
            0,
            SmpRecvWindow::from(INITIAL_SMP_WINDOW),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ));
        assert!(send_cmd(
            &sh2,
            &tx2,
            SmpDriverCmd::Syn {
                entry: Arc::clone(&stale2_0),
            }
        ));
        assert_eq!(sh2.active_sid_count(), 2);

        assert!(drv2.poll_loop(&mut cx).is_ready());
        assert!(matches!(
            data_rx.await.unwrap(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::BrokenPipe
        ));
        assert!(sh2.get_session(1).is_none());
        assert!(drained_late.core.lock().unwrap().is_closing());
        assert!(stale2_0.core.lock().unwrap().is_closing());
        assert_eq!(sh2.active_sid_count(), 1);
        assert!(Arc::ptr_eq(
            &sh2.get_session(0).expect("live2_0 must not be evicted"),
            &live2_0
        ));

        // 3. Variant: unstamped session swept in `shutdown_sessions` (with no
        // trailing `Syn` command) is removed from the session table immediately
        // when skipped during graceful teardown.
        let (mut s3, _) = ScriptedStream::new(true);
        s3.writes.extend([
            WriteAction::AcceptAll, // SYN 0
            WriteAction::AcceptAll, // FIN 0
        ]);
        s3.shutdowns
            .extend([ShutdownAction::Pending, ShutdownAction::Ok]);
        let sh3 = Arc::new(SmpShared::new());
        let (tx3, rx3) = mpsc::unbounded_channel();
        let mut drv3 = SmpDriver::new(Box::new(s3), Arc::clone(&sh3), rx3);
        let live3_0 = open_session(&sh3, &tx3, INITIAL_SMP_WINDOW);
        assert!(drv3.poll_loop(&mut cx).is_pending());

        let (shut3_tx, shut3_rx) = oneshot::channel();
        assert!(send_cmd(
            &sh3,
            &tx3,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: shut3_tx,
            }
        ));
        // Registered before `stamp_cmd(Shutdown)` snapshots `all_sessions()`,
        // with no `Syn` command enqueued so only `shutdown_sessions` sees it.
        let unstamped3_1 = sh3
            .open_session_entry(
                SmpRecvWindow::from(INITIAL_SMP_WINDOW),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .unwrap();
        assert_eq!(unstamped3_1.sid, 1);
        assert_eq!(sh3.active_sid_count(), 2);

        // Poll 1 processes both entries regardless of HashMap order and parks
        // in `WriteState::ShuttingDown`: SID 1 is removed immediately while
        // live SID 0 stays registered.
        assert!(drv3.poll_loop(&mut cx).is_pending());
        assert!(
            sh3.get_session(1).is_none(),
            "unstamped session skipped by shutdown_sessions must be removed immediately"
        );
        assert!(unstamped3_1.core.lock().unwrap().is_closing());
        assert!(Arc::ptr_eq(
            &sh3.get_session(0).expect("live3_0 still registered"),
            &live3_0
        ));
        assert!(drv3.poll_loop(&mut cx).is_ready());
        shut3_rx.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn poll_reads_does_not_mark_caught_up_while_partial_frame_buffered() {
        let fin = raw_frame(SmpFlags::Fin as u8, 0, 0, INITIAL_SMP_WINDOW, &[]);
        let (mut stream, _) = ScriptedStream::new(false);
        stream.reads.push_back(ReadAction::Bytes(fin[..8].to_vec()));
        stream.reads.push_back(ReadAction::Pending);
        stream.reads.push_back(ReadAction::Bytes(fin[8..].to_vec()));
        stream.reads.push_back(ReadAction::Pending);

        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let entry = open_session(&shared, &cmd_tx, INITIAL_SMP_WINDOW);
        let mut driver = SmpDriver::new(Box::new(stream), Arc::clone(&shared), cmd_rx);
        let epoch = shared.request_catch_up();
        let wake = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&wake));
        let mut cx = Context::from_waker(&waker);

        // First poll reads 8 of 16 FIN bytes and hits Pending: rx is non-empty,
        // so caught_up must NOT advance.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(
            !shared.caught_up_to(epoch),
            "partial FIN in rx must not acknowledge catch-up"
        );
        assert_eq!(
            entry.core.lock().unwrap().state(),
            SmpSessionState::Established
        );

        // Second poll reads remaining 8 bytes, dispatches FIN, drains rx, and
        // acknowledges catch-up on Pending.
        assert!(driver.poll_loop(&mut cx).is_pending());
        assert!(shared.caught_up_to(epoch));
        assert_eq!(
            entry.core.lock().unwrap().state(),
            SmpSessionState::FinReceived
        );
    }

    /// Regression (Round-16 Finding #9): when the first pre-EOF grace write
    /// returns `Pending` and `poll_cmd_closure` stages the remaining grace
    /// command PLUS a late post-EOF `FIN` and a late post-EOF `Shutdown(true)`,
    /// `poll_next_cmd`/`try_next_cmd` MUST enforce `eof_grace_cmds` across
    /// `staged_cmds` (writing ONLY the pre-EOF grace frames, zero late `FIN`s)
    /// and the late post-EOF `Shutdown(true)` MUST NOT suppress EOF publication!
    #[tokio::test]
    async fn staged_cmds_and_late_graceful_shutdown_respect_eof_grace_budget() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let (mut s, log) = ScriptedStream::new(true);
        // 8 initial SYNs succeed on Poll 1; SYN 8 returns Pending on Poll 2 then AcceptAll on Poll 3;
        // SYN 9 succeeds on Poll 3.
        for _ in 0..8 {
            s.writes.push_back(WriteAction::AcceptAll);
        }
        s.writes.push_back(WriteAction::Pending);
        s.writes.push_back(WriteAction::AcceptAll);
        s.writes.push_back(WriteAction::AcceptAll);
        s.reads.push_back(ReadAction::Eof);

        let shared = Arc::new(SmpShared::new());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
        let initial: Vec<_> = (0..10)
            .map(|_| open_session(&shared, &tx, INITIAL_SMP_WINDOW))
            .collect();

        // Poll 1: writes 8 SYNs, hits EOF with `eof_grace_cmds == 2` (SYNs 8 & 9).
        assert!(drv.poll_loop(&mut cx).is_pending());
        assert_eq!(log.lock().unwrap().written.len(), 8 * SMP_HEADER_SIZE);

        // Post-EOF `FIN` AND post-EOF `Shutdown(true)` are rejected IMMEDIATELY
        // at `cmd_gate` once `FLAG_PEER_EOF_OBSERVED` published atomically with
        // the single `cmd_rx.len()` snapshot (`#11`)!
        let (late_fin_tx, _late_fin_rx) = oneshot::channel();
        assert!(
            !send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Fin {
                    entry: Arc::clone(&initial[0]),
                    done_tx: late_fin_tx,
                }
            ),
            "post-EOF FIN must be refused under cmd_gate"
        );
        let (late_sd_tx, _late_sd_rx) = oneshot::channel();
        assert!(
            !send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: late_sd_tx,
                }
            ),
            "post-EOF Shutdown(true) must be refused under cmd_gate"
        );

        // Poll 2: SYN 8 hits Pending (`eof_grace_cmds: 2 -> 1`), `poll_cmd_closure`
        // stages SYN 9 (pre-EOF), draining `eof_uninspected_cmds` to 0 ->
        // `poll_reads` aborts IMMEDIATELY on EOF (zero livelock on wedged write,
        // zero late FIN or shutdown frames)!
        assert!(drv.poll_loop(&mut cx).is_ready());
        assert!(
            !drv.has_staged_graceful_shutdown(),
            "late post-EOF Shutdown(true) must NOT count as a pre-EOF staged graceful shutdown"
        );
        assert_eq!(
            log.lock().unwrap().written.len(),
            8 * SMP_HEADER_SIZE,
            "zero post-EOF FIN or shutdown frames may hit the wire!"
        );
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert_eq!(log.lock().unwrap().shutdown_calls, 0);

        // Also test the non-wedged case: SYN 8 and SYN 9 write immediately on Poll 2
        // (`eof_grace_cmds: 2 -> 0`), post-EOF FIN & Shutdown(true) are rejected
        // under `cmd_gate`, and `poll_reads` aborts on EOF with strictly the 10
        // pre-EOF SYNs on the wire.
        let (mut s2, log2) = ScriptedStream::new(true);
        for _ in 0..10 {
            s2.writes.push_back(WriteAction::AcceptAll);
        }
        s2.reads.push_back(ReadAction::Eof);
        let shared2 = Arc::new(SmpShared::new());
        let (tx2, rx2) = mpsc::unbounded_channel();
        let mut drv2 = SmpDriver::new(Box::new(s2), Arc::clone(&shared2), rx2);
        let init2: Vec<_> = (0..10)
            .map(|_| open_session(&shared2, &tx2, INITIAL_SMP_WINDOW))
            .collect();
        assert!(drv2.poll_loop(&mut cx).is_pending()); // 8 SYNs + EOF (`eof_grace_cmds = 2`)
        let (f2_tx, _f2_rx) = oneshot::channel();
        assert!(!send_cmd(
            &shared2,
            &tx2,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&init2[0]),
                done_tx: f2_tx,
            }
        ));
        let (sd2_tx, _sd2_rx) = oneshot::channel();
        assert!(!send_cmd(
            &shared2,
            &tx2,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: sd2_tx,
            }
        ));
        // Ungraceful `Shutdown(false)` MUST still bypass `peer_eof_observed` via `try_send_teardown_cmd`!
        assert!(drv2.poll_loop(&mut cx).is_ready());
        assert_eq!(log2.lock().unwrap().written.len(), 10 * SMP_HEADER_SIZE);
        assert_eq!(log2.lock().unwrap().abort_calls, 1);
        assert_eq!(log2.lock().unwrap().shutdown_calls, 0);
    }

    /// Regression (Round-16 Finding #13): `drain_remaining_cmds` MUST close
    /// `cmd_rx` *before* draining so a sender paused past its liveness check
    /// (while `SmpDriver` is still alive before drop) gets `send_cmd` refused
    /// instead of depositing a command after `drain_remaining_cmds` saw `Empty`
    /// and leaking `queued_cmds` / stranding a `Pending` handle.
    #[tokio::test]
    async fn drain_remaining_cmds_closes_cmd_rx_before_drain_rejecting_paused_sender() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let (mut s, _) = ScriptedStream::new(true);
        s.reads.push_back(ReadAction::Eof);
        let shared = Arc::new(SmpShared::new());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
        let entry = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
        // Poll 1: writes SYN and observes EOF -> runs `publish` -> `drain_remaining_cmds`!
        assert!(drv.poll_loop(&mut cx).is_ready());
        assert!(!shared.has_queued_cmds());

        // `drv` is NOT dropped yet (`cmd_rx` still owned by `drv`), simulating a
        // sender resuming right after `drain_remaining_cmds` saw `Empty`:
        // because `drain_remaining_cmds` closed `cmd_rx`, `send_cmd` MUST fail!
        let (done_tx, _done_rx) = oneshot::channel();
        let accepted = send_cmd(
            &shared,
            &tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&entry),
                done_tx,
            },
        );
        assert!(
            !accepted,
            "send_cmd must fail once drain_remaining_cmds closed cmd_rx (before SmpDriver::drop)"
        );
        assert!(
            !shared.has_queued_cmds(),
            "rejected send_cmd must not leak queued_cmds"
        );
    }

    /// Regression (Round-17 Finding #6): a permanently-`Pending` write or flush
    /// with inspected non-shutdown normal commands queued behind it MUST fail
    /// promptly on peer EOF in bounded polls (zero `BudgetReached` livelock),
    /// whereas a pre-EOF graceful `Shutdown(true)` queued behind a wedged write
    /// (at position 2 or position 18) still runs `poll_shutdown` once unblocked.
    #[tokio::test]
    async fn wedged_writer_with_normal_cmds_terminates_on_eof_without_livelock_vs_pre_eof_graceful_shutdown()
     {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        // 1. Permanently-`Pending` write with 1 and 10 normal commands behind it (no shutdown).
        for trailing_cmds in [1usize, 10] {
            let (mut s, log) = ScriptedStream::new(true);
            for _ in 0..16 {
                s.writes.push_back(WriteAction::Pending);
            }
            s.reads.push_back(ReadAction::Eof);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let entries: Vec<_> = (0..(1 + trailing_cmds))
                .map(|_| open_session(&shared, &tx, INITIAL_SMP_WINDOW))
                .collect();
            let mut polls = 0usize;
            while drv.poll_loop(&mut cx).is_pending() {
                polls += 1;
                assert!(
                    polls <= 4,
                    "trailing_cmds={trailing_cmds}: wedged write behind normal cmds livelocked past {polls} polls!"
                );
            }
            assert!(
                polls <= 2,
                "trailing_cmds={trailing_cmds}: expected prompt EOF termination in <= 2 polls, took {polls}"
            );
            assert_eq!(log.lock().unwrap().abort_calls, 1);
            assert_eq!(log.lock().unwrap().shutdown_calls, 0);
            assert!(shared.is_dead());
            assert!(!shared.has_queued_cmds());
            drop(entries);
        }

        // 2. Permanently-`Pending` flush with 1 normal command behind it.
        {
            let (mut s, log) = ScriptedStream::new(true);
            s.writes.push_back(WriteAction::AcceptAll);
            for _ in 0..8 {
                s.flushes.push_back(FlushAction::Pending);
            }
            s.reads.push_back(ReadAction::Eof);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let _e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let _e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let mut polls = 0usize;
            while drv.poll_loop(&mut cx).is_pending() {
                polls += 1;
                assert!(
                    polls <= 4,
                    "wedged flush behind normal cmd livelocked past {polls} polls!"
                );
            }
            assert_eq!(log.lock().unwrap().abort_calls, 1);
            assert_eq!(log.lock().unwrap().shutdown_calls, 0);
            assert!(shared.is_dead());
            assert!(!shared.has_queued_cmds());
        }

        // 3. Pre-EOF graceful `Shutdown(true)` at pos 2 AND pos 18 behind a
        //    temporarily wedged write: `poll_cmd_closure` sees it before EOF
        //    aborts, defers EOF, and completes graceful shutdown once unblocked.
        for pre_syns in [1usize, 17] {
            let (mut s, log) = ScriptedStream::new(true);
            // Keep SYN 0 wedged across 3 polls so `poll_cmd_closure` (8-cmd budget)
            // stages all pre-EOF commands through pos 18 before writes unblock!
            for _ in 0..3 {
                s.writes.push_back(WriteAction::Pending);
            }
            for _ in 0..pre_syns {
                s.writes.push_back(WriteAction::AcceptAll);
            }
            s.reads.push_back(ReadAction::Eof);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let _entries: Vec<_> = (0..pre_syns)
                .map(|_| open_session(&shared, &tx, INITIAL_SMP_WINDOW))
                .collect();
            let (sd_tx, sd_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: sd_tx,
                }
            ));
            // Poll 1: SYN 0 hits Pending, EOF arrives; for `pre_syns = 1`,
            // `poll_cmd_closure` immediately finds Shutdown(true); for `pre_syns = 17`,
            // `poll_cmd_closure` stages the first 8 commands (`eof_uninspected_cmds > 0`)
            // and defers EOF across polls until pos 18's Shutdown(true) is staged!
            assert!(
                drv.poll_loop(&mut cx).is_pending(),
                "pre_syns={pre_syns}: pre-EOF graceful shutdown must defer EOF"
            );
            let mut saw_staged_shutdown = drv.has_staged_graceful_shutdown();
            if pre_syns == 1 {
                assert!(saw_staged_shutdown);
            }
            // Subsequent polls stage remaining pre-EOF commands and complete
            // graceful shutdown once writes unblock.
            let mut polls = 0usize;
            while drv.poll_loop(&mut cx).is_pending() {
                saw_staged_shutdown |= drv.has_staged_graceful_shutdown();
                polls += 1;
                assert!(polls <= 16, "pre_syns={pre_syns}: shutdown stalled");
            }
            assert!(
                saw_staged_shutdown,
                "pre_syns={pre_syns}: pre-EOF graceful shutdown must be staged before completing"
            );
            assert_eq!(log.lock().unwrap().shutdown_calls, 1);
            assert_eq!(log.lock().unwrap().abort_calls, 0);
            sd_rx
                .await
                .unwrap()
                .expect("pre-EOF graceful shutdown should succeed");
        }
    }

    /// Regression (Round-17 Findings #8, #11 & Copilot 5115040219):
    /// 1. Chunk splits across every offset `1..15` inside a same-SID `DATA`
    ///    header during graceful shutdown preserve per-SID dirty refusal while
    ///    leaving unrelated SIDs clean.
    /// 2. Payload continuation shaped like another SID's `DATA` header never
    ///    falsely taints that unrelated SID.
    /// 3. Malformed SMP framing fails closed (marks truncated/dirty for all SIDs).
    /// 4. One coalesced 32-frame burst decodes at most 8 frames per poll,
    ///    retains the uninspected suffix without certifying pending tracked
    ///    starts clean across it, and responds promptly to abort between turns.
    /// 5. Complete control frames (`FIN`, `ACK`, 0-byte `DATA`, coalesced, and
    ///    split control) followed by EOF leave `truncated_rx_on_failure == false`,
    ///    while non-empty `DATA` or truncated frames set it `true`.
    #[tokio::test]
    async fn shutdown_rx_discard_scanner_handles_chunk_splits_budget_and_control_vs_truncated() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let encode_frame = |hdr: SmpHeader, body: &[u8]| {
            let mut out = vec![0u8; SMP_HEADER_SIZE + body.len()];
            let hdr_arr: &mut [u8; SMP_HEADER_SIZE] =
                (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
            hdr.encode(hdr_arr);
            out[SMP_HEADER_SIZE..].copy_from_slice(body);
            out
        };
        let queue_tracked_data = |shared: &Arc<SmpShared>,
                                  tx: &mpsc::UnboundedSender<SmpDriverCmd>,
                                  entry: &Arc<SmpSessionEntry>,
                                  body: &[u8]| {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            let h = entry.begin_tracked_send();
            let mut frame = vec![0u8; SMP_HEADER_SIZE + body.len()];
            frame[SMP_HEADER_SIZE..].copy_from_slice(body);
            let (done_tx, done_rx) = oneshot::channel();
            let ok = send_cmd(
                shared,
                tx,
                SmpDriverCmd::Data {
                    entry: Arc::clone(entry),
                    frame,
                    deadline: None,
                    credit: SendCreditGuard::new(Arc::clone(entry)),
                    done_tx: Some(done_tx),
                    require_drained_epoch: Some(0),
                    stamp_track: Some(h.generation()),
                },
            );
            drop(core);
            assert!(ok);
            (h, done_rx)
        };

        // 1. Header chunk split across every offset `1..15` (including split at 4 bytes).
        for split in 1..SMP_HEADER_SIZE {
            tokio::task::yield_now().await;
            let (mut s, _log) = ScriptedStream::new(true);
            let same_sid_data = encode_frame(
                SmpHeader::data(0, 4, 1, INITIAL_SMP_WINDOW).unwrap(),
                b"boom",
            );
            // Poll 1 reads only the split prefix into `io.rx` (followed by Pending),
            // leaving the split header buffered when graceful Shutdown begins;
            // the remainder arrives during `poll_drain_shutdown_reads`!
            s.reads
                .push_back(ReadAction::Bytes(same_sid_data[..split].to_vec()));
            s.reads.push_back(ReadAction::Pending);
            s.reads
                .push_back(ReadAction::Bytes(same_sid_data[split..].to_vec()));
            s.reads.push_back(ReadAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Ok);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            assert!(drv.poll_loop(&mut cx).is_pending()); // sends SYNs + reads split prefix into io.rx
            assert_eq!(drv.cell.try_lock_io().unwrap().rx().len(), split);
            let (sd_tx, sd_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: sd_tx,
                }
            ));
            // Queue tracked starts for SID 0 (target) and SID 1 (unrelated control) behind Shutdown.
            let (h0, d0_rx) = queue_tracked_data(&shared, &tx, &e0, b"s0");
            let (h1, d1_rx) = queue_tracked_data(&shared, &tx, &e1, b"s1");
            let mut polls = 0usize;
            while drv.poll_loop(&mut cx).is_pending() {
                polls += 1;
                assert!(polls <= 16, "split={split}: shutdown stalled");
            }
            sd_rx.await.unwrap().unwrap();
            assert!(matches!(
                d0_rx.await.unwrap(),
                Err(Error::ConnectionClosed(_))
            ));
            assert!(matches!(
                d1_rx.await.unwrap(),
                Err(Error::ConnectionClosed(_))
            ));
            assert!(
                h0.was_refused_dirty(),
                "split={split}: same-SID split DATA header must refuse SID 0 dirty"
            );
            assert!(
                h1.was_refused() && !h1.was_refused_dirty(),
                "split={split}: unrelated SID 1 must stay clean across SID 0 split DATA"
            );
        }

        // 2. Payload continuation shaped like SID 1's DATA header must NOT taint SID 1.
        {
            let shared = Arc::new(SmpShared::new());
            let (tx, _rx) = mpsc::unbounded_channel();
            let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let mut fake_sid1_hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(1, 10, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut fake_sid1_hdr);
            let sid0_frame = encode_frame(
                SmpHeader::data(0, SMP_HEADER_SIZE, 1, INITIAL_SMP_WINDOW).unwrap(),
                &fake_sid1_hdr,
            );
            let mut scanner =
                crate::connection::transport::smp::io::ShutdownRxDiscardScanner::default();
            let mut rx_buf = sid0_frame[..SMP_HEADER_SIZE + 2].to_vec();
            let mut budget = 8usize;
            let n1 = scanner.feed_budgeted(&shared, &rx_buf, &mut budget);
            rx_buf.drain(..n1);
            assert!(rx_buf.is_empty());
            rx_buf.extend_from_slice(&sid0_frame[SMP_HEADER_SIZE + 2..]);
            let n2 = scanner.feed_budgeted(&shared, &rx_buf, &mut budget);
            rx_buf.drain(..n2);
            assert!(rx_buf.is_empty());
            assert!(!scanner.is_malformed());
            assert!(e0.core.lock().unwrap().tracked_send_saw_payload());
            assert!(
                !e1.core.lock().unwrap().tracked_send_saw_payload(),
                "SMP-header-shaped payload inside SID 0 must NOT taint unrelated SID 1"
            );
            assert!(scanner.had_truncated_or_payload_rx(&rx_buf));
        }

        // 3. Malformed SMP framing fails closed.
        {
            let shared = Arc::new(SmpShared::new());
            let mut scanner =
                crate::connection::transport::smp::io::ShutdownRxDiscardScanner::default();
            let mut rx_buf = vec![0xFF; SMP_HEADER_SIZE];
            let mut budget = 8usize;
            let n = scanner.feed_budgeted(&shared, &rx_buf, &mut budget);
            rx_buf.drain(..n);
            assert!(scanner.is_malformed());
            assert!(scanner.had_truncated_or_payload_rx(&rx_buf));
        }

        // 4. Coalesced 32-frame burst (24 ACKs + 8 SID-1 DATA frames) respects the
        //    shared 8-frame per-poll budget, never certifies tracked start clean while
        //    uninspected suffix remains, and responds to abort between turns.
        for abort_after_turn_1 in [false, true] {
            tokio::task::yield_now().await;
            let mut burst = Vec::with_capacity(32 * (SMP_HEADER_SIZE + 1));
            for seq in 1..=24u32 {
                burst.extend_from_slice(&encode_frame(
                    SmpHeader::ack(0, seq, INITIAL_SMP_WINDOW),
                    &[],
                ));
            }
            for seq in 1..=8u32 {
                burst.extend_from_slice(&encode_frame(
                    SmpHeader::data(1, 1, seq, INITIAL_SMP_WINDOW).unwrap(),
                    b"x",
                ));
            }
            let (mut s, log) = ScriptedStream::new(true);
            s.reads.push_back(ReadAction::Pending); // initial SYN poll
            s.reads.push_back(ReadAction::Bytes(burst));
            s.reads.push_back(ReadAction::Pending);
            for _ in 0..4 {
                s.shutdowns.push_back(ShutdownAction::Pending);
            }
            s.shutdowns.push_back(ShutdownAction::Ok);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let _e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            assert!(drv.poll_loop(&mut cx).is_pending()); // writes SYNs

            let (sd_tx, mut sd_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: sd_tx,
                }
            ));
            let (h1, mut d1_rx) = queue_tracked_data(&shared, &tx, &e1, b"after-burst");

            // Turn 1 of shutdown: reads the 32-frame burst, MUST decode <= 8 frames
            // and retain uninspected bytes in `io.rx`!
            assert!(drv.poll_loop(&mut cx).is_pending());
            let decoded_turn_1 = drv.shutdown_rx_scanner.frames_decoded_for_test();
            assert!(
                decoded_turn_1 <= 8,
                "abort={abort_after_turn_1}: Poll 1 decoded {decoded_turn_1} frames, exceeding 8-frame budget!"
            );
            assert!(
                !drv.cell.try_lock_io().unwrap().rx().is_empty(),
                "uninspected suffix must be retained across polls"
            );
            // Tracked start for SID 1 must NOT be certified clean while suffix remains!
            assert!(
                !h1.was_refused() || h1.was_refused_dirty(),
                "tracked start must never be certified clean while uninspected suffix remains"
            );

            if abort_after_turn_1 {
                shared.request_abort();
                assert!(
                    drv.poll_loop(&mut cx).is_ready(),
                    "abort between budgeted turns must stop immediately without scanning remaining 24 frames"
                );
                assert!(
                    drv.shutdown_rx_scanner.frames_decoded_for_test() <= 8,
                    "abort must skip scanning remaining uninspected frames"
                );
                assert_eq!(log.lock().unwrap().abort_calls, 1);
                assert!(h1.was_refused_dirty());
                assert!(matches!(
                    sd_rx.try_recv(),
                    Ok(Err(Error::ConnectionClosed(_)))
                ));
                assert!(matches!(
                    d1_rx.try_recv(),
                    Ok(Err(Error::ConnectionClosed(_)))
                ));
            } else {
                let mut extra_polls = 0usize;
                while drv.poll_loop(&mut cx).is_pending() {
                    extra_polls += 1;
                    assert!(
                        drv.shutdown_rx_scanner.frames_decoded_for_test() <= (extra_polls + 1) * 8,
                        "each poll must charge at most 8 frames"
                    );
                    assert!(extra_polls <= 16);
                }
                assert_eq!(drv.shutdown_rx_scanner.frames_decoded_for_test(), 32);
                sd_rx.await.unwrap().unwrap();
                assert!(matches!(
                    d1_rx.await.unwrap(),
                    Err(Error::ConnectionClosed(_))
                ));
                assert!(
                    h1.was_refused_dirty(),
                    "later SID-1 DATA frames in the uninspected suffix must mark SID 1 dirty"
                );
            }
        }

        // 5. Complete control frames (`FIN`, `ACK`, 0-byte `DATA`, coalesced, split `FIN`)
        //    followed by EOF during shutdown drain leave `truncated_rx_on_failure == false`,
        //    whereas non-empty `DATA` or truncated frames set it `true`.
        let fin_frame = encode_frame(SmpHeader::fin(0, 1, INITIAL_SMP_WINDOW), &[]);
        let ack_frame = encode_frame(SmpHeader::ack(0, 1, INITIAL_SMP_WINDOW), &[]);
        let empty_data = encode_frame(SmpHeader::data(0, 0, 1, INITIAL_SMP_WINDOW).unwrap(), &[]);
        let nonempty_data =
            encode_frame(SmpHeader::data(0, 1, 1, INITIAL_SMP_WINDOW).unwrap(), b"z");
        let mut coalesced_ctrl = Vec::new();
        coalesced_ctrl.extend_from_slice(&ack_frame);
        coalesced_ctrl.extend_from_slice(&empty_data);
        coalesced_ctrl.extend_from_slice(&fin_frame);

        let cases: &[(&str, Vec<Vec<u8>>, bool)] = &[
            ("empty_eof", vec![], false),
            ("complete_fin", vec![fin_frame.clone()], false),
            ("complete_ack", vec![ack_frame.clone()], false),
            ("empty_data_control", vec![empty_data.clone()], false),
            ("coalesced_control", vec![coalesced_ctrl], false),
            (
                "split_fin_4_12",
                vec![fin_frame[..4].to_vec(), fin_frame[4..].to_vec()],
                false,
            ),
            ("nonempty_data", vec![nonempty_data.clone()], true),
            ("truncated_fin_8", vec![fin_frame[..8].to_vec()], true),
            (
                "truncated_data_body",
                vec![nonempty_data[..SMP_HEADER_SIZE].to_vec()],
                true,
            ),
        ];
        for (label, chunks, expect_truncated) in cases {
            tokio::task::yield_now().await;
            let (mut s, _log) = ScriptedStream::new(true);
            s.reads.push_back(ReadAction::Pending); // initial SYN poll
            for c in chunks {
                s.reads.push_back(ReadAction::Bytes(c.clone()));
            }
            s.reads.push_back(ReadAction::Eof);
            s.shutdowns.push_back(ShutdownAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Ok);
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let _e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            assert!(drv.poll_loop(&mut cx).is_pending());
            let (sd_tx, sd_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: sd_tx,
                }
            ));
            let mut polls = 0usize;
            while drv.poll_loop(&mut cx).is_pending() {
                polls += 1;
                assert!(polls <= 16, "case={label}: shutdown drain stalled");
            }
            sd_rx.await.unwrap().unwrap();
            assert_eq!(
                shared.truncated_rx_on_failure(),
                *expect_truncated,
                "case={label}: unexpected truncated_rx_on_failure"
            );
            assert_eq!(
                shared.terminal_rx_finalized_clean(),
                !*expect_truncated,
                "case={label}: unexpected terminal_rx_finalized_clean"
            );
        }
    }

    /// Regression (Round-17 Finding #12): when `SmpShared::request_abort()`
    /// fires during the driver's own `poll_read` (which returns `Pending`),
    /// `read_would_block` MUST NOT acknowledge `caught_up` on the dead transport.
    #[tokio::test]
    async fn driver_read_would_block_does_not_ack_caught_up_after_abort_during_poll_read() {
        struct AbortOnPollRead {
            shared: Arc<SmpShared>,
            armed: Arc<AtomicBool>,
        }
        impl AsyncRead for AbortOnPollRead {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if self.armed.swap(false, Ordering::AcqRel) {
                    self.shared.request_abort();
                }
                Poll::Pending
            }
        }
        impl AsyncWrite for AbortOnPollRead {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for AbortOnPollRead {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let shared = Arc::new(SmpShared::new());
        let armed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::unbounded_channel();
        let mut drv = SmpDriver::new(
            Box::new(AbortOnPollRead {
                shared: Arc::clone(&shared),
                armed: Arc::clone(&armed),
            }),
            Arc::clone(&shared),
            rx,
        );
        let entry = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
        assert!(drv.poll_loop(&mut cx).is_pending()); // initial SYN write + clean read

        // Create an unacknowledged catch-up epoch: stream start -> stream end!
        shared.set_session_streaming(&entry, true);
        assert!(shared.set_session_streaming(&entry, false));
        assert!(shared.idle_catch_up_pending());

        // Arm `poll_read` to call `shared.request_abort()` and return `Pending`.
        armed.store(true, Ordering::Release);
        let _ = drv.poll_loop(&mut cx);
        assert!(
            shared.idle_catch_up_pending(),
            "driver read_would_block must NOT acknowledge caught_up after abort fired during poll_read"
        );
    }

    /// Regression (Round-17 Finding #14): `SmpShared::try_send_cmd` +
    /// `close_cmd_gate()` strictly serialize every concurrent command send
    /// against `drain_remaining_cmds` and `SmpDriver::drop` so no mid-push
    /// command can slip past `cmd_rx.close()` / `try_recv() == Empty` and
    /// strand its `TrackedSendHandle` or leak `queued_cmds`.
    #[tokio::test]
    async fn cmd_gate_synchronizes_concurrent_send_against_drain_remaining_cmds_and_drop() {
        for drop_mode in [false, true] {
            for iter in 0..64 {
                let shared = Arc::new(SmpShared::new());
                let (tx, rx) = mpsc::unbounded_channel();
                let (mut s, _) = ScriptedStream::new(true);
                s.reads.push_back(ReadAction::Eof);
                let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
                let entry = open_session(&shared, &tx, INITIAL_SMP_WINDOW);

                let barrier = Arc::new(std::sync::Barrier::new(2));
                let s_t = Arc::clone(&shared);
                let e_t = Arc::clone(&entry);
                let b_t = Arc::clone(&barrier);
                let tx_t = tx.clone();
                let sender = std::thread::spawn(move || {
                    let h = {
                        let mut core = e_t.core.lock().unwrap();
                        assert!(core.try_reserve_send());
                        e_t.begin_tracked_send()
                    };
                    let mut frame = vec![0u8; SMP_HEADER_SIZE + 4];
                    frame[SMP_HEADER_SIZE..].copy_from_slice(b"race");
                    let (done_tx, done_rx) = oneshot::channel();
                    b_t.wait();
                    let accepted = s_t
                        .try_send_cmd(
                            &tx_t,
                            SmpDriverCmd::Data {
                                entry: Arc::clone(&e_t),
                                frame,
                                deadline: None,
                                credit: SendCreditGuard::new(Arc::clone(&e_t)),
                                done_tx: Some(done_tx),
                                require_drained_epoch: Some(0),
                                stamp_track: Some(h.generation()),
                            },
                        )
                        .is_ok();
                    (accepted, h, done_rx)
                });

                barrier.wait();
                if drop_mode {
                    drop(drv);
                } else {
                    let counter = WakeCounter::new();
                    let waker = Waker::from(Arc::clone(&counter));
                    let mut cx = Context::from_waker(&waker);
                    let mut polls = 0usize;
                    while drv.poll_loop(&mut cx).is_pending() {
                        polls += 1;
                        assert!(polls <= 4, "iter={iter}: EOF drain exceeded bounded polls");
                    }
                    // Explicitly inspect BEFORE dropping `drv` (`cmd_rx` still live)!
                    let (accepted, h, mut done_rx) = sender.join().unwrap();
                    if accepted {
                        // Accepted command either ran pre-EOF (`Ok(())` + stamped)
                        // or was drained post-EOF (`Err(ConnectionClosed)` + refused)
                        // — NEVER stranded (`Err(TryRecvError::Empty)` / `is_pending()`)!
                        match done_rx.try_recv() {
                            Ok(Ok(())) => assert!(
                                !h.is_pending() && !h.was_refused(),
                                "iter={iter}: written cmd must be stamped"
                            ),
                            Ok(Err(Error::ConnectionClosed(_))) => {
                                assert!(h.was_refused(), "iter={iter}: drained cmd must be refused")
                            }
                            other => panic!(
                                "iter={iter}: accepted cmd was stranded or unexpected: {other:?}"
                            ),
                        }
                        assert!(
                            !h.is_pending(),
                            "iter={iter}: accepted TrackedSendHandle remained Pending!"
                        );
                    }
                    assert!(
                        !shared.has_queued_cmds(),
                        "iter={iter}: queued_cmds leaked after drain_remaining_cmds"
                    );
                    drop(drv);
                    continue;
                }

                let (accepted, h, mut done_rx) = sender.join().unwrap();
                if accepted {
                    assert!(
                        matches!(done_rx.try_recv(), Ok(Err(Error::ConnectionClosed(_)))),
                        "drop_mode iter={iter}: accepted cmd stranded on SmpDriver::drop!"
                    );
                    assert!(
                        h.was_refused(),
                        "drop_mode iter={iter}: accepted TrackedSendHandle remained Pending after drop!"
                    );
                }
                assert!(
                    !shared.has_queued_cmds(),
                    "drop_mode iter={iter}: queued_cmds leaked after drop"
                );
            }
        }

        // Deterministic forced mid-send handoff (`#3`): pause `try_send_cmd`
        // strictly AFTER acquiring `cmd_gate` (before `cmd_tx.send`) while
        // `drain_remaining_cmds` / `drop(drv)` blocks on `close_cmd_gate()`,
        // proving `close_cmd_gate` waits for the mid-push sender to finish!
        for drop_mode in [false, true] {
            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let (mut s, _) = ScriptedStream::new(true);
            // Use `ReadAction::Err` (not `Eof`, which blocks on `cmd_gate`
            // earlier inside `note_peer_eof_and_snapshot_cmd_rx`) so
            // `drop_mode == false` directly contends on `close_cmd_gate()` (`#15`).
            s.reads
                .push_back(ReadAction::Err(ErrorKind::ConnectionReset));
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let entry = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            shared.set_before_cmd_tx_send(move || {
                let _ = hit_tx.send(());
                let _ = rel_rx.recv_timeout(Duration::from_secs(5));
            });

            let s_t = Arc::clone(&shared);
            let e_t = Arc::clone(&entry);
            let tx_t = tx.clone();
            let sender = std::thread::spawn(move || {
                let h = {
                    let mut core = e_t.core.lock().unwrap();
                    assert!(core.try_reserve_send());
                    e_t.begin_tracked_send()
                };
                let mut frame = vec![0u8; SMP_HEADER_SIZE + 4];
                frame[SMP_HEADER_SIZE..].copy_from_slice(b"mid!");
                let (done_tx, done_rx) = oneshot::channel();
                let accepted = s_t
                    .try_send_cmd(
                        &tx_t,
                        SmpDriverCmd::Data {
                            entry: Arc::clone(&e_t),
                            frame,
                            deadline: None,
                            credit: SendCreditGuard::new(Arc::clone(&e_t)),
                            done_tx: Some(done_tx),
                            require_drained_epoch: Some(0),
                            stamp_track: Some(h.generation()),
                        },
                    )
                    .is_ok();
                (accepted, h, done_rx)
            });

            hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (close_hit_tx, close_hit_rx) = std::sync::mpsc::channel();
            shared.set_before_close_cmd_gate(move || {
                let _ = close_hit_tx.send(());
            });
            let (fin_tx, fin_rx) = std::sync::mpsc::channel();
            let closer = std::thread::spawn(move || {
                if drop_mode {
                    drop(drv);
                } else {
                    let counter = WakeCounter::new();
                    let waker = Waker::from(Arc::clone(&counter));
                    let mut cx = Context::from_waker(&waker);
                    let mut polls = 0usize;
                    while drv.poll_loop(&mut cx).is_pending() {
                        polls += 1;
                        assert!(polls <= 4);
                    }
                    drop(drv);
                }
                let _ = fin_tx.send(());
            });
            // Deterministically prove the closer actually entered
            // `close_cmd_gate()` and is contending on `cmd_gate` (not stopped
            // earlier on EOF/abort — `#15`).
            close_hit_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("closer must reach close_cmd_gate");
            assert!(
                fin_rx.try_recv().is_err(),
                "drop_mode={drop_mode}: close_cmd_gate must wait for mid-push sender!"
            );
            rel_tx.send(()).unwrap();
            closer.join().unwrap();
            let (accepted, h, mut done_rx) = sender.join().unwrap();
            assert!(accepted);
            // Assert exact forced failure (`Round-20 #11.4`), never accepting `Ok(())`.
            if drop_mode {
                assert!(
                    matches!(done_rx.try_recv(), Ok(Err(Error::ConnectionClosed(_)))),
                    "drop_mode=true: mid-push command must fail with ConnectionClosed on driver drop"
                );
            } else {
                assert!(
                    matches!(
                        done_rx.try_recv(),
                        Ok(Err(Error::Io(ref err))) if err.kind() == ErrorKind::ConnectionReset
                    ),
                    "drop_mode=false: mid-push command must fail with exact Io(ConnectionReset)"
                );
            }
            assert!(!h.is_pending());
            assert!(!shared.has_queued_cmds());
        }
    }

    /// Regression (Round-18 Finding #10): when `ShutdownRxDiscardScanner` has
    /// buffered an unresolved partial SMP header (`< 4` ambiguous bytes, `4..7`
    /// matching-SID `DATA` bytes, or mid-payload skip) across `Pending` (so
    /// `io.rx` is empty!), BOTH `poll_teardown_cmds` and `drain_remaining_cmds`
    /// MUST fail closed for ambiguous/matching SIDs while preserving known
    /// other-SID controls.
    #[tokio::test]
    async fn shutdown_scanner_unresolved_partial_header_across_pending_and_budget_yields() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let encode_frame = |hdr: SmpHeader, body: &[u8]| {
            let mut out = vec![0u8; SMP_HEADER_SIZE + body.len()];
            let hdr_arr: &mut [u8; SMP_HEADER_SIZE] =
                (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
            hdr.encode(hdr_arr);
            out[SMP_HEADER_SIZE..].copy_from_slice(body);
            out
        };
        let queue_tracked_data = |shared: &Arc<SmpShared>,
                                  tx: &mpsc::UnboundedSender<SmpDriverCmd>,
                                  entry: &Arc<SmpSessionEntry>,
                                  body: &[u8]| {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            let h = entry.begin_tracked_send();
            let mut frame = vec![0u8; SMP_HEADER_SIZE + body.len()];
            frame[SMP_HEADER_SIZE..].copy_from_slice(body);
            let (done_tx, done_rx) = oneshot::channel();
            assert!(send_cmd(
                shared,
                tx,
                SmpDriverCmd::Data {
                    entry: Arc::clone(entry),
                    frame,
                    deadline: None,
                    credit: SendCreditGuard::new(Arc::clone(entry)),
                    done_tx: Some(done_tx),
                    require_drained_epoch: Some(0),
                    stamp_track: Some(h.generation()),
                },
            ));
            drop(core);
            (h, done_rx)
        };

        for (label, prefix_len, expect_sid0_dirty, expect_sid1_dirty) in [
            ("ambiguous_2b_pending", 2usize, true, true),
            ("sid0_data_4b_pending", 4usize, true, false),
            ("sid0_mid_payload_pending", SMP_HEADER_SIZE + 1, true, false),
        ] {
            tokio::task::yield_now().await;
            let sid0_frame = encode_frame(
                SmpHeader::data(0, 4, 1, INITIAL_SMP_WINDOW).unwrap(),
                b"boom",
            );
            let (mut s, _log) = ScriptedStream::new(true);
            s.reads.push_back(ReadAction::Pending);
            s.reads
                .push_back(ReadAction::Bytes(sid0_frame[..prefix_len].to_vec()));
            s.reads.push_back(ReadAction::Pending);
            s.reads
                .push_back(ReadAction::Bytes(sid0_frame[prefix_len..].to_vec()));
            s.reads.push_back(ReadAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Pending);
            s.shutdowns.push_back(ShutdownAction::Ok);

            let shared = Arc::new(SmpShared::new());
            let (tx, rx) = mpsc::unbounded_channel();
            let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
            let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
            assert!(drv.poll_loop(&mut cx).is_pending());

            let (sd_tx, sd_rx) = oneshot::channel();
            assert!(send_cmd(
                &shared,
                &tx,
                SmpDriverCmd::Shutdown {
                    graceful: true,
                    done_tx: sd_tx,
                }
            ));
            let (h0, d0_rx) = queue_tracked_data(&shared, &tx, &e0, b"s0");
            let (h1, d1_rx) = queue_tracked_data(&shared, &tx, &e1, b"s1");

            assert!(drv.poll_loop(&mut cx).is_pending());
            assert!(
                drv.cell.try_lock_io().unwrap().rx().is_empty(),
                "{label}: io.rx must be empty while scanner holds unresolved prefix"
            );
            assert!(h0.was_refused(), "{label}: h0 refused on Turn 1");
            assert!(h1.was_refused(), "{label}: h1 refused on Turn 1");
            assert_eq!(
                h0.was_refused_dirty(),
                expect_sid0_dirty,
                "{label}: SID 0 dirty refusal mismatch"
            );
            assert_eq!(
                h1.was_refused_dirty(),
                expect_sid1_dirty,
                "{label}: SID 1 dirty refusal mismatch"
            );
            while drv.poll_loop(&mut cx).is_pending() {}
            sd_rx.await.unwrap().unwrap();
            assert!(matches!(
                d0_rx.await.unwrap(),
                Err(Error::ConnectionClosed(_))
            ));
            assert!(matches!(
                d1_rx.await.unwrap(),
                Err(Error::ConnectionClosed(_))
            ));
        }
    }

    /// Regression (Round-18 Finding #11): `note_peer_eof_and_snapshot_cmd_rx`
    /// publishes `FLAG_PEER_EOF_OBSERVED` and snapshots `cmd_rx.len()` atomically
    /// under `cmd_gate`, rejecting post-EOF `FIN` and `Shutdown(true)` while
    /// allowing ungraceful `Shutdown(false)` escalation via `try_send_teardown_cmd`.
    #[tokio::test]
    async fn eof_publishes_atomically_with_single_cmd_rx_cutoff_blocking_post_eof_fin_and_shutdown()
    {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let (mut s, log) = ScriptedStream::new(true);
        for _ in 0..4 {
            s.writes.push_back(WriteAction::Pending);
        }
        s.reads.push_back(ReadAction::Eof);
        let shared = Arc::new(SmpShared::new());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
        let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
        let _rest: Vec<_> = (0..9)
            .map(|_| open_session(&shared, &tx, INITIAL_SMP_WINDOW))
            .collect();

        assert!(drv.poll_loop(&mut cx).is_pending());
        assert!(shared.peer_eof_observed());

        let (fin_tx, _fin_rx) = oneshot::channel();
        assert!(!send_cmd(
            &shared,
            &tx,
            SmpDriverCmd::Fin {
                entry: Arc::clone(&e0),
                done_tx: fin_tx,
            }
        ));
        let (g_tx, _g_rx) = oneshot::channel();
        assert!(!send_cmd(
            &shared,
            &tx,
            SmpDriverCmd::Shutdown {
                graceful: true,
                done_tx: g_tx,
            }
        ));
        let (u_tx, u_rx) = oneshot::channel();
        assert!(
            shared
                .try_send_teardown_cmd(
                    &tx,
                    SmpDriverCmd::Shutdown {
                        graceful: false,
                        done_tx: u_tx,
                    }
                )
                .is_ok(),
            "ungraceful Shutdown(false) must bypass peer_eof_observed fence"
        );
        assert!(drv.poll_loop(&mut cx).is_ready());
        assert_eq!(log.lock().unwrap().abort_calls, 1);
        assert_eq!(log.lock().unwrap().shutdown_calls, 0);
        assert!(matches!(
            u_rx.await.unwrap(),
            Err(Error::ConnectionClosed(_))
        ));
    }

    /// Regression (Round-19 Finding #12): when `Shutdown(true)` completes on
    /// its first `poll_shutdown` turn (`Ready`) while `io.rx` already buffers a
    /// 2-byte ambiguous prefix or 4-byte matching-SID `DATA` prefix from prior
    /// `poll_reads`, `drain_remaining_cmds` MUST apply the exact same bounded
    /// `ShutdownRxDiscardScanner` partial-header policy as `Pending` shutdown
    /// (2-byte -> dirty for all SIDs; 4-byte SID-0 `DATA` -> dirty for SID 0
    /// and clean for unrelated SID 1; complete `FIN` -> clean for all SIDs).
    #[tokio::test]
    async fn r19_12_immediate_shutdown_ready_matches_pending_partial_header_refusal() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let encode_frame = |hdr: SmpHeader, payload: &[u8]| -> Vec<u8> {
            let mut out = vec![0u8; SMP_HEADER_SIZE + payload.len()];
            let arr: &mut [u8; SMP_HEADER_SIZE] = (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
            hdr.encode(arr);
            out[SMP_HEADER_SIZE..].copy_from_slice(payload);
            out
        };
        let queue_tracked_data = |shared: &Arc<SmpShared>,
                                  tx: &mpsc::UnboundedSender<SmpDriverCmd>,
                                  entry: &Arc<SmpSessionEntry>,
                                  body: &[u8]| {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            let h = entry.begin_tracked_send();
            let mut frame = vec![0u8; SMP_HEADER_SIZE + body.len()];
            frame[SMP_HEADER_SIZE..].copy_from_slice(body);
            let (done_tx, done_rx) = oneshot::channel();
            assert!(send_cmd(
                shared,
                tx,
                SmpDriverCmd::Data {
                    entry: Arc::clone(entry),
                    frame,
                    deadline: None,
                    credit: SendCreditGuard::new(Arc::clone(entry)),
                    done_tx: Some(done_tx),
                    require_drained_epoch: Some(0),
                    stamp_track: Some(h.generation()),
                },
            ));
            drop(core);
            (h, done_rx)
        };

        let sid0_data = encode_frame(
            SmpHeader::data(0, 4, 1, INITIAL_SMP_WINDOW).unwrap(),
            b"boom",
        );
        let sid0_fin = encode_frame(SmpHeader::fin(0, 1, INITIAL_SMP_WINDOW), &[]);

        for immediate_ready in [true, false] {
            for (label, prefix, expect_s0_dirty, expect_s1_dirty, expect_truncated) in [
                ("ambiguous_2b", sid0_data[..2].to_vec(), true, true, true),
                ("sid0_data_4b", sid0_data[..4].to_vec(), true, false, true),
                ("complete_fin", sid0_fin.clone(), false, false, false),
            ] {
                let case = format!("immediate_ready={immediate_ready} prefix={label}");
                let (mut s, _log) = ScriptedStream::new(true);
                if label == "complete_fin" {
                    // Turn 1 stays Pending so we can prebuffer the complete FIN
                    // directly into `io.rx` right before Shutdown(true), ensuring
                    // even `immediate_ready == true` exercises `feed_budgeted` on it (`Round-20 #11.4`).
                    s.reads.push_back(ReadAction::Pending);
                    s.reads.push_back(ReadAction::Pending);
                } else {
                    s.reads.push_back(ReadAction::Bytes(prefix.clone()));
                    s.reads.push_back(ReadAction::Pending);
                    s.reads.push_back(ReadAction::Pending);
                }
                if immediate_ready {
                    s.shutdowns.push_back(ShutdownAction::Ok);
                } else {
                    s.shutdowns.push_back(ShutdownAction::Pending);
                    s.shutdowns.push_back(ShutdownAction::Ok);
                }

                let shared = Arc::new(SmpShared::new());
                let (tx, rx) = mpsc::unbounded_channel();
                let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
                let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
                let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
                // Turn 1: sends SYNs and reads the partial prefix into `io.rx` then Pending!
                assert!(drv.poll_loop(&mut cx).is_pending(), "{case}");
                if label == "complete_fin" {
                    drv.cell.try_lock_io().unwrap().extend_rx_for_test(&prefix);
                }
                assert_eq!(
                    drv.cell.try_lock_io().unwrap().rx().len(),
                    prefix.len(),
                    "{case}: io.rx must hold exact prebuffered bytes before Shutdown(true)"
                );

                // Queue Shutdown(true) BEFORE tracked starts so when
                // `poll_shutdown` returns `Ready` immediately, tracked starts
                // stay queued for `drain_remaining_cmds` (NOT `poll_teardown_cmds`).
                let (sd_tx, sd_rx) = oneshot::channel();
                assert!(send_cmd(
                    &shared,
                    &tx,
                    SmpDriverCmd::Shutdown {
                        graceful: true,
                        done_tx: sd_tx,
                    }
                ));
                let (h0, d0_rx) = queue_tracked_data(&shared, &tx, &e0, b"s0");
                let (h1, d1_rx) = queue_tracked_data(&shared, &tx, &e1, b"s1");

                // Run `SmpDriver::run` (or drive to `Ready` + `publish` via `run`)
                // so `drain_remaining_cmds` executes identically to production!
                let mut run_fut = Box::pin(drv.run());
                while futures::poll!(run_fut.as_mut()).is_pending() {
                    tokio::task::yield_now().await;
                }

                sd_rx.await.unwrap().unwrap();
                assert!(h0.was_refused(), "{case}: h0 must be refused");
                assert!(h1.was_refused(), "{case}: h1 must be refused");
                assert_eq!(
                    h0.was_refused_dirty(),
                    expect_s0_dirty,
                    "{case}: SID 0 dirty refusal mismatch"
                );
                assert_eq!(
                    h1.was_refused_dirty(),
                    expect_s1_dirty,
                    "{case}: SID 1 dirty refusal mismatch"
                );
                assert_eq!(
                    shared.truncated_rx_on_failure(),
                    expect_truncated,
                    "{case}: truncated_rx_on_failure mismatch"
                );
                assert!(matches!(
                    d0_rx.await.unwrap(),
                    Err(Error::ConnectionClosed(_))
                ));
                assert!(matches!(
                    d1_rx.await.unwrap(),
                    Err(Error::ConnectionClosed(_))
                ));
            }
        }
    }

    /// Regression (Round-20 Finding #9): when the first teardown `FIN` write or
    /// flush fails immediately during graceful `Shutdown(true)` (before reaching
    /// `poll_shutdown`), `SmpDriver` MUST still apply the same bounded
    /// `ShutdownRxDiscardScanner` classification to buffered `io.rx` prefixes
    /// (2-byte ambiguous -> dirty for all SIDs; 4-byte SID-0 `DATA` -> dirty for
    /// SID 0 and clean for unrelated SID 1; complete `FIN` -> clean), while
    /// surfacing the exact `Io(ConnectionReset)` failure.
    #[tokio::test]
    async fn r20_9_initial_fin_failure_applies_bounded_partial_header_scanner() {
        let counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);

        let encode_frame = |hdr: SmpHeader, payload: &[u8]| -> Vec<u8> {
            let mut out = vec![0u8; SMP_HEADER_SIZE + payload.len()];
            let arr: &mut [u8; SMP_HEADER_SIZE] = (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
            hdr.encode(arr);
            out[SMP_HEADER_SIZE..].copy_from_slice(payload);
            out
        };
        let queue_tracked_data = |shared: &Arc<SmpShared>,
                                  tx: &mpsc::UnboundedSender<SmpDriverCmd>,
                                  entry: &Arc<SmpSessionEntry>,
                                  body: &[u8]| {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            let h = entry.begin_tracked_send();
            let mut frame = vec![0u8; SMP_HEADER_SIZE + body.len()];
            frame[SMP_HEADER_SIZE..].copy_from_slice(body);
            let (done_tx, done_rx) = oneshot::channel();
            assert!(send_cmd(
                shared,
                tx,
                SmpDriverCmd::Data {
                    entry: Arc::clone(entry),
                    frame,
                    deadline: None,
                    credit: SendCreditGuard::new(Arc::clone(entry)),
                    done_tx: Some(done_tx),
                    require_drained_epoch: Some(0),
                    stamp_track: Some(h.generation()),
                },
            ));
            drop(core);
            (h, done_rx)
        };

        let sid0_data = encode_frame(
            SmpHeader::data(0, 4, 1, INITIAL_SMP_WINDOW).unwrap(),
            b"boom",
        );
        let sid0_fin = encode_frame(SmpHeader::fin(0, 1, INITIAL_SMP_WINDOW), &[]);

        for fail_on_flush in [false, true] {
            for (label, prefix, expect_s0_dirty, expect_s1_dirty, expect_truncated) in [
                ("ambiguous_2b", sid0_data[..2].to_vec(), true, true, true),
                ("sid0_data_4b", sid0_data[..4].to_vec(), true, false, true),
                ("complete_fin", sid0_fin.clone(), false, false, false),
            ] {
                let case = format!("fail_on_flush={fail_on_flush} prefix={label}");
                let (mut s, _log) = ScriptedStream::new(true);
                // Turn 1: accept the 2 SYNs cleanly!
                s.writes.push_back(WriteAction::AcceptAll);
                s.writes.push_back(WriteAction::AcceptAll);
                s.flushes.push_back(FlushAction::Ok);
                s.flushes.push_back(FlushAction::Ok);
                // Turn 2 (first teardown FIN): fail immediately on write OR flush!
                if fail_on_flush {
                    s.writes.push_back(WriteAction::AcceptAll);
                    s.flushes
                        .push_back(FlushAction::Err(ErrorKind::ConnectionReset));
                } else {
                    s.writes
                        .push_back(WriteAction::Err(ErrorKind::ConnectionReset));
                }
                if label == "complete_fin" {
                    s.reads.push_back(ReadAction::Pending);
                } else {
                    s.reads.push_back(ReadAction::Bytes(prefix.clone()));
                    s.reads.push_back(ReadAction::Pending);
                }

                let shared = Arc::new(SmpShared::new());
                let (tx, rx) = mpsc::unbounded_channel();
                let mut drv = SmpDriver::new(Box::new(s), Arc::clone(&shared), rx);
                let e0 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
                let e1 = open_session(&shared, &tx, INITIAL_SMP_WINDOW);
                assert!(drv.poll_loop(&mut cx).is_pending(), "{case}");
                if label == "complete_fin" {
                    drv.cell.try_lock_io().unwrap().extend_rx_for_test(&prefix);
                }
                assert_eq!(drv.cell.try_lock_io().unwrap().rx().len(), prefix.len());

                let (sd_tx, sd_rx) = oneshot::channel();
                assert!(send_cmd(
                    &shared,
                    &tx,
                    SmpDriverCmd::Shutdown {
                        graceful: true,
                        done_tx: sd_tx,
                    }
                ));
                let (h0, d0_rx) = queue_tracked_data(&shared, &tx, &e0, b"s0");
                let (h1, d1_rx) = queue_tracked_data(&shared, &tx, &e1, b"s1");

                let mut run_fut = Box::pin(drv.run());
                while futures::poll!(run_fut.as_mut()).is_pending() {
                    tokio::task::yield_now().await;
                }

                let sd_err = sd_rx.await.unwrap().unwrap_err();
                assert!(
                    matches!(sd_err, Error::Io(ref e) if e.kind() == ErrorKind::ConnectionReset),
                    "{case}: expected exact ConnectionReset, got {sd_err:?}"
                );
                assert!(h0.was_refused(), "{case}: h0 refused");
                assert!(h1.was_refused(), "{case}: h1 refused");
                assert_eq!(
                    h0.was_refused_dirty(),
                    expect_s0_dirty,
                    "{case}: SID 0 dirty refusal mismatch"
                );
                assert_eq!(
                    h1.was_refused_dirty(),
                    expect_s1_dirty,
                    "{case}: SID 1 dirty refusal mismatch"
                );
                assert_eq!(
                    shared.truncated_rx_on_failure(),
                    expect_truncated,
                    "{case}: truncated_rx_on_failure mismatch"
                );
                assert!(matches!(
                    d0_rx.await.unwrap(),
                    Err(Error::Io(ref e)) if e.kind() == ErrorKind::ConnectionReset
                ));
                assert!(matches!(
                    d1_rx.await.unwrap(),
                    Err(Error::Io(ref e)) if e.kind() == ErrorKind::ConnectionReset
                ));
            }
        }
    }
}
