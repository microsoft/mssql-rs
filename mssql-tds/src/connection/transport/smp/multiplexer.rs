// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` connection multiplexer and per-session async handle.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Context, Poll, Wake, Waker};

use bytes::Bytes;
use futures::task::AtomicWaker;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::driver::{
    InlineRead, InlineWrite, MAX_INLINE_FRAMES, SmpDriver, SmpDriverCmd, SmpReadCell, read_inline,
    write_ack_inline, write_inline,
};
use crate::connection::transport::smp::header::SMP_HEADER_SIZE;
use crate::connection::transport::smp::session::{
    MAX_LOCAL_INFLIGHT_SENDS_PER_SID, SmpRecvGrowthPool, SmpRecvWindow, SmpSessionCore,
    SmpSessionState,
};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};

/// Written `DATA` frame buffers a connection keeps for its senders' next queued
/// frames. A session queues at most [`MAX_LOCAL_INFLIGHT_SENDS_PER_SID`] frames for
/// the driver task, so one long message cycles through about that many, and an
/// idle connection keeps at most this many frames' worth of memory.
const SPARE_FRAMES: usize = MAX_LOCAL_INFLIGHT_SENDS_PER_SID as usize;

#[derive(Debug, Clone)]
pub(crate) enum FatalSmpError {
    Protocol(String),
    Closed(String),
    /// The physical stream failed a read, write or flush.
    Io(SharedIoError),
    /// A session whose request may still run on the server could not be settled,
    /// so the connection was ended rather than the session closed: a `FIN` then
    /// puts the server session in the kill state (spec-ambiguities.md, MC-SMP
    /// 3.1.4.4).
    Retired(String),
}

impl FatalSmpError {
    /// A protocol violation, keeping the message of the error that reports it:
    /// its `Display` would name the category a second time.
    pub(crate) fn protocol(error: Error) -> Self {
        match error {
            Error::ProtocolError(message) => Self::Protocol(message),
            other => Self::Protocol(other.to_string()),
        }
    }

    pub(crate) fn io(context: &'static str, error: std::io::Error) -> Self {
        Self::Io(SharedIoError {
            context,
            error: Arc::new(error),
        })
    }

    /// The error every session the failure ends reports. A stream failure keeps
    /// its `io::ErrorKind`, with the original error as its source, as on a plain
    /// connection.
    pub(crate) fn to_tds_error(&self) -> Error {
        match self {
            Self::Protocol(msg) => Error::ProtocolError(msg.clone()),
            Self::Closed(msg) | Self::Retired(msg) => Error::ConnectionClosed(msg.clone()),
            Self::Io(shared) => Error::Io(std::io::Error::new(shared.error.kind(), shared.clone())),
        }
    }
}

/// A physical stream I/O failure, shared by the errors of every session it ends.
#[derive(Debug, Clone)]
pub(crate) struct SharedIoError {
    context: &'static str,
    error: Arc<std::io::Error>,
}

impl std::fmt::Display for SharedIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.error)
    }
}

impl std::error::Error for SharedIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.error)
    }
}

/// Called once, when the physical transport fails, with a probe answering whether
/// a session retired the connection (see [`FatalSmpError::Retired`]). The probe
/// stays current after the failure is published: a session can retire the
/// connection after that, before its request releases its admission, so the hook
/// asks it under the lock that releases admissions.
type PhysicalFailureHook = Box<dyn Fn(&dyn Fn() -> bool) + Send + Sync>;

const RETIRED_MESSAGE: &str =
    "MARS connection retired: a session whose request may still run could not be settled";

/// Shared state for a single SMP session (`SID`).
pub(crate) struct SmpSessionEntry {
    pub(crate) sid: u16,
    pub(crate) core: Mutex<SmpSessionCore>,
    /// Waker of the session's single reader (the owning `NetworkTransport`), woken
    /// on inbound `DATA`/`FIN` and when the physical transport dies.
    pub(crate) recv_waker: AtomicWaker,
    pub(crate) send_window_notify: Notify,
    /// A response is being streamed to this session; see [`SmpSession::set_streaming`].
    streaming: AtomicBool,
}

impl std::fmt::Debug for SmpSessionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmpSessionEntry")
            .field("sid", &self.sid)
            .finish()
    }
}

impl SmpSessionEntry {
    pub(crate) fn new(
        sid: u16,
        window: SmpRecvWindow,
        growth_pool: Arc<SmpRecvGrowthPool>,
    ) -> Self {
        Self {
            sid,
            core: Mutex::new(SmpSessionCore::new(sid, window, growth_pool)),
            recv_waker: AtomicWaker::new(),
            send_window_notify: Notify::new(),
            streaming: AtomicBool::new(false),
        }
    }
}

