// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` connection multiplexer and per-session async handle.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, Weak};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::driver::{SmpDriver, SmpDriverCmd};
use crate::connection::transport::smp::header::SMP_HEADER_SIZE;
use crate::connection::transport::smp::io::{
    InlineRead, InlineWrite, MAX_INLINE_FRAMES, SmpReadCell, WriteGate, read_inline,
    write_ack_inline,
};
use crate::connection::transport::smp::session::{
    SmpRecvGrowthPool, SmpRecvWindow, SmpSessionCore, SmpSessionState,
};
use crate::connection::transport::smp::shared::{
    CarrierDispatchGate, FatalSmpError, SendCreditGuard, SmpSessionEntry, SmpShared,
    TrackedSendHandle,
};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};

/// Physical `[MC-SMP]` multiplexer running a single full-duplex [`SmpDriver`] task.
pub(crate) struct SmpMultiplexer {
    shared: Arc<SmpShared>,
    cmd_tx: mpsc::UnboundedSender<SmpDriverCmd>,
    runtime_handle: tokio::runtime::Handle,
    /// Receive window bounds of every session opened here.
    recv_window: SmpRecvWindow,
    /// Window growth shared by those sessions.
    growth_pool: Arc<SmpRecvGrowthPool>,
    /// The stream, for session readers; gone once the driver task ended.
    io: Weak<SmpReadCell>,
    /// Wakes the driver task (see [`SmpShared`]'s `Wake`).
    driver_waker: Waker,
}

impl std::fmt::Debug for SmpMultiplexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmpMultiplexer")
            .field("dead", &self.is_dead())
            .finish()
    }
}

/// The last handle gone ends the driver immediately: sets `abort_requested`
/// synchronously and wakes the driver, preempting even a wedged graceful
/// `poll_shutdown` (where channel closure alone is ignored so graceful teardown
/// can complete).
impl Drop for SmpMultiplexer {
    fn drop(&mut self) {
        self.shared.request_abort();
    }
}

/// Result of a synchronous non-blocking reuse/liveness probe on [`SmpMultiplexer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReuseProbe {
    /// Stream is alive and drained to a clean frame boundary (`WouldBlock`).
    Clean,
    /// Stream is alive, but inline drain could not finish now (busy, out of
    /// cooperative/frame budget, or partial frame buffered).
    Busy,
    /// Stream is dead or already observed EOF/error; the driver task has been
    /// woken to publish the physical failure.
    Stopped,
}

impl SmpMultiplexer {
    /// Starts the background full-duplex [`SmpDriver`] owning `stream`. Sessions
    /// advertise `recv_window.base` packets of receive credit and grow towards
    /// `recv_window.max` while their readers keep up (see
    /// [`crate::connection::transport::smp::session::SmpSessionCore::new`]); a
    /// plain `u32` is a window that never grows. Must be called within an active
    /// Tokio runtime.
    pub(crate) fn start(
        stream: Box<dyn Stream>,
        recv_window: impl Into<SmpRecvWindow>,
    ) -> Arc<Self> {
        let recv_window = recv_window.into().clamped();
        let runtime_handle = tokio::runtime::Handle::current();
        let shared = Arc::new(SmpShared::new());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let driver = SmpDriver::new(stream, Arc::clone(&shared), cmd_rx);
        let io = driver.read_cell();
        runtime_handle.spawn(driver.run());

        Arc::new(Self {
            driver_waker: Waker::from(Arc::clone(&shared)),
            shared,
            cmd_tx,
            runtime_handle,
            recv_window,
            growth_pool: Arc::new(SmpRecvGrowthPool::new(recv_window.growth_pool_size())),
            io,
        })
    }

    /// Reads the stream on the caller's thread; see [`read_inline`].
    fn read_inline(&self, own: Option<u16>, budget: &mut usize) -> InlineRead {
        read_inline(&self.io, &self.shared, &self.driver_waker, own, budget)
    }

    /// The stream, for tests that hold it as a session reader would.
    #[cfg(test)]
    pub(crate) fn read_cell(&self) -> Option<Arc<SmpReadCell>> {
        self.io.upgrade()
    }

    /// Writes one `DATA` frame on the sender's thread; see [`super::io::write_inline`].
    fn write_inline(
        &self,
        entry: &SmpSessionEntry,
        payload: &[u8],
        gate: WriteGate<'_>,
    ) -> InlineWrite {
        super::io::write_inline(
            &self.io,
            &self.shared,
            &self.driver_waker,
            entry,
            payload,
            gate,
        )
    }

    /// Writes a session's `ACK` on the reader's thread; see [`write_ack_inline`].
    fn write_ack_inline(&self, entry: &SmpSessionEntry) -> bool {
        write_ack_inline(&self.io, &self.shared, &self.driver_waker, entry)
    }

    /// Reads what the stream holds on the caller's thread within the caller's
    /// remaining `budget`, leaving the driver task registered for more, or wakes
    /// the task when `budget` is exhausted or this thread cannot finish catching
    /// up.
    fn read_available_with_budget(&self, budget: &mut usize) {
        if *budget == 0
            || !matches!(
                self.read_inline(None, budget),
                InlineRead::WouldBlock | InlineRead::Incomplete
            )
        {
            self.shared.wake_driver();
        }
    }

    /// Reads what the stream holds on the caller's thread within one fresh
    /// inline read budget, leaving the driver task registered for more, or wakes
    /// the task when this thread cannot.
    fn read_available(&self) {
        let mut budget = MAX_INLINE_FRAMES;
        self.read_available_with_budget(&mut budget);
    }

    /// See [`SmpShared::idle_catch_up_pending`].
    pub(crate) fn idle_catch_up_pending(&self) -> bool {
        self.shared.idle_catch_up_pending()
    }

    /// Synchronously drains frames currently readable from the stream and probes
    /// OS-level transport EOF/RST via [`Stream::is_connection_dead`], so dead
    /// sockets and already-readable peer `FIN` frames are detected before reuse
    /// or idle admission.
    ///
    /// Distinguishes a clean frame boundary ([`ReuseProbe::Clean`]) and a
    /// live-but-busy stream ([`ReuseProbe::Busy`], including partial frames or
    /// inline read budget exhaustion) from a dead or EOF stream
    /// ([`ReuseProbe::Stopped`], where `io.fatal` was recorded and the driver
    /// task woken to publish failure).
    ///
    /// On a `current_thread` Tokio runtime where `block_on` has not yet turned
    /// the I/O driver, this check rejects OS-level EOF/RST immediately via
    /// `is_connection_dead()`; callers that also need a fresh reactor turn to
    /// surface peer `FIN` frames that arrived while outside `block_on` should
    /// await [`Self::see_arrived`].
    pub(crate) fn probe_arrived(&self) -> ReuseProbe {
        let mut hook = super::io::DeferredFailureHook::none();
        let probe = self.probe_arrived_into(&mut hook);
        hook.fire();
        probe
    }

    /// As [`Self::probe_arrived`], depositing any deferred physical-failure hook
    /// into `deferred_sink` inside `SmpIoGuard::drop` (unwind-safe) so callers
    /// holding outer `MarsConnection` locks release them before firing.
    pub(crate) fn probe_arrived_into(
        &self,
        deferred_sink: &mut super::io::DeferredFailureHook,
    ) -> ReuseProbe {
        if self.is_stopping_or_dead() {
            return ReuseProbe::Stopped;
        }
        let mut budget = MAX_INLINE_FRAMES;
        match super::io::read_inline_for_reuse_into(
            &self.io,
            &self.shared,
            &self.driver_waker,
            &mut budget,
            deferred_sink,
        ) {
            InlineRead::WouldBlock => {
                if self.is_stopping_or_dead() {
                    ReuseProbe::Stopped
                } else {
                    ReuseProbe::Clean
                }
            }
            InlineRead::Stopped => ReuseProbe::Stopped,
            InlineRead::Busy
            | InlineRead::Budget
            | InlineRead::Incomplete
            | InlineRead::OwnData => ReuseProbe::Busy,
        }
    }

