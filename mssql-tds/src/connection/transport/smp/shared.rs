// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared `[MC-SMP]` connection state, session table, and send-credit guard.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Wake};

use futures::task::AtomicWaker;
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

use crate::connection::transport::smp::session::{
    MAX_LOCAL_INFLIGHT_SENDS_PER_SID, SmpRecvGrowthPool, SmpRecvWindow, SmpSessionCore,
};
use crate::core::TdsResult;
use crate::error::Error;

/// Written `DATA` frame buffers a connection keeps for its senders' next queued
/// frames. A session queues at most [`MAX_LOCAL_INFLIGHT_SENDS_PER_SID`] frames for
/// the driver task, so one long message cycles through about that many, and an
/// idle connection keeps at most this many frames' worth of memory.
pub(crate) const SPARE_FRAMES: usize = MAX_LOCAL_INFLIGHT_SENDS_PER_SID as usize;

#[derive(Debug, Clone)]
pub(crate) enum FatalSmpError {
    Protocol(String),
    Closed(String),
    /// The physical stream failed a read, write or flush.
    Io(SharedIoError),
    /// A session whose request may still run on the server could not be settled,
    /// so the connection was ended rather than the session closed: sending `FIN`
    /// while a request is active puts the server session in the kill state
    /// (`MC-SMP 3.1.4.4`).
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

const TRACKED_SEND_STATUS_BITS: u32 = 2;
const TRACKED_SEND_STATUS_MASK: u64 = (1u64 << TRACKED_SEND_STATUS_BITS) - 1;
const TRACKED_SEND_GEN_MASK: u64 = (1u64 << (64 - TRACKED_SEND_STATUS_BITS)) - 1;
const TRACKED_SEND_NONE: u64 = 0;
const TRACKED_SEND_PENDING: u64 = 1;
const TRACKED_SEND_REFUSED: u64 = 2;
/// Refused because inbound payload bytes were present (in `session.recv_queue`,
/// `io.rx` prefix, or already dequeued before stamping) rather than a clean
/// zero-`DATA` peer `FIN`.
const TRACKED_SEND_REFUSED_DIRTY: u64 = 3;

/// Handle to one tracked queued `DATA` frame's stamp outcome on an
/// [`SmpSessionEntry`]. Survives transport detach (`self.stream = None`) so
/// `take_reset_dispatched` can still observe a late stamp-time refusal after
/// `close_transport` or `abort_transport`.
#[derive(Debug, Clone)]
pub(crate) struct TrackedSendHandle {
    state: Arc<AtomicU64>,
    generation: NonZeroU64,
}

impl TrackedSendHandle {
    pub(crate) fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// True while the tracked queued send is still awaiting `SmpDriver::stamp_cmd`
    /// (neither stamped nor refused).
    pub(crate) fn is_pending(&self) -> bool {
        self.state.load(Ordering::Acquire)
            == ((self.generation.get() << TRACKED_SEND_STATUS_BITS) | TRACKED_SEND_PENDING)
    }

    /// True iff the tracked queued send identified by this handle was refused
    /// without writing any bytes to the wire (either at `SmpDriver::stamp_cmd`,
    /// linearized on peer `FIN`, or drained unstamped during driver shutdown).
    pub(crate) fn was_refused(&self) -> bool {
        let state = self.state.load(Ordering::Acquire);
        let shifted = self.generation.get() << TRACKED_SEND_STATUS_BITS;
        state == (shifted | TRACKED_SEND_REFUSED) || state == (shifted | TRACKED_SEND_REFUSED_DIRTY)
    }

    /// True iff this tracked queued send was definitively refused because
    /// inbound payload bytes were present (in `session.recv_queue`, `io.rx`
    /// prefix, or already dequeued before stamping) rather than a clean
    /// zero-`DATA` peer `FIN`.
    pub(crate) fn was_refused_dirty(&self) -> bool {
        let shifted = self.generation.get() << TRACKED_SEND_STATUS_BITS;
        self.state.load(Ordering::Acquire) == (shifted | TRACKED_SEND_REFUSED_DIRTY)
    }
}

/// 100% lock-free carrier dispatch gate (`CARRIER_OPEN`/`DISPATCHED`/`RELEASED`
/// plus mechanical `OnceLock<Arc<AtomicU64>>` + `AtomicU64` generation binding)
/// shared between a MARS [`ResetCarrierGuard`] and `[MC-SMP]` outbound sends
/// (`write_inline` / `try_enqueue_data`), giving outbound commitment
/// (`Open -> Dispatched`) and guard re-arm (`Open -> Released`) a single atomic
/// winner, publishing the queued generation's refusal tracker mechanically
/// before `drop(core)`, and keeping `MarsClientDisposition::phase` a strict
/// leaf lock (zero mutexes acquired inside `CarrierDispatchGate`).
pub(crate) const CARRIER_OPEN: u8 = 0;
pub(crate) const CARRIER_DISPATCHED: u8 = 1;
pub(crate) const CARRIER_RELEASED: u8 = 2;

#[derive(Debug)]
pub(crate) struct CarrierDispatchGate {
    state: std::sync::atomic::AtomicU8,
    tracked_state: std::sync::OnceLock<Arc<AtomicU64>>,
    tracked_generation: AtomicU64,
}

impl CarrierDispatchGate {
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::atomic::AtomicU8::new(CARRIER_OPEN),
            tracked_state: std::sync::OnceLock::new(),
            tracked_generation: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_released(&self) -> bool {
        self.state.load(Ordering::Acquire) == CARRIER_RELEASED
    }

    pub(crate) fn is_dispatched(&self) -> bool {
        self.state.load(Ordering::Acquire) == CARRIER_DISPATCHED
    }