/// Cancellation-safe RAII guard holding one reserved outbound `DATA` credit.
///
/// Transferred into `SmpDriverCmd::Data` atomically under `entry.core` lock.
/// Disarmed by `SmpDriver` when `stamp_data` decrements `reserved_sends`, or
/// explicitly on enqueue failure while holding the lock (preventing re-entrant
/// lock acquisition). If the driver drops queued commands on shutdown, `Drop`
/// releases the credit and wakes waiting senders.
pub(crate) struct SendCreditGuard {
    entry: Option<Arc<SmpSessionEntry>>,
}

impl SendCreditGuard {
    fn new(entry: Arc<SmpSessionEntry>) -> Self {
        Self { entry: Some(entry) }
    }

    pub(crate) fn disarm(&mut self) {
        self.entry = None;
    }
}

impl Drop for SendCreditGuard {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            {
                let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                core.release_reserved_send();
            }
            entry.send_window_notify.notify_waiters();
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionTable {
    pub(crate) entries: HashMap<u16, Arc<SmpSessionEntry>>,
    pub(crate) next_sid_hint: u16,
}

impl SessionTable {
    fn allocate_sid(&mut self) -> Option<u16> {
        // Scan all 65,536 SIDs starting from hint; never reuse a SID still present
        // in `entries` (including FinSent sessions awaiting peer FIN, MC-SMP 3.1.4.4).
        // Until the SIDs wrap, the hint is one past the highest SID opened, the only
        // new SID SQL Server accepts (spec-ambiguities.md, MC-SMP 3.3.2.2).
        let start = self.next_sid_hint;
        for offset in 0..=u16::MAX {
            let candidate = start.wrapping_add(offset);
            if !self.entries.contains_key(&candidate) {
                self.next_sid_hint = candidate.wrapping_add(1);
                return Some(candidate);
            }
        }
        None
    }
}

/// Shared state owned jointly by [`SmpMultiplexer`] and [`SmpDriver`].
pub(crate) struct SmpShared {
    pub(crate) dead: AtomicBool,
    pub(crate) fatal_error: Mutex<Option<FatalSmpError>>,
    pub(crate) sessions: Mutex<SessionTable>,
    on_physical_failure: Mutex<Option<PhysicalFailureHook>>,
    /// Set by [`SmpMultiplexer::abort`] and [`SmpSession::retire_connection`].
    /// Unlike a queued command, the driver sees it on its next poll even while a
    /// frame write is pending on the stream.
    abort_requested: AtomicBool,
    /// A session retired the connection ([`SmpSession::retire_connection`]),
    /// possibly after a failure was published.
    retire_requested: AtomicBool,
    /// Waker of the driver task, woken by an abort request.
    driver_waker: AtomicWaker,
    /// Sessions a response is being streamed to ([`SmpSession::set_streaming`])
    /// in the low [`STREAMING_BITS`], and the catch-up epoch above them, bumped as
    /// each streamed response ends. One atomic, so the end of the last stream asks
    /// for a catch-up in the same step that ends demand mode, and a read pass that
    /// started before that step can never acknowledge it.
    stream_state: AtomicU64,
    /// Session readers waiting on an empty receive queue and senders waiting for
    /// send credit: the driver task reads for them while a response streams.
    read_waiters: AtomicUsize,
    /// The latest catch-up epoch a read pass started at and ended on an empty
    /// stream, having dispatched everything that arrived before it.
    caught_up: AtomicU64,
    /// Notified as `caught_up` advances and as the connection dies.
    caught_up_notify: Notify,
    /// Commands queued for the driver task that it has not taken yet: frames are
    /// written inline only while there are none, so none waits behind them.
    queued_cmds: AtomicUsize,
    /// Buffers of written `DATA` frames, which the driver task hands back for the
    /// next queued frame, at most [`SPARE_FRAMES`].
    spare_frames: Mutex<Vec<Vec<u8>>>,
    /// `DATA` frames sent inline and through the driver task's queue, so a test
    /// can assert which path its sends took.
    #[cfg(test)]
    inline_data_frames: AtomicUsize,
    #[cfg(test)]
    queued_data_frames: AtomicUsize,
    /// Queued `DATA` frames that found no spare buffer.
    #[cfg(test)]
    frame_buffers_allocated: AtomicUsize,
    /// Runs once a `DATA` frame's send credit is reserved and before the frame is
    /// queued, with its session locked: when a driver task ending on another
    /// thread leaves the sender a closed queue.
    #[cfg(test)]
    before_data_queued: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Bits of [`SmpShared::stream_state`] counting streaming sessions, more than
/// the 65,536 SIDs a connection can have.
const STREAMING_BITS: u32 = 20;
const STREAMING_MASK: u64 = (1 << STREAMING_BITS) - 1;
/// Ends a stream: one fewer streaming session, the next catch-up epoch.
const END_STREAM: u64 = (1 << STREAMING_BITS) - 1;

/// The driver task's waker, as session readers poll the stream with it: a read
/// that would block leaves the task, not the reader's future, registered.
impl Wake for SmpShared {
    fn wake(self: Arc<Self>) {
        self.wake_driver();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_driver();
    }
}

impl SmpShared {
    pub(crate) fn new() -> Self {
        Self {
            dead: AtomicBool::new(false),
            fatal_error: Mutex::new(None),
            sessions: Mutex::new(SessionTable::default()),
            on_physical_failure: Mutex::new(None),
            abort_requested: AtomicBool::new(false),
            retire_requested: AtomicBool::new(false),
            driver_waker: AtomicWaker::new(),
            stream_state: AtomicU64::new(0),
            read_waiters: AtomicUsize::new(0),
            caught_up: AtomicU64::new(0),
            caught_up_notify: Notify::new(),
            queued_cmds: AtomicUsize::new(0),
            spare_frames: Mutex::new(Vec::new()),
            #[cfg(test)]
            inline_data_frames: AtomicUsize::new(0),
            #[cfg(test)]
            queued_data_frames: AtomicUsize::new(0),
            #[cfg(test)]
            frame_buffers_allocated: AtomicUsize::new(0),
            #[cfg(test)]
            before_data_queued: Mutex::new(None),
        }
    }