    /// Returns `true` only when [`Self::probe_arrived`] finds the stream alive
    /// and drained to a clean frame boundary.
    pub(crate) fn saw_arrived(&self) -> bool {
        self.probe_arrived() == ReuseProbe::Clean
    }

    /// Waits until a read pass that started after this call found the stream
    /// empty at a clean frame boundary, so everything that arrived before the
    /// call was dispatched: its own pass, or else the driver task's, which reads
    /// for it meanwhile and records such a pass ([`SmpShared::note_caught_up`]).
    /// Yields once via [`tokio::task::yield_now`] so a `current_thread` runtime
    /// turns its I/O driver (`park_yield`) and refreshes socket readiness before
    /// polling the stream. A pass that leaves frames or partial bytes unread
    /// proves nothing. `false` when the transport failed or is shutting down
    /// instead; the driver task publishes why.
    pub(crate) async fn see_arrived(&self) -> bool {
        if self.shared.is_stopping_or_dead() {
            return false;
        }
        // Yield once through Tokio's deferred queue BEFORE minting the catch-up
        // epoch or raising `ReadDemand` so a `current_thread` runtime drains any
        // already-runnable tasks and runs `park_yield` (refreshing OS socket
        // readiness) first; otherwise an already-runnable driver task polling
        // ahead of `park_yield` could observe stale `WouldBlock` and falsely
        // acknowledge the newly minted epoch.
        tokio::task::yield_now().await;
        if self.shared.is_stopping_or_dead() {
            return false;
        }
        // Advance the catch-up epoch only after readiness is refreshed so neither
        // an earlier pass nor an initial/prior catch-up can satisfy this wait.
        let epoch = self.shared.request_catch_up();
        let _demand = ReadDemand::new(&self.shared);
        loop {
            let caught_up = self.shared.caught_up_notified();
            tokio::pin!(caught_up);
            // Registered before checking, so a pass or failure in between still wakes it.
            caught_up.as_mut().enable();
            // Death first: no pass records a catch-up or notifies after it, and the
            // stream may stay busy with a holder that cannot know.
            if self.shared.is_stopping_or_dead() {
                return false;
            }
            #[cfg(test)]
            self.shared.run_before_see_arrived_epoch_check();
            if self.shared.caught_up_to(epoch) {
                return !self.shared.is_stopping_or_dead();
            }
            let mut budget = MAX_INLINE_FRAMES;
            match self.read_inline(None, &mut budget) {
                InlineRead::WouldBlock => return !self.shared.is_stopping_or_dead(),
                InlineRead::Stopped => return false,
                InlineRead::Incomplete => {
                    // A partial frame sits in `rx` and `driver_waker` is already
                    // registered on the stream; wait for the driver to finish
                    // reading and acknowledge catch-up once `rx` drains cleanly.
                    caught_up.await;
                }
                InlineRead::Busy | InlineRead::Budget | InlineRead::OwnData => {
                    self.shared.wake_driver();
                    caught_up.await;
                }
            }
        }
    }

    /// Queues `cmd` for the driver task under `SmpShared`'s leaf `cmd_gate`
    /// so Tokio's two-phase mpsc push can never race with `drain_remaining_cmds`.
    fn send_cmd(&self, cmd: SmpDriverCmd) -> Result<(), mpsc::error::SendError<SmpDriverCmd>> {
        self.shared.try_send_cmd(&self.cmd_tx, cmd)
    }

    fn send_teardown_cmd(
        &self,
        cmd: SmpDriverCmd,
    ) -> Result<(), mpsc::error::SendError<SmpDriverCmd>> {
        self.shared.try_send_teardown_cmd(&self.cmd_tx, cmd)
    }

    #[cfg(test)]
    pub(crate) fn lock_cmd_gate_for_test(&self) -> std::sync::MutexGuard<'_, bool> {
        self.shared.lock_cmd_gate_for_test()
    }

    #[cfg(test)]
    pub(crate) fn set_before_cmd_gate_lock_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        self.shared.set_before_cmd_gate_lock(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_before_data_enqueued_callback_for_test(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        self.shared.set_before_data_enqueued_callback(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_before_see_arrived_epoch_check_for_test(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        self.shared.set_before_see_arrived_epoch_check(hook);
    }

    /// Registers a one-shot callback fired on the first physical transport
    /// failure (synchronously when [`super::io::SmpReadCell`] is uncontended,
    /// or deferred until the active cell holder releases it and any outer locks);
    /// see [`SmpShared::set_on_physical_failure`].
    pub(crate) fn set_on_physical_failure(
        &self,
        hook: impl Fn(&dyn Fn() -> bool) + Send + Sync + 'static,
    ) {
        self.shared.set_on_physical_failure(hook);
    }

    pub(crate) fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.runtime_handle
    }

    /// Driver-published cached liveness (never peeks/reads the raw socket).
    pub(crate) fn is_dead(&self) -> bool {
        self.shared.is_dead()
    }

    /// True once the multiplexer is dead, aborting, or has a staged/unpublished
    /// physical failure waiting for driver publication (never peeks the socket).
    pub(crate) fn is_stopping_or_dead(&self) -> bool {
        self.shared.is_stopping_or_dead()
    }

    /// True once `SmpDriver::poll_reads` observed peer EOF (`Ok(0)`), including
    /// across any bounded `eof_grace_cmds` half-close yield.
    pub(crate) fn peer_eof_observed(&self) -> bool {
        self.shared.peer_eof_observed()
    }

    /// True if any session requested explicit shared-connection retirement.
    pub(crate) fn is_retired(&self) -> bool {
        self.shared.retire_requested()
    }

    pub(crate) fn had_truncated_rx_on_failure(&self) -> bool {
        self.shared.truncated_rx_on_failure()
    }

    pub(crate) fn dead_error(&self) -> Error {
        self.shared.dead_error()
    }

    /// Opens a new logical SMP session, allocating a unique SID and queueing `SYN`
    /// under the session-table lock so `SYN`s reach the wire in SID order
    /// (`MC-SMP 3.3.2.2`, `docs/protocols/spec-ambiguities.md`).
    pub(crate) fn open_session(self: &Arc<Self>) -> TdsResult<SmpSession> {
        let entry = self.shared.open_session_entry(
            self.recv_window,
            Arc::clone(&self.growth_pool),
            |entry| {
                self.send_cmd(SmpDriverCmd::Syn {
                    entry: Arc::clone(entry),
                })
                .is_ok()
            },
        )?;

        Ok(SmpSession {
            mux: Arc::clone(self),
            entry,
            attention_outstanding: AtomicBool::new(false),
        })
    }

    /// Gracefully shuts down the SMP connection (`MC-SMP 3.1.4.5`): emits best-effort
    /// `FIN` frames on open sessions and shuts down the underlying stream.
    pub(crate) async fn shutdown(&self, graceful: bool) -> TdsResult<()> {
        // Already-dead graceful shutdown is idempotent even before the driver
        // task repolls and closes `cmd_gate` (`Round-20 #10`), while live
        // post-EOF graceful shutdown (`!is_dead()`) still returns `Err`.
        if graceful && self.is_dead() {
            return Ok(());
        }
        let (done_tx, done_rx) = oneshot::channel();
        let cmd = SmpDriverCmd::Shutdown { graceful, done_tx };
        let res = if graceful {
            self.send_cmd(cmd)
        } else {
            self.send_teardown_cmd(cmd)
        };
        if res.is_err() {
            // Distinguish already-dead idempotence from a live post-EOF
            // rejection while pre-EOF work is still draining (`#14`).
            if graceful && !self.is_dead() {
                return Err(self.dead_error());
            }
            return Ok(());
        }
        match done_rx.await {
            Ok(res) => res,
            Err(_) => Ok(()),
        }
    }

    /// Lock-free, callback-free stop gate: marks the multiplexer dead so no
    /// sibling can open a new SID (`SYN`) or send a frame while the caller
    /// still holds outer locks (such as `MarsConnection::lifecycle`), before
    /// the unlocked `abort()` completes terminal publication.
    pub(crate) fn request_abort_lock_free(&self) {
        self.shared.request_abort();
    }

    /// Synchronously aborts the physical transport without awaiting graceful
    /// shutdown, including while the driver is blocked writing a frame.
    pub(crate) fn abort(&self) {
        self.shared.request_abort();
        let cell = self.io.upgrade();
        self.shared.mark_dead_with_cell(
            FatalSmpError::Closed("SMP transport connection aborted".to_string()),
            cell.as_deref(),
        );
    }

    /// Receive-window growth steps granted to this connection's sessions so far.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn window_growths(&self) -> u64 {
        self.growth_pool.grants()
    }

    /// The `DATA` frames sent so far, as `(inline, queued)`. An idle writer takes a
    /// frame inline ([`write_inline`]), so a test of the driver task's queue
    /// asserts that its frames took it.
    #[cfg(test)]
    pub(crate) fn data_frame_paths(&self) -> (usize, usize) {
        self.shared.data_frame_paths()
    }

    /// Queued `DATA` frames that allocated a buffer, and the written frames'
    /// buffers kept for later ones.
    #[cfg(test)]
    pub(crate) fn frame_buffers(&self) -> (usize, usize) {
        self.shared.frame_buffers()
    }

    /// The capacity of each buffer kept for a later frame: the memory an idle
    /// connection holds for them.
    #[cfg(test)]
    pub(crate) fn kept_frame_capacities(&self) -> Vec<usize> {
        self.shared.kept_frame_capacities()
    }

    #[cfg(test)]
    pub(crate) fn growth_pool_available(&self) -> u32 {
        self.growth_pool.available()
    }

    #[cfg(test)]
    pub(crate) fn active_sid_count(&self) -> usize {
        self.shared.active_sid_count()
    }

    #[cfg(test)]
    pub(crate) fn demand_mode(&self) -> bool {
        self.shared.demand_mode()
    }

    #[cfg(test)]
    pub(crate) fn has_read_waiters(&self) -> bool {
        self.shared.has_read_waiters()
    }
}