    pub(crate) fn try_claim_dispatch(&self) -> bool {
        self.state
            .compare_exchange(
                CARRIER_OPEN,
                CARRIER_DISPATCHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn rollback_dispatch(&self) {
        let _ = self.state.compare_exchange(
            CARRIER_DISPATCHED,
            CARRIER_OPEN,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn set_stamp_track(&self, handle: Option<TrackedSendHandle>) {
        if let Some(handle) = handle {
            let _ = self.tracked_state.set(handle.state);
            self.tracked_generation
                .store(handle.generation.get(), Ordering::Release);
        }
    }

    pub(crate) fn force_released(&self) {
        self.state.store(CARRIER_RELEASED, Ordering::Release);
    }

    /// Lock-free atomic seal (`CARRIER_OPEN -> CARRIER_RELEASED`), returning
    /// `true` if sealed (or already released / refused-unstamped) and `false`
    /// if an unacknowledged outbound send won `CARRIER_DISPATCHED`.
    pub(crate) fn try_seal_released(&self) -> bool {
        match self.state.compare_exchange(
            CARRIER_OPEN,
            CARRIER_RELEASED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(CARRIER_RELEASED) => true,
            Err(_) => {
                if self.was_refused_unstamped() {
                    self.state.store(CARRIER_RELEASED, Ordering::Release);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn was_refused_unstamped(&self) -> bool {
        if !self.is_dispatched() {
            return false;
        }
        let gen_val = self.tracked_generation.load(Ordering::Acquire);
        if gen_val == 0 {
            return false;
        }
        let Some(state_atom) = self.tracked_state.get() else {
            return false;
        };
        let state = state_atom.load(Ordering::Acquire);
        let shifted = gen_val << TRACKED_SEND_STATUS_BITS;
        state == (shifted | TRACKED_SEND_REFUSED) || state == (shifted | TRACKED_SEND_REFUSED_DIRTY)
    }

    pub(crate) fn was_refused_dirty(&self) -> bool {
        if !self.is_dispatched() {
            return false;
        }
        let gen_val = self.tracked_generation.load(Ordering::Acquire);
        if gen_val == 0 {
            return false;
        }
        let Some(state_atom) = self.tracked_state.get() else {
            return false;
        };
        let shifted = gen_val << TRACKED_SEND_STATUS_BITS;
        state_atom.load(Ordering::Acquire) == (shifted | TRACKED_SEND_REFUSED_DIRTY)
    }
}

const LIFECYCLE_DEAD: u8 = 1 << 0;
const LIFECYCLE_RETIRE_REQUESTED: u8 = 1 << 1;

const FLAG_FAILURE_PENDING: u8 = 1 << 0;
const FLAG_TERMINAL_RX_FINALIZED: u8 = 1 << 1;
const FLAG_TRUNCATED_RX: u8 = 1 << 2;
const FLAG_PEER_EOF_OBSERVED: u8 = 1 << 3;

/// Shared state for a single SMP session (`SID`).
pub(crate) struct SmpSessionEntry {
    pub(crate) sid: u16,
    pub(crate) core: Mutex<SmpSessionCore>,
    /// Waker of the session's single reader (the owning `NetworkTransport`), woken
    /// on inbound `DATA`/`FIN` and when the physical transport dies.
    pub(crate) recv_waker: AtomicWaker,
    pub(crate) send_window_notify: Notify,
    /// A response is being streamed to this session (`SmpShared::set_session_streaming`).
    streaming: AtomicBool,
    /// Serializes transitions of [`Self::streaming`] with [`SmpShared::stream_state`]
    /// so a concurrent start and clear cannot interleave between flag and count updates.
    streaming_lock: Mutex<()>,
    /// Lock-free monotonic count of nonempty inbound `DATA` payloads pushed into
    /// (or discarded post-death from) this session (`dispatch_frame`).
    enqueued_payload_epoch: AtomicU64,
    /// Lock-free monotonic mirror of `SmpSessionCore::recv_payload_epoch` bumped
    /// on every nonempty `DATA` dequeue, allowing `MarsClientDisposition::with_rearm_allowed`
    /// to detect late queued or pre-mirror dequeued payloads without acquiring `entry.core`.
    dequeued_payload_epoch: AtomicU64,
    /// Stamp outcome of the latest queued `DATA` frame that opted into refusal
    /// tracking (`SendOptions::track_stamp_refusal`), packed as
    /// `(generation << 2) | status` (`0` = none/stamped, `1` = pending,
    /// `2` = refused cleanly without writing wire bytes, `3` = refused dirty
    /// due to inbound payload bytes).
    tracked_send: Arc<AtomicU64>,
    /// Monotonic ownership generation bumped on every `MarsConnection`
    /// checkout/re-checkout so a stale finisher or carrier guard from a prior
    /// checkout never blames a new checkout's legitimate traffic on itself (`#1`).
    checkout_generation: AtomicU64,
    #[cfg(test)]
    before_state_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_dispatch_core_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
            streaming_lock: Mutex::new(()),
            enqueued_payload_epoch: AtomicU64::new(0),
            dequeued_payload_epoch: AtomicU64::new(0),
            tracked_send: Arc::new(AtomicU64::new(TRACKED_SEND_NONE)),
            checkout_generation: AtomicU64::new(0),
            #[cfg(test)]
            before_state_lock: Mutex::new(None),
            #[cfg(test)]
            before_dispatch_core_lock: Mutex::new(None),
        }
    }

    pub(crate) fn note_enqueued_payload(&self) {
        self.enqueued_payload_epoch.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn note_dequeued_payload(&self) {
        self.dequeued_payload_epoch.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn payload_epochs(&self) -> (u64, u64) {
        (
            self.enqueued_payload_epoch.load(Ordering::Acquire),
            self.dequeued_payload_epoch.load(Ordering::Acquire),
        )
    }

    pub(crate) fn checkout_generation(&self) -> u64 {
        self.checkout_generation.load(Ordering::Acquire)
    }

    pub(crate) fn advance_checkout_generation(&self) -> u64 {
        self.checkout_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    #[cfg(test)]
    pub(crate) fn set_before_dispatch_core_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_dispatch_core_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_dispatch_core_lock(&self) {
        let hook = self
            .before_dispatch_core_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_state_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_state_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_state_lock(&self) {
        let hook = self
            .before_state_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Reserves a non-zero tracking generation for a queued `DATA` frame and
    /// marks it pending. Called under [`Self::core`] lock before queueing.
    pub(crate) fn begin_tracked_send(&self) -> TrackedSendHandle {
        let prev_gen = self.tracked_send.load(Ordering::Relaxed) >> TRACKED_SEND_STATUS_BITS;
        let next_gen = (prev_gen + 1) & TRACKED_SEND_GEN_MASK;
        let generation = NonZeroU64::new(next_gen).unwrap_or(NonZeroU64::MIN);
        self.tracked_send.store(
            (generation.get() << TRACKED_SEND_STATUS_BITS) | TRACKED_SEND_PENDING,
            Ordering::Release,
        );
        TrackedSendHandle {
            state: Arc::clone(&self.tracked_send),
            generation,
        }
    }

    /// Records `SmpDriver::stamp_cmd`'s outcome for `generation`, ignoring it
    /// if a newer tracked send has already superseded it or peer `FIN` already
    /// marked it refused. Called under [`Self::core`] lock.
    pub(crate) fn finish_tracked_send(&self, generation: NonZeroU64, refused: bool) {
        self.finish_tracked_send_status(
            generation,
            if refused {
                TRACKED_SEND_REFUSED
            } else {
                TRACKED_SEND_NONE
            },
        );
    }

    /// Records a stamp-time refusal caused by inbound payload bytes (`io.rx`
    /// prefix, queued `DATA`, or epoch mismatch). Called under [`Self::core`] lock.
    pub(crate) fn finish_tracked_send_dirty(&self, generation: NonZeroU64) {
        self.finish_tracked_send_status(generation, TRACKED_SEND_REFUSED_DIRTY);
    }

    fn finish_tracked_send_status(&self, generation: NonZeroU64, status: u64) {
        let shifted = generation.get() << TRACKED_SEND_STATUS_BITS;
        let expected = shifted | TRACKED_SEND_PENDING;
        let next = shifted | status;
        let _ = self.tracked_send.compare_exchange(
            expected,
            next,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    /// Transitions an unstamped (`PENDING`) tracked send to `REFUSED` under
    /// [`Self::core`] lock once an irreversible session-state transition (such
    /// as peer `FIN`) guarantees `stamp_data` can never stamp it. An
    /// already-stamped (`NONE`) send is left untouched.
    #[cfg(test)]
    pub(crate) fn refuse_pending_tracked_send(&self) {
        self.refuse_pending_tracked_send_with_dirty(false);
    }

    pub(crate) fn refuse_pending_tracked_send_with_dirty(&self, dirty: bool) {
        let current = self.tracked_send.load(Ordering::Relaxed);
        if (current & TRACKED_SEND_STATUS_MASK) == TRACKED_SEND_PENDING {
            let status = if dirty {
                TRACKED_SEND_REFUSED_DIRTY
            } else {
                TRACKED_SEND_REFUSED
            };
            let refused = (current & !TRACKED_SEND_STATUS_MASK) | status;
            self.tracked_send.store(refused, Ordering::Release);
        }
    }
}

/// Cancellation-safe RAII guard holding one reserved outbound `DATA` credit.
///
/// Transferred into a queued `DATA` command atomically under `entry.core` lock.
/// Disarmed by the driver when `stamp_data` decrements `reserved_sends`, or
/// explicitly on enqueue failure while holding the lock (preventing re-entrant
/// lock acquisition). If the driver drops queued commands on shutdown, `Drop`
/// releases the credit and wakes waiting senders.
pub(crate) struct SendCreditGuard {
    entry: Option<Arc<SmpSessionEntry>>,
}

impl SendCreditGuard {
    pub(crate) fn new(entry: Arc<SmpSessionEntry>) -> Self {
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

/// Reason [`SmpShared::try_send_cmd_checked`] refused a queued command under
/// the leaf `cmd_gate` lock before pushing into `cmd_tx`.
pub(crate) enum CmdSendError<T> {
    Closed(T),
    CarrierReleased(T),
    Cancelled(T),
    TimedOut(T),
}

#[derive(Default)]
pub(crate) struct SessionTable {
    entries: HashMap<u16, Arc<SmpSessionEntry>>,
    next_sid_hint: u16,
}

impl SessionTable {
    fn allocate_sid(&mut self) -> Option<u16> {
        // Scan all 65,536 SIDs starting from hint; never reuse a SID still present
        // in `entries` (including FinSent sessions awaiting peer FIN, MC-SMP 3.1.4.4).
        // Until the SIDs wrap, the hint stays one past the highest SID opened so
        // new SYNs arrive in strictly monotonic SID order (MC-SMP 3.3.2.2).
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

/// Shared state owned jointly by the SMP multiplexer and its I/O driver.
pub(crate) struct SmpShared {
    /// Single `AtomicU8` packing `LIFECYCLE_DEAD` and `LIFECYCLE_RETIRE_REQUESTED`
    /// so lock-free `request_retire()` and `mark_dead_with_cell`'s
    /// `fetch_or(LIFECYCLE_DEAD, SeqCst)` share one exact `SeqCst` RMW
    /// linearization point (a retirement ordered before `dead` always wins).
    lifecycle_bits: std::sync::atomic::AtomicU8,
    fatal_error: Mutex<Option<FatalSmpError>>,
    sessions: Mutex<SessionTable>,
    on_physical_failure: Mutex<Option<PhysicalFailureHook>>,
    /// Set by connection abort and session retirement ([`Self::request_abort`],
    /// [`Self::request_retire`]). Unlike a queued command, the driver sees it on
    /// its next poll even while a frame write is pending on the stream.
    abort_requested: AtomicBool,
    /// Single atomic bitmask packing `FLAG_FAILURE_PENDING`,
    /// `FLAG_TERMINAL_RX_FINALIZED`, `FLAG_TRUNCATED_RX`, and
    /// `FLAG_PEER_EOF_OBSERVED` so `fatal_error` staging, stop-gate visibility,
    /// RX-finalization, and truncated-RX status publish in one atomic
    /// `fetch_or(..., Release)` with zero split-window in either direction.
    terminal_flags: std::sync::atomic::AtomicU8,
    /// Waker of the driver task, woken by an abort request and by inline I/O.
    driver_waker: AtomicWaker,
    /// Sessions a response is being streamed to ([`Self::set_session_streaming`])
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
    /// Strict leaf mutex serializing `mpsc::UnboundedSender::send` against
    /// `SmpDriver::drain_remaining_cmds` (`close_cmd_gate`), so Tokio's
    /// two-phase mpsc push can never be mid-flight when `try_recv()` sees
    /// `Empty` and drops `cmd_rx`.
    cmd_gate: Mutex<bool>,
    /// Set once `fire_physical_failure_hook` has taken the one-shot callback,
    /// so `set_on_physical_failure` registered while terminal hook execution is
    /// deferred to an active `SmpReadCell` holder still observes exact post-read
    /// `truncated_rx_on_failure` instead of firing early.
    hook_fired: AtomicBool,
    /// Buffers of written `DATA` frames, which the driver task hands back for the
    /// next queued frame, at most [`SPARE_FRAMES`].
    spare_frames: Mutex<Vec<Vec<u8>>>,
    /// Queued `DATA` frames that found no spare buffer.
    #[cfg(test)]
    frame_buffers_allocated: AtomicUsize,
    /// `DATA` frames sent inline and through the driver task's queue, so a test
    /// can assert which path its sends took.
    #[cfg(test)]
    inline_data_frames: AtomicUsize,
    #[cfg(test)]
    queued_data_frames: AtomicUsize,
    /// Runs once a `DATA` frame's send credit is reserved and before the frame is
    /// queued, with its session locked: when a driver task ending on another
    /// thread leaves the sender a closed queue.
    #[cfg(test)]
    before_data_queued: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs right after `try_enqueue_data` drops `entry.core` and strictly
    /// before invoking the unlocked `on_enqueued` callback.
    #[cfg(test)]
    before_data_enqueued_callback: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_see_arrived_epoch_check: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_cmd_tx_send: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_cmd_gate_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_close_cmd_gate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Bits of [`SmpShared::stream_state`] counting streaming sessions, more than
/// the 65,536 SIDs a connection can have.
const STREAMING_BITS: u32 = 20;
const STREAMING_MASK: u64 = (1 << STREAMING_BITS) - 1;
/// Advances the catch-up epoch by 1 without changing the streaming count.
const NEXT_EPOCH: u64 = 1 << STREAMING_BITS;
/// Ends a stream: one fewer streaming session, the next catch-up epoch.
const END_STREAM: u64 = NEXT_EPOCH - 1;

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
            lifecycle_bits: std::sync::atomic::AtomicU8::new(0),
            fatal_error: Mutex::new(None),
            sessions: Mutex::new(SessionTable::default()),
            on_physical_failure: Mutex::new(None),
            abort_requested: AtomicBool::new(false),
            terminal_flags: std::sync::atomic::AtomicU8::new(0),
            driver_waker: AtomicWaker::new(),
            stream_state: AtomicU64::new(0),
            read_waiters: AtomicUsize::new(0),
            caught_up: AtomicU64::new(0),
            caught_up_notify: Notify::new(),
            queued_cmds: AtomicUsize::new(0),
            cmd_gate: Mutex::new(false),
            hook_fired: AtomicBool::new(false),
            spare_frames: Mutex::new(Vec::new()),
            #[cfg(test)]
            frame_buffers_allocated: AtomicUsize::new(0),
            #[cfg(test)]
            inline_data_frames: AtomicUsize::new(0),
            #[cfg(test)]
            queued_data_frames: AtomicUsize::new(0),
            #[cfg(test)]
            before_data_queued: Mutex::new(None),
            #[cfg(test)]
            before_data_enqueued_callback: Mutex::new(None),
            #[cfg(test)]
            before_see_arrived_epoch_check: Mutex::new(None),
            #[cfg(test)]
            before_cmd_tx_send: Mutex::new(None),
            #[cfg(test)]
            before_cmd_gate_lock: Mutex::new(None),
            #[cfg(test)]
            before_close_cmd_gate: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_data_enqueued_callback(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_data_enqueued_callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_data_enqueued_callback(&self) {
        let hook = self
            .before_data_enqueued_callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_see_arrived_epoch_check(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_see_arrived_epoch_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_see_arrived_epoch_check(&self) {
        let hook = self
            .before_see_arrived_epoch_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_cmd_tx_send(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_cmd_tx_send
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_before_cmd_tx_send(&self) {
        let hook = self
            .before_cmd_tx_send
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_cmd_gate_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_cmd_gate_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_before_cmd_gate_lock(&self) {
        let hook = self
            .before_cmd_gate_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_close_cmd_gate(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_close_cmd_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_before_close_cmd_gate(&self) {
        let hook = self
            .before_close_cmd_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn lock_cmd_gate_for_test(&self) -> std::sync::MutexGuard<'_, bool> {
        self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Atomically checks the leaf command gate and EOF cutoff, then completes
    /// both phases of Tokio's unbounded mpsc `send`, guaranteeing no normal
    /// command can be mid-push when `SmpDriver::drain_remaining_cmds` closes
    /// `cmd_rx` or slip past `peer_eof_observed` into the pre-EOF grace budget.
    pub(crate) fn try_send_cmd<T>(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<T>,
        cmd: T,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<T>> {
        let closed = self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner);
        if *closed || self.peer_eof_observed() {
            return Err(tokio::sync::mpsc::error::SendError(cmd));
        }
        #[cfg(test)]
        self.run_before_cmd_tx_send();
        self.cmd_queued();
        match cmd_tx.send(cmd) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.cmd_taken();
                Err(err)
            }
        }
    }

    /// Sends an ungraceful teardown command (`Shutdown { graceful: false }`)
    /// under `cmd_gate`, bypassing the `peer_eof_observed` fence so explicit
    /// abort escalation always preempts wedged post-EOF writes or flushes.
    pub(crate) fn try_send_teardown_cmd<T>(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<T>,
        cmd: T,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<T>> {
        let closed = self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner);
        if *closed {
            return Err(tokio::sync::mpsc::error::SendError(cmd));
        }
        self.cmd_queued();
        match cmd_tx.send(cmd) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.cmd_taken();
                Err(err)
            }
        }
    }

    /// As [`Self::try_send_cmd`], rechecking liveness, cancellation, and
    /// deadline strictly under `cmd_gate` BEFORE claiming `dispatch_gate`
    /// (`CARRIER_OPEN -> CARRIER_DISPATCHED`) and binding `stamp_track`, so an
    /// expired/cancelled/closed send never flips `CARRIER_DISPATCHED` (`#8`)
    /// and never pushes expired/cancelled bytes into `cmd_rx` (`#2`).
    pub(crate) fn try_send_cmd_checked<T>(
        &self,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<T>,
        cmd: T,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&crate::core::CancelHandle>,
        dispatch_gate: Option<&CarrierDispatchGate>,
        stamp_track: Option<&TrackedSendHandle>,
    ) -> Result<(), CmdSendError<T>> {
        #[cfg(test)]
        self.run_before_cmd_gate_lock();
        let closed = self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner);
        if *closed || self.is_stopping_or_dead() {
            return Err(CmdSendError::Closed(cmd));
        }
        if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
            return Err(CmdSendError::Cancelled(cmd));
        }
        if deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
            return Err(CmdSendError::TimedOut(cmd));
        }
        if let Some(gate_state) = dispatch_gate {
            if !gate_state.try_claim_dispatch() {
                return Err(CmdSendError::CarrierReleased(cmd));
            }
            if let Some(track) = stamp_track {
                gate_state.set_stamp_track(Some(track.clone()));
            }
        }
        #[cfg(test)]
        self.run_before_cmd_tx_send();
        self.cmd_queued();
        match cmd_tx.send(cmd) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.cmd_taken();
                if let Some(gate_state) = dispatch_gate {
                    gate_state.rollback_dispatch();
                }
                Err(CmdSendError::Closed(err.0))
            }
        }
    }

    /// Serializes peer-EOF publication (`FLAG_PEER_EOF_OBSERVED`) with a single
    /// `cmd_rx.len()` snapshot under `cmd_gate` so `eof_grace_cmds` and
    /// `eof_uninspected_cmds` agree on one cutoff and no post-EOF `FIN` or
    /// graceful `Shutdown(true)` can sneak in as pre-EOF work.
    pub(crate) fn note_peer_eof_and_snapshot_cmd_rx(
        &self,
        truncated: bool,
        snapshot_len: impl FnOnce() -> usize,
    ) -> usize {
        let _gate = self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let rx_len = snapshot_len();
        self.note_peer_eof_with_rx(truncated);
        rx_len
    }

    /// Closes the leaf command gate and waits for every in-flight
    /// [`Self::try_send_cmd`] push to finish before `drain_remaining_cmds`
    /// closes `cmd_rx` and drains with `try_recv()`.
    pub(crate) fn close_cmd_gate(&self) {
        #[cfg(test)]
        self.run_before_close_cmd_gate();
        *self.cmd_gate.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    pub(crate) fn wake_driver(&self) {
        self.driver_waker.wake();
    }

    pub(crate) fn note_truncated_rx_on_failure(&self) {
        self.terminal_flags
            .fetch_or(FLAG_TRUNCATED_RX, Ordering::Release);
    }

    pub(crate) fn truncated_rx_on_failure(&self) -> bool {
        (self.terminal_flags.load(Ordering::Acquire) & FLAG_TRUNCATED_RX) != 0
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
        let prev = self.read_waiters.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(prev > 0, "read_waiters underflow");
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

    /// Updates `entry`'s streaming state. Returns `true` when `entry` stopped
    /// streaming and was the last streaming session on this connection.
    ///
    /// Steady-state calls with no change avoid locking via an `Acquire` load.
    /// Actual transitions serialize under `entry.streaming_lock` and update
    /// `stream_state` before publishing `entry.streaming` (`Release`), so a
    /// concurrent `clear_session_streaming` or opposing toggle can never observe
    /// a flipped flag ahead of its paired counter update.
    pub(crate) fn set_session_streaming(&self, entry: &SmpSessionEntry, streaming: bool) -> bool {
        if entry.streaming.load(Ordering::Acquire) == streaming {
            return false;
        }
        #[cfg(test)]
        tests::run_after_streaming_fast_path();
        let _guard = entry
            .streaming_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if entry.streaming.load(Ordering::Relaxed) == streaming {
            return false;
        }
        let ended_last = if streaming {
            #[cfg(test)]
            tests::run_before_streaming_count();
            self.add_streaming_session();
            false
        } else {
            self.remove_streaming_session()
        };
        entry.streaming.store(streaming, Ordering::Release);
        ended_last
    }

    /// Clears `entry`'s streaming flag when its session drops. Returns `true`
    /// when it was the last streaming session on this connection.
    pub(crate) fn clear_session_streaming(&self, entry: &SmpSessionEntry) -> bool {
        let _guard = entry
            .streaming_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !entry.streaming.load(Ordering::Relaxed) {
            return false;
        }
        let ended_last = self.remove_streaming_session();
        entry.streaming.store(false, Ordering::Release);
        ended_last
    }

    pub(crate) fn catch_up_epoch(&self) -> u64 {
        self.stream_state.load(Ordering::SeqCst) >> STREAMING_BITS
    }

    /// Requests a fresh catch-up generation without changing the streaming
    /// session count, so only a read pass started *after* this call and ending
    /// on an empty stream can satisfy [`Self::caught_up_to`] for the returned
    /// epoch.
    pub(crate) fn request_catch_up(&self) -> u64 {
        (self.stream_state.fetch_add(NEXT_EPOCH, Ordering::SeqCst) >> STREAMING_BITS) + 1
    }

    pub(crate) fn note_caught_up(&self, epoch: u64) {
        if self.caught_up.fetch_max(epoch, Ordering::SeqCst) < epoch {
            self.caught_up_notify.notify_waiters();
        }
    }

    pub(crate) fn caught_up_to(&self, epoch: u64) -> bool {
        self.caught_up.load(Ordering::SeqCst) >= epoch
    }

    pub(crate) fn caught_up_notified(&self) -> Notified<'_> {
        self.caught_up_notify.notified()
    }

    /// Ends a streamed response with no session, as one dropped mid-stream does.
    #[cfg(test)]
    pub(crate) fn end_stream(&self) {
        self.add_streaming_session();
        self.remove_streaming_session();
    }

    pub(crate) fn cmd_queued(&self) {
        self.queued_cmds.fetch_add(1, Ordering::Relaxed);
    }

    /// The driver task took a queued command.
    pub(crate) fn cmd_taken(&self) {
        let prev = self.queued_cmds.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(prev > 0, "queued_cmds underflow");
    }

    /// Only a hint for fairness: a frame of one session written inline just as
    /// another session queues one overtakes it, which `[MC-SMP]` allows. Each
    /// session's own order is kept by its fences ([`super::io::write_inline`]).
    pub(crate) fn has_queued_cmds(&self) -> bool {
        self.queued_cmds.load(Ordering::Relaxed) > 0
    }

    #[cfg(test)]
    pub(crate) fn queued_cmds_count(&self) -> usize {
        self.queued_cmds.load(Ordering::Relaxed)
    }

    /// Counts a `DATA` frame sent inline or queued for the driver task.
    #[cfg(test)]
    pub(crate) fn note_data_frame(&self, inline: bool) {
        let frames = if inline {
            &self.inline_data_frames
        } else {
            &self.queued_data_frames
        };
        frames.fetch_add(1, Ordering::Relaxed);
    }

    /// The `DATA` frames sent so far, as `(inline, queued)`.
    #[cfg(test)]
    pub(crate) fn data_frame_paths(&self) -> (usize, usize) {
        (
            self.inline_data_frames.load(Ordering::Relaxed),
            self.queued_data_frames.load(Ordering::Relaxed),
        )
    }

    /// Sets the hook run between a `DATA` frame's credit reservation and its
    /// queueing.
    #[cfg(test)]
    pub(crate) fn set_before_data_queued(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_data_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_data_queued(&self) {
        let hook = self
            .before_data_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// An empty buffer for a queued `DATA` frame of `len` bytes: a written
    /// frame's ([`Self::recycle_frame`]) when one is spare, grown only to fit,
    /// so a kept buffer holds no more than the largest frame it carried.
    pub(crate) fn frame_buffer(&self, len: usize) -> Vec<u8> {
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

    /// Queued `DATA` frames that allocated a buffer, and the written frames'
    /// buffers kept for later ones.
    #[cfg(test)]
    pub(crate) fn frame_buffers(&self) -> (usize, usize) {
        (
            self.frame_buffers_allocated.load(Ordering::Relaxed),
            self.spare_frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        )
    }

    /// The capacity of each buffer kept for a later frame: the memory an idle
    /// connection holds for them.
    #[cfg(test)]
    pub(crate) fn kept_frame_capacities(&self) -> Vec<usize> {
        self.spare_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(Vec::capacity)
            .collect()
    }

    /// Frames that arrived while a response streamed may still be unread: a
    /// response streams, or the last one ended and no read pass caught up since.
    /// A `FIN` among them is not yet known to its session.
    #[cfg(test)]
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

    /// Registers a one-shot callback fired on the first physical transport
    /// failure, with a probe answering whether a session retired the connection
    /// (see [`PhysicalFailureHook`]). When [`super::io::SmpReadCell`] is
    /// uncontended, the hook runs synchronously on the publishing thread before
    /// waking sessions; when contended by an active cell holder, publication is
    /// deferred until that holder releases the cell (and any outer
    /// `MarsConnection` locks via [`super::io::DeferredFailureHook`]) so exact
    /// `!io.rx().is_empty()` is observed without lock inversion, and sessions
    /// are woken again once the hook runs. A callback registered after the hook
    /// has already fired runs immediately on the caller's thread.
    pub(crate) fn set_on_physical_failure(
        &self,
        hook: impl Fn(&dyn Fn() -> bool) + Send + Sync + 'static,
    ) {
        let mut slot = self
            .on_physical_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // `fire_physical_failure_hook` sets `hook_fired` under this lock before
        // taking the hook, so the hook runs strictly once — and never before a
        // deferred `SmpReadCell` holder finishes observing `io.rx`.
        if !self.hook_fired.load(Ordering::Acquire) {
            *slot = Some(Box::new(hook));
            return;
        }
        drop(slot);
        hook(&|| self.retire_requested());
    }

    /// Asks the driver to abort the physical stream at its next poll.
    pub(crate) fn request_abort(&self) {
        self.abort_requested.store(true, Ordering::Release);
        self.driver_waker.wake();
    }

    /// Asks the driver to end the connection as [`FatalSmpError::Retired`], and
    /// marks it retired even when it already failed, so its failure hook never
    /// recovers it. It takes no lock, so it is safe from any `Drop`; the hook
    /// runs on the driver task or on the releasing [`super::io::SmpReadCell`]
    /// holder if terminal publication is deferred across contention.
    pub(crate) fn request_retire(&self) {
        let _ = self.request_retire_inner();
    }

    /// Shared lock-free retirement RMW used by production [`Self::request_retire`]
    /// and directly observed by race tests (`true` iff `request_retire`
    /// linearized before `LIFECYCLE_DEAD`).
    pub(crate) fn request_retire_inner(&self) -> bool {
        // Lock-free (safe from any `Drop`): shares one `SeqCst` atomic with
        // `LIFECYCLE_DEAD` so `mark_dead_with_cell`'s `fetch_or(LIFECYCLE_DEAD)`
        // strictly linearizes every pre-publication retirement.
        let prev = self
            .lifecycle_bits
            .fetch_or(LIFECYCLE_RETIRE_REQUESTED, Ordering::SeqCst);
        self.request_abort();
        (prev & LIFECYCLE_DEAD) == 0
    }

    /// Registers the driver's waker, then reports whether an abort was requested.
    pub(crate) fn poll_abort_requested(&self, cx: &Context<'_>) -> bool {
        self.driver_waker.register(cx.waker());
        self.abort_requested.load(Ordering::Acquire)
    }

    /// A session retired the connection (see [`Self::request_retire`]).
    pub(crate) fn retire_requested(&self) -> bool {
        (self.lifecycle_bits.load(Ordering::Acquire) & LIFECYCLE_RETIRE_REQUESTED) != 0
    }

    /// Stages the original physical failure error (first writer wins for plain
    /// abort, preserving `Io(ErrorKind)` / `Protocol` over generic `Closed`,
    /// while pre-publication `request_retire` always wins under the same
    /// `fatal_error` mutex) and flips `FLAG_FAILURE_PENDING` immediately.
    pub(crate) fn stage_fatal_failure(&self, error: FatalSmpError) {
        self.store_staged_fatal_error(error);
        self.terminal_flags
            .fetch_or(FLAG_FAILURE_PENDING, Ordering::Release);
    }

    /// As [`Self::stage_fatal_failure`], atomically publishing
    /// `FLAG_FAILURE_PENDING | FLAG_TERMINAL_RX_FINALIZED | (if truncated { FLAG_TRUNCATED_RX } else { 0 })`
    /// in a single `fetch_or(..., Release)` strictly after storing `fatal_error`,
    /// so no concurrent reader can observe `terminal_rx_finalized` before
    /// `failure_pending` or `failure_pending` before `terminal_rx_finalized`.
    pub(crate) fn stage_fatal_failure_with_rx(&self, error: FatalSmpError, truncated: bool) {
        self.store_staged_fatal_error(error);
        let bits = FLAG_FAILURE_PENDING
            | FLAG_TERMINAL_RX_FINALIZED
            | if truncated { FLAG_TRUNCATED_RX } else { 0 };
        self.terminal_flags.fetch_or(bits, Ordering::Release);
    }

    fn store_staged_fatal_error(&self, error: FatalSmpError) {
        let mut slot = self
            .fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bits = self.lifecycle_bits.load(Ordering::SeqCst);
        if (bits & LIFECYCLE_DEAD) == 0 {
            if (bits & LIFECYCLE_RETIRE_REQUESTED) != 0 {
                *slot = Some(FatalSmpError::Retired(RETIRED_MESSAGE.to_string()));
            } else {
                slot.get_or_insert(error);
            }
        }
    }

    /// Finalizes the terminal RX snapshot atomically (`TERMINAL_RX_FINALIZED`
    /// plus `TRUNCATED_RX` iff `truncated`) once the terminal owner holds `SmpIo`
    /// exclusively with `io.stopped = true`.
    pub(crate) fn finalize_terminal_rx(&self, truncated: bool) {
        let bits = FLAG_TERMINAL_RX_FINALIZED | if truncated { FLAG_TRUNCATED_RX } else { 0 };
        self.terminal_flags.fetch_or(bits, Ordering::Release);
    }

    /// Records peer EOF (`Ok(0)`) from `poll_reads` or `poll_drain_shutdown_reads`
    /// while holding `SmpIo` exclusively with reads stopped, publishing
    /// `PEER_EOF_OBSERVED | TERMINAL_RX_FINALIZED | (if truncated { TRUNCATED_RX } else { 0 })`
    /// in one atomic step.
    pub(crate) fn note_peer_eof_with_rx(&self, truncated: bool) {
        let bits = FLAG_PEER_EOF_OBSERVED
            | FLAG_TERMINAL_RX_FINALIZED
            | if truncated { FLAG_TRUNCATED_RX } else { 0 };
        self.terminal_flags.fetch_or(bits, Ordering::Release);
    }

    pub(crate) fn peer_eof_observed(&self) -> bool {
        (self.terminal_flags.load(Ordering::Acquire) & FLAG_PEER_EOF_OBSERVED) != 0
    }

    /// True once the physical transport's terminal RX snapshot has already
    /// finalized cleanly (`TERMINAL_RX_FINALIZED && !TRUNCATED_RX`), proving
    /// zero undispatched partial/complete bytes existed in `io.rx` at death
    /// (remaining `false` while any in-flight read still holds the cell).
    pub(crate) fn terminal_rx_finalized_clean(&self) -> bool {
        let flags = self.terminal_flags.load(Ordering::Acquire);
        (flags & FLAG_TERMINAL_RX_FINALIZED) != 0 && (flags & FLAG_TRUNCATED_RX) == 0
    }

    /// Dead once the driver failed, and already once an abort is requested, so
    /// nothing is sent, and no session is opened or closed with a `FIN`, while the
    /// driver catches up.
    pub(crate) fn is_dead(&self) -> bool {
        (self.lifecycle_bits.load(Ordering::Acquire) & LIFECYCLE_DEAD) != 0
            || self.abort_requested.load(Ordering::Acquire)
    }

    /// True once the multiplexer is dead, aborting, has an unpublished inline
    /// `io.fatal` waiting for driver publication, or observed peer EOF (`Ok(0)`).
    pub(crate) fn is_stopping_or_dead(&self) -> bool {
        self.is_dead()
            || (self.terminal_flags.load(Ordering::Acquire)
                & (FLAG_FAILURE_PENDING | FLAG_PEER_EOF_OBSERVED))
                != 0
    }

    pub(crate) fn dead_error(&self) -> Error {
        let slot = self
            .fatal_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Before publication (`!LIFECYCLE_DEAD`), an explicit lock-free
        // `request_retire` takes precedence over any staged physical error.
        // Once published (`LIFECYCLE_DEAD`), `slot` holds the immutable error.
        let bits = self.lifecycle_bits.load(Ordering::SeqCst);
        if (bits & LIFECYCLE_DEAD) == 0 && (bits & LIFECYCLE_RETIRE_REQUESTED) != 0 {
            return FatalSmpError::Retired(RETIRED_MESSAGE.to_string()).to_tds_error();
        }
        slot.as_ref()
            .map(FatalSmpError::to_tds_error)
            .unwrap_or_else(|| {
                Error::ConnectionClosed("SMP transport connection is closed".to_string())
            })
    }

    /// Invokes any registered physical-failure hook strictly once.
    pub(crate) fn fire_physical_failure_hook(&self) {
        let hook = {
            let mut slot = self
                .on_physical_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.hook_fired.store(true, Ordering::Release);
            slot.take()
        };
        if let Some(hook) = hook {
            hook(&|| self.retire_requested());
        }
    }

    /// Wakes every session reader, send-window waiter, and catch-up waiter.
    pub(crate) fn wake_all_waiters(&self) {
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

    /// Marks the physical SMP transport dead, invokes any registered failure
    /// hook once, and wakes every session reader and writer.
    ///
    /// A failure published after a retirement was requested is reported as
    /// [`FatalSmpError::Retired`], whichever path publishes it (an abort, an end
    /// of stream, a write error). The hook does not take that from the error: its
    /// probe still answers a retirement requested after the failure is published.
    #[cfg(test)]
    pub(crate) fn mark_dead(&self, error: FatalSmpError) {
        self.mark_dead_with_cell(error, None);
    }

    /// As [`Self::mark_dead`], synchronizing `truncated_rx_on_failure` and
    /// one-shot physical-failure hook execution with `cell`:
    /// - When `cell` is uncontended, sets `io.stopped = true` and observes
    ///   exact `!io.rx().is_empty()` under the cell lock before releasing it
    ///   and firing the hook (closing the window between inspection and
    ///   publication and preventing new reads from starting).
    /// - When `cell` is held by an active driver or inline reader/writer,
    ///   defers the one-shot hook via a `SeqCst` Dekker handshake so the
    ///   holder's `SmpIoGuard::drop` observes exact post-read `!io.rx().is_empty()`
    ///   (preserving `BrokenIdle` for empty-cell contention while retiring any
    ///   in-flight partial read into `BrokenUnrecoverable`).
    pub(crate) fn mark_dead_with_cell(
        &self,
        error: FatalSmpError,
        cell: Option<&crate::connection::transport::smp::io::SmpReadCell>,
    ) {
        let was_dead = {
            let mut slot = self
                .fatal_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Single `SeqCst` RMW linearizes `mark_dead_with_cell` against
            // lock-free `request_retire()` (`fetch_or(LIFECYCLE_RETIRE_REQUESTED)`):
            // any retirement ordered before `LIFECYCLE_DEAD` is strictly
            // observed in `prev` and wins over the staged physical error.
            let prev = self
                .lifecycle_bits
                .fetch_or(LIFECYCLE_DEAD, Ordering::SeqCst);
            let was_dead = (prev & LIFECYCLE_DEAD) != 0;
            if !was_dead {
                if (prev & LIFECYCLE_RETIRE_REQUESTED) != 0 {
                    *slot = Some(FatalSmpError::Retired(RETIRED_MESSAGE.to_string()));
                } else {
                    slot.get_or_insert(error);
                }
            }
            was_dead
        };
        if !was_dead {
            match cell {
                None => self.fire_physical_failure_hook(),
                Some(cell) => cell.publish_terminal_hook(self),
            }
        }

        self.wake_all_waiters();
    }

    /// Allocates a unique SID, inserts its session entry, and runs `enqueue_syn`
    /// while holding the session-table lock so `SYN` commands reach the wire in
    /// SID allocation order (`MC-SMP 3.3.2.2`).
    ///
    /// Rolls back both the entry insertion and `next_sid_hint` if `enqueue_syn`
    /// returns `false`.
    pub(crate) fn open_session_entry(
        &self,
        recv_window: SmpRecvWindow,
        growth_pool: Arc<SmpRecvGrowthPool>,
        enqueue_syn: impl FnOnce(&Arc<SmpSessionEntry>) -> bool,
    ) -> TdsResult<Arc<SmpSessionEntry>> {
        if self.is_stopping_or_dead() {
            return Err(self.dead_error());
        }
        #[cfg(test)]
        tests::run_after_open_dead_fast_path();

        let mut table = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopping_or_dead() {
            return Err(self.dead_error());
        }
        let prev_hint = table.next_sid_hint;
        let sid = table
            .allocate_sid()
            .ok_or_else(|| Error::UsageError("Exhausted all 65,536 SMP session IDs".to_string()))?;
        let entry = Arc::new(SmpSessionEntry::new(sid, recv_window, growth_pool));
        table.entries.insert(sid, Arc::clone(&entry));
        if !enqueue_syn(&entry) {
            table.entries.remove(&sid);
            table.next_sid_hint = prev_hint;
            return Err(self.dead_error());
        }
        Ok(entry)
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

    #[cfg(test)]
    pub(crate) fn active_sid_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::error::Error as StdError;
    use std::future::Future;
    use std::io;
    use std::task::{Poll, Waker};

    use crate::connection::transport::smp::header::INITIAL_SMP_WINDOW;

    use super::*;

    type Hook = Box<dyn FnOnce()>;

    std::thread_local! {
        static BEFORE_STREAMING_COUNT: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER_STREAMING_FAST_PATH: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER_OPEN_DEAD_FAST_PATH: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    fn set_before_streaming_count(hook: impl FnOnce() + 'static) {
        BEFORE_STREAMING_COUNT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_streaming_count() {
        let hook = BEFORE_STREAMING_COUNT.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn set_after_streaming_fast_path(hook: impl FnOnce() + 'static) {
        AFTER_STREAMING_FAST_PATH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_after_streaming_fast_path() {
        let hook = AFTER_STREAMING_FAST_PATH.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn set_after_open_dead_fast_path(hook: impl FnOnce() + 'static) {
        AFTER_OPEN_DEAD_FAST_PATH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_after_open_dead_fast_path() {
        let hook = AFTER_OPEN_DEAD_FAST_PATH.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    struct WakeCounter(AtomicUsize);

    impl WakeCounter {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicUsize::new(0)))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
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

    fn fixed_entry(sid: u16) -> Arc<SmpSessionEntry> {
        Arc::new(SmpSessionEntry::new(
            sid,
            INITIAL_SMP_WINDOW.into(),
            Arc::new(SmpRecvGrowthPool::new(0)),
        ))
    }

    #[test]
    fn tracked_send_cas_ignores_stale_generation_preserves_stamped_and_skips_zero_on_wrap() {
        let entry = fixed_entry(0);
        let h1 = entry.begin_tracked_send();
        assert!(h1.is_pending());
        let h2 = entry.begin_tracked_send();
        assert_ne!(h1.generation(), h2.generation());
        assert!(
            !h1.is_pending(),
            "superseded generation is no longer pending"
        );
        assert!(h2.is_pending());
        assert!(!h1.was_refused());
        assert!(!h2.was_refused());

        // Stale generation completion must not overwrite newer generation's pending state.
        entry.finish_tracked_send(h1.generation(), true);
        assert!(h2.is_pending());
        assert!(!h1.was_refused());
        assert!(!h2.was_refused());

        // Finishing the active generation as stamped (not refused) protects it from
        // a later peer-FIN `refuse_pending_tracked_send`.
        entry.finish_tracked_send(h2.generation(), false);
        assert!(!h2.is_pending());
        assert!(!h2.was_refused());
        entry.refuse_pending_tracked_send();
        assert!(!h2.was_refused());

        // A pending tracked send transitions to REFUSED on peer-FIN linearization,
        // and a subsequent stale finish cannot un-refuse it; older handles must
        // observe neither the newer generation's pending nor refused status.
        let h3 = entry.begin_tracked_send();
        assert!(!h1.is_pending());
        assert!(!h2.is_pending());
        assert!(h3.is_pending());
        assert!(!h3.was_refused());
        entry.refuse_pending_tracked_send();
        assert!(!h3.is_pending());
        assert!(
            !h1.was_refused(),
            "superseded h1 must not observe h3's refusal"
        );
        assert!(
            !h2.was_refused(),
            "stamped h2 must not observe h3's refusal"
        );
        assert!(h3.was_refused());
        entry.finish_tracked_send(h3.generation(), false);
        assert!(h3.was_refused());

        // Wraparound past TRACKED_SEND_GEN_MASK skips generation 0 and allocates 1.
        entry.tracked_send.store(
            (TRACKED_SEND_GEN_MASK << TRACKED_SEND_STATUS_BITS) | TRACKED_SEND_NONE,
            Ordering::SeqCst,
        );
        let wrapped = entry.begin_tracked_send();
        assert_eq!(wrapped.generation(), NonZeroU64::MIN);
        entry.finish_tracked_send(wrapped.generation(), true);
        assert!(wrapped.was_refused());
    }

    #[test]
    fn fatal_smp_error_maps_all_variants_and_preserves_shared_io_source() {
        // ProtocolError preserves inner message verbatim without double-prefixing.
        let proto = FatalSmpError::protocol(Error::ProtocolError("bad seq".to_string()));
        match proto.to_tds_error() {
            Error::ProtocolError(msg) => assert_eq!(msg, "bad seq"),
            other => panic!("expected ProtocolError, got {other:?}"),
        }

        // Non-ProtocolError variants stringify cleanly into ProtocolError.
        let other_proto = FatalSmpError::protocol(Error::UsageError("invalid usage".to_string()));
        match other_proto.to_tds_error() {
            Error::ProtocolError(msg) => assert!(msg.contains("invalid usage"), "{msg}"),
            other => panic!("expected ProtocolError, got {other:?}"),
        }

        match FatalSmpError::Closed("eof".to_string()).to_tds_error() {
            Error::ConnectionClosed(msg) => assert_eq!(msg, "eof"),
            other => panic!("expected ConnectionClosed, got {other:?}"),
        }

        match FatalSmpError::Retired("retired".to_string()).to_tds_error() {
            Error::ConnectionClosed(msg) => assert_eq!(msg, "retired"),
            other => panic!("expected ConnectionClosed, got {other:?}"),
        }

        let io_fatal = FatalSmpError::io(
            "SMP read failed",
            io::Error::new(io::ErrorKind::BrokenPipe, "pipe broke"),
        );
        let cloned = io_fatal.clone();
        for err in [io_fatal.to_tds_error(), cloned.to_tds_error()] {
            match err {
                Error::Io(io_err) => {
                    assert_eq!(io_err.kind(), io::ErrorKind::BrokenPipe);
                    assert_eq!(io_err.to_string(), "SMP read failed: pipe broke");
                    let shared = io_err
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<SharedIoError>())
                        .expect("Io error wraps SharedIoError");
                    assert_eq!(shared.to_string(), "SMP read failed: pipe broke");
                    let root = io_err
                        .source()
                        .expect("io::Error::source delegates to SharedIoError::source");
                    let root_io = root
                        .downcast_ref::<io::Error>()
                        .expect("root source is original io::Error");
                    assert_eq!(root_io.kind(), io::ErrorKind::BrokenPipe);
                    assert_eq!(root_io.to_string(), "pipe broke");
                }
                other => panic!("expected Error::Io, got {other:?}"),
            }
        }
    }

    #[test]
    fn send_credit_guard_drop_releases_credit_and_wakes_waiter_while_disarm_keeps_it() {
        let entry = fixed_entry(7);
        assert!(format!("{entry:?}").contains("sid: 7"));

        let waker_counter = WakeCounter::new();
        let waker = Waker::from(Arc::clone(&waker_counter));
        let mut cx = Context::from_waker(&waker);

        // Armed drop releases reserved credit and wakes send_window_notify waiters.
        {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            assert_eq!(core.reserved_sends(), 1);
        }
        let notified = entry.send_window_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        assert!(notified.as_mut().poll(&mut cx).is_pending());

        let guard = SendCreditGuard::new(Arc::clone(&entry));
        drop(guard);

        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);
        assert_eq!(waker_counter.count(), 1);
        assert!(matches!(notified.as_mut().poll(&mut cx), Poll::Ready(())));

        // Disarmed drop leaves reserved credit untouched and does not wake waiters.
        {
            let mut core = entry.core.lock().unwrap();
            assert!(core.try_reserve_send());
            assert_eq!(core.reserved_sends(), 1);
        }
        let notified2 = entry.send_window_notify.notified();
        tokio::pin!(notified2);
        notified2.as_mut().enable();
        assert!(notified2.as_mut().poll(&mut cx).is_pending());

        let mut guard2 = SendCreditGuard::new(Arc::clone(&entry));
        guard2.disarm();
        drop(guard2);

        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 1);
        assert_eq!(waker_counter.count(), 1);
        assert!(notified2.as_mut().poll(&mut cx).is_pending());

        entry.core.lock().unwrap().release_reserved_send();
    }

    #[test]
    fn session_table_allocates_monotonically_wraps_skips_occupied_and_detects_exhaustion() {
        let mut table = SessionTable::default();
        let sentinel = fixed_entry(0);

        // Sequential allocation from 0.
        assert_eq!(table.allocate_sid(), Some(0));
        table.entries.insert(0, Arc::clone(&sentinel));
        assert_eq!(table.allocate_sid(), Some(1));
        table.entries.insert(1, Arc::clone(&sentinel));
        assert_eq!(table.allocate_sid(), Some(2));
        table.entries.insert(2, Arc::clone(&sentinel));

        // Removing SID 1 does not rewind hint; next SID stays monotonic (MC-SMP 3.3.2.2).
        table.entries.remove(&1);
        assert_eq!(table.allocate_sid(), Some(3));
        table.entries.insert(3, Arc::clone(&sentinel));

        // Wrap around u16::MAX, skipping occupied SID 0 and recycling free SID 1.
        table.next_sid_hint = u16::MAX - 1;
        assert_eq!(table.allocate_sid(), Some(u16::MAX - 1));
        table.entries.insert(u16::MAX - 1, Arc::clone(&sentinel));
        assert_eq!(table.allocate_sid(), Some(u16::MAX));
        table.entries.insert(u16::MAX, Arc::clone(&sentinel));
        assert_eq!(table.allocate_sid(), Some(1));
        assert_eq!(table.next_sid_hint, 2);

        // Exhaust all 65,536 SIDs.
        for sid in 0..=u16::MAX {
            table
                .entries
                .entry(sid)
                .or_insert_with(|| Arc::clone(&sentinel));
        }
        assert_eq!(table.entries.len(), 65_536);
        assert_eq!(table.allocate_sid(), None);
    }

    #[test]
    fn open_session_entry_registers_and_rolls_back_atomically_on_failure() {
        let shared = SmpShared::new();
        let pool = Arc::new(SmpRecvGrowthPool::new(0));
        let win: SmpRecvWindow = INITIAL_SMP_WINDOW.into();

        let mut seen_sids = Vec::new();
        let e0 = shared
            .open_session_entry(win, Arc::clone(&pool), |e| {
                seen_sids.push(e.sid);
                true
            })
            .expect("sid 0 opens");
        assert_eq!(e0.sid, 0);
        assert_eq!(shared.active_sid_count(), 1);
        assert_eq!(shared.get_session(0).map(|e| e.sid), Some(0));
        assert_eq!(shared.all_sessions().len(), 1);

        // Enqueue failure removes entry and restores next_sid_hint so SID 1 is not skipped.
        let err = shared
            .open_session_entry(win, Arc::clone(&pool), |e| {
                seen_sids.push(e.sid);
                false
            })
            .unwrap_err();
        assert!(matches!(err, Error::ConnectionClosed(_)));
        assert_eq!(shared.active_sid_count(), 1);
        assert!(shared.get_session(1).is_none());

        let e1 = shared
            .open_session_entry(win, Arc::clone(&pool), |e| {
                seen_sids.push(e.sid);
                true
            })
            .expect("sid 1 opens without skipping");
        assert_eq!(e1.sid, 1);
        assert_eq!(seen_sids, vec![0, 1, 1]);
        assert_eq!(shared.active_sid_count(), 2);

        shared.remove_sid(0);
        assert!(shared.get_session(0).is_none());
        assert_eq!(shared.active_sid_count(), 1);

        // Dead transport rejects opens without invoking enqueue_syn.
        shared.mark_dead(FatalSmpError::Protocol("boom".to_string()));
        let mut called = false;
        let dead_err = shared
            .open_session_entry(win, Arc::clone(&pool), |_| {
                called = true;
                true
            })
            .unwrap_err();
        assert!(!called);
        match dead_err {
            Error::ProtocolError(msg) => assert_eq!(msg, "boom"),
            other => panic!("expected ProtocolError, got {other:?}"),
        }

        // Exhausting all 65,536 SIDs returns UsageError without invoking enqueue_syn.
        let full = SmpShared::new();
        {
            let mut table = full.sessions.lock().unwrap();
            let sentinel = fixed_entry(0);
            for sid in 0..=u16::MAX {
                table.entries.insert(sid, Arc::clone(&sentinel));
            }
        }
        let mut called_when_full = false;
        let full_err = full
            .open_session_entry(win, Arc::clone(&pool), |_| {
                called_when_full = true;
                true
            })
            .unwrap_err();
        assert!(!called_when_full);
        assert!(matches!(full_err, Error::UsageError(msg) if msg.contains("65,536")));
    }

    #[test]
    fn wake_impl_and_abort_request_wake_registered_driver_waker() {
        let shared = Arc::new(SmpShared::new());
        let counter = WakeCounter::new();
        let driver_waker = Waker::from(Arc::clone(&counter));
        let cx = Context::from_waker(&driver_waker);

        assert!(!shared.poll_abort_requested(&cx));
        assert!(!shared.is_dead());
        assert_eq!(counter.count(), 0);

        let shared_waker = Waker::from(Arc::clone(&shared));
        shared_waker.wake_by_ref();
        assert_eq!(counter.count(), 1);
        assert!(!shared.poll_abort_requested(&cx));
        shared_waker.wake();
        assert_eq!(counter.count(), 2);

        assert!(!shared.poll_abort_requested(&cx));
        shared.request_abort();
        assert_eq!(counter.count(), 3);
        assert!(shared.is_dead());
        assert!(shared.poll_abort_requested(&cx));
        assert!(!shared.retire_requested());
        match shared.dead_error() {
            Error::ConnectionClosed(msg) => {
                assert_eq!(msg, "SMP transport connection is closed");
            }
            other => panic!("expected default ConnectionClosed, got {other:?}"),
        }
    }

    #[test]
    fn mark_dead_publishes_first_error_runs_hook_once_and_wakes_all_sessions() {
        let shared = Arc::new(SmpShared::new());
        let pool = Arc::new(SmpRecvGrowthPool::new(0));
        let win: SmpRecvWindow = INITIAL_SMP_WINDOW.into();

        let e0 = shared
            .open_session_entry(win, Arc::clone(&pool), |_| true)
            .unwrap();
        let e1 = shared
            .open_session_entry(win, Arc::clone(&pool), |_| true)
            .unwrap();

        let r0 = WakeCounter::new();
        let r1 = WakeCounter::new();
        e0.recv_waker.register(&Waker::from(Arc::clone(&r0)));
        e1.recv_waker.register(&Waker::from(Arc::clone(&r1)));

        let s0_waker = WakeCounter::new();
        let s1_waker = WakeCounter::new();
        let cu_waker = WakeCounter::new();
        let s0_notif = e0.send_window_notify.notified();
        let s1_notif = e1.send_window_notify.notified();
        let cu_notif = shared.caught_up_notified();
        tokio::pin!(s0_notif, s1_notif, cu_notif);
        s0_notif.as_mut().enable();
        s1_notif.as_mut().enable();
        cu_notif.as_mut().enable();
        assert!(
            s0_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &s0_waker
                ))))
                .is_pending()
        );
        assert!(
            s1_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &s1_waker
                ))))
                .is_pending()
        );
        assert!(
            cu_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &cu_waker
                ))))
                .is_pending()
        );

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_saw_retired = Arc::new(AtomicBool::new(true));
        let hc = Arc::clone(&hook_calls);
        let hsr = Arc::clone(&hook_saw_retired);
        shared.set_on_physical_failure(move |is_retired| {
            hc.fetch_add(1, Ordering::SeqCst);
            hsr.store(is_retired(), Ordering::SeqCst);
        });

        shared.mark_dead(FatalSmpError::Protocol("first".to_string()));
        assert!(shared.is_dead());
        match shared.dead_error() {
            Error::ProtocolError(msg) => assert_eq!(msg, "first"),
            other => panic!("expected first ProtocolError, got {other:?}"),
        }
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert!(!hook_saw_retired.load(Ordering::SeqCst));
        assert_eq!(r0.count(), 1);
        assert_eq!(r1.count(), 1);
        assert_eq!(s0_waker.count(), 1);
        assert_eq!(s1_waker.count(), 1);
        assert_eq!(cu_waker.count(), 1);

        // Second mark_dead keeps first error and does not fire hook again.
        shared.mark_dead(FatalSmpError::Closed("second".to_string()));
        match shared.dead_error() {
            Error::ProtocolError(msg) => assert_eq!(msg, "first"),
            other => panic!("expected first error preserved, got {other:?}"),
        }
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retire_overrides_error_and_late_failure_hook_runs_immediately_with_current_probe() {
        // Retire before mark_dead converts any error into RETIRED_MESSAGE.
        let shared = SmpShared::new();
        let driver = WakeCounter::new();
        let driver_waker = Waker::from(Arc::clone(&driver));
        let cx = Context::from_waker(&driver_waker);
        assert!(!shared.poll_abort_requested(&cx));

        let retired_seen = Arc::new(AtomicBool::new(false));
        let rs = Arc::clone(&retired_seen);
        shared.set_on_physical_failure(move |probe| {
            rs.store(probe(), Ordering::SeqCst);
        });

        shared.request_retire();
        assert!(shared.retire_requested());
        assert!(shared.is_dead());
        assert_eq!(driver.count(), 1);

        shared.mark_dead(FatalSmpError::Protocol("overridden".to_string()));
        match shared.dead_error() {
            Error::ConnectionClosed(msg) => assert_eq!(msg, RETIRED_MESSAGE),
            other => panic!("expected retired ConnectionClosed, got {other:?}"),
        }
        assert!(retired_seen.load(Ordering::SeqCst));

        // Hook registered after mark_dead runs immediately once, observing post-death retirement.
        let late_shared = SmpShared::new();
        late_shared.mark_dead(FatalSmpError::Closed("eof".to_string()));
        let late_calls = Arc::new(AtomicUsize::new(0));
        let late_retired = Arc::new(AtomicBool::new(true));
        let lc = Arc::clone(&late_calls);
        let lr = Arc::clone(&late_retired);
        late_shared.set_on_physical_failure(move |probe| {
            lc.fetch_add(1, Ordering::SeqCst);
            lr.store(probe(), Ordering::SeqCst);
        });
        assert_eq!(late_calls.load(Ordering::SeqCst), 1);
        assert!(!late_retired.load(Ordering::SeqCst));

        late_shared.request_retire();
        let post_retire_seen = Arc::new(AtomicBool::new(false));
        let prs = Arc::clone(&post_retire_seen);
        late_shared.set_on_physical_failure(move |probe| {
            prs.store(probe(), Ordering::SeqCst);
        });
        assert!(post_retire_seen.load(Ordering::SeqCst));
    }

    #[test]
    fn demand_mode_catch_up_epochs_and_read_waiter_counters_transition_cleanly() {
        let shared = SmpShared::new();
        let a = fixed_entry(0);
        let b = fixed_entry(1);

        assert!(!shared.demand_mode());
        assert_eq!(shared.catch_up_epoch(), 0);
        assert!(shared.caught_up_to(0));
        assert!(!shared.arrivals_unseen());
        assert!(!shared.idle_catch_up_pending());

        // Start streaming on A (idempotent second call does not double-count).
        assert!(!shared.set_session_streaming(&a, true));
        assert!(!shared.set_session_streaming(&a, true));
        assert!(shared.demand_mode());
        assert!(shared.arrivals_unseen());
        assert!(!shared.idle_catch_up_pending());
        assert_eq!(shared.catch_up_epoch(), 0);

        // Start streaming on B, then stop A: demand mode stays on, epoch advances to 1.
        assert!(!shared.set_session_streaming(&b, true));
        assert!(!shared.set_session_streaming(&a, false));
        assert!(!shared.set_session_streaming(&a, false));
        assert!(shared.demand_mode());
        assert_eq!(shared.catch_up_epoch(), 1);
        assert!(shared.arrivals_unseen());
        assert!(!shared.idle_catch_up_pending());

        // Stopping B via clear_session_streaming ends demand mode and bumps epoch to 2.
        assert!(shared.clear_session_streaming(&b));
        assert!(!shared.clear_session_streaming(&b));
        assert!(!shared.demand_mode());
        assert_eq!(shared.catch_up_epoch(), 2);
        assert!(shared.arrivals_unseen());
        assert!(shared.idle_catch_up_pending());
        assert!(!shared.caught_up_to(2));

        // Advancing caught_up wakes waiters only when epoch strictly increases.
        let wake1 = WakeCounter::new();
        let n1 = shared.caught_up_notified();
        tokio::pin!(n1);
        n1.as_mut().enable();
        assert!(
            n1.as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(&wake1))))
                .is_pending()
        );
        shared.note_caught_up(1);
        assert_eq!(wake1.count(), 1);
        assert!(shared.caught_up_to(1));
        assert!(!shared.caught_up_to(2));
        assert!(shared.arrivals_unseen());
        assert!(shared.idle_catch_up_pending());

        let wake_stale = WakeCounter::new();
        let n_stale = shared.caught_up_notified();
        tokio::pin!(n_stale);
        n_stale.as_mut().enable();
        assert!(
            n_stale
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &wake_stale
                ))))
                .is_pending()
        );
        shared.note_caught_up(1);
        assert_eq!(wake_stale.count(), 0);

        shared.note_caught_up(2);
        assert_eq!(wake_stale.count(), 1);
        assert!(shared.caught_up_to(2));
        assert!(!shared.arrivals_unseen());
        assert!(!shared.idle_catch_up_pending());

        // end_stream helper bumps epoch atomically with no session attached.
        shared.end_stream();
        assert_eq!(shared.catch_up_epoch(), 3);
        assert!(shared.idle_catch_up_pending());

        // request_catch_up mints a fresh generation without altering streaming count
        // whether idle or streaming, so an already-acknowledged epoch cannot satisfy it.
        shared.note_caught_up(3);
        assert!(shared.caught_up_to(3));
        assert!(!shared.idle_catch_up_pending());
        let g4 = shared.request_catch_up();
        assert_eq!(g4, 4);
        assert!(!shared.demand_mode());
        assert!(!shared.caught_up_to(g4));
        assert!(shared.idle_catch_up_pending());
        shared.note_caught_up(g4);
        assert!(shared.caught_up_to(g4));
        assert!(!shared.idle_catch_up_pending());

        assert!(!shared.set_session_streaming(&a, true));
        assert!(shared.demand_mode());
        let g5 = shared.request_catch_up();
        assert_eq!(g5, 5);
        assert!(shared.demand_mode());
        assert!(!shared.caught_up_to(g5));
        assert!(!shared.idle_catch_up_pending());
        shared.note_caught_up(g5);
        assert!(shared.caught_up_to(g5));
        assert!(shared.clear_session_streaming(&a));
        assert_eq!(shared.catch_up_epoch(), 6);
        assert!(shared.idle_catch_up_pending());

        // Read waiter and queued command counters.
        assert!(!shared.has_read_waiters());
        shared.add_read_waiter();
        shared.add_read_waiter();
        assert!(shared.has_read_waiters());
        shared.remove_read_waiter();
        assert!(shared.has_read_waiters());
        shared.remove_read_waiter();
        assert!(!shared.has_read_waiters());

        assert!(!shared.has_queued_cmds());
        shared.cmd_queued();
        shared.cmd_queued();
        assert!(shared.has_queued_cmds());
        shared.cmd_taken();
        assert!(shared.has_queued_cmds());
        shared.cmd_taken();
        assert!(!shared.has_queued_cmds());
    }

    #[test]
    fn spare_frame_pool_reuses_allocation_clears_before_reserving_and_caps_at_spare_frames() {
        let shared = SmpShared::new();

        let mut b0 = shared.frame_buffer(256);
        assert_eq!(shared.frame_buffers(), (1, 0));
        assert!(b0.is_empty());
        assert!(b0.capacity() >= 256);
        b0.extend_from_slice(&[0xAB; 256]);
        let ptr0 = b0.as_ptr();

        shared.recycle_frame(b0);
        assert_eq!(shared.frame_buffers(), (1, 1));

        // Reusing a recycled buffer keeps the exact same backing allocation and clears it.
        let b1 = shared.frame_buffer(256);
        assert_eq!(shared.frame_buffers(), (1, 0));
        assert!(b1.is_empty());
        assert_eq!(b1.as_ptr(), ptr0);

        // Growing a recycled buffer clears old bytes first so reserve_exact does not
        // reserve `old_len + new_len`.
        let mut small = Vec::with_capacity(1024);
        small.resize(1024, 0xCC);
        shared.recycle_frame(small);
        let grown = shared.frame_buffer(2048);
        assert_eq!(shared.frame_buffers(), (1, 0));
        assert!(grown.is_empty());
        assert!(grown.capacity() >= 2048);
        assert!(
            grown.capacity() < 3072,
            "cleared before reserve_exact: cap={}",
            grown.capacity()
        );

        // Recycling beyond SPARE_FRAMES drops surplus buffers.
        for i in 0..(SPARE_FRAMES + 3) {
            shared.recycle_frame(Vec::with_capacity(64 + i * 16));
        }
        assert_eq!(shared.frame_buffers(), (1, SPARE_FRAMES));
        assert_eq!(shared.kept_frame_capacities().len(), SPARE_FRAMES);
    }

    #[test]
    fn start_and_clear_streaming_interleaving_serializes_flag_and_count_without_missed_wake() {
        let shared = Arc::new(SmpShared::new());
        let entry = fixed_entry(0);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let hook_active = Arc::new(AtomicBool::new(false));
        let cleared_during_hook = Arc::new(AtomicBool::new(false));

        let b_hook = Arc::clone(&barrier);
        let active_hook = Arc::clone(&hook_active);
        set_before_streaming_count(move || {
            active_hook.store(true, Ordering::SeqCst);
            b_hook.wait();
            // Give an unserialized clear thread ample room to overtake before count increments.
            std::thread::sleep(std::time::Duration::from_millis(20));
            active_hook.store(false, Ordering::SeqCst);
        });

        let shared_clear = Arc::clone(&shared);
        let entry_clear = Arc::clone(&entry);
        let b_clear = Arc::clone(&barrier);
        let active_clear = Arc::clone(&hook_active);
        let during_clear = Arc::clone(&cleared_during_hook);
        let clear_thread = std::thread::spawn(move || {
            b_clear.wait();
            let ended_last = shared_clear.clear_session_streaming(&entry_clear);
            if active_clear.load(Ordering::SeqCst) {
                during_clear.store(true, Ordering::SeqCst);
            }
            ended_last
        });

        let start_ended = shared.set_session_streaming(&entry, true);
        let clear_ended = clear_thread.join().expect("clear thread succeeded");

        assert!(
            !cleared_during_hook.load(Ordering::SeqCst),
            "clear_session_streaming must wait for in-flight set_session_streaming transition"
        );
        assert!(!start_ended);
        assert!(
            clear_ended,
            "last streaming session exiting must report true for catch-up wake"
        );
        assert!(!shared.demand_mode());
        assert!(shared.idle_catch_up_pending());
        assert_eq!(shared.catch_up_epoch(), 1);
        assert!(!entry.streaming.load(Ordering::Acquire));

        // Concurrent toggle/clear rounds keep flag and stream_state count strictly consistent.
        for _ in 0..200 {
            let round_shared = Arc::new(SmpShared::new());
            let round_entry = fixed_entry(0);
            let round_barrier = Arc::new(std::sync::Barrier::new(2));

            let s2 = Arc::clone(&round_shared);
            let e2 = Arc::clone(&round_entry);
            let b2 = Arc::clone(&round_barrier);
            let t2 = std::thread::spawn(move || {
                b2.wait();
                s2.clear_session_streaming(&e2)
            });

            round_barrier.wait();
            let r1 = round_shared.set_session_streaming(&round_entry, true);
            let r2 = t2.join().expect("round thread succeeded");

            let flag = round_entry.streaming.load(Ordering::Acquire);
            let count = round_shared.stream_state.load(Ordering::SeqCst) & STREAMING_MASK;
            assert_eq!(count, u64::from(flag));
            assert!(!r1);
            if !flag {
                assert!(
                    r2,
                    "idle final state after start/clear race must report last-stream exit"
                );
                assert!(round_shared.idle_catch_up_pending());
            } else {
                assert!(!r2);
                assert!(round_shared.demand_mode());
            }
        }
    }

    #[test]
    fn set_session_streaming_under_lock_recheck_prevents_double_decrement_and_double_increment() {
        // 1. set(false) raced past the Acquire fast path by clear_session_streaming:
        //    without the under-lock recheck, END_STREAM runs twice, borrowing from the
        //    epoch bits and leaving demand_mode stuck on with count == STREAMING_MASK.
        {
            let shared = Arc::new(SmpShared::new());
            let entry = fixed_entry(0);
            assert!(!shared.set_session_streaming(&entry, true));
            let (s, e) = (Arc::clone(&shared), Arc::clone(&entry));
            set_after_streaming_fast_path(move || {
                assert!(s.clear_session_streaming(&e));
            });
            assert!(!shared.set_session_streaming(&entry, false));
            assert_eq!(
                shared.stream_state.load(Ordering::SeqCst) & STREAMING_MASK,
                0
            );
            assert_eq!(shared.catch_up_epoch(), 1);
            assert!(!shared.demand_mode());
            assert!(shared.idle_catch_up_pending());
            assert!(!entry.streaming.load(Ordering::Acquire));
        }

        // 2. set(true) raced past the Acquire fast path by another set(true):
        //    without the under-lock recheck, count becomes 2 for a single session.
        {
            let shared = Arc::new(SmpShared::new());
            let entry = fixed_entry(0);
            let (s, e) = (Arc::clone(&shared), Arc::clone(&entry));
            set_after_streaming_fast_path(move || {
                assert!(!s.set_session_streaming(&e, true));
            });
            assert!(!shared.set_session_streaming(&entry, true));
            assert_eq!(
                shared.stream_state.load(Ordering::SeqCst) & STREAMING_MASK,
                1
            );
            assert_eq!(shared.catch_up_epoch(), 0);
            assert!(shared.demand_mode());
            assert!(entry.streaming.load(Ordering::Acquire));
            // Clearing once must end demand mode cleanly.
            assert!(shared.clear_session_streaming(&entry));
            assert!(!shared.demand_mode());
            assert_eq!(shared.catch_up_epoch(), 1);
        }

        // 3. set(true) raced past the Acquire fast path by set(true) then clear:
        //    under-lock flag is false again, so set(true) proceeds and leaves count == 1.
        {
            let shared = Arc::new(SmpShared::new());
            let entry = fixed_entry(0);
            let (s, e) = (Arc::clone(&shared), Arc::clone(&entry));
            set_after_streaming_fast_path(move || {
                assert!(!s.set_session_streaming(&e, true));
                assert!(s.clear_session_streaming(&e));
            });
            assert!(!shared.set_session_streaming(&entry, true));
            assert_eq!(
                shared.stream_state.load(Ordering::SeqCst) & STREAMING_MASK,
                1
            );
            assert_eq!(shared.catch_up_epoch(), 1);
            assert!(shared.demand_mode());
            assert!(entry.streaming.load(Ordering::Acquire));
        }
    }

    #[test]
    fn open_session_entry_under_lock_dead_recheck_rejects_after_fast_path_race() {
        let shared = Arc::new(SmpShared::new());
        let pool = Arc::new(SmpRecvGrowthPool::new(0));
        let win: SmpRecvWindow = INITIAL_SMP_WINDOW.into();

        // mark_dead fires after the pre-lock is_dead() fast path and before sessions.lock().
        let s = Arc::clone(&shared);
        set_after_open_dead_fast_path(move || {
            s.mark_dead(FatalSmpError::Protocol("died mid-open".to_string()));
        });
        let mut called = false;
        let err = shared
            .open_session_entry(win, Arc::clone(&pool), |_| {
                called = true;
                true
            })
            .unwrap_err();
        assert!(
            !called,
            "enqueue_syn must not run when connection died mid-open"
        );
        match err {
            Error::ProtocolError(msg) => assert_eq!(msg, "died mid-open"),
            other => panic!("expected ProtocolError, got {other:?}"),
        }
        assert_eq!(shared.active_sid_count(), 0);
        assert_eq!(shared.sessions.lock().unwrap().next_sid_hint, 0);

        // request_abort firing in the same pre-lock window also rejects cleanly.
        let aborted = Arc::new(SmpShared::new());
        let a = Arc::clone(&aborted);
        set_after_open_dead_fast_path(move || {
            a.request_abort();
        });
        let mut called_abort = false;
        let abort_err = aborted
            .open_session_entry(win, Arc::clone(&pool), |_| {
                called_abort = true;
                true
            })
            .unwrap_err();
        assert!(!called_abort);
        assert!(matches!(abort_err, Error::ConnectionClosed(_)));
        assert_eq!(aborted.active_sid_count(), 0);
        assert_eq!(aborted.sessions.lock().unwrap().next_sid_hint, 0);
    }
}