    pub(crate) fn wake_driver(&self) {
        self.driver_waker.wake();
    }

    // The demand counters are changed and read `SeqCst`. A reader counts its wait
    // and then reads the mode (returning without reading inline when no response
    // streams), while the driver task reads the mode and then the waits: only a
    // single order over all four accesses ensures one of them sees the other.

    /// A response streams on the connection: the driver task reads only while
    /// someone waits, and session readers read the stream themselves.
    ///
    /// On Windows, polling a socket that has nothing re-arms its AFD poll, and
    /// each send of the response would then wake a parked thread of this process
    /// from SQL Server's sending thread, on SQL Server's CPU (over loopback).
    pub(crate) fn demand_mode(&self) -> bool {
        self.stream_state.load(Ordering::SeqCst) & STREAMING_MASK > 0
    }

    pub(crate) fn has_read_waiters(&self) -> bool {
        self.read_waiters.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn add_read_waiter(&self) {
        self.read_waiters.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn remove_read_waiter(&self) {
        self.read_waiters.fetch_sub(1, Ordering::SeqCst);
    }

    fn add_streaming_session(&self) {
        self.stream_state.fetch_add(1, Ordering::SeqCst);
    }

    /// `true` when it was the last one: the driver task reads eagerly again. What
    /// arrived meanwhile may be unread until a read pass catches up, so the same
    /// step asks for a catch-up: whoever sees the mode change also sees it pending.
    fn remove_streaming_session(&self) -> bool {
        // Never borrows from the epoch: this session was counted.
        self.stream_state.fetch_add(END_STREAM, Ordering::SeqCst) & STREAMING_MASK == 1
    }

    pub(crate) fn catch_up_epoch(&self) -> u64 {
        self.stream_state.load(Ordering::SeqCst) >> STREAMING_BITS
    }

    pub(crate) fn note_caught_up(&self, epoch: u64) {
        if self.caught_up.fetch_max(epoch, Ordering::SeqCst) < epoch {
            self.caught_up_notify.notify_waiters();
        }
    }

    fn caught_up_to(&self, epoch: u64) -> bool {
        self.caught_up.load(Ordering::SeqCst) >= epoch
    }

    /// Ends a streamed response with no session, as one dropped mid-stream does.
    #[cfg(test)]
    pub(crate) fn end_stream(&self) {
        self.add_streaming_session();
        self.remove_streaming_session();
    }

    fn cmd_queued(&self) {
        self.queued_cmds.fetch_add(1, Ordering::Relaxed);
    }

    /// The driver task took a queued command.
    pub(crate) fn cmd_taken(&self) {
        self.queued_cmds.fetch_sub(1, Ordering::Relaxed);
    }

    /// Only a hint for fairness: a frame of one session written inline just as
    /// another session queues one overtakes it, which `[MC-SMP]` allows. Each
    /// session's own order is kept by its fences ([`write_inline`]).
    pub(crate) fn has_queued_cmds(&self) -> bool {
        self.queued_cmds.load(Ordering::Relaxed) > 0
    }

    /// An empty buffer for a queued `DATA` frame of `len` bytes: a written
    /// frame's ([`Self::recycle_frame`]) when one is spare, grown only to fit,
    /// so a kept buffer holds no more than the largest frame it carried.
    fn frame_buffer(&self, len: usize) -> Vec<u8> {
        let spare = self
            .spare_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let Some(mut frame) = spare else {
            #[cfg(test)]
            self.frame_buffers_allocated.fetch_add(1, Ordering::Relaxed);
            return Vec::with_capacity(len);
        };
        // Cleared first: a reservation counts past the written frame still in it.
        frame.clear();
        frame.reserve_exact(len);
        frame
    }

    /// Keeps a written `DATA` frame's buffer for the next queued frame, unless
    /// [`SPARE_FRAMES`] are already kept.
    pub(crate) fn recycle_frame(&self, frame: Vec<u8>) {
        let mut spare = self
            .spare_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if spare.len() < SPARE_FRAMES {
            spare.push(frame);
        }
    }

    /// Counts a `DATA` frame sent inline or queued for the driver task.
    #[cfg(test)]
    fn note_data_frame(&self, inline: bool) {
        let frames = if inline {
            &self.inline_data_frames
        } else {
            &self.queued_data_frames
        };
        frames.fetch_add(1, Ordering::Relaxed);
    }

    /// Sets the hook run between a `DATA` frame's credit reservation and its
    /// queueing.
    #[cfg(test)]
    pub(crate) fn set_before_data_queued(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_data_queued.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_before_data_queued(&self) {
        let hook = self.before_data_queued.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Frames that arrived while a response streamed may still be unread: a
    /// response streams, or the last one ended and no read pass caught up since.
    /// A `FIN` among them is not yet known to its session.
    pub(crate) fn arrivals_unseen(&self) -> bool {
        let state = self.stream_state.load(Ordering::SeqCst);
        state & STREAMING_MASK > 0
            || self.caught_up.load(Ordering::SeqCst) < state >> STREAMING_BITS
    }

    /// No response streams, but the last one ended and no read pass caught up
    /// since: an end of stream that arrived meanwhile may be unread while the
    /// connection is idle.
    pub(crate) fn idle_catch_up_pending(&self) -> bool {
        let state = self.stream_state.load(Ordering::SeqCst);
        state & STREAMING_MASK == 0
            && self.caught_up.load(Ordering::SeqCst) < state >> STREAMING_BITS
    }

    /// Asks the driver to abort the physical stream at its next poll.
    fn request_abort(&self) {
        self.abort_requested.store(true, Ordering::Release);
        self.driver_waker.wake();
    }

    /// Asks the driver to end the connection as [`FatalSmpError::Retired`], and
    /// marks it retired even when it already failed, so its failure hook never
    /// recovers it. It takes no lock, so it is safe from any `Drop`; the hook runs
    /// on the driver task.
    fn request_retire(&self) {
        self.retire_requested.store(true, Ordering::Release);
        self.request_abort();
    }

    /// Registers the driver's waker, then reports whether an abort was requested.
    pub(crate) fn poll_abort_requested(&self, cx: &Context<'_>) -> bool {
        self.driver_waker.register(cx.waker());
        self.abort_requested.load(Ordering::Acquire)
    }

    /// A session retired the connection (see [`Self::request_retire`]).
    pub(crate) fn retire_requested(&self) -> bool {
        self.retire_requested.load(Ordering::Acquire)
    }

    /// Dead once the driver failed, and already once an abort is requested, so
    /// nothing is sent, and no session is opened or closed with a `FIN`, while the
    /// driver catches up.
    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire) || self.abort_requested.load(Ordering::Acquire)
    }

    pub(crate) fn dead_error(&self) -> Error {
        self.fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(FatalSmpError::to_tds_error)
            .unwrap_or_else(|| {
                Error::ConnectionClosed("SMP transport connection is closed".to_string())
            })
    }

    /// Marks the physical SMP transport dead, invokes any registered failure
    /// hook once, and wakes every session reader and writer.
    ///
    /// A failure published after a retirement was requested is reported as
    /// [`FatalSmpError::Retired`], whichever path publishes it (an abort, an end
    /// of stream, a write error). The hook does not take that from the error: its
    /// probe still answers a retirement requested after the failure is published.
    pub(crate) fn mark_dead(&self, error: FatalSmpError) {
        let error = if self.retire_requested() {
            FatalSmpError::Retired(RETIRED_MESSAGE.to_string())
        } else {
            error
        };
        self.fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(error);

        let was_dead = self.dead.swap(true, Ordering::AcqRel);
        if !was_dead {
            let hook = self
                .on_physical_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hook) = hook {
                hook(&|| self.retire_requested());
            }
        }

        let entries: Vec<Arc<SmpSessionEntry>> = {
            let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            table.entries.values().cloned().collect()
        };
        for entry in entries {
            entry.recv_waker.wake();
            entry.send_window_notify.notify_waiters();
        }
        self.caught_up_notify.notify_waiters();
    }

    pub(crate) fn remove_sid(&self, sid: u16) {
        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.remove(&sid);
    }

    pub(crate) fn get_session(&self, sid: u16) -> Option<Arc<SmpSessionEntry>> {
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.get(&sid).cloned()
    }

    pub(crate) fn all_sessions(&self) -> Vec<Arc<SmpSessionEntry>> {
        let table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        table.entries.values().cloned().collect()
    }
}

/// Physical `[MC-SMP]` multiplexer running a single full-duplex [`SmpDriver`] task.
pub(crate) struct SmpMultiplexer {
    pub(crate) shared: Arc<SmpShared>,
    pub(crate) cmd_tx: mpsc::UnboundedSender<SmpDriverCmd>,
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

/// The last handle gone ends the driver. Dropping `cmd_tx` alone does not: the
/// driver sees a closed channel only between writes, so a write its peer stopped
/// reading would keep the task and the stream forever.
impl Drop for SmpMultiplexer {
    fn drop(&mut self) {
        self.shared.request_abort();
    }
}

impl SmpMultiplexer {
    /// Starts the background full-duplex [`SmpDriver`] owning `stream`. Sessions
    /// advertise `recv_window.base` packets of receive credit and grow towards
    /// `recv_window.max` while their readers keep up (see [`SmpSessionCore::new`]);
    /// a plain `u32` is a window that never grows. Must be called within an active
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