/// Handle to one logical SMP session (`SID`) multiplexed over [`SmpMultiplexer`].
#[derive(Debug)]
pub(crate) struct SmpSession {
    mux: Arc<SmpMultiplexer>,
    entry: Arc<SmpSessionEntry>,
    /// An ATTENTION was committed on this session and its acknowledgement has not
    /// been read. Atomic because the interrupted-read path sends ATTENTION through
    /// a clone of the session while the reader still borrows the transport.
    attention_outstanding: AtomicBool,
}

/// Per-frame dispatch options for [`SmpSession::send_data_gated`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SendOptions {
    /// Await the physical wire flush rather than returning once committed.
    pub(crate) await_write: bool,
    /// Attempt an inline write on the caller's thread when the writer is idle.
    pub(crate) inline: bool,
    /// Reject the frame if inbound payload bytes are queued or buffered for
    /// this session (see [`crate::connection::transport::smp::io::holds_payload_for`]).
    pub(crate) require_drained: bool,
    /// Record a stamp-time refusal on the session so a sender dropped after
    /// queueing can still reconcile that nothing reached the wire.
    pub(crate) track_stamp_refusal: bool,
    /// Postcommit driver write-stall watchdog deadline (`None` for ordinary
    /// queries so local query timeouts never abort shared physical I/O, `#9`).
    pub(crate) watchdog_deadline: Option<Instant>,
    /// Whether `send_data_gated` itself applies `deadline` / `cancel` after
    /// wire commit (inline post-write cancel check and Phase-2 `done_rx` wait).
    /// `PacketWriter` passes `false` so writer-supplied deadline/cancel stay
    /// strictly precommit-only inside SMP while the outer `PacketWriter`
    /// `select!` accounts committed EOM packets before surfacing cancellation
    /// or timeout (`Round-20 #2`).
    pub(crate) postcommit_interrupt: bool,
}

impl SmpSession {
    pub(crate) fn sid(&self) -> u16 {
        self.entry.sid
    }

    /// Lock-free `(enqueued_payload_epoch, dequeued_payload_epoch)` snapshot
    /// for detecting late inbound `DATA` arrival or pre-mirror dequeue without
    /// acquiring `entry.core`.
    pub(crate) fn payload_epochs(&self) -> (u64, u64) {
        self.entry.payload_epochs()
    }

    pub(crate) fn checkout_generation(&self) -> u64 {
        self.entry.checkout_generation()
    }

    pub(crate) fn advance_checkout_generation(&self) -> u64 {
        self.entry.advance_checkout_generation()
    }

    /// Synchronizes with `dispatch_frame`'s `entry.core` lock and reports
    /// whether this session's `(enqueued_payload_epoch, dequeued_payload_epoch)`
    /// advanced past `observed` since the carrier snapshot (never re-triggering
    /// on already-inspected queued nonfatal frames). Caller must NOT hold
    /// `MarsClientDisposition::phase` (`lifecycle -> entry.core`).
    pub(crate) fn has_late_payload_since(&self, observed: (u64, u64)) -> bool {
        let _core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.entry.payload_epochs() != observed
    }

    /// Wakes any sender parked on `send_window_notify` (e.g., after
    /// `ResetCarrierGuard::drop` sealed `CARRIER_RELEASED`). Must be called
    /// outside all locks.
    pub(crate) fn wake_send_waiters(&self) {
        self.entry.send_window_notify.notify_waiters();
    }

    /// The multiplexer this session runs on, kept as a connection would keep it.
    #[cfg(test)]
    pub(crate) fn multiplexer(&self) -> Arc<SmpMultiplexer> {
        Arc::clone(&self.mux)
    }