    /// Writes one `DATA` frame on the sender's thread; see [`write_inline`].
    fn write_inline(
        &self,
        entry: &SmpSessionEntry,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> InlineWrite {
        write_inline(
            &self.io,
            &self.shared,
            &self.driver_waker,
            entry,
            payload,
            deadline,
        )
    }

    /// Writes a session's `ACK` on the reader's thread; see [`write_ack_inline`].
    fn write_ack_inline(&self, entry: &SmpSessionEntry) -> bool {
        write_ack_inline(&self.io, &self.shared, &self.driver_waker, entry)
    }

    /// Reads what the stream holds on the caller's thread, leaving the driver task
    /// registered for more, or wakes the task when this thread cannot.
    fn read_available(&self) {
        if self.dispatch_arrived() != InlineRead::WouldBlock {
            self.shared.wake_driver();
        }
    }

    /// Dispatches everything that arrived, within one read budget. Only
    /// `WouldBlock` means all of it was seen.
    fn dispatch_arrived(&self) -> InlineRead {
        let mut budget = MAX_INLINE_FRAMES;
        self.read_inline(None, &mut budget)
    }

    /// See [`SmpShared::idle_catch_up_pending`].
    pub(crate) fn idle_catch_up_pending(&self) -> bool {
        self.shared.idle_catch_up_pending()
    }

    /// Before a cached session is reused: when frames that arrived may be unread
    /// ([`SmpShared::arrivals_unseen`]), dispatches them, so a `FIN` the server
    /// sent for that session is seen, as the eager driver task would have seen it.
    /// `false` when that could not finish now, and the cached sessions cannot be
    /// trusted.
    pub(crate) fn saw_arrived(&self) -> bool {
        !self.shared.arrivals_unseen() || self.dispatch_arrived() == InlineRead::WouldBlock
    }

    /// Waits until a read pass that started after this call found the stream
    /// empty, so everything that arrived before the call was dispatched: its own
    /// pass, or else the driver task's, which reads for it meanwhile and records
    /// such a pass ([`SmpShared::note_caught_up`]). A pass that leaves frames
    /// unread proves nothing. `false` when the transport failed or is shutting
    /// down instead; the driver task publishes why.
    pub(crate) async fn see_arrived(&self) -> bool {
        let epoch = self.shared.catch_up_epoch();
        let _demand = ReadDemand::new(&self.shared);
        loop {
            let caught_up = self.shared.caught_up_notify.notified();
            tokio::pin!(caught_up);
            // Registered before checking, so a pass or failure in between still wakes it.
            caught_up.as_mut().enable();
            // Death first: no pass records a catch-up or notifies after it, and the
            // stream may stay busy with a holder that cannot know.
            if self.shared.is_dead() {
                return false;
            }
            if self.shared.caught_up_to(epoch) {
                return true;
            }
            let mut budget = MAX_INLINE_FRAMES;
            match self.read_inline(None, &mut budget) {
                InlineRead::WouldBlock => return true,
                InlineRead::Stopped => return false,
                InlineRead::Busy | InlineRead::Budget | InlineRead::OwnData => {
                    self.shared.wake_driver();
                    caught_up.await;
                }
            }
        }
    }

    /// Queues `cmd` for the driver task, counted until the task takes it.
    pub(crate) fn send_cmd(
        &self,
        cmd: SmpDriverCmd,
    ) -> Result<(), mpsc::error::SendError<SmpDriverCmd>> {
        self.shared.cmd_queued();
        let sent = self.cmd_tx.send(cmd);
        if sent.is_err() {
            self.shared.cmd_taken();
        }
        sent
    }

    /// Registers a one-shot callback fired atomically on the first physical
    /// transport failure (before waking sessions), with a probe answering whether
    /// a session retired the connection (see [`PhysicalFailureHook`]). A callback
    /// registered after the failure was published runs at once, on the caller's
    /// thread: the driver task can fail before its caller registers.
    pub(crate) fn set_on_physical_failure(
        &self,
        hook: impl Fn(&dyn Fn() -> bool) + Send + Sync + 'static,
    ) {
        let mut slot = self
            .shared
            .on_physical_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // `mark_dead` publishes `dead` before it takes the hook under this lock, so
        // the hook runs exactly once: there, or here.
        if !self.shared.dead.load(Ordering::Acquire) {
            *slot = Some(Box::new(hook));
            return;
        }
        drop(slot);
        hook(&|| self.shared.retire_requested());
    }

    pub(crate) fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.runtime_handle
    }

    /// Driver-published cached liveness (never peeks/reads the raw socket).
    pub(crate) fn is_dead(&self) -> bool {
        self.shared.is_dead()
    }

    pub(crate) fn dead_error(&self) -> Error {
        self.shared.dead_error()
    }

    /// Opens a new logical SMP session, allocating a unique SID and queueing `SYN`
    /// (`MC-SMP 3.3.2.2`).
    pub(crate) fn open_session(self: &Arc<Self>) -> TdsResult<SmpSession> {
        if self.is_dead() {
            return Err(self.dead_error());
        }

        let mut table = self
            .shared
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.is_dead() {
            return Err(self.dead_error());
        }
        let sid = table
            .allocate_sid()
            .ok_or_else(|| Error::UsageError("Exhausted all 65,536 SMP session IDs".to_string()))?;
        let entry = Arc::new(SmpSessionEntry::new(
            sid,
            self.recv_window,
            Arc::clone(&self.growth_pool),
        ));
        table.entries.insert(sid, Arc::clone(&entry));
        // Queued under the allocation lock so SYNs reach the wire in SID order: a
        // SYN that overtakes a lower new SID skips ahead, and SQL Server closes the
        // connection (spec-ambiguities.md, MC-SMP 3.3.2.2).
        if self
            .send_cmd(SmpDriverCmd::Syn {
                entry: Arc::clone(&entry),
            })
            .is_err()
        {
            table.entries.remove(&sid);
            return Err(self.dead_error());
        }
        drop(table);

        Ok(SmpSession {
            mux: Arc::clone(self),
            entry,
            attention_outstanding: AtomicBool::new(false),
        })
    }