    #[cfg(test)]
    pub(crate) fn lock_core_for_test(
        &self,
    ) -> std::sync::MutexGuard<'_, super::session::SmpSessionCore> {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn try_lock_core_for_test(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, super::session::SmpSessionCore>> {
        self.entry.core.try_lock().ok()
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.mux.is_stopping_or_dead()
    }

    pub(crate) fn attention_outstanding(&self) -> bool {
        self.attention_outstanding.load(Ordering::Acquire)
    }

    pub(crate) fn set_attention_outstanding(&self, outstanding: bool) {
        self.attention_outstanding
            .store(outstanding, Ordering::Release);
    }

    /// Ends the whole connection instead of closing only this session — either
    /// because its request may still run on the server (see
    /// [`FatalSmpError::Retired`]) or because an unparsed withdrawal discarded
    /// unreconciled connection-wide state (`MS-TDS 2.2.1.7`) — and marks it
    /// retired even when it already failed. Takes no lock: callable from any
    /// `Drop`.
    pub(crate) fn retire_connection(&self) {
        self.mux.shared.request_retire();
    }

    /// A session retired this session's connection.
    #[cfg(test)]
    pub(crate) fn connection_retired(&self) -> bool {
        self.mux.shared.retire_requested()
    }

    pub(crate) fn state(&self) -> SmpSessionState {
        #[cfg(test)]
        self.entry.run_before_state_lock();
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state()
    }

    /// The peer closed this session (`MC-SMP 3.1.5.1.3`), and every `DATA`
    /// packet it sent before its `FIN` was taken off the receive queue.
    pub(crate) fn ended_by_peer(&self) -> bool {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        core.state() == SmpSessionState::FinReceived && !core.has_recv_data()
    }

    /// Monotonic count of non-empty inbound `DATA` payloads dequeued so far.
    pub(crate) fn recv_payload_epoch(&self) -> u64 {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_payload_epoch()
    }

    /// True when at least one non-empty received `DATA` payload sits queued on
    /// this session (`Session.ReceivePacketQueue`).
    pub(crate) fn has_queued_recv_bytes(&self) -> bool {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_queued_recv_bytes()
    }

    /// Inspects queued inbound `DATA` payloads regardless of session state
    /// (`Established` or `FinReceived`).
    pub(crate) fn inspect_recv_queue<R>(
        &self,
        f: impl FnOnce(&std::collections::VecDeque<Bytes>) -> R,
    ) -> R {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        f(core.recv_queue())
    }

    /// Atomically snapshots `(recv_payload_epoch, recv_queue)` under a single
    /// `entry.core` lock so `ResetCarrierGuard::drop` detects any non-empty
    /// chunk currently in-flight between dequeue and `carrier_disposition` mirror.
    pub(crate) fn inspect_recv_queue_with_epoch<R>(
        &self,
        f: impl FnOnce(u64, &std::collections::VecDeque<Bytes>) -> R,
    ) -> R {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        f(core.recv_payload_epoch(), core.recv_queue())
    }

    /// Non-blocking check for whether the multiplexer's undispatched read
    /// buffer (`io.rx`) currently holds a `DATA` header/payload prefix for this
    /// session (`holds_payload_for`), using `lock_for_inline` + `ReleaseNotice`
    /// so `SmpDriver` is always woken if `task_wanted` was set during the probe.
    /// Returns `None` when the I/O cell is contended or torn down.
    pub(crate) fn mux_rx_holds_payload(&self) -> Option<bool> {
        super::io::probe_rx_holds_payload_for(&self.mux.io, &self.mux.shared, self.entry.sid)
    }

    /// As [`Self::mux_rx_holds_payload`], depositing any deferred failure hook
    /// into `deferred_sink` inside `SmpIoGuard::drop` (unwind-safe) so callers
    /// holding `MarsConnection` locks can release them first.
    pub(crate) fn mux_rx_holds_payload_into(
        &self,
        deferred_sink: &mut super::io::DeferredFailureHook,
    ) -> Option<bool> {
        super::io::probe_rx_holds_payload_for_into(
            &self.mux.io,
            &self.mux.shared,
            self.entry.sid,
            deferred_sink,
        )
    }

    /// True when the multiplexer's undispatched read buffer (`io.rx`) is
    /// confirmed to hold a non-empty SMP `DATA` header/payload prefix for this
    /// session (`Some(true)`). Returns `false` when `io.rx` holds no bytes for
    /// this SID or when the I/O cell is contended (`None`), so clean concurrent
    /// check-ins are never falsely retired by busy siblings.
    #[cfg(test)]
    pub(crate) fn has_confirmed_rx_payload(&self) -> bool {
        self.mux_rx_holds_payload() == Some(true)
    }

    /// True once the physical multiplexer's terminal RX snapshot finalized
    /// cleanly (zero undispatched bytes in `io.rx` after `io.stopped = true`).
    pub(crate) fn mux_terminal_rx_finalized_clean(&self) -> bool {
        self.mux.shared.terminal_rx_finalized_clean()
    }

    /// Scans `recv_queue` using `base_scanner` and returns `(found_fatal,
    /// exact_epochs)` under a single `entry.core` lock so detached/ordinary
    /// checkouts and verified cache boundaries never rely on unmirrored
    /// carrier dequeue epochs (`Round-20 #4`).
    pub(crate) fn scan_recv_queue_with_exact_epochs(
        &self,
        base_scanner: &crate::connection::transport::network_transport::UnframedTdsServerErrorScanner,
    ) -> (bool, (u64, u64)) {
        self.inspect_recv_queue_with_exact_epochs(|epochs, recv_queue| {
            let mut scanner = base_scanner.clone();
            if !scanner.found {
                for frame in recv_queue {
                    scanner.feed(frame);
                    if scanner.found || scanner.malformed {
                        break;
                    }
                }
            }
            (scanner.found, epochs)
        })
    }

    /// Inspects `recv_queue` and exact synchronized `(enqueued, dequeued)`
    /// payload epochs under a single `entry.core` lock so callers record only
    /// epochs actually covered by the scan (`#2`).
    pub(crate) fn inspect_recv_queue_with_exact_epochs<R>(
        &self,
        f: impl FnOnce((u64, u64), &std::collections::VecDeque<Bytes>) -> R,
    ) -> R {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let epochs = self.entry.payload_epochs();
        f(epochs, core.recv_queue())
    }

    /// Non-I/O direct RX probe that inspects a free cell even when
    /// `task_wanted` is set (waking the driver on unlock), used by
    /// `resolve_inconclusive_rearm_rx` so `task_wanted` never triggers
    /// `Busy -> re-register -> synchronous callback` recursion (`Round-20 #1`).
    pub(crate) fn mux_rx_holds_payload_direct_into(
        &self,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> Option<bool> {
        crate::connection::transport::smp::io::probe_rx_holds_payload_direct_into(
            &self.mux.io,
            &self.mux.shared,
            self.entry.sid,
            deferred_sink,
        )
    }

    /// Unlocked counterpart to [`Self::mux_rx_holds_payload_direct_into`] that
    /// fires any claimed deferred failure hook before returning (`Round-28 #1`).
    pub(crate) fn mux_rx_holds_payload_direct(&self) -> Option<bool> {
        let mut hook = crate::connection::transport::smp::DeferredFailureHook::none();
        let probe = self.mux_rx_holds_payload_direct_into(&mut hook);
        hook.fire();
        probe
    }

    /// Iterative non-recursive step counterpart to [`Self::verify_rx_or_defer`]
    /// (`Round-20 #1`): returns `Err(())` if the cell is already torn down,
    /// `Ok(Some(dirty))` if evaluated immediately (caller loops iteratively),
    /// or `Ok(None)` if deferred to the current holder's `SmpIoGuard::drop`.
    pub(crate) fn try_verify_rx_or_defer_step(
        &self,
        observed_epochs: (u64, u64),
        expected_checkout_gen: u64,
        on_resolved: impl FnOnce(super::io::DeferredRxOutcome) + Send + 'static,
    ) -> Result<Option<super::io::DeferredRxOutcome>, ()> {
        let Some(cell) = self.mux.io.upgrade() else {
            return Err(());
        };
        Ok(cell.try_verify_rx_or_defer_step(
            Arc::clone(&self.entry),
            observed_epochs,
            expected_checkout_gen,
            on_resolved,
        ))
    }

    /// Registers a deferred RX/epoch verification on `SmpReadCell` using a
    /// `SeqCst` Dekker handshake (`io.rx` -> `entry.core`), guarded by
    /// `expected_checkout_gen` so a re-checked-out SID never blames new traffic
    /// on an old checkout (`#1`). Returns `true` if registered or resolved
    /// immediately, or `false` if the physical transport cell is already torn down.
    pub(crate) fn verify_rx_or_defer(
        &self,
        observed_epochs: (u64, u64),
        expected_checkout_gen: u64,
        on_resolved: impl FnOnce(super::io::DeferredRxOutcome) + Send + 'static,
    ) -> bool {
        let Some(cell) = self.mux.io.upgrade() else {
            return false;
        };
        cell.verify_rx_or_defer(
            Arc::clone(&self.entry),
            observed_epochs,
            expected_checkout_gen,
            on_resolved,
        );
        true
    }

    /// Atomically evaluates `(rx_probe_is_unscannable, has_late_payload_since)`
    /// under a single `entry.core` lock (`Round-25 #5`) so a `DATA + FIN`
    /// arriving between an epoch read and a `FinReceived` state read can never
    /// exempt `probe == None` while reusing a stale `late == false`.
    pub(crate) fn rx_unscannable_and_late_since(
        &self,
        probe: Option<bool>,
        observed: (u64, u64),
    ) -> (bool, bool) {
        #[cfg(test)]
        if probe.is_none() {
            self.entry.run_before_state_lock();
        }
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let late = self.entry.payload_epochs() != observed;
        let unscannable = match probe {
            Some(true) => true,
            Some(false) => false,
            None => {
                core.state() != SmpSessionState::FinReceived
                    && !self.mux.shared.terminal_rx_finalized_clean()
            }
        };
        (unscannable, late)
    }

    /// Evaluates whether an already-collected [`Self::mux_rx_holds_payload`]
    /// probe leaves an unscannable inbound payload possible for this session:
    /// an actual `DATA` prefix (`Some(true)`), or a contended I/O cell (`None`)
    /// while the session is still open (`!FinReceived`) and the physical
    /// transport has not already finalized a clean empty terminal RX snapshot.
    /// Once `FinReceived`, `MC-SMP 3.1.5.1.3` forbids further `DATA` for this
    /// SID, and once the physical transport's terminal RX snapshot finalized
    /// cleanly, a dropped `Weak<SmpReadCell>` proves zero partial bytes existed.
    pub(crate) fn rx_probe_is_unscannable(&self, probe: Option<bool>) -> bool {
        match probe {
            Some(true) => true,
            Some(false) => false,
            None => {
                self.state() != SmpSessionState::FinReceived
                    && !self.mux.shared.terminal_rx_finalized_clean()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_state_lock_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        self.entry.set_before_state_lock(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_before_dispatch_core_lock_for_test(
        &self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        self.entry.set_before_dispatch_core_lock(hook);
    }

    /// Inspects queued inbound `DATA` payloads when the peer has already closed
    /// this session (`FinReceived`). Returns `None` in every other state.
    pub(crate) fn inspect_fin_recv_queue<R>(
        &self,
        f: impl FnOnce(&std::collections::VecDeque<Bytes>) -> R,
    ) -> Option<R> {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (core.state() == SmpSessionState::FinReceived).then(|| f(core.recv_queue()))
    }

    /// Receive-window growth this session holds, borrowed from its connection's
    /// pool, in packets.
    pub(crate) fn granted_growth(&self) -> u32 {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .granted_growth()
    }

    /// Frees the session's receive arena when nothing is queued for its reader.
    pub(crate) fn release_recv_arena(&self) {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release_recv_arena();
    }

    #[cfg(test)]
    pub(crate) fn recv_arena_capacity(&self) -> usize {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_arena_capacity()
    }

    /// Enqueues one SMP `DATA` packet after reserving send-window credit and
    /// awaits physical wire flush (`MC-SMP 3.1.4.3`, `3.1.5.2.1`).
    #[cfg(test)]
    pub(crate) async fn send_data(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        self.send_data_with_hook(payload, deadline, cancel, true, true, || {})
            .await
            .map(|_| ())
    }

    /// Enqueues one SMP `DATA` packet after reserving send-window credit, and
    /// invokes `on_enqueued` immediately after the packet is committed to
    /// `SmpDriver` (conservative dispatch boundary for `RESETCONNECTION`
    /// verification). With `inline`, it is written on this thread instead when
    /// nothing else writes ([`write_inline`]). With `await_write` it then awaits
    /// the physical wire flush (`MC-SMP 3.1.4.3`, `3.1.5.2.1`); without, it
    /// returns once the frame is committed; a failed write then fails the whole
    /// transport, which every later send and read reports.
    ///
    /// Returns whether the send suspended until the peer granted credit. Such a
    /// frame is written inline too: its sender waited anyway, and a hand-off to
    /// the driver task would only add a thread wake per `ACK`. A wait that ends
    /// without suspending, on an `ACK` already read, or one for the local quota,
    /// does not count, so every frame written this way follows a yield.
    pub(crate) fn send_data_with_hook(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
        await_write: bool,
        inline: bool,
        mut on_enqueued: impl FnMut(),
    ) -> impl Future<Output = TdsResult<bool>> {
        self.send_data_gated(
            payload,
            deadline,
            cancel,
            SendOptions {
                await_write,
                inline,
                require_drained: false,
                track_stamp_refusal: false,
                watchdog_deadline: deadline,
                postcommit_interrupt: true,
            },
            None,
            move |_| on_enqueued(),
        )
    }

    /// As [`Self::send_data_with_hook`], configured by [`SendOptions`] plus an
    /// optional lock-free `dispatch_gate` (`CARRIER_OPEN -> CARRIER_DISPATCHED`)
    /// claimed under `entry.core` strictly before stamping/queuing so
    /// `on_enqueued` always runs outside `entry.core` and `SmpReadCell`.
    pub(crate) async fn send_data_gated(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
        options: SendOptions,
        dispatch_gate: Option<&CarrierDispatchGate>,
        mut on_enqueued: impl FnMut(Option<TrackedSendHandle>),
    ) -> TdsResult<bool> {
        let SendOptions {
            await_write,
            inline,
            require_drained,
            track_stamp_refusal,
            watchdog_deadline,
            postcommit_interrupt,
        } = options;
        let gate = WriteGate {
            deadline,
            watchdog_deadline,
            cancel,
            require_drained,
            dispatch_gate,
        };
        // Whether the last wait suspended for the peer's credit, and whether any did.
        let mut promote = false;
        let mut waited_for_peer = false;
        let mut coop_checked = inline;
        // Phase 1: wait for send credit and atomically enqueue under entry.core lock.
        let done_rx = loop {
            if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
                return Err(Error::OperationCancelledError(
                    "SMP send cancelled before window credit acquired".to_string(),
                ));
            }
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                return Err(Error::TimeoutError(TimeoutErrorType::String(
                    "Timed out waiting for SMP send window".to_string(),
                )));
            }
            if !coop_checked {
                coop_checked = true;
                tokio::task::coop::consume_budget().await;
            }

            // Written on this thread when nothing else writes ([`write_inline`]).
            if inline || promote {
                match self.mux.write_inline(&self.entry, payload, gate) {
                    InlineWrite::Written => {
                        on_enqueued(None);
                        #[cfg(test)]
                        self.mux.shared.note_data_frame(true);
                        // When called directly (not under `PacketWriter`'s outer
                        // postcommit accounting), cancellation wins as on queued
                        // frames. Under `PacketWriter` (`postcommit_interrupt ==
                        // false`), let `PacketWriter` account the committed EOM
                        // packet first before surfacing cancellation (`Round-20 #2`).
                        if postcommit_interrupt && await_write {
                            if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
                                return Err(Error::OperationCancelledError(
                                    "SMP send cancelled while flushing frame".to_string(),
                                ));
                            }
                            if deadline.is_some_and(|dl| Instant::now() >= dl) {
                                return Err(Error::TimeoutError(TimeoutErrorType::String(
                                    "Timed out waiting for SMP frame write completion".to_string(),
                                )));
                            }
                        }
                        return Ok(waited_for_peer);
                    }
                    InlineWrite::HandedOver(done_rx) => {
                        on_enqueued(None);
                        #[cfg(test)]
                        self.mux.shared.note_data_frame(true);
                        if !await_write {
                            return Ok(waited_for_peer);
                        }
                        break Some(done_rx);
                    }
                    InlineWrite::Rejected => {
                        return Err(Error::ConnectionClosed(
                            "MARS reset carrier guard was dropped before dispatch".to_string(),
                        ));
                    }
                    InlineWrite::NotNow => {}
                }
            }

            // Credit is usually available, so try before registering for a wakeup.
            if let Enqueued::Committed(done_rx) = self.try_enqueue_data(
                payload,
                gate,
                await_write,
                track_stamp_refusal,
                &mut on_enqueued,
            )? {
                break done_rx;
            }
            let notified = self.entry.send_window_notify.notified();
            tokio::pin!(notified);
            // Registered before re-checking, so credit freed in between still wakes it.
            notified.as_mut().enable();
            let peer = match self.try_enqueue_data(
                payload,
                gate,
                await_write,
                track_stamp_refusal,
                &mut on_enqueued,
            )? {
                Enqueued::Committed(done_rx) => break done_rx,
                Enqueued::NoCredit { peer } => peer,
            };
            // Credit comes in an ACK or DATA frame someone must read: counted as a
            // reader while waiting, so the driver task reads for it even while a
            // response streams. That frame may already be buffered, so read it here.
            let _demand = ReadDemand::new(&self.mux.shared);
            if self.mux.shared.demand_mode() {
                self.mux.read_available();
            }

            // Wait for window advancement, deadline, or cancellation.
            let mut parked = false;
            let wait_fut = async {
                let notified = std::future::poll_fn(|cx| {
                    let polled = notified.as_mut().poll(cx);
                    parked |= polled.is_pending();
                    polled
                });
                match deadline {
                    Some(dl) => tokio::time::timeout_at(dl, notified).await.map_err(|_| {
                        Error::TimeoutError(TimeoutErrorType::String(
                            "Timed out waiting for SMP send window".to_string(),
                        ))
                    }),
                    None => {
                        notified.await;
                        Ok(())
                    }
                }
            };

            match cancel {
                Some(handle) => {
                    tokio::select! {
                        biased;
                        _ = handle.cancel_token.cancelled() => {
                            return Err(Error::OperationCancelledError(
                                "SMP send cancelled while waiting for send window".to_string(),
                            ));
                        }
                        res = wait_fut => res?,
                    }
                }
                None => wait_fut.await?,
            }
            promote = peer && parked;
            waited_for_peer |= promote;
        };
        let Some(done_rx) = done_rx else {
            // `done_rx == None` is the queued `await_write == false` path; keep
            // enqueue-only success consistent with inline / handed-over
            // `await_write == false` (`Round-23 #6`).
            return Ok(waited_for_peer);
        };

        // Phase 2: await driver write completion. When `postcommit_interrupt`
        // is `false` (called under `PacketWriter`'s outer `select!`), keep
        // writer-supplied deadline/cancel strictly precommit-only so
        // `PacketWriter` accounts committed EOM packets before reporting local
        // cancellation or timeout (`Round-20 #2`), while still preserving the
        // `watchdog_deadline` timeout classification when the driver aborted a
        // stalled `IGNORE` frame.
        if !postcommit_interrupt {
            return match done_rx.await {
                Ok(Ok(())) => Ok(waited_for_peer),
                _ if watchdog_deadline.is_some_and(|dl| Instant::now() >= dl) => {
                    Err(Error::TimeoutError(TimeoutErrorType::String(
                        "Timed out waiting for SMP frame write completion".to_string(),
                    )))
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(self.mux.dead_error()),
            };
        }

        let await_done = async {
            match deadline {
                Some(dl) => {
                    // Exact per-poll deadline check (`thread:5116795875`): never
                    // use `timeout_at` here, which polls `done_rx` ahead of the
                    // timer and can return `Ok(())` when a queued completion is
                    // already ready on an expired poll or within sub-ms rounding.
                    let mut done_rx = done_rx;
                    let sleep = tokio::time::sleep_until(dl);
                    tokio::pin!(sleep);
                    std::future::poll_fn(|cx| {
                        if Instant::now() >= dl {
                            return Poll::Ready(Err(Error::TimeoutError(
                                TimeoutErrorType::String(
                                    "Timed out waiting for SMP frame write completion".to_string(),
                                ),
                            )));
                        }
                        if let Poll::Ready(res) = std::pin::Pin::new(&mut done_rx).poll(cx) {
                            return Poll::Ready(match res {
                                Ok(Ok(())) if Instant::now() >= dl => {
                                    Err(Error::TimeoutError(TimeoutErrorType::String(
                                        "Timed out waiting for SMP frame write completion"
                                            .to_string(),
                                    )))
                                }
                                Ok(Ok(())) => Ok(()),
                                _ if Instant::now() >= dl => {
                                    Err(Error::TimeoutError(TimeoutErrorType::String(
                                        "Timed out waiting for SMP frame write completion"
                                            .to_string(),
                                    )))
                                }
                                Ok(Err(error)) => Err(error),
                                Err(_) => Err(self.mux.dead_error()),
                            });
                        }
                        if sleep.as_mut().poll(cx).is_ready() {
                            return Poll::Ready(Err(Error::TimeoutError(
                                TimeoutErrorType::String(
                                    "Timed out waiting for SMP frame write completion".to_string(),
                                ),
                            )));
                        }
                        Poll::Pending
                    })
                    .await
                }
                None => match done_rx.await {
                    Ok(res) => res,
                    Err(_) => Err(self.mux.dead_error()),
                },
            }
        };

        match cancel {
            Some(handle) => {
                tokio::select! {
                    biased;
                    _ = handle.cancel_token.cancelled() => Err(Error::OperationCancelledError(
                        "SMP send cancelled while flushing frame".to_string(),
                    )),
                    res = await_done => res,
                }
            }
            None => await_done.await,
        }
        .map(|()| waited_for_peer)
    }

    /// Reserves send credit and enqueues `payload` as one `DATA` frame, atomically
    /// under the session lock so `FIN` cannot overtake it (`MC-SMP 3.1.4.3`).
    fn try_enqueue_data(
        &self,
        payload: &[u8],
        gate: WriteGate<'_>,
        await_write: bool,
        track_stamp_refusal: bool,
        on_enqueued: &mut impl FnMut(Option<TrackedSendHandle>),
    ) -> TdsResult<Enqueued> {
        let WriteGate {
            deadline,
            watchdog_deadline,
            cancel,
            require_drained,
            dispatch_gate,
        } = gate;
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
            return Err(Error::OperationCancelledError(
                "SMP send cancelled before window credit acquired".to_string(),
            ));
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(Error::TimeoutError(TimeoutErrorType::String(
                "Timed out waiting for SMP send window".to_string(),
            )));
        }
        if self.mux.is_stopping_or_dead() {
            return Err(self.mux.dead_error());
        }
        if core.is_closing() || core.state() != SmpSessionState::Established {
            return Err(Error::ConnectionClosed(format!(
                "SMP session {} is closing or closed",
                self.entry.sid
            )));
        }
        if require_drained && core.has_queued_recv_bytes() {
            return Err(Error::ProtocolError(format!(
                "SMP session {} received payload bytes before its next request was sent",
                self.entry.sid
            )));
        }
        // Check a sealed carrier gate BEFORE testing send credit so an orphaned
        // carrier on a credit-exhausted SID fails promptly instead of parking
        // on `send_window_notify`.
        if dispatch_gate.is_some_and(CarrierDispatchGate::is_released) {
            return Err(Error::ConnectionClosed(
                "MARS reset carrier guard was dropped before dispatch".to_string(),
            ));
        }
        if !core.try_reserve_send() {
            return Ok(Enqueued::NoCredit {
                peer: core.awaits_peer_credit(),
            });
        }
        // The payload's only copy: the driver stamps the header slot in place and
        // writes this buffer as is, then hands it back for a later frame.
        let mut frame = self
            .mux
            .shared
            .frame_buffer(SMP_HEADER_SIZE + payload.len());
        frame.resize(SMP_HEADER_SIZE, 0);
        frame.extend_from_slice(payload);
        let (done_tx, done_rx) = if await_write {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let require_drained_epoch = require_drained.then(|| core.recv_payload_epoch());
        let stamp_track = track_stamp_refusal.then(|| {
            core.note_tracked_send_epoch();
            self.entry.begin_tracked_send()
        });
        let cmd = SmpDriverCmd::Data {
            entry: Arc::clone(&self.entry),
            frame,
            deadline: watchdog_deadline,
            credit: SendCreditGuard::new(Arc::clone(&self.entry)),
            done_tx,
            require_drained_epoch,
            stamp_track: stamp_track.as_ref().map(TrackedSendHandle::generation),
        };
        #[cfg(test)]
        self.mux.shared.run_before_data_queued();
        // Claim `CARRIER_OPEN -> CARRIER_DISPATCHED` and bind `stamp_track`
        // strictly under `cmd_gate` AFTER rechecking liveness/cancel/deadline
        // so an expired or cancelled send never flips `CARRIER_DISPATCHED` (`#8`).
        if let Err(send_err) = self.mux.shared.try_send_cmd_checked(
            &self.mux.cmd_tx,
            cmd,
            deadline,
            cancel,
            dispatch_gate,
            stamp_track.as_ref(),
        ) {
            let (returned_cmd, err) = match send_err {
                super::shared::CmdSendError::Closed(c) => (c, self.mux.dead_error()),
                super::shared::CmdSendError::CarrierReleased(c) => (
                    c,
                    Error::ConnectionClosed(
                        "MARS reset carrier guard was dropped before dispatch".to_string(),
                    ),
                ),
                super::shared::CmdSendError::Cancelled(c) => (
                    c,
                    Error::OperationCancelledError(
                        "SMP send cancelled before enqueueing frame".to_string(),
                    ),
                ),
                super::shared::CmdSendError::TimedOut(c) => (
                    c,
                    Error::TimeoutError(TimeoutErrorType::String(
                        "Timed out before enqueueing SMP DATA frame".to_string(),
                    )),
                ),
            };
            // Release credit while holding the lock and disarm guard to avoid
            // re-entrant mutex lock on SendCreditGuard::drop.
            if let SmpDriverCmd::Data { mut credit, .. } = returned_cmd {
                credit.disarm();
            }
            core.release_reserved_send();
            if let Some(track) = stamp_track {
                self.entry.finish_tracked_send(track.generation(), true);
            }
            drop(core);
            self.entry.send_window_notify.notify_waiters();
            return Err(err);
        }
        drop(core);
        #[cfg(test)]
        self.mux.shared.run_before_data_enqueued_callback();
        // Run caller hook strictly OUTSIDE `entry.core` so re-entrant hooks
        // (e.g. querying `session.state()`) never self-deadlock.
        on_enqueued(stamp_track);
        #[cfg(test)]
        self.mux.shared.note_data_frame(false);
        Ok(Enqueued::Committed(done_rx))
    }

    /// True while this exact session instance still owns its SID slot in the
    /// shared session table.
    fn is_registered(&self) -> bool {
        self.mux
            .shared
            .get_session(self.entry.sid)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &self.entry))
    }

    /// Polls for the next non-empty received `DATA` payload (`MC-SMP 3.1.4.2`),
    /// sharing `budget` across session reads within one outer poll.
    ///
    /// Skips 0-byte `DATA` packets (`LENGTH == 16`, `MC-SMP 2.2.5`) without
    /// reporting EOF. Skipped empty payloads, already-queued non-empty payloads
    /// and frames read inline all draw from `budget`; once it reaches zero, a
    /// further read returns `Pending`, having woken the waker in `cx` with `wait`,
    /// so a peer sending empty or fragmented frames cannot hold the caller's
    /// thread. Returns `Ready(Ok(None))` only after peer `FIN` is received
    /// and all queued `DATA` packets have been drained, and `Ready(Err(_))` once the
    /// physical transport is dead and nothing remains queued. With `wait`, on
    /// `Pending` the waker in `cx` is woken by the next inbound `DATA`/`FIN` or
    /// transport death, and the reader counts as waiting until a payload, its
    /// session's end or the transport's death reaches it, or
    /// [`Self::end_read_wait`]. Without `wait` (a synchronous probe) nothing is
    /// registered, so `Pending` only means "not yet".
    ///
    /// While a response streams on the connection ([`SmpShared::demand_mode`]), a
    /// reader whose queue is empty reads the stream itself (see [`read_inline`]),
    /// as the application thread does on a connection without MARS.
    pub(crate) fn poll_recv_chunk_with_budget(
        &self,
        cx: &mut Context<'_>,
        wait: bool,
        budget: &mut usize,
    ) -> Poll<TdsResult<Option<RecvChunk>>> {
        if *budget == 0 {
            if wait {
                cx.waker().wake_by_ref();
            }
            return Poll::Pending;
        }
        let mut charge_data = true;
        loop {
            // Queue pops bypass `AsyncRead::poll_read`, so async reads consume
            // Tokio's cooperative budget explicitly to preserve sibling and
            // cancellation fairness across multi-packet reads. Keep
            // `RestoreOnPending` scoped to `take_recv_data` so it never nests
            // over `read_inline`'s own `poll_read`.
            let coop = if wait && charge_data {
                match tokio::task::coop::poll_proceed(cx) {
                    Poll::Ready(coop) => Some(coop),
                    Poll::Pending => return Poll::Pending,
                }
            } else {
                None
            };
            let budget_before = *budget;
            match self.take_recv_data(budget, charge_data) {
                Taken::Ready(ready) => {
                    if let Some(coop) = coop {
                        coop.made_progress();
                    }
                    return Poll::Ready(ready);
                }
                Taken::Budget => {
                    if let Some(coop) = coop {
                        coop.made_progress();
                    }
                    if wait {
                        cx.waker().wake_by_ref();
                    }
                    return Poll::Pending;
                }
                Taken::Nothing => {
                    if *budget < budget_before
                        && let Some(ref coop) = coop
                    {
                        coop.made_progress();
                    }
                    drop(coop);
                    charge_data = true;
                }
            }
            if wait {
                // Register, then count the wait, before reading: a frame queued from
                // here on wakes this waker, and a driver task woken by the stream
                // finds the wait and reads for it.
                self.entry.recv_waker.register(cx.waker());
                if !self.begin_read_wait() {
                    continue;
                }
            }
            if !self.mux.shared.demand_mode() {
                // The driver task reads everything while no response streams.
                return Poll::Pending;
            }
            match self.mux.read_inline(Some(self.entry.sid), budget) {
                InlineRead::OwnData => {
                    // `read_inline` already charged `budget` for the dispatched frame(s).
                    charge_data = false;
                }
                // The driver task is registered for the stream's next data.
                InlineRead::WouldBlock | InlineRead::Incomplete => return Poll::Pending,
                InlineRead::Budget => {
                    if wait {
                        cx.waker().wake_by_ref();
                    }
                    return Poll::Pending;
                }
                // The holder may be the driver task, having decided not to read
                // before this wait was counted. A failure is published by the task.
                InlineRead::Busy | InlineRead::Stopped => {
                    if wait {
                        self.mux.shared.wake_driver();
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn poll_recv_data_with_budget(
        &self,
        cx: &mut Context<'_>,
        wait: bool,
        budget: &mut usize,
    ) -> Poll<TdsResult<Option<Bytes>>> {
        self.poll_recv_chunk_with_budget(cx, wait, budget)
            .map_ok(|chunk| chunk.map(|chunk| chunk.payload))
    }

    /// Convenience wrapper over [`Self::poll_recv_data_with_budget`] with a fresh
    /// [`MAX_INLINE_FRAMES`] budget for single-frame test polls.
    #[cfg(test)]
    pub(crate) fn poll_recv_data(
        &self,
        cx: &mut Context<'_>,
        wait: bool,
    ) -> Poll<TdsResult<Option<Bytes>>> {
        let mut budget = MAX_INLINE_FRAMES;
        self.poll_recv_data_with_budget(cx, wait, &mut budget)
    }

    /// True once no further inbound frames can arrive because the peer ended
    /// the session or the physical transport died.
    fn is_read_terminal(&self, core: &SmpSessionCore) -> bool {
        self.mux.is_dead()
            || matches!(
                core.state(),
                SmpSessionState::FinReceived | SmpSessionState::Closed
            )
    }

    /// Counts this session's reader as waiting unless something already reached
    /// it: queued data, its session's end, an unstamped session's teardown
    /// removal, or the transport's death. `false` means take that instead.
    fn begin_read_wait(&self) -> bool {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if core.has_recv_data() || self.is_read_terminal(&core) {
            return false;
        }
        if core.is_closing() && !core.is_syn_stamped() {
            drop(core);
            if !self.is_registered() {
                return false;
            }
            core = self
                .entry
                .core
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if core.has_recv_data() || self.is_read_terminal(&core) {
                return false;
            }
        }
        if core.begin_reader_wait() {
            self.mux.shared.add_read_waiter();
        }
        true
    }

    /// Ends this session reader's wait, for a read abandoned while it waited (a
    /// cancellation or a lookahead's deadline), so the driver task stops reading
    /// for it.
    pub(crate) fn end_read_wait(&self) {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if core.end_reader_wait() {
            self.mux.shared.remove_read_waiter();
        }
    }

    /// One non-blocking receive attempt, without registering a waker. Anything it
    /// returns ends the reader's wait. Each empty `DATA` payload it skips costs a
    /// unit of `budget` (leaving remaining empty frames queued at zero); a
    /// non-empty payload costs one when `charge_data` is true (already-queued
    /// frames not yet charged by `read_inline`).
    fn take_recv_data(&self, budget: &mut usize, charge_data: bool) -> Taken {
        loop {
            let (payload, should_ack, pre_stamp, recv_epoch) = {
                let mut core = self
                    .entry
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if core.front_recv_is_empty() {
                    if *budget == 0 {
                        return Taken::Budget;
                    }
                    *budget -= 1;
                }
                // Captured under `entry.core` lock at dequeue time: if an
                // outbound DATA frame is still queued unstamped (`reserved_sends > 0`),
                // these bytes cannot be the response to that queued request even
                // if `SmpDriver` stamps it before the reader frames or parses them.
                let pre_stamp = core.reserved_sends() > 0;
                let consumed = core.consume_recv_packet(Instant::now);
                let recv_epoch = core.recv_payload_epoch();
                if let Some((ref payload, _)) = consumed
                    && !payload.is_empty()
                {
                    self.entry.note_dequeued_payload();
                }
                if consumed.is_none() && !self.is_read_terminal(&core) {
                    let maybe_dropped_unstamped = core.is_closing() && !core.is_syn_stamped();
                    drop(core);
                    if maybe_dropped_unstamped && !self.is_registered() {
                        self.end_read_wait();
                        return Taken::Ready(if self.mux.is_dead() {
                            Err(self.mux.dead_error())
                        } else {
                            Ok(None)
                        });
                    }
                    return Taken::Nothing;
                }
                if core.end_reader_wait() {
                    self.mux.shared.remove_read_waiter();
                }
                match consumed {
                    Some((payload, should_ack)) => (payload, should_ack, pre_stamp, recv_epoch),
                    None if self.mux.is_dead() => {
                        return Taken::Ready(Err(self.mux.dead_error()));
                    }
                    None => return Taken::Ready(Ok(None)),
                }
            };
            if should_ack && !self.mux.write_ack_inline(&self.entry) {
                let _ = self.mux.send_cmd(SmpDriverCmd::Ack {
                    entry: Arc::clone(&self.entry),
                });
            }
            if !payload.is_empty() {
                if charge_data {
                    *budget = budget.saturating_sub(1);
                }
                return Taken::Ready(Ok(Some(RecvChunk {
                    payload,
                    pre_stamp,
                    recv_epoch,
                })));
            }
        }
    }

    /// Records whether a response is being streamed to this session: whether the
    /// last TDS packet its reader framed lacked `EOM` (`MS-TDS 2.2.3.1.2`).
    ///
    /// When the last streaming session on the connection stops, the driver task,
    /// which did not poll the stream meanwhile, reads eagerly again. This reader
    /// catches up with what arrived within the caller's remaining `budget` and
    /// leaves the task registered for more without waking it when catch-up
    /// finishes inline; when `budget` is exhausted (or the stream is busy or
    /// hit a failure), it wakes the driver task so one outer poll never exceeds
    /// its frame budget. Until a pass catches up, admission waits for that
    /// ([`SmpShared::idle_catch_up_pending`]), so an idle connection can still
    /// recover.
    pub(crate) fn set_streaming_with_budget(&self, streaming: bool, budget: &mut usize) {
        if self
            .mux
            .shared
            .set_session_streaming(&self.entry, streaming)
        {
            self.mux.read_available_with_budget(budget);
        }
    }

    /// Test convenience wrapper for [`Self::set_streaming_with_budget`] with a
    /// fresh [`MAX_INLINE_FRAMES`] budget.
    #[cfg(test)]
    pub(crate) fn set_streaming(&self, streaming: bool) {
        let mut budget = MAX_INLINE_FRAMES;
        self.set_streaming_with_budget(streaming, &mut budget);
    }

    /// Dispatches what the stream holds when a response streams and nobody may be
    /// reading, for tests that observe a session's state without reading it.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_received(&self) {
        if self.mux.shared.demand_mode() {
            self.mux.read_available();
        }
    }

    pub(crate) fn probe_arrived(&self) -> ReuseProbe {
        self.mux.probe_arrived()
    }

    pub(crate) async fn see_arrived(&self) -> bool {
        self.mux.see_arrived().await
    }

    /// Non-blocking pop of the next non-empty received `DATA` payload, skipping at
    /// most [`MAX_INLINE_FRAMES`] empty ones; `Ok(None)` when nothing is buffered,
    /// at EOF, and past that budget.
    #[cfg(test)]
    pub(crate) fn try_recv_data(&self) -> TdsResult<Option<Bytes>> {
        let mut budget = MAX_INLINE_FRAMES;
        match self.take_recv_data(&mut budget, true) {
            Taken::Ready(result) => result.map(|chunk| chunk.map(|chunk| chunk.payload)),
            Taken::Nothing | Taken::Budget => Ok(None),
        }
    }

    /// Reads the next non-empty `DATA` payload for this session; see
    /// [`Self::poll_recv_data`].
    #[cfg(test)]
    pub(crate) async fn recv_data(&self) -> TdsResult<Option<Bytes>> {
        std::future::poll_fn(|cx| self.poll_recv_data(cx, true)).await
    }

    /// Linearizes `FIN` behind all committed `DATA` on this SID without blocking
    /// (`MC-SMP 3.1.4.4`). Idempotent if already closing/closed.
    pub(crate) fn enqueue_fin(&self) -> Option<oneshot::Receiver<TdsResult<()>>> {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !core.mark_closing() {
            return None;
        }
        let (done_tx, done_rx) = oneshot::channel();
        let _ = self.mux.send_cmd(SmpDriverCmd::Fin {
            entry: Arc::clone(&self.entry),
            done_tx,
        });
        drop(core);
        self.entry.send_window_notify.notify_waiters();
        Some(done_rx)
    }

    /// Sends `FIN` on this session and awaits wire flush (does not block for peer `FIN`,
    /// which is handled asynchronously by `SmpDriver` to recycle the SID).
    #[cfg(test)]
    pub(crate) async fn close(&self) -> TdsResult<()> {
        if let Some(done_rx) = self.enqueue_fin() {
            match done_rx.await {
                Ok(res) => res,
                Err(_) => Ok(()),
            }
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_queue_len(&self) -> usize {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_queue_len()
    }

    /// The highest stamped outbound `DATA` sequence number on this session.
    #[cfg(test)]
    pub(crate) fn seq_num_for_send(&self) -> u32 {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .seq_num_for_send()
    }

    /// The peer's send window, the highest sequence number its `ACK`s granted
    /// (`HighWaterForSend`), for tests that wait for an `ACK` to be dispatched.
    #[cfg(test)]
    pub(crate) fn peer_window(&self) -> u32 {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .high_water_for_send()
    }
}

/// One non-empty inbound `[MC-SMP]` `DATA` payload paired with whether it was
/// dequeued while an outbound `DATA` frame was still queued unstamped.
pub(crate) struct RecvChunk {
    pub(crate) payload: Bytes,
    pub(crate) pre_stamp: bool,
    pub(crate) recv_epoch: u64,
}

/// What one non-blocking receive attempt found ([`SmpSession::take_recv_data`]).
enum Taken {
    /// A payload, the session's end, or the transport's failure.
    Ready(TdsResult<Option<RecvChunk>>),
    /// Nothing queued.
    Nothing,
    /// The budget ran out with empty `DATA` payloads still queued.
    Budget,
}

/// Outcome of one attempt to enqueue a `DATA` frame.
enum Enqueued {
    /// No send credit yet: `peer` when the peer's window is spent, otherwise the
    /// local quota is full.
    NoCredit { peer: bool },
    /// Committed to the driver, with its write completion when one was requested.
    Committed(Option<oneshot::Receiver<TdsResult<()>>>),
}

/// Counts a sender waiting for send credit as a reader for as long as it waits.
struct ReadDemand<'a>(&'a SmpShared);

impl<'a> ReadDemand<'a> {
    fn new(shared: &'a SmpShared) -> Self {
        shared.add_read_waiter();
        Self(shared)
    }
}

impl Drop for ReadDemand<'_> {
    fn drop(&mut self) {
        self.0.remove_read_waiter();
    }
}

impl Drop for SmpSession {
    fn drop(&mut self) {
        self.end_read_wait();
        if self.mux.shared.clear_session_streaming(&self.entry) {
            // Back to eager reads; nothing may otherwise wake the task for them.
            self.mux.shared.wake_driver();
        }
        // Ensure a dropped SMP session always transitions out of Established so the
        // server can reclaim the session and return FIN to recycle its SID.
        if !self.mux.is_stopping_or_dead() {
            let _ = self.enqueue_fin();
        }
    }
}

#[cfg(test)]
mod tests;