    /// Gracefully shuts down the SMP connection (`MC-SMP 3.1.4.5`): emits best-effort
    /// `FIN` frames on open sessions and shuts down the underlying stream.
    pub(crate) async fn shutdown(&self, graceful: bool) -> TdsResult<()> {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .send_cmd(SmpDriverCmd::Shutdown { graceful, done_tx })
            .is_err()
        {
            return Ok(());
        }
        match done_rx.await {
            Ok(res) => res,
            Err(_) => Ok(()),
        }
    }

    /// Synchronously aborts the physical transport without awaiting graceful
    /// shutdown, including while the driver is blocked writing a frame.
    pub(crate) fn abort(&self) {
        self.shared.mark_dead(FatalSmpError::Closed(
            "SMP transport connection aborted".to_string(),
        ));
        self.shared.request_abort();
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
        (
            self.shared.inline_data_frames.load(Ordering::Relaxed),
            self.shared.queued_data_frames.load(Ordering::Relaxed),
        )
    }

    /// Queued `DATA` frames that allocated a buffer, and the written frames'
    /// buffers kept for later ones.
    #[cfg(test)]
    pub(crate) fn frame_buffers(&self) -> (usize, usize) {
        (
            self.shared.frame_buffers_allocated.load(Ordering::Relaxed),
            self.shared
                .spare_frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        )
    }

    /// The capacity of each buffer kept for a later frame: the memory an idle
    /// connection holds for them.
    #[cfg(test)]
    pub(crate) fn kept_frame_capacities(&self) -> Vec<usize> {
        self.shared
            .spare_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(Vec::capacity)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn growth_pool_available(&self) -> u32 {
        self.growth_pool.available()
    }

    #[cfg(test)]
    pub(crate) fn active_sid_count(&self) -> usize {
        self.shared
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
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

impl SmpSession {
    pub(crate) fn sid(&self) -> u16 {
        self.entry.sid
    }

    /// The multiplexer this session runs on, kept as a connection would keep it.
    #[cfg(test)]
    pub(crate) fn multiplexer(&self) -> Arc<SmpMultiplexer> {
        Arc::clone(&self.mux)
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.mux.is_dead()
    }

    pub(crate) fn attention_outstanding(&self) -> bool {
        self.attention_outstanding.load(Ordering::Acquire)
    }

    pub(crate) fn set_attention_outstanding(&self, outstanding: bool) {
        self.attention_outstanding
            .store(outstanding, Ordering::Release);
    }

    /// Ends the whole connection instead of closing this session, for a session
    /// whose request may still run on the server (see [`FatalSmpError::Retired`]),
    /// and marks it retired even when it already failed. Takes no lock: callable
    /// from any `Drop`.
    pub(crate) fn retire_connection(&self) {
        self.mux.shared.request_retire();
    }

    /// A session retired this session's connection.
    #[cfg(test)]
    pub(crate) fn connection_retired(&self) -> bool {
        self.mux.shared.retire_requested()
    }

    pub(crate) fn state(&self) -> SmpSessionState {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state
    }

    /// The peer closed this session (`MC-SMP 3.1.5.1.3`), and every `DATA`
    /// packet it sent before its `FIN` was taken off the receive queue.
    pub(crate) fn ended_by_peer(&self) -> bool {
        let core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        core.state == SmpSessionState::FinReceived && core.recv_queue.is_empty()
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
    pub(crate) async fn send_data_with_hook(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
        cancel: Option<&CancelHandle>,
        await_write: bool,
        inline: bool,
        mut on_enqueued: impl FnMut(),
    ) -> TdsResult<bool> {
        // Whether the last wait suspended for the peer's credit, and whether any did.
        let mut promote = false;
        let mut waited_for_peer = false;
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

            // Written on this thread when nothing else writes ([`write_inline`]).
            if inline || promote {
                match self.mux.write_inline(&self.entry, payload, deadline) {
                    InlineWrite::Written => {
                        #[cfg(test)]
                        self.mux.shared.note_data_frame(true);
                        on_enqueued();
                        // As for a queued frame found written, cancellation wins.
                        if await_write && cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
                            return Err(Error::OperationCancelledError(
                                "SMP send cancelled while flushing frame".to_string(),
                            ));
                        }
                        return Ok(waited_for_peer);
                    }
                    InlineWrite::HandedOver(done_rx) => {
                        #[cfg(test)]
                        self.mux.shared.note_data_frame(true);
                        on_enqueued();
                        if !await_write {
                            return Ok(waited_for_peer);
                        }
                        break Some(done_rx);
                    }
                    InlineWrite::NotNow => {}
                }
            }

            // Credit is usually available, so try before registering for a wakeup.
            if let Enqueued::Committed(done_rx) =
                self.try_enqueue_data(payload, deadline, await_write, &mut on_enqueued)?
            {
                break done_rx;
            }
            let notified = self.entry.send_window_notify.notified();
            tokio::pin!(notified);
            // Registered before re-checking, so credit freed in between still wakes it.
            notified.as_mut().enable();
            let peer =
                match self.try_enqueue_data(payload, deadline, await_write, &mut on_enqueued)? {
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
            return Ok(waited_for_peer);
        };

        // Phase 2: await driver write completion (respecting deadline/cancel).
        // The driver finishes the atomic SMP frame even if we stop awaiting early.
        let await_done = async {
            match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, done_rx).await {
                    Ok(Ok(Ok(()))) => Ok(()),
                    // The frame missed its own deadline, which is what failed it,
                    // whether this wait or the stall abort the deadline caused
                    // ended first.
                    _ if Instant::now() >= dl => {
                        Err(Error::TimeoutError(TimeoutErrorType::String(
                            "Timed out waiting for SMP frame write completion".to_string(),
                        )))
                    }
                    Ok(Ok(Err(error))) => Err(error),
                    Ok(Err(_)) | Err(_) => Err(self.mux.dead_error()),
                },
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
        deadline: Option<Instant>,
        await_write: bool,
        on_enqueued: &mut impl FnMut(),
    ) -> TdsResult<Enqueued> {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.mux.is_dead() {
            return Err(self.mux.dead_error());
        }
        if core.closing || core.state != SmpSessionState::Established {
            return Err(Error::ConnectionClosed(format!(
                "SMP session {} is closing or closed",
                self.entry.sid
            )));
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
        let cmd = SmpDriverCmd::Data {
            entry: Arc::clone(&self.entry),
            frame,
            deadline,
            credit: SendCreditGuard::new(Arc::clone(&self.entry)),
            done_tx,
        };
        #[cfg(test)]
        self.mux.shared.run_before_data_queued();
        if let Err(send_err) = self.mux.send_cmd(cmd) {
            // Release credit while holding the lock and disarm guard to avoid
            // re-entrant mutex lock on SendCreditGuard::drop.
            if let SmpDriverCmd::Data { mut credit, .. } = send_err.0 {
                credit.disarm();
            }
            core.release_reserved_send();
            drop(core);
            return Err(self.mux.dead_error());
        }
        drop(core);
        #[cfg(test)]
        self.mux.shared.note_data_frame(false);
        on_enqueued();
        Ok(Enqueued::Committed(done_rx))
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
    pub(crate) fn poll_recv_data_with_budget(
        &self,
        cx: &mut Context<'_>,
        wait: bool,
        budget: &mut usize,
    ) -> Poll<TdsResult<Option<Bytes>>> {
        if *budget == 0 {
            if wait {
                cx.waker().wake_by_ref();
            }
            return Poll::Pending;
        }
        let mut charge_data = true;
        loop {
            match self.take_recv_data(budget, charge_data) {
                Taken::Ready(ready) => return Poll::Ready(ready),
                Taken::Budget => {
                    if wait {
                        cx.waker().wake_by_ref();
                    }
                    return Poll::Pending;
                }
                Taken::Nothing => {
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
                InlineRead::WouldBlock => return Poll::Pending,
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

    /// Counts this session's reader as waiting unless something already reached
    /// it: queued data, its session's end, or the transport's death. `false` means
    /// take that instead.
    fn begin_read_wait(&self) -> bool {
        let mut core = self
            .entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !core.recv_queue.is_empty()
            || matches!(
                core.state,
                SmpSessionState::FinReceived | SmpSessionState::Closed
            )
            || self.mux.is_dead()
        {
            return false;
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
            let (payload, should_ack) = {
                let mut core = self
                    .entry
                    .core
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if core.recv_queue.front().is_some_and(Bytes::is_empty) {
                    if *budget == 0 {
                        return Taken::Budget;
                    }
                    *budget -= 1;
                }
                let consumed = core.consume_recv_packet(Instant::now);
                if consumed.is_none()
                    && !self.mux.is_dead()
                    && !matches!(
                        core.state,
                        SmpSessionState::FinReceived | SmpSessionState::Closed
                    )
                {
                    return Taken::Nothing;
                }
                if core.end_reader_wait() {
                    self.mux.shared.remove_read_waiter();
                }
                match consumed {
                    Some(consumed) => consumed,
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
                return Taken::Ready(Ok(Some(payload)));
            }
        }
    }

    /// Records whether a response is being streamed to this session: whether the
    /// last TDS packet its reader framed lacked `EOM` (`MS-TDS 2.2.3.1.2`).
    ///
    /// When the last streaming session on the connection stops, the driver task,
    /// which did not poll the stream meanwhile, reads eagerly again. This reader
    /// catches up with what arrived and leaves the task registered for more,
    /// without waking it: a wake per response costs a thread hand-off. A failure
    /// it finds is left for the task to publish; until a pass catches up,
    /// admission waits for that ([`SmpShared::idle_catch_up_pending`]), so an idle
    /// connection can still recover.
    pub(crate) fn set_streaming(&self, streaming: bool) {
        if self.entry.streaming.load(Ordering::Relaxed) == streaming
            || self.entry.streaming.swap(streaming, Ordering::AcqRel) == streaming
        {
            return;
        }
        if streaming {
            self.mux.shared.add_streaming_session();
        } else if self.mux.shared.remove_streaming_session() {
            self.mux.read_available();
        }
    }

    /// Dispatches what the stream holds when a response streams and nobody may be
    /// reading, for tests that observe a session's state without reading it.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn dispatch_received(&self) {
        if self.mux.shared.demand_mode() {
            self.mux.read_available();
        }
    }

    /// Non-blocking pop of the next non-empty received `DATA` payload, skipping at
    /// most [`MAX_INLINE_FRAMES`] empty ones; `Ok(None)` when nothing is buffered,
    /// at EOF, and past that budget.
    #[cfg(test)]
    pub(crate) fn try_recv_data(&self) -> TdsResult<Option<Bytes>> {
        let mut budget = MAX_INLINE_FRAMES;
        match self.take_recv_data(&mut budget, true) {
            Taken::Ready(result) => result,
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
            .recv_queue
            .len()
    }

    /// The peer's send window, the highest sequence number its `ACK`s granted
    /// (`HighWaterForSend`), for tests that wait for an `ACK` to be dispatched.
    #[cfg(test)]
    pub(crate) fn peer_window(&self) -> u32 {
        self.entry
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .high_water_for_send
    }
}

/// What one non-blocking receive attempt found ([`SmpSession::take_recv_data`]).
enum Taken {
    /// A payload, the session's end, or the transport's failure.
    Ready(TdsResult<Option<Bytes>>),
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
        if self.entry.streaming.swap(false, Ordering::AcqRel)
            && self.mux.shared.remove_streaming_session()
        {
            // Back to eager reads; nothing may otherwise wake the task for them.
            self.mux.shared.wake_driver();
        }
        // Ensure a dropped SMP session always transitions out of Established so the
        // server can reclaim the session and return FIN to recycle its SID.
        if !self.mux.is_dead() {
            let _ = self.enqueue_fin();
        }
    }
}
