// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared `[MC-SMP]` stream cell, write state machine, and inline session-thread I/O.
//!
//! Holds the physical stream and its unread bytes in [`SmpReadCell`], which
//! session readers and writers borrow under a try-lock while the background
//! driver task retains sole strong ownership:
//! - Strict 3-state write machine ([`WriteState`]: `Idle -> Writing -> Flushing`)
//!   so `poll_flush` never interrupts a pending `poll_write` (required by
//!   `SchannelTlsStream`),
//! - Buffered inbound reads ([`SMP_READ_CHUNK_SIZE`]) that decode and validate
//!   each header in place before reserving room for its payload and preserve the
//!   initialized slice across `try_reclaim` reads ([`poll_read_rx`]),
//! - Demand-driven inline reads ([`read_inline`]) keeping a reader's own `DATA`
//!   payloads in the read buffer without copying into an arena,
//! - Inline single-frame writes ([`write_inline`], [`write_ack_inline`]) on an
//!   idle writer with zero queued commands, handing partial writes/flushes or
//!   errors off to the driver task.

use std::io::ErrorKind;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::task::{Context, Poll, Waker, ready};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::ReadBuf;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::trace;

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SMP_ID, SmpFlags, SmpHeader};
use crate::connection::transport::smp::shared::{FatalSmpError, SmpSessionEntry, SmpShared};
use crate::core::{CancelHandle, TdsResult};
use crate::error::Error;

/// Maximum frames processed per direction per driver poll tick before self-waking.
pub(crate) const MAX_FRAMES_PER_POLL: usize = 8;

/// Queued frames gathered into one write and one flush; a batch exceeds it by at
/// most the last frame added.
pub(crate) const MAX_COALESCED_BYTES: usize = 64 * 1024;

/// Free space requested from the stream per inbound read, so one read (or one
/// TLS record drain) yields several frames instead of a header and a payload read
/// per frame. A frame larger than this is read whole once its header validates.
pub(crate) const SMP_READ_CHUNK_SIZE: usize = 64 * 1024;

/// Frames a session reader may dispatch from the stream, and empty `DATA`
/// payloads it may skip in its queue, per poll before it yields: bounds how long
/// it holds the stream for other sessions' frames, and its own thread.
pub(crate) const MAX_INLINE_FRAMES: usize = MAX_FRAMES_PER_POLL;

/// The physical stream and its unread bytes, shared by the driver task and the
/// session readers and writers that borrow it inline ([`read_inline`],
/// [`write_inline`], [`write_ack_inline`]).
///
/// Only the driver task holds it strongly: when the task ends, however it ends,
/// the stream is closed once any reader still holding it lets go. Nobody holds it
/// across `Pending`. The task never blocks on it: it only tries the lock, and a
/// holder that releases it wakes the task if the task found it busy meanwhile, so
/// an application thread descheduled while holding it cannot stall the runtime.
pub(crate) struct SmpReadCell {
    io: Mutex<SmpIo>,
    /// The driver task found the cell busy and waits for its holder to release it.
    task_wanted: AtomicBool,
    /// Terminal publication (`abort` or `SmpDriver::drop`) found the cell held
    /// by an active holder and deferred firing `SmpShared`'s one-shot failure
    /// hook until the holder finishes its read, observes exact `!io.rx.is_empty()`,
    /// and releases the lock.
    terminal_hook_deferred: AtomicBool,
    /// Deferred per-SID RX/epoch verifications registered when a clean losing
    /// carrier orphan or transient reset-barrier revalidation encountered a
    /// busy cell, resolved under `SmpIo` in monotonic (`io.rx` -> `entry.core`)
    /// order right before `SmpIoGuard` unlocks and invoked strictly outside all
    /// locks (never self-deadlocking even when the same thread holds `SmpIo`).
    has_pending_rx_verifiers: AtomicBool,
    pending_rx_verifiers: Mutex<Vec<DeferredRxVerifier>>,
    /// Back-reference to `SmpShared` so any `SmpIoGuard` holder (driver, inline
    /// reader/writer, or test) can publish a deferred terminal hook on drop.
    shared: Option<Weak<SmpShared>>,
    /// Cached from [`Stream::delimits_writes`]: when `true` (TLS records or
    /// named-pipe messages), SQL Server reads each write on its own (`MC-SMP 2.1`),
    /// so queued frames are never coalesced across writes.
    delimits_writes: bool,
    #[cfg(test)]
    before_driver_cell_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_driver_lock_failed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_stamp_cmd_core_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Outcome reported by [`SmpReadCell::verify_rx_or_defer`] /
/// [`SmpReadCell::try_verify_rx_or_defer_step`] preserving whether a positive
/// same-SID prefix was confirmed in `io.rx` separately from a queued epoch
/// change (`Round-25 #4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredRxOutcome {
    Clean,
    EpochChanged,
    ConfirmedRxPrefix,
}

type RxVerifierCallback = Box<dyn FnOnce(DeferredRxOutcome) + Send>;

struct DeferredRxVerifier {
    entry: Arc<SmpSessionEntry>,
    observed_epochs: (u64, u64),
    expected_checkout_gen: u64,
    claimed: Option<Arc<AtomicBool>>,
    on_resolved: RxVerifierCallback,
}

/// Physical-failure hook and/or deferred RX-verifier callbacks whose execution
/// was deferred so a caller that probed [`SmpReadCell`] while holding outer
/// locks (such as `MarsConnection::lifecycle` or `session_cache`) can drop
/// those locks first and fire callbacks unlocked. Also fires on `Drop` so an
/// unwinding panic never loses deferred work.
#[must_use]
pub(crate) struct DeferredFailureHook {
    shared: Option<Arc<SmpShared>>,
    rx_callbacks: Vec<(RxVerifierCallback, DeferredRxOutcome)>,
}

impl DeferredFailureHook {
    pub(crate) fn none() -> Self {
        Self {
            shared: None,
            rx_callbacks: Vec::new(),
        }
    }

    /// Deposits `other`'s deferred hook and RX verifier callbacks into `self`
    /// without firing either.
    pub(crate) fn deposit(&mut self, mut other: Self) {
        if let Some(shared) = other.shared.take() {
            debug_assert!(self.shared.is_none());
            self.shared = Some(shared);
        }
        self.rx_callbacks.append(&mut other.rx_callbacks);
    }

    fn fire_inner(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.fire_physical_failure_hook();
            shared.wake_all_waiters();
        }
        for (cb, dirty) in self.rx_callbacks.drain(..) {
            cb(dirty);
        }
    }

    pub(crate) fn fire(mut self) {
        self.fire_inner();
    }
}

impl Drop for DeferredFailureHook {
    fn drop(&mut self) {
        self.fire_inner();
    }
}

/// Guard over [`SmpReadCell`]'s [`SmpIo`]. On release, claims any
/// `terminal_hook_deferred` strictly under exclusive `SmpIo` ownership (never
/// swapping `terminal_hook_deferred` while unlocked), records exact
/// `!io.rx.is_empty()` and `io.stopped = true`, wakes the driver if
/// `task_wanted` was set, and either deposits a claimed [`DeferredFailureHook`]
/// into `deferred_sink` (including during panic unwind while outer locks are
/// still held!) or fires it immediately when no outer locks are held.
pub(crate) struct SmpIoGuard<'a> {
    io: Option<MutexGuard<'a, SmpIo>>,
    cell: &'a SmpReadCell,
    wake_driver_on_drop: bool,
    deferred_sink: Option<&'a mut DeferredFailureHook>,
}

impl std::ops::Deref for SmpIoGuard<'_> {
    type Target = SmpIo;

    fn deref(&self) -> &Self::Target {
        self.io.as_ref().expect("SmpIoGuard active until Drop")
    }
}

impl std::ops::DerefMut for SmpIoGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.io.as_mut().expect("SmpIoGuard active until Drop")
    }
}

impl SmpIoGuard<'_> {
    fn release_deferring_hook_inner(&mut self) -> DeferredFailureHook {
        let Some(mut io) = self.io.take() else {
            return DeferredFailureHook::none();
        };
        let shared = self.cell.shared.as_ref().and_then(Weak::upgrade);
        let mut out = DeferredFailureHook::none();
        // Step 1: drain deferred RX verifiers (monotonic `io.rx` -> `entry.core`)
        // and claim `terminal_hook_deferred` strictly UNDER exclusive `SmpIo`
        // ownership before unlocking.
        self.cell.drain_rx_verifiers_under_lock(&io, &mut out);
        if let Some(shared) = shared.as_ref() {
            if shared.is_dead() {
                io.stopped = true;
            }
            if let Some(hook) = self.cell.claim_under_lock(&mut io, shared) {
                out.deposit(hook);
            }
        }
        // Step 2: unlock `SmpIo` and notify any driver that set `task_wanted`.
        #[cfg(test)]
        tests::run_between_step1_and_unlock();
        drop(io);
        if self.wake_driver_on_drop
            && let Some(shared) = shared.as_ref()
        {
            self.cell.notify_driver_if_wanted(shared);
        }
        #[cfg(test)]
        tests::run_after_io_guard_unlock();
        // Step 3: SeqCst Dekker re-check loop after unlock (`#4`). Loop until
        // both `terminal_hook_deferred` and `has_pending_rx_verifiers` stay
        // clear after unlock (or another `SmpIoGuard` holder owns `io` and will
        // run this exact loop on its own unlock).
        loop {
            fence(Ordering::SeqCst);
            let need_terminal = self.cell.terminal_hook_deferred.load(Ordering::Acquire);
            let need_verifiers = self.cell.has_pending_rx_verifiers.load(Ordering::Acquire);
            if !(need_terminal || need_verifiers) {
                break;
            }
            let Some(mut io) = try_lock_io(&self.cell.io) else {
                break;
            };
            self.cell.drain_rx_verifiers_under_lock(&io, &mut out);
            if let Some(shared) = shared.as_ref() {
                if shared.is_dead() {
                    io.stopped = true;
                }
                if let Some(hook) = self.cell.claim_under_lock(&mut io, shared) {
                    out.deposit(hook);
                }
            }
            drop(io);
            if self.wake_driver_on_drop
                && let Some(shared) = shared.as_ref()
            {
                self.cell.notify_driver_if_wanted(shared);
            }
        }
        out
    }
}

impl Drop for SmpIoGuard<'_> {
    fn drop(&mut self) {
        let hook = self.release_deferring_hook_inner();
        if let Some(sink) = self.deferred_sink.take() {
            sink.deposit(hook);
        } else {
            hook.fire();
        }
    }
}

pub(crate) struct SmpIo {
    pub(crate) stream: Box<dyn Stream>,
    /// Inbound bytes read from the stream but not yet dispatched as frames.
    /// Private to this module so every reallocation flows through [`reserve_rx`]
    /// and maintains the [`Self::rx_initialized`] safety invariant.
    rx: BytesMut,
    /// Addresses of the part of `rx`'s allocation that a read has initialized,
    /// passed to the next read as initialized ([`poll_read_rx`]) until a
    /// reservation that may allocate ([`reserve_rx`]).
    rx_initialized: Option<Range<usize>>,
    /// A failure a session reader or writer found, for the driver task to publish.
    pub(crate) fatal: Option<FatalSmpError>,
    /// The transport failed or is shutting down: nobody reads the stream again.
    pub(crate) stopped: bool,
    /// True while `SmpDriver`'s incremental `ShutdownRxDiscardScanner` holds
    /// an unresolved partial SMP header or payload after advancing `rx` (reset
    /// to `false` as soon as a split control frame completes cleanly), so direct
    /// `mux.abort()` and held-cell finalizers never classify an incomplete
    /// buffered header as clean empty RX (`#3`).
    pub(crate) shutdown_rx_partial: bool,
    /// The outbound write in progress, shared with senders writing inline
    /// ([`write_inline`]), which start one only from `Idle`.
    pub(crate) write: WriteState,
    /// Completions of the frames in the current `Writing`/`Flushing` batch.
    pub(crate) batch_done: Vec<oneshot::Sender<TdsResult<()>>>,
    /// Reused for multi-frame batches, header-only frames and inline writes.
    pub(crate) coalesce_buf: Vec<u8>,
}

impl SmpIo {
    /// Read-only view of buffered inbound bytes.
    pub(crate) fn rx(&self) -> &BytesMut {
        &self.rx
    }

    #[cfg(test)]
    pub(crate) fn extend_rx_for_test(&mut self, bytes: &[u8]) {
        self.rx.extend_from_slice(bytes);
    }

    /// True if either `rx` holds undispatched bytes OR the incremental shutdown
    /// RX scanner currently holds an unresolved partial header/payload.
    pub(crate) fn has_unfinalized_rx(&self) -> bool {
        !self.rx.is_empty() || self.shutdown_rx_partial
    }

    /// Consumes `cnt` bytes from the front of `rx` without reallocating,
    /// preserving [`Self::rx_initialized`].
    pub(crate) fn advance_rx(&mut self, cnt: usize) {
        self.rx.advance(cnt);
    }
}

pub(crate) enum WriteState {
    Idle,
    /// Calling `poll_write` ONLY until `cursor == buf.len()`. Never calls
    /// `poll_flush` in this state (`SchannelTlsStream` duplicate-plaintext invariant)
    /// and never changes `buf`, which the stream may have partially encrypted.
    /// Completions of the frames in `buf` wait in [`SmpIo::batch_done`].
    Writing {
        buf: Vec<u8>,
        cursor: usize,
        deadline: Option<Instant>,
        /// `buf` is the driver's coalescing buffer, kept for reuse once written;
        /// otherwise a sender's `DATA` frame, handed back for a later one.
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

fn try_lock_io(io: &Mutex<SmpIo>) -> Option<MutexGuard<'_, SmpIo>> {
    match io.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl SmpReadCell {
    #[cfg(test)]
    pub(crate) fn new(stream: Box<dyn Stream>) -> Self {
        Self::new_inner(stream, None)
    }

    pub(crate) fn with_shared(stream: Box<dyn Stream>, shared: Weak<SmpShared>) -> Self {
        Self::new_inner(stream, Some(shared))
    }

    fn new_inner(stream: Box<dyn Stream>, shared: Option<Weak<SmpShared>>) -> Self {
        let delimits_writes = stream.delimits_writes();
        Self {
            io: Mutex::new(SmpIo {
                stream,
                rx: BytesMut::with_capacity(SMP_READ_CHUNK_SIZE),
                rx_initialized: None,
                fatal: None,
                stopped: false,
                shutdown_rx_partial: false,
                write: WriteState::Idle,
                batch_done: Vec::new(),
                coalesce_buf: Vec::new(),
            }),
            task_wanted: AtomicBool::new(false),
            terminal_hook_deferred: AtomicBool::new(false),
            has_pending_rx_verifiers: AtomicBool::new(false),
            pending_rx_verifiers: Mutex::new(Vec::new()),
            shared,
            delimits_writes,
            #[cfg(test)]
            before_driver_cell_lock: Mutex::new(None),
            #[cfg(test)]
            after_driver_lock_failed: Mutex::new(None),
            #[cfg(test)]
            before_stamp_cmd_core_lock: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_stamp_cmd_core_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_stamp_cmd_core_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_stamp_cmd_core_lock(&self) {
        let hook = self
            .before_stamp_cmd_core_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_driver_cell_lock(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .before_driver_cell_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_driver_cell_lock(&self) {
        let hook = self
            .before_driver_cell_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_after_driver_lock_failed(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .after_driver_lock_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn run_after_driver_lock_failed(&self) {
        let hook = self
            .after_driver_lock_failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Evaluates every registered [`DeferredRxVerifier`] in monotonic
    /// (`io.rx` -> `entry.core`) order while holding exclusive `SmpIo` ownership
    /// and deposits their callbacks into `out` to fire strictly after unlock.
    fn drain_rx_verifiers_under_lock(&self, io: &SmpIo, out: &mut DeferredFailureHook) {
        if !self.has_pending_rx_verifiers.load(Ordering::Acquire) {
            return;
        }
        let verifiers = {
            let mut q = self
                .pending_rx_verifiers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.has_pending_rx_verifiers
                .store(false, Ordering::Release);
            std::mem::take(&mut *q)
        };
        for v in verifiers {
            // Atomically claim ownership under exclusive `SmpIo` lock (`Round-26 #6`)
            // so `try_verify_rx_or_defer_step`'s retry can never reclaim an
            // already-drained `ConfirmedRxPrefix` and downgrade it to `EpochChanged`!
            if v.claimed
                .as_ref()
                .is_some_and(|c| c.swap(true, Ordering::AcqRel))
            {
                continue;
            }
            // If this logical session has already been cleanly re-checked-out
            // by a newer generation, never attribute its new traffic to the old
            // verifier (`#1`). Otherwise check monotonically (`io.rx` BEFORE
            // `entry.core` epochs) while keeping `ConfirmedRxPrefix` distinct
            // from `EpochChanged` (`Round-25 #4`).
            let outcome = if v.entry.checkout_generation() != v.expected_checkout_gen {
                DeferredRxOutcome::Clean
            } else if holds_payload_for(io.rx(), v.entry.sid) {
                DeferredRxOutcome::ConfirmedRxPrefix
            } else if v.entry.payload_epochs() != v.observed_epochs {
                DeferredRxOutcome::EpochChanged
            } else {
                DeferredRxOutcome::Clean
            };
            out.rx_callbacks.push((v.on_resolved, outcome));
        }
    }

    /// Non-blocking registration/probing step for iterative callers
    /// (`MarsConnection::resolve_inconclusive_rearm_rx`): probes immediately
    /// without invoking `on_resolved` when the cell is free (returning
    /// `Some(outcome)` so the caller loops iteratively with zero stack growth),
    /// or enqueues `on_resolved` for the current holder's `SmpIoGuard::drop`
    /// and returns `None`. If the holder unlocks right between enqueue and the
    /// `SeqCst` Dekker retry, reclaims the freshly enqueued entry atomically
    /// under `SmpIo` lock (`Round-26 #6`) ONLY if the holder has not already
    /// drained and claimed it, returning `Some(outcome)` iteratively without
    /// synchronous recursion (`#1`).
    pub(crate) fn try_verify_rx_or_defer_step(
        &self,
        entry: Arc<SmpSessionEntry>,
        observed_epochs: (u64, u64),
        expected_checkout_gen: u64,
        on_resolved: impl FnOnce(DeferredRxOutcome) + Send + 'static,
    ) -> Option<DeferredRxOutcome> {
        let eval = |io: &SmpIo, e: &SmpSessionEntry| {
            if e.checkout_generation() != expected_checkout_gen {
                DeferredRxOutcome::Clean
            } else if holds_payload_for(io.rx(), e.sid) {
                DeferredRxOutcome::ConfirmedRxPrefix
            } else if e.payload_epochs() != observed_epochs {
                DeferredRxOutcome::EpochChanged
            } else {
                DeferredRxOutcome::Clean
            }
        };
        if let Some(guard) = self.try_lock_io() {
            let outcome = eval(&guard, &entry);
            drop(guard);
            return Some(outcome);
        }
        #[cfg(test)]
        tests::run_before_try_verify_enqueue();
        let reclaimed = Arc::new(AtomicBool::new(false));
        {
            let mut q = self
                .pending_rx_verifiers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            q.push(DeferredRxVerifier {
                entry: Arc::clone(&entry),
                observed_epochs,
                expected_checkout_gen,
                claimed: Some(Arc::clone(&reclaimed)),
                on_resolved: Box::new(on_resolved),
            });
            self.has_pending_rx_verifiers.store(true, Ordering::SeqCst);
        }
        fence(Ordering::SeqCst);
        #[cfg(test)]
        tests::run_before_try_verify_retry();
        if let Some(guard) = self.try_lock_io() {
            // Reclaim strictly under `SmpIo` lock (`Round-26 #6`): if the prior
            // holder already drained our entry in `drain_rx_verifiers_under_lock`,
            // `reclaimed` is already `true` so we yield ownership (`None`) and
            // let the holder deliver its exact captured outcome (`ConfirmedRxPrefix`).
            let ours = !reclaimed.swap(true, Ordering::AcqRel);
            let outcome = ours.then(|| eval(&guard, &entry));
            drop(guard);
            return outcome;
        }
        None
    }

    /// Registers a one-shot RX/epoch verification on this cell using a `SeqCst`
    /// Dekker handshake routed through [`Self::try_lock_io`] (`SmpIoGuard`) so
    /// both `pending_rx_verifiers` and `terminal_hook_deferred` share the exact
    /// same drain/unlock/recheck loop (`#4`) and callbacks always fire strictly
    /// outside all locks.
    pub(crate) fn verify_rx_or_defer(
        &self,
        entry: Arc<SmpSessionEntry>,
        observed_epochs: (u64, u64),
        expected_checkout_gen: u64,
        on_resolved: impl FnOnce(DeferredRxOutcome) + Send + 'static,
    ) {
        {
            let mut q = self
                .pending_rx_verifiers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            q.push(DeferredRxVerifier {
                entry,
                observed_epochs,
                expected_checkout_gen,
                claimed: None,
                on_resolved: Box::new(on_resolved),
            });
            self.has_pending_rx_verifiers.store(true, Ordering::SeqCst);
        }
        fence(Ordering::SeqCst);
        // Dekker re-check through `SmpIoGuard` (never raw mutex!): if the cell
        // just unlocked before seeing `has_pending_rx_verifiers`, `SmpIoGuard::drop`
        // drains both verifiers and any concurrent `terminal_hook_deferred` in
        // one common post-unlock recheck loop and fires callbacks unlocked.
        if let Some(guard) = self.try_lock_io() {
            drop(guard);
        }
    }

    /// Claims `terminal_hook_deferred` strictly under exclusive `SmpIo`
    /// ownership, stopping future reads and recording exact `!io.rx.is_empty()`.
    fn claim_under_lock(
        &self,
        io: &mut SmpIo,
        shared: &Arc<SmpShared>,
    ) -> Option<DeferredFailureHook> {
        if self.terminal_hook_deferred.swap(false, Ordering::AcqRel) {
            io.stopped = true;
            shared.finalize_terminal_rx(io.has_unfinalized_rx());
            Some(DeferredFailureHook {
                shared: Some(Arc::clone(shared)),
                rx_callbacks: Vec::new(),
            })
        } else {
            None
        }
    }

    /// Pairs with `lock_for_driver`'s `SeqCst` fence: wakes the driver task if
    /// it observed this cell busy and parked with `task_wanted = true`.
    fn notify_driver_if_wanted(&self, shared: &SmpShared) {
        fence(Ordering::SeqCst);
        if self.task_wanted.load(Ordering::Relaxed) {
            shared.wake_driver();
        }
    }

    /// Synchronizes terminal failure-hook publication with any active holder of
    /// this cell (paired with [`SmpIoGuard::release_deferring_hook_inner`]).
    /// Must only be called when no outer `MarsConnection` locks are held.
    pub(crate) fn publish_terminal_hook(&self, shared: &SmpShared) {
        // Store deferred FIRST, then SeqCst fence, then acquire through
        // `SmpIoGuard` (so both `terminal_hook_deferred` and any concurrent
        // `pending_rx_verifiers` share one common drain/unlock/recheck loop,
        // `#4`). For unit-test `SmpReadCell::new` cells without a `shared`
        // back-ref, fall back directly on the provided `shared`.
        self.terminal_hook_deferred.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        if self.shared.is_some() {
            if let Some(guard) = self.try_lock_io() {
                #[cfg(test)]
                tests::run_inside_publish_terminal_hook();
                drop(guard);
            }
            return;
        }
        let mut claimed = false;
        let mut out = DeferredFailureHook::none();
        if let Some(mut io) = try_lock_io(&self.io) {
            #[cfg(test)]
            tests::run_inside_publish_terminal_hook();
            self.drain_rx_verifiers_under_lock(&io, &mut out);
            if self.terminal_hook_deferred.swap(false, Ordering::AcqRel) {
                io.stopped = true;
                shared.finalize_terminal_rx(io.has_unfinalized_rx());
                claimed = true;
            }
            drop(io);
            self.notify_driver_if_wanted(shared);
        }
        if claimed {
            shared.fire_physical_failure_hook();
        }
        out.fire();
    }

    /// Whether the underlying stream preserves write boundaries (TLS records or
    /// named-pipe messages, `MC-SMP 2.1`).
    #[cfg(test)]
    pub(crate) fn delimits_writes(&self) -> bool {
        self.delimits_writes
    }

    /// Whether queued outbound frames may be coalesced into one write and flush.
    pub(crate) fn coalesce_writes(&self) -> bool {
        !self.delimits_writes
    }

    /// Non-blocking lock without setting `task_wanted` (used by inline readers,
    /// `SmpDriver::drop`, and tests; participates in deferred terminal-hook
    /// handoff and driver-wake notification on drop).
    pub(crate) fn try_lock_io(&self) -> Option<SmpIoGuard<'_>> {
        try_lock_io(&self.io).map(|io| SmpIoGuard {
            io: Some(io),
            cell: self,
            wake_driver_on_drop: true,
            deferred_sink: None,
        })
    }

    fn try_lock_io_with_sink<'a>(
        &'a self,
        deferred_sink: Option<&'a mut DeferredFailureHook>,
    ) -> Option<SmpIoGuard<'a>> {
        try_lock_io(&self.io).map(|io| SmpIoGuard {
            io: Some(io),
            cell: self,
            wake_driver_on_drop: true,
            deferred_sink,
        })
    }

    /// The driver task's acquisition. On contention it asks the holder to wake the
    /// task and returns `None`. Its want stays set until it acquires the cell,
    /// and session readers and writers leave the cell to it meanwhile
    /// ([`lock_for_inline`]), so they cannot starve it of the stream.
    pub(crate) fn lock_for_driver(&self) -> Option<SmpIoGuard<'_>> {
        if let Some(io) = try_lock_io(&self.io) {
            self.task_wanted.store(false, Ordering::Relaxed);
            return Some(SmpIoGuard {
                io: Some(io),
                cell: self,
                wake_driver_on_drop: false,
                deferred_sink: None,
            });
        }
        self.task_wanted.store(true, Ordering::Relaxed);
        // Pairs with the fence in `ReleaseNotice::drop` / `notify_driver_if_wanted`:
        // either this retry sees the holder's unlock, or the holder sees
        // `task_wanted` and wakes the task.
        fence(Ordering::SeqCst);
        #[cfg(test)]
        tests::run_before_driver_retry();
        let Some(io) = try_lock_io(&self.io) else {
            #[cfg(test)]
            self.run_after_driver_lock_failed();
            return None;
        };
        self.task_wanted.store(false, Ordering::Relaxed);
        Some(SmpIoGuard {
            io: Some(io),
            cell: self,
            wake_driver_on_drop: false,
            deferred_sink: None,
        })
    }

    /// Where the next inbound byte is or will be read to, for tests of how the
    /// read buffer is reused.
    #[cfg(test)]
    pub(crate) fn unread_at(&self) -> *const u8 {
        self.io
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rx
            .as_ptr()
    }

    /// Blocking lock of the stream cell for tests that simulate a held stream
    /// or inspect mid-write/fatal state.
    #[cfg(test)]
    pub(crate) fn lock_io(&self) -> SmpIoGuard<'_> {
        let io = self.io.lock().unwrap_or_else(PoisonError::into_inner);
        SmpIoGuard {
            io: Some(io),
            cell: self,
            wake_driver_on_drop: true,
            deferred_sink: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_task_wanted(&self, wanted: bool) {
        self.task_wanted.store(wanted, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn is_task_wanted(&self) -> bool {
        self.task_wanted.load(Ordering::SeqCst)
    }
}

/// A session reader's or writer's acquisition: none while the driver task wants
/// the cell.
fn lock_for_inline(cell: &SmpReadCell) -> Option<SmpIoGuard<'_>> {
    lock_for_inline_with_sink(cell, None)
}

fn lock_for_inline_with_sink<'a>(
    cell: &'a SmpReadCell,
    deferred_sink: Option<&'a mut DeferredFailureHook>,
) -> Option<SmpIoGuard<'a>> {
    if cell.task_wanted.load(Ordering::Relaxed) {
        return None;
    }
    cell.try_lock_io_with_sink(deferred_sink)
}

/// Wakes the driver task if it found the cell busy, once the holder released it.
struct ReleaseNotice<'a> {
    cell: &'a SmpReadCell,
    shared: &'a SmpShared,
}

impl Drop for ReleaseNotice<'_> {
    fn drop(&mut self) {
        fence(Ordering::SeqCst);
        if self.cell.task_wanted.load(Ordering::Relaxed) {
            self.shared.wake_driver();
        }
    }
}

/// The cell as held by a session reader or writer. Fields drop in declaration
/// order, so the lock is released (and any deferred terminal hook is either
/// deposited into `deferred_sink` or fired) before the driver task is told.
struct InlineIo<'a> {
    io: SmpIoGuard<'a>,
    _notice: ReleaseNotice<'a>,
}

/// How a session reader's own read of the stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineRead {
    /// A `DATA` payload or `FIN` for the reader's session was dispatched.
    OwnData,
    /// The stream has nothing more for now and `rx` is at a clean frame
    /// boundary; the driver task is registered for more, and everything that
    /// arrived before the read was dispatched.
    WouldBlock,
    /// The stream would block with a partial frame still buffered in `rx`; the
    /// driver task is registered for the remaining bytes, and catch-up was not
    /// acknowledged.
    Incomplete,
    /// Another reader or the driver task holds the stream, or the task wants it.
    Busy,
    /// The transport failed, ended, or is shutting down; the driver task publishes
    /// the failure.
    Stopped,
    /// The reader used up its read budget, or the task its cooperative budget;
    /// what remains unread is unknown.
    Budget,
}

fn record_inline_fatal(io: &mut SmpIo, shared: &SmpShared, failure: FatalSmpError) {
    // We already own `SmpIo` exclusively: stop further inline reads/dispatch,
    // stage `fatal_error` first, and publish `FAILURE_PENDING | TERMINAL_RX_FINALIZED`
    // (+ `TRUNCATED_RX` iff `!io.rx.is_empty()`) in one atomic `fetch_or` so no
    // reader observes `terminal_rx_finalized` before `failure_pending` or vice versa.
    io.stopped = true;
    shared.stage_fatal_failure_with_rx(failure.clone(), io.has_unfinalized_rx());
    io.fatal.get_or_insert(failure);
}

/// Reads the stream and dispatches its frames (`MC-SMP 3.1.5`) on a session
/// reader's thread, until a `DATA` payload or `FIN` for session `own` arrives, the
/// stream would block, or `budget` frames are dispatched.
///
/// Frames already buffered are dispatched before the stream is polled, and with
/// the frames read alongside the reader's own; those left over when the budget
/// runs out are left to the driver task, which is woken for them and dispatches
/// buffered frames whether or not anyone waits. The stream is polled with
/// `driver`, the driver task's waker: when it would block, the task, which
/// outlives the caller's future, is the one registered for more. A failure is kept
/// for the task to publish, and the task is woken for it.
pub(crate) fn read_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    own: Option<u16>,
    budget: &mut usize,
) -> InlineRead {
    read_inline_inner(cell, shared, driver, own, budget, false, None)
}

/// Non-blocking check for whether the driver's inbound read buffer (`rx`)
/// currently holds a `DATA` header/payload prefix for `sid`, participating
/// properly in `lock_for_inline` + `ReleaseNotice` so `SmpDriver` is never
/// left parked with `task_wanted = true`.
///
/// Returns `Some(true)` if `rx` holds a prefix for `sid`, `Some(false)` if
/// clean, or `None` if the cell is contended (`task_wanted` or held by driver)
/// or already torn down.
pub(crate) fn probe_rx_holds_payload_for(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    sid: u16,
) -> Option<bool> {
    let mut hook = DeferredFailureHook::none();
    let probe = probe_rx_holds_payload_for_into(cell, shared, sid, &mut hook);
    hook.fire();
    probe
}

/// Pure non-I/O memory probe of `io.rx()` used when revalidating a deferred
/// RX verifier callback under `lifecycle` (`Round-20 #1`): acquires a free cell
/// via `try_lock_io_with_sink` even while `task_wanted` is set (still waking
/// the driver via `ReleaseNotice` and `SmpIoGuard::drop` upon unlock) so a
/// parked driver cannot cause `probe -> Busy -> re-register -> try_lock_io`
/// synchronous recursion.
pub(crate) fn probe_rx_holds_payload_direct_into(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    sid: u16,
    deferred_sink: &mut DeferredFailureHook,
) -> Option<bool> {
    let cell = cell.upgrade()?;
    let io = cell.try_lock_io_with_sink(Some(deferred_sink))?;
    let held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let holds = holds_payload_for(held.io.rx(), sid);
    drop(held);
    Some(holds)
}

/// As [`probe_rx_holds_payload_for`], depositing any deferred physical-failure
/// hook into `deferred_sink` inside `SmpIoGuard::drop` (even on panic unwind!)
/// so callers holding outer `MarsConnection` locks (`lifecycle`, `session_cache`)
/// never self-deadlock while unwinding or returning.
pub(crate) fn probe_rx_holds_payload_for_into(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    sid: u16,
    deferred_sink: &mut DeferredFailureHook,
) -> Option<bool> {
    let cell = cell.upgrade()?;
    let io = lock_for_inline_with_sink(&cell, Some(deferred_sink))?;
    let held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let holds = holds_payload_for(held.io.rx(), sid);
    #[cfg(test)]
    tests::run_before_probe_rx_unlock();
    drop(held);
    Some(holds)
}

/// Like [`read_inline`] with `own = None`, plus a non-destructive OS-level
/// [`Stream::is_connection_dead`] check when `poll_read` returns `Pending` at
/// a clean frame boundary so synchronous reuse checks (`saw_arrived`) reject
/// dead sockets immediately even on a `current_thread` runtime whose I/O
/// driver has not turned since peer EOF/RST, depositing any deferred
/// physical-failure hook into `deferred_sink` inside `SmpIoGuard::drop` (even
/// on panic unwind!) so callers holding `MarsConnection::lifecycle` can drop it
/// first.
pub(crate) fn read_inline_for_reuse_into(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    budget: &mut usize,
    deferred_sink: &mut DeferredFailureHook,
) -> InlineRead {
    read_inline_inner(
        cell,
        shared,
        driver,
        None,
        budget,
        true,
        Some(deferred_sink),
    )
}

fn read_inline_inner(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    own: Option<u16>,
    budget: &mut usize,
    check_dead: bool,
    deferred_sink: Option<&mut DeferredFailureHook>,
) -> InlineRead {
    let Some(cell) = cell.upgrade() else {
        return InlineRead::Stopped;
    };
    let Some(io) = lock_for_inline_with_sink(&cell, deferred_sink) else {
        return InlineRead::Busy;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let outcome = read_held(&mut held.io, shared, driver, own, budget, check_dead);
    let backlog = matches!(
        next_buffered_frame(&held.io.rx),
        Ok(BufferedFrame::Complete(_))
    );
    drop(held);
    if backlog || outcome == InlineRead::Stopped {
        shared.wake_driver();
    }
    outcome
}

fn read_held(
    io: &mut SmpIo,
    shared: &SmpShared,
    driver: &Waker,
    own: Option<u16>,
    budget: &mut usize,
    check_dead: bool,
) -> InlineRead {
    if io.stopped || io.fatal.is_some() || shared.is_dead() {
        return InlineRead::Stopped;
    }
    let epoch = shared.catch_up_epoch();
    let mut cx = Context::from_waker(driver);
    let mut own_ready = false;
    // Charge partial reads that do not complete a frame and `Interrupted`
    // retries to `budget` so a slow-drip or repeatedly interrupted stream
    // cannot hold the stream lock unboundedly across one poll.
    let mut read_pending_charge = false;
    loop {
        let mut dispatched_any = false;
        let needed = loop {
            // Stop before dispatching newly read frames if physical abort/death
            // landed during `poll_read_rx`, leaving those bytes in `io.rx` so
            // `claim_under_lock` records non-empty terminal RX and disqualifies
            // `BrokenIdle` instead of dispatching them into a dropped SID.
            if io.stopped || shared.is_dead() {
                return InlineRead::Stopped;
            }
            match next_buffered_frame(&io.rx) {
                Ok(BufferedFrame::Complete(header)) => {
                    if *budget == 0 {
                        return if own_ready {
                            InlineRead::OwnData
                        } else {
                            InlineRead::Budget
                        };
                    }
                    *budget -= 1;
                    dispatched_any = true;
                    let frame_len = SMP_HEADER_SIZE + header.payload_len();
                    // A DATA payload for this reader's own session is split off `rx`
                    // instead of copied into the session's arena: the reader takes
                    // every queued payload, and drops each once copied out, before it
                    // reads the stream again, so `rx` is normally free for reuse by
                    // then. Until the last payload cut from it is dropped, `rx`'s whole
                    // allocation (64 KiB, more after a larger frame) stays pinned, and
                    // the next read allocates afresh. Other sessions' payloads, which
                    // may wait longer, get the arena.
                    let dispatched = if own == Some(header.sid)
                        && header.flags == SmpFlags::Data
                        && header.payload_len() > 0
                    {
                        io.rx.advance(SMP_HEADER_SIZE);
                        let payload = io.rx.split_to(header.payload_len()).freeze();
                        dispatch_frame(shared, header, FramePayload::Taken(payload), own)
                    } else {
                        let payload = FramePayload::Buffered(&io.rx[SMP_HEADER_SIZE..frame_len]);
                        let dispatched = dispatch_frame(shared, header, payload, own);
                        io.rx.advance(frame_len);
                        dispatched
                    };
                    match dispatched {
                        Ok(for_own) => own_ready |= for_own,
                        Err(err) => {
                            record_inline_fatal(io, shared, FatalSmpError::protocol(err));
                            return InlineRead::Stopped;
                        }
                    }
                }
                Ok(BufferedFrame::Incomplete { needed }) => break needed,
                Err(err) => {
                    record_inline_fatal(io, shared, FatalSmpError::protocol(err));
                    return InlineRead::Stopped;
                }
            }
        };
        if read_pending_charge && !dispatched_any {
            *budget = budget.saturating_sub(1);
        }
        read_pending_charge = false;
        if own_ready {
            return InlineRead::OwnData;
        }
        if io.stopped || shared.is_dead() {
            return InlineRead::Stopped;
        }
        if *budget == 0 {
            return InlineRead::Budget;
        }
        reserve_rx(io, needed);
        match poll_read_rx(io, &mut cx) {
            Poll::Ready(Ok(0)) => {
                if !io.rx.is_empty() {
                    shared.note_truncated_rx_on_failure();
                }
                record_inline_fatal(io, shared, closed_while_reading(&io.rx));
                return InlineRead::Stopped;
            }
            Poll::Ready(Ok(_)) => {
                read_pending_charge = true;
            }
            Poll::Ready(Err(err)) if err.kind() == ErrorKind::Interrupted => {
                *budget = budget.saturating_sub(1);
            }
            Poll::Ready(Err(err)) => {
                record_inline_fatal(io, shared, FatalSmpError::io("SMP read failed", err));
                return InlineRead::Stopped;
            }
            Poll::Pending => {
                if !io.rx.is_empty() {
                    return if tokio::task::coop::has_budget_remaining() {
                        InlineRead::Incomplete
                    } else {
                        InlineRead::Budget
                    };
                }
                if shared.is_stopping_or_dead() {
                    return InlineRead::Stopped;
                }
                if check_dead && io.stream.is_connection_dead() {
                    record_inline_fatal(io, shared, closed_while_reading(&io.rx));
                    return InlineRead::Stopped;
                }
                if shared.is_stopping_or_dead() {
                    return InlineRead::Stopped;
                }
                return if read_would_block(shared, epoch) {
                    if shared.is_stopping_or_dead() {
                        InlineRead::Stopped
                    } else {
                        InlineRead::WouldBlock
                    }
                } else {
                    InlineRead::Budget
                };
            }
        }
    }
}

/// Whether a stream read that returned `Pending` found nothing to read. Out of
/// cooperative budget, tokio returns `Pending` without polling the stream, which
/// proves nothing about what arrived. A pass that started at catch-up `epoch` and
/// found the stream empty has dispatched everything that arrived before it.
pub(crate) fn read_would_block(shared: &SmpShared, epoch: u64) -> bool {
    if shared.is_stopping_or_dead() {
        return false;
    }
    let found_empty = tokio::task::coop::has_budget_remaining();
    if found_empty && !shared.is_stopping_or_dead() {
        shared.note_caught_up(epoch);
    }
    found_empty && !shared.is_stopping_or_dead()
}

/// Makes room in `rx` for the next read: `needed` bytes and at least
/// [`SMP_READ_CHUNK_SIZE`]. Room found in its allocation keeps what earlier reads
/// initialized there ([`poll_read_rx`]); a reservation that may allocate forgets
/// it first, since a reallocation may return memory spanning the old addresses
/// without their contents.
pub(crate) fn reserve_rx(io: &mut SmpIo, needed: usize) {
    let additional = needed.max(SMP_READ_CHUNK_SIZE);
    if !io.rx.try_reclaim(additional) {
        io.rx_initialized = None;
        io.rx.reserve(additional);
    }
}

/// Reads from the stream into `rx`'s spare capacity, as
/// `tokio_util::io::poll_read_buf` does, but passes the part of it that an
/// earlier read already initialized as initialized. `tokio-native-tls` (Linux,
/// and macOS outside Strict encryption) reads through OpenSSL's or Secure
/// Transport's `&mut [u8]` API, so it zeroes every byte of the buffer it is not
/// told is initialized (`ReadBuf::initialize_unfilled`) before each read: each
/// read would otherwise zero [`SMP_READ_CHUNK_SIZE`] bytes that the previous read
/// had zeroed, which a connection without MARS, reading into an initialized
/// buffer, never does.
pub(crate) fn poll_read_rx(io: &mut SmpIo, cx: &mut Context<'_>) -> Poll<std::io::Result<usize>> {
    let spare = io.rx.spare_capacity_mut();
    let range = spare.as_ptr_range();
    let region = range.start as usize..range.end as usize;
    let mut buf = ReadBuf::uninit(spare);
    match &io.rx_initialized {
        Some(known) if known.start <= region.start && region.end <= known.end => {
            // SAFETY: a read initialized every byte of `known` in the allocation
            // `rx` still has: `reserve_rx` forgets `known` before any reservation
            // that may allocate, and the ones that keep it (`try_reclaim`) stay in
            // the allocation and copy only initialized bytes within it. Initialized
            // bytes stay initialized, and `region` lies inside `known`.
            unsafe { buf.assume_init(region.len()) };
        }
        _ => io.rx_initialized = None,
    }
    let filled = buf.filled().as_ptr();
    let polled = Pin::new(&mut *io.stream).poll_read(cx, &mut buf);
    assert_eq!(
        filled,
        buf.filled().as_ptr(),
        "the stream replaced the read buffer"
    );
    // A TLS stream initializes the whole buffer even when the read would block.
    if io.rx_initialized.is_none() && buf.initialized().len() == region.len() {
        io.rx_initialized = Some(region);
    }
    let read = buf.filled().len();
    ready!(polled)?;
    // SAFETY: the stream filled the first `read` bytes of the spare capacity.
    unsafe { io.rx.advance_mut(read) };
    Poll::Ready(Ok(read))
}

/// How a sender's own write of a `DATA` frame went ([`write_inline`]).
pub(crate) enum InlineWrite {
    /// Written and flushed on the sender's thread.
    Written,
    /// Committed, its write, flush or failure left to the driver task, which
    /// reports through the receiver.
    HandedOver(oneshot::Receiver<TdsResult<()>>),
    /// Not written: queue it.
    NotNow,
    /// Carrier dispatch gate was already released by `ResetCarrierGuard::drop`
    /// (`CARRIER_RELEASED`); zero wire bytes were stamped or written.
    Rejected,
}

/// Call-site deadline, cancellation, receive-drain, and lock-free carrier
/// commit gating shared by [`write_inline`] and queued sends.
#[derive(Clone, Copy, Default)]
pub(crate) struct WriteGate<'a> {
    pub(crate) deadline: Option<Instant>,
    /// Postcommit driver write-stall watchdog deadline (strictly `None` for
    /// ordinary queries so local query timeouts never abort shared physical I/O).
    pub(crate) watchdog_deadline: Option<Instant>,
    pub(crate) cancel: Option<&'a CancelHandle>,
    pub(crate) require_drained: bool,
    /// Optional carrier dispatch gate (`CARRIER_OPEN -> CARRIER_DISPATCHED` +
    /// leaf `TrackedSendHandle` slot) claimed mechanically under `entry.core`
    /// strictly before stamping or queuing, preventing any callback under
    /// `entry.core` / `SmpReadCell` and serializing atomically with guard re-arm.
    pub(crate) dispatch_gate:
        Option<&'a crate::connection::transport::smp::shared::CarrierDispatchGate>,
}

/// Writes one `DATA` frame of `entry` on the sender's thread, as a connection
/// without MARS does, instead of handing it to the driver task. The transport
/// asks for it for a request's `EOM` packet and the first packets of a message;
/// a long message's later packets gain by leaving the write to the task while
/// the sender prepares the next. Only from an idle writer with nothing queued for
/// the task, while the task does not want the stream, and when nothing of the
/// session is queued before it, so its frames reach the wire in the order sent:
/// a queued `DATA` holds a send reservation until the task stamps it, a queued
/// `FIN` marks the session closing, and its `SYN` is stamped first. `SYN`s,
/// whose order SQL Server checks (`MC-SMP 3.3.2.2`), are never written here.
///
/// The header is stamped at wire-commit time under the session's lock, so
/// `SEQNUM` and `WNDW` follow wire order (`MC-SMP 3.1.5.2.1`). A write or flush
/// that would block is left to the task as a write it started itself, and a
/// failure is left for it to publish; the sender waits for either through the
/// task, which is woken for it.
///
/// With `gate.require_drained`, a session holding received payload bytes,
/// queued or still in the read buffer, is not written before any credit is
/// reserved (see [`holds_payload_for`] for what passes unseen).
pub(crate) fn write_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    entry: &SmpSessionEntry,
    payload: &[u8],
    gate: WriteGate<'_>,
) -> InlineWrite {
    let WriteGate {
        deadline,
        watchdog_deadline,
        cancel,
        require_drained,
        dispatch_gate,
    } = gate;
    if cancel.is_some_and(|c| c.cancel_token.is_cancelled())
        || deadline.is_some_and(|dl| Instant::now() >= dl)
    {
        return InlineWrite::NotNow;
    }
    let Some(cell) = cell.upgrade() else {
        return InlineWrite::NotNow;
    };
    let Some(io) = lock_for_inline(&cell) else {
        return InlineWrite::NotNow;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let io = &mut *held.io;
    if !writer_idle(io, shared) {
        return InlineWrite::NotNow;
    }
    #[cfg(test)]
    tests::run_before_write_inline_core_lock();
    let header = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.is_stopping_or_dead()
            || shared.has_queued_cmds()
            || cancel.is_some_and(|c| c.cancel_token.is_cancelled())
            || deadline.is_some_and(|dl| Instant::now() >= dl)
            || (require_drained
                && (core.has_queued_recv_bytes() || holds_payload_for(&io.rx, entry.sid)))
        {
            return InlineWrite::NotNow;
        }
        if !core.is_syn_stamped() || core.reserved_sends() != 0 {
            return InlineWrite::NotNow;
        }
        if dispatch_gate.is_some_and(|g| g.is_released()) {
            return InlineWrite::Rejected;
        }
        if !core.try_reserve_send() {
            return InlineWrite::NotNow;
        }
        if let Some(gate_state) = dispatch_gate
            && !gate_state.try_claim_dispatch()
        {
            core.release_reserved_send();
            return InlineWrite::Rejected;
        }
        match core.stamp_data(payload.len()) {
            Ok(header) => header,
            Err(_) => {
                if let Some(gate_state) = dispatch_gate {
                    gate_state.rollback_dispatch();
                }
                return InlineWrite::NotNow;
            }
        }
    };
    trace!(
        sid = header.sid,
        seq = header.seqnum,
        wndw = header.wndw,
        len = payload.len(),
        "SMP TX DATA inline"
    );
    let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    buf.extend_from_slice(&raw);
    buf.extend_from_slice(payload);
    let outcome = match write_frame_held(io, shared, driver, buf, watchdog_deadline) {
        FrameWrite::Written => InlineWrite::Written,
        FrameWrite::HandedOver | FrameWrite::Failed => InlineWrite::HandedOver(write_waiter(io)),
    };
    drop(held);
    if !matches!(outcome, InlineWrite::Written) {
        shared.wake_driver();
    }
    outcome
}

/// Writes `entry`'s `ACK` (`MC-SMP 3.1.5.2.3`) on the reader's thread on the
/// terms of [`write_inline`], sparing the driver task a turn that would hold
/// the stream while the reader reads it. `false` when it must be queued
/// instead. It is stamped at wire-commit time, and elided if a `DATA` of the
/// session advertised the window meanwhile.
pub(crate) fn write_ack_inline(
    cell: &Weak<SmpReadCell>,
    shared: &SmpShared,
    driver: &Waker,
    entry: &SmpSessionEntry,
) -> bool {
    let Some(cell) = cell.upgrade() else {
        return false;
    };
    let Some(io) = lock_for_inline(&cell) else {
        return false;
    };
    let mut held = InlineIo {
        io,
        _notice: ReleaseNotice {
            cell: &cell,
            shared,
        },
    };
    let io = &mut *held.io;
    if !writer_idle(io, shared) {
        return false;
    }
    #[cfg(test)]
    tests::run_before_write_ack_inline_core_lock();
    let stamped = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.is_stopping_or_dead() || shared.has_queued_cmds() {
            return false;
        }
        core.stamp_ack_if_needed()
    };
    let Some(header) = stamped else {
        return true;
    };
    trace!(
        sid = header.sid,
        seq = header.seqnum,
        wndw = header.wndw,
        "SMP TX ACK inline"
    );
    let mut buf = take_coalesce_buf(&mut io.coalesce_buf);
    let mut raw = [0u8; SMP_HEADER_SIZE];
    header.encode(&mut raw);
    buf.extend_from_slice(&raw);
    let written = matches!(
        write_frame_held(io, shared, driver, buf, None),
        FrameWrite::Written
    );
    drop(held);
    if !written {
        shared.wake_driver();
    }
    true
}

/// Nothing is being written, and nothing waits for the driver task to write it,
/// which an inline frame would overtake, possibly again and again.
fn writer_idle(io: &SmpIo, shared: &SmpShared) -> bool {
    !io.stopped
        && io.fatal.is_none()
        && !shared.is_stopping_or_dead()
        && matches!(io.write, WriteState::Idle)
        && !shared.has_queued_cmds()
}

enum FrameWrite {
    Written,
    HandedOver,
    Failed,
}

/// Writes one whole frame from an idle writer, with the driver task's waker.
/// What would block is left to the task as a write it started itself
/// (`SchannelTlsStream` must be offered the same bytes again, and is never
/// flushed mid-write); a failure is kept for the task to publish.
fn write_frame_held(
    io: &mut SmpIo,
    shared: &SmpShared,
    driver: &Waker,
    buf: Vec<u8>,
    deadline: Option<Instant>,
) -> FrameWrite {
    let mut cx = Context::from_waker(driver);
    let mut cursor = 0;
    let mut write_ops = 0;
    while cursor < buf.len() {
        if shared.is_stopping_or_dead() {
            io.coalesce_buf = buf;
            return FrameWrite::Failed;
        }
        if write_ops >= MAX_INLINE_FRAMES {
            io.write = WriteState::Writing {
                buf,
                cursor,
                deadline,
                reusable: true,
            };
            return FrameWrite::HandedOver;
        }
        let failure = match Pin::new(&mut *io.stream).poll_write(&mut cx, &buf[cursor..]) {
            Poll::Ready(Ok(0)) => FatalSmpError::Closed(
                "Physical stream accepted zero bytes during SMP write".to_string(),
            ),
            Poll::Ready(Ok(n)) => {
                cursor += n;
                write_ops += 1;
                continue;
            }
            Poll::Ready(Err(err)) => FatalSmpError::io("SMP write failed", err),
            Poll::Pending => {
                io.write = WriteState::Writing {
                    buf,
                    cursor,
                    deadline,
                    reusable: true,
                };
                return FrameWrite::HandedOver;
            }
        };
        record_inline_fatal(io, shared, failure);
        return FrameWrite::Failed;
    }
    io.coalesce_buf = buf;
    if shared.is_stopping_or_dead() {
        return FrameWrite::Failed;
    }
    match Pin::new(&mut *io.stream).poll_flush(&mut cx) {
        Poll::Ready(Ok(())) => FrameWrite::Written,
        Poll::Ready(Err(err)) => {
            record_inline_fatal(io, shared, FatalSmpError::io("SMP flush failed", err));
            FrameWrite::Failed
        }
        Poll::Pending => {
            io.write = WriteState::Flushing { deadline };
            FrameWrite::HandedOver
        }
    }
}

/// A waiter for the write in progress, completed by the driver task with it, or
/// failed as the task publishes why it ended.
fn write_waiter(io: &mut SmpIo) -> oneshot::Receiver<TdsResult<()>> {
    let (tx, rx) = oneshot::channel();
    io.batch_done.push(tx);
    rx
}

/// Takes and clears the reusable coalescing buffer without discarding capacity.
pub(crate) fn take_coalesce_buf(coalesce_buf: &mut Vec<u8>) -> Vec<u8> {
    let mut buf = std::mem::take(coalesce_buf);
    buf.clear();
    buf
}

/// The failure for an end of stream with `rx` holding what was read of a frame.
pub(crate) fn closed_while_reading(rx: &BytesMut) -> FatalSmpError {
    let section = if rx.len() < SMP_HEADER_SIZE {
        "header"
    } else {
        "DATA payload"
    };
    FatalSmpError::Closed(format!(
        "Connection closed by server while reading SMP {section}"
    ))
}

/// Progress of the frame at the front of the driver's inbound buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferedFrame {
    /// Header validated and the whole frame (header + payload) is buffered.
    Complete(SmpHeader),
    /// More bytes are required before the frame can be dispatched.
    Incomplete { needed: usize },
}

/// Decodes and validates the header at the front of `rx` (`MC-SMP 2.2.1`),
/// reporting whether its whole frame is buffered or how many more bytes it needs.
pub(crate) fn next_buffered_frame(rx: &BytesMut) -> TdsResult<BufferedFrame> {
    let Some(raw) = rx.first_chunk::<SMP_HEADER_SIZE>() else {
        return Ok(BufferedFrame::Incomplete {
            needed: SMP_HEADER_SIZE - rx.len(),
        });
    };
    let header = SmpHeader::decode(raw)?;
    let total = header.length as usize;
    Ok(match total.checked_sub(rx.len()) {
        Some(missing) if missing > 0 => BufferedFrame::Incomplete { needed: missing },
        _ => BufferedFrame::Complete(header),
    })
}

/// Whether `rx` holds the header of a `DATA` frame with payload for session
/// `sid`, read but not yet dispatched: payload the session will receive, even
/// if the rest of the frame is still to come. An invalid header is left to
/// the dispatcher, which fails the connection.
///
/// Only a holder of the stream reads or dispatches frames, so checking
/// `rx` at stamp time sees every byte read before the commit. A header still
/// arriving names its kind, session, and length in its first 8 bytes
/// (`MC-SMP 2.2.1`); bytes still in the socket at the stamp, or a prefix
/// shorter than 8 bytes, pass unseen, like bytes in flight.
pub(crate) fn holds_payload_for(rx: &[u8], sid: u16) -> bool {
    let mut rest = rx;
    while let Some(raw) = rest.first_chunk::<SMP_HEADER_SIZE>() {
        match SmpHeader::decode(raw) {
            Ok(h) if h.sid == sid && h.flags == SmpFlags::Data && h.payload_len() > 0 => {
                return true;
            }
            // A decoded header's length covers at least the header itself.
            Ok(h) => rest = rest.get(h.length as usize..).unwrap_or_default(),
            Err(_) => return false,
        }
    }
    matches!(rest, [SMP_ID, flags, s0, s1, l0, l1, l2, l3, ..]
        if *flags == SmpFlags::Data as u8
            && u16::from_le_bytes([*s0, *s1]) == sid
            && u32::from_le_bytes([*l0, *l1, *l2, *l3]) as usize > SMP_HEADER_SIZE)
}

/// Stateful framing scanner used by `SmpDriver::poll_drain_shutdown_reads`
/// across chunk splits and poll-budget boundaries so discarding `io.rx` during
/// graceful teardown preserves exact per-SID non-empty `DATA` dirty-refusal
/// evidence without ever misparsing payload continuation bytes as SMP headers
/// (failing closed on malformed SMP framing).
#[derive(Debug, Default)]
pub(crate) struct ShutdownRxDiscardScanner {
    header: [u8; SMP_HEADER_SIZE],
    header_len: usize,
    payload_remaining: usize,
    active_payload_sid: Option<u16>,
    prefix_reported: bool,
    saw_any_frame: bool,
    saw_nonempty_data: bool,
    malformed: bool,
    #[cfg(test)]
    frames_decoded_for_test: usize,
}

impl ShutdownRxDiscardScanner {
    #[cfg(test)]
    pub(crate) fn is_malformed(&self) -> bool {
        self.malformed
    }

    /// True iff `sid` cannot be certified clean against unresolved or malformed
    /// shutdown-RX framing state (covering both `poll_teardown_cmds` and
    /// `drain_remaining_cmds` across `Pending` and read-budget yields):
    /// - malformed SMP framing (`self.malformed`) fails closed for all SIDs;
    /// - uninspected residual bytes in `io.rx` (`!residual_rx.is_empty()`) fail
    ///   closed for all SIDs in O(1) without re-walking an unbounded suffix;
    /// - an active payload skip taints only its own SID (`active_payload_sid`);
    /// - a partial header `< 4` bytes (SID unknown) fails closed for all SIDs;
    ///   a partial header `>= 4` bytes identifies its SID (`header[2..4]`),
    ///   failing closed only for matching-SID `DATA` (`< 8` bytes or length `> 16`)
    ///   while keeping known other-SID and control-frame prefixes clean.
    pub(crate) fn is_ambiguous_or_dirty_for_sid(&self, residual_rx: &[u8], sid: u16) -> bool {
        if self.malformed || !residual_rx.is_empty() {
            return true;
        }
        if self.payload_remaining > 0 && self.active_payload_sid == Some(sid) {
            return true;
        }
        if self.header_len > 0 {
            if self.header_len < 4 {
                return true;
            }
            let flags = self.header[1];
            let hdr_sid = u16::from_le_bytes([self.header[2], self.header[3]]);
            if hdr_sid == sid && flags == SmpFlags::Data as u8 {
                if self.header_len < 8 {
                    return true;
                }
                let length = u32::from_le_bytes([
                    self.header[4],
                    self.header[5],
                    self.header[6],
                    self.header[7],
                ]) as usize;
                if length > SMP_HEADER_SIZE {
                    return true;
                }
            }
        }
        false
    }

    /// True when the incremental shutdown-RX cursor is currently mid-frame or
    /// still has uninspected residual bytes in `residual_rx` (used to decide
    /// whether `drain_remaining_cmds` may fall back to aligned `holds_payload_for`
    /// on non-shutdown aborts).
    pub(crate) fn was_used(&self) -> bool {
        self.saw_any_frame
            || self.saw_nonempty_data
            || self.malformed
            || self.header_len > 0
            || self.payload_remaining > 0
    }

    /// True while the cursor holds an incomplete SMP header or payload (cleared
    /// as soon as a split control frame finishes cleanly).
    pub(crate) fn has_partial_frame(&self) -> bool {
        self.header_len > 0 || self.payload_remaining > 0
    }

    /// True iff shutdown-read draining observed non-empty `DATA` payload bytes,
    /// malformed SMP framing, an incomplete trailing header/payload, or
    /// uninspected residual bytes in `io.rx` (complete `ACK`/`FIN`/0-byte `DATA`
    /// control frames leave this `false` so idle `BrokenIdle` is preserved).
    pub(crate) fn had_truncated_or_payload_rx(&self, residual_rx: &[u8]) -> bool {
        self.saw_nonempty_data
            || self.malformed
            || self.header_len > 0
            || self.payload_remaining > 0
            || !residual_rx.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn frames_decoded_for_test(&self) -> usize {
        self.frames_decoded_for_test
    }

    /// Scans at most `*frame_budget` SMP frames from `chunk`, returning the
    /// exact number of bytes consumed so uninspected coalesced bytes stay in
    /// `io.rx` for the next self-woken poll without monopolizing `SmpReadCell`.
    pub(crate) fn feed_budgeted(
        &mut self,
        shared: &SmpShared,
        mut chunk: &[u8],
        frame_budget: &mut usize,
    ) -> usize {
        let orig_len = chunk.len();
        if self.malformed {
            // Once malformed, fail closed for all future refusals and discard
            // remaining garbage bytes without spinning.
            return orig_len;
        }
        while !chunk.is_empty() {
            if self.payload_remaining > 0 {
                let skip = chunk.len().min(self.payload_remaining);
                chunk = &chunk[skip..];
                self.payload_remaining -= skip;
                if self.payload_remaining == 0 {
                    self.active_payload_sid = None;
                }
                continue;
            }
            if *frame_budget == 0 {
                break;
            }
            let need = SMP_HEADER_SIZE - self.header_len;
            let take = chunk.len().min(need);
            self.header[self.header_len..self.header_len + take].copy_from_slice(&chunk[..take]);
            self.header_len += take;
            chunk = &chunk[take..];

            if self.header_len >= 1 && self.header[0] != SMP_ID {
                self.malformed = true;
                shared.note_truncated_rx_on_failure();
                return orig_len;
            }
            if self.header_len >= 8 && !self.prefix_reported {
                let flags = self.header[1];
                let sid = u16::from_le_bytes([self.header[2], self.header[3]]);
                let length = u32::from_le_bytes([
                    self.header[4],
                    self.header[5],
                    self.header[6],
                    self.header[7],
                ]) as usize;
                if length < SMP_HEADER_SIZE {
                    self.malformed = true;
                    shared.note_truncated_rx_on_failure();
                    return orig_len;
                }
                if flags == SmpFlags::Data as u8 && length > SMP_HEADER_SIZE {
                    self.prefix_reported = true;
                    self.saw_nonempty_data = true;
                    // Publish sticky shared dirty-RX evidence BEFORE discarding
                    // non-empty DATA bytes so a subsequent Pending -> shutdown
                    // completion, read error, abort, or Drop cannot publish
                    // BrokenIdle despite skipped response/state bytes (#5115587176).
                    shared.note_truncated_rx_on_failure();
                    if let Some(entry) = shared.get_session(sid) {
                        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
                        core.note_post_death_rx_payload();
                    }
                }
            }
            if self.header_len == SMP_HEADER_SIZE {
                *frame_budget -= 1;
                self.saw_any_frame = true;
                #[cfg(test)]
                {
                    self.frames_decoded_for_test += 1;
                }
                match SmpHeader::decode(&self.header) {
                    Ok(h) => {
                        self.payload_remaining = h.payload_len();
                        self.active_payload_sid = (self.payload_remaining > 0).then_some(h.sid);
                        self.header_len = 0;
                        self.prefix_reported = false;
                    }
                    Err(_) => {
                        self.malformed = true;
                        shared.note_truncated_rx_on_failure();
                        return orig_len;
                    }
                }
            }
        }
        orig_len - chunk.len()
    }
}

/// The bytes of an inbound frame's payload.
pub(crate) enum FramePayload<'a> {
    /// Still in the read buffer.
    Buffered(&'a [u8]),
    /// A `DATA` payload split off the read buffer by its session's own reader.
    Taken(Bytes),
}

impl FramePayload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Buffered(bytes) => bytes.len(),
            Self::Taken(bytes) => bytes.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Hands one inbound frame to its session. Returns whether it was a `DATA`
/// payload or `FIN` for session `reader`, the inline reader dispatching it, whose
/// waker is then not woken: that reader is running.
pub(crate) fn dispatch_frame(
    shared: &SmpShared,
    header: SmpHeader,
    payload: FramePayload<'_>,
    reader: Option<u16>,
) -> TdsResult<bool> {
    trace!(
        sid = header.sid,
        flags = ?header.flags,
        seq = header.seqnum,
        wndw = header.wndw,
        payload_len = payload.len(),
        "SMP RX"
    );

    // A SYN on a known session breaks MC-SMP 3.1.5.1's MUST, and a client SHOULD
    // reject any SYN (3.3.3.1).
    if header.flags == SmpFlags::Syn {
        return Err(Error::ProtocolError(format!(
            "Client received unexpected SMP SYN for session {} (MC-SMP 3.3.3.1)",
            header.sid
        )));
    }

    // MC-SMP 3.1.5.1: unknown SID for non-SYN is a fatal protocol error.
    let Some(entry) = shared.get_session(header.sid) else {
        // Preserve sticky dirty-RX evidence whenever rejecting a nonempty DATA
        // frame (`thread:5118555395`) before callers advance `io.rx`, so an
        // idle connection cannot enter `BrokenIdle` after discarding uninspected
        // payload.
        if header.flags == SmpFlags::Data && !payload.is_empty() {
            shared.note_truncated_rx_on_failure();
        }
        return Err(Error::ProtocolError(format!(
            "Received SMP {:?} for unknown session {} (MC-SMP 3.1.5.1)",
            header.flags, header.sid
        )));
    };

    #[cfg(test)]
    entry.run_before_dispatch_core_lock();
    let outcome = {
        let mut core = entry.core.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.is_dead() {
            // Physical abort/death landed after `io.rx` advanced/split this
            // frame: never push post-death `DATA` into `recv_queue` (preventing
            // payload delivery after a terminal error!), and preserve non-empty
            // payload evidence via `truncated_rx_on_failure` + bumped payload
            // epoch so `BrokenIdle` and clean-refusal tracking cannot lose it.
            if header.flags == SmpFlags::Data && !payload.is_empty() {
                shared.note_truncated_rx_on_failure();
                core.note_post_death_rx_payload();
                entry.note_enqueued_payload();
            }
            return Ok(false);
        }
        let non_empty_data = header.flags == SmpFlags::Data && !payload.is_empty();
        let recv_result = match header.flags {
            SmpFlags::Data => match payload {
                FramePayload::Buffered(bytes) => core.on_recv_data(&header, bytes),
                FramePayload::Taken(bytes) => core.on_recv_taken_data(&header, bytes),
            },
            SmpFlags::Ack => core.on_recv_ack(&header),
            SmpFlags::Fin => core.on_recv_fin(&header).inspect(|_| {
                // Once peer FIN transitions `state` out of `Established`, any
                // still-pending queued tracked send can never be stamped; mark
                // it refused now under `entry.core` lock (recording dirty when
                // non-empty peer `DATA` payload bytes are queued or were
                // already dequeued since the start was queued, ignoring
                // zero-byte `DATA` frames per MC-SMP 2.2.5) while leaving any
                // stamped send intact.
                entry.refuse_pending_tracked_send_with_dirty(core.tracked_send_saw_payload());
            }),
            SmpFlags::Syn => unreachable!("handled above"),
        };
        let outcome = match recv_result {
            Ok(outcome) => outcome,
            Err(err) => {
                // Preserve sticky dirty-RX and per-session payload-epoch
                // evidence whenever rejecting a nonempty DATA frame (e.g.,
                // out-of-order SEQNUM, WNDW regression, window overflow, or
                // post-FIN DATA; `thread:5118555395`) BEFORE `poll_reads` or
                // inline `read_held` advances/splits `io.rx` and publishes
                // failure, so `on_physical_transport_failure` publishes
                // `BrokenUnrecoverable` instead of `BrokenIdle`.
                if non_empty_data {
                    shared.note_truncated_rx_on_failure();
                    core.note_post_death_rx_payload();
                    entry.note_enqueued_payload();
                }
                return Err(err);
            }
        };
        if non_empty_data {
            entry.note_enqueued_payload();
        }
        // Its reader's wait is over once something is queued for it, so the
        // driver task stops reading for it before it even runs.
        if outcome.wake_readers && core.end_reader_wait() {
            shared.remove_read_waiter();
        }
        outcome
    };

    if outcome.recycle_sid {
        shared.remove_sid(header.sid);
    }
    if outcome.wake_senders {
        entry.send_window_notify.notify_waiters();
    }
    let for_reader = outcome.wake_readers && reader == Some(header.sid);
    if outcome.wake_readers && !for_reader {
        entry.recv_waker.wake();
    }
    Ok(for_reader)
}

#[cfg(test)]
pub(crate) use tests::{
    set_after_io_guard_unlock, set_before_probe_rx_unlock_for_test,
    set_before_try_verify_enqueue_for_test, set_before_try_verify_retry_for_test,
    set_before_write_inline_core_lock, set_between_step1_and_unlock,
    set_inside_publish_terminal_hook,
};

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;
    use std::time::Duration;

    use tokio::io::{AsyncRead, AsyncWrite};

    use crate::connection::transport::smp::header::{INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH};
    use crate::connection::transport::smp::session::{SmpRecvGrowthPool, SmpSessionState};

    use super::*;

    type Hook = Box<dyn FnOnce()>;

    std::thread_local! {
        static BEFORE_DRIVER_RETRY: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_WRITE_INLINE_CORE_LOCK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_WRITE_ACK_INLINE_CORE_LOCK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_PROBE_RX_UNLOCK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER_IO_GUARD_UNLOCK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static INSIDE_PUBLISH_TERMINAL_HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_TRY_VERIFY_RETRY: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_TRY_VERIFY_ENQUEUE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn set_before_try_verify_enqueue_for_test(hook: impl FnOnce() + 'static) {
        BEFORE_TRY_VERIFY_ENQUEUE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_try_verify_enqueue() {
        let hook = BEFORE_TRY_VERIFY_ENQUEUE.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn set_before_try_verify_retry_for_test(hook: impl FnOnce() + 'static) {
        BEFORE_TRY_VERIFY_RETRY.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_try_verify_retry() {
        let hook = BEFORE_TRY_VERIFY_RETRY.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn set_before_probe_rx_unlock(hook: impl FnOnce() + 'static) {
        BEFORE_PROBE_RX_UNLOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn set_before_probe_rx_unlock_for_test(hook: impl FnOnce() + 'static) {
        set_before_probe_rx_unlock(hook);
    }

    pub(super) fn run_before_probe_rx_unlock() {
        let hook = BEFORE_PROBE_RX_UNLOCK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    thread_local! {
        static BETWEEN_STEP1_AND_UNLOCK: RefCell<Option<Box<dyn FnOnce()>>> =
            const { RefCell::new(None) };
    }

    pub(crate) fn set_between_step1_and_unlock(hook: impl FnOnce() + 'static) {
        BETWEEN_STEP1_AND_UNLOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_between_step1_and_unlock() {
        let hook = BETWEEN_STEP1_AND_UNLOCK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn set_after_io_guard_unlock(hook: impl FnOnce() + 'static) {
        AFTER_IO_GUARD_UNLOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_after_io_guard_unlock() {
        let hook = AFTER_IO_GUARD_UNLOCK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn set_inside_publish_terminal_hook(hook: impl FnOnce() + 'static) {
        INSIDE_PUBLISH_TERMINAL_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_inside_publish_terminal_hook() {
        let hook = INSIDE_PUBLISH_TERMINAL_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn set_before_driver_retry(hook: impl FnOnce() + 'static) {
        BEFORE_DRIVER_RETRY.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_driver_retry() {
        let hook = BEFORE_DRIVER_RETRY.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn set_before_write_inline_core_lock(hook: impl FnOnce() + 'static) {
        BEFORE_WRITE_INLINE_CORE_LOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_write_inline_core_lock() {
        let hook = BEFORE_WRITE_INLINE_CORE_LOCK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn set_before_write_ack_inline_core_lock(hook: impl FnOnce() + 'static) {
        BEFORE_WRITE_ACK_INLINE_CORE_LOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_write_ack_inline_core_lock() {
        let hook = BEFORE_WRITE_ACK_INLINE_CORE_LOCK.with(|slot| slot.borrow_mut().take());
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

    enum ReadStep {
        Bytes(Vec<u8>),
        Eof,
        Pending,
        Err(ErrorKind),
    }

    enum WriteStep {
        Accept(usize),
        AcceptAll,
        Zero,
        Pending,
        Err(ErrorKind),
    }

    enum FlushStep {
        Ok,
        Pending,
        Err(ErrorKind),
    }

    #[derive(Default)]
    struct MockLog {
        reads: Vec<(usize, usize)>,
        written: Vec<u8>,
        write_calls: usize,
        flush_calls: usize,
        write_pending: bool,
    }

    struct MockStream {
        delimits_writes: bool,
        zeroes_unfilled: bool,
        reads: VecDeque<ReadStep>,
        writes: VecDeque<WriteStep>,
        flushes: VecDeque<FlushStep>,
        log: Arc<Mutex<MockLog>>,
    }

    impl MockStream {
        fn new(delimits_writes: bool) -> (Self, Arc<Mutex<MockLog>>) {
            let log = Arc::new(Mutex::new(MockLog::default()));
            (
                Self {
                    delimits_writes,
                    zeroes_unfilled: false,
                    reads: VecDeque::new(),
                    writes: VecDeque::new(),
                    flushes: VecDeque::new(),
                    log: Arc::clone(&log),
                },
                log,
            )
        }
    }

    impl AsyncRead for MockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.log
                .lock()
                .unwrap()
                .reads
                .push((buf.initialized().len(), buf.capacity()));
            if self.zeroes_unfilled {
                let _ = buf.initialize_unfilled();
            }
            match self.reads.pop_front().unwrap_or(ReadStep::Pending) {
                ReadStep::Bytes(bytes) => {
                    let take = bytes.len().min(buf.remaining());
                    buf.put_slice(&bytes[..take]);
                    if take < bytes.len() {
                        self.reads
                            .push_front(ReadStep::Bytes(bytes[take..].to_vec()));
                    }
                    Poll::Ready(Ok(()))
                }
                ReadStep::Eof => Poll::Ready(Ok(())),
                ReadStep::Pending => Poll::Pending,
                ReadStep::Err(kind) => Poll::Ready(Err(io::Error::new(kind, "mock read error"))),
            }
        }
    }

    impl AsyncWrite for MockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let step = self.writes.pop_front().unwrap_or(WriteStep::AcceptAll);
            let mut log = self.log.lock().unwrap();
            log.write_calls += 1;
            match step {
                WriteStep::AcceptAll => {
                    log.written.extend_from_slice(buf);
                    log.write_pending = false;
                    Poll::Ready(Ok(buf.len()))
                }
                WriteStep::Accept(n) => {
                    let take = n.min(buf.len());
                    log.written.extend_from_slice(&buf[..take]);
                    log.write_pending = take < buf.len();
                    Poll::Ready(Ok(take))
                }
                WriteStep::Zero => {
                    log.write_pending = false;
                    Poll::Ready(Ok(0))
                }
                WriteStep::Pending => {
                    log.write_pending = true;
                    Poll::Pending
                }
                WriteStep::Err(kind) => {
                    log.write_pending = false;
                    Poll::Ready(Err(io::Error::new(kind, "mock write error")))
                }
            }
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let step = self.flushes.pop_front().unwrap_or(FlushStep::Ok);
            let mut log = self.log.lock().unwrap();
            assert!(
                !log.write_pending,
                "poll_flush must never interrupt a pending poll_write"
            );
            log.flush_calls += 1;
            match step {
                FlushStep::Ok => Poll::Ready(Ok(())),
                FlushStep::Pending => Poll::Pending,
                FlushStep::Err(kind) => Poll::Ready(Err(io::Error::new(kind, "mock flush error"))),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for MockStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            self.delimits_writes
        }
    }

    fn encode_frame(hdr: SmpHeader, payload: &[u8]) -> Vec<u8> {
        hdr.encode_with_payload(payload)
    }

    fn open_session(shared: &SmpShared) -> Arc<SmpSessionEntry> {
        shared
            .open_session_entry(
                INITIAL_SMP_WINDOW.into(),
                Arc::new(SmpRecvGrowthPool::new(0)),
                |_| true,
            )
            .expect("open test session")
    }

    #[test]
    fn read_cell_reports_delimits_writes_and_coalesce_writes_from_stream() {
        let (plain, _) = MockStream::new(false);
        let plain_cell = SmpReadCell::new(Box::new(plain));
        assert!(!plain_cell.delimits_writes());
        assert!(plain_cell.coalesce_writes());

        let (delimited, _) = MockStream::new(true);
        let delimited_cell = SmpReadCell::new(Box::new(delimited));
        assert!(delimited_cell.delimits_writes());
        assert!(!delimited_cell.coalesce_writes());
    }

    #[test]
    fn read_cell_contention_blocks_inline_and_releases_lock_before_waking_driver() {
        struct AssertUnlockedWaker {
            cell: Arc<SmpReadCell>,
            wakes: AtomicUsize,
            saw_unlocked: AtomicBool,
        }

        impl Wake for AssertUnlockedWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.wakes.fetch_add(1, Ordering::SeqCst);
                let unlocked = self.cell.try_lock_io().is_some();
                self.saw_unlocked.store(unlocked, Ordering::SeqCst);
            }
        }

        let (stream, _) = MockStream::new(false);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let check_waker = Arc::new(AssertUnlockedWaker {
            cell: Arc::clone(&cell),
            wakes: AtomicUsize::new(0),
            saw_unlocked: AtomicBool::new(false),
        });
        let check_waker_handle = Waker::from(Arc::clone(&check_waker));
        let cx = Context::from_waker(&check_waker_handle);
        assert!(!shared.poll_abort_requested(&cx));

        // Releasing InlineIo when driver never asked does not wake driver.
        {
            let io = lock_for_inline(&cell).expect("uncontended inline lock");
            let _held = InlineIo {
                io,
                _notice: ReleaseNotice {
                    cell: &cell,
                    shared: &shared,
                },
            };
            assert!(cell.try_lock_io().is_none());
        }
        assert_eq!(check_waker.wakes.load(Ordering::SeqCst), 0);

        // When driver finds cell busy, task_wanted blocks later inline acquisitions
        // and ReleaseNotice wakes the driver AFTER releasing the mutex.
        {
            let io = lock_for_inline(&cell).expect("inline lock");
            let _held = InlineIo {
                io,
                _notice: ReleaseNotice {
                    cell: &cell,
                    shared: &shared,
                },
            };
            assert!(cell.lock_for_driver().is_none());
        }
        assert_eq!(check_waker.wakes.load(Ordering::SeqCst), 1);
        assert!(
            check_waker.saw_unlocked.load(Ordering::SeqCst),
            "mutex must be released before driver is woken"
        );

        // Inline callers keep yielding while task_wanted stays set.
        assert!(lock_for_inline(&cell).is_none());
        let weak = Arc::downgrade(&cell);
        let mut budget = MAX_INLINE_FRAMES;
        let driver_waker = Waker::from(Arc::clone(&shared));
        assert_eq!(
            read_inline(&weak, &shared, &driver_waker, None, &mut budget),
            InlineRead::Busy
        );
        let entry = open_session(&shared);
        let _ = entry.core.lock().unwrap().stamp_syn();
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver_waker,
                &entry,
                b"x",
                WriteGate::default(),
            ),
            InlineWrite::NotNow
        ));
        assert!(!write_ack_inline(&weak, &shared, &driver_waker, &entry));

        // Driver acquires cell and clears task_wanted; inline access resumes after drop.
        {
            let _driver_io = cell.lock_for_driver().expect("driver acquires cell");
            assert!(lock_for_inline(&cell).is_none());
        }
        assert!(lock_for_inline(&cell).is_some());

        // Post-fence retry in lock_for_driver: holder unlocks after the initial
        // try_lock_io fails and before the retry (simulating a holder that did not
        // observe task_wanted). Driver must still acquire the lock and clear task_wanted.
        {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
            let (unlocked_tx, unlocked_rx) = std::sync::mpsc::channel();
            let holder_cell = Arc::clone(&cell);
            let holder = std::thread::spawn(move || {
                let guard = holder_cell.try_lock_io().expect("holder locks cell");
                locked_tx.send(()).unwrap();
                unlock_rx.recv().unwrap();
                drop(guard);
                unlocked_tx.send(()).unwrap();
            });
            locked_rx.recv().unwrap();
            set_before_driver_retry(move || {
                unlock_tx.send(()).unwrap();
                unlocked_rx.recv().unwrap();
            });
            let retry_guard = cell
                .lock_for_driver()
                .expect("post-fence retry must acquire unlocked cell");
            drop(retry_guard);
            holder.join().expect("holder thread finished");
            assert!(
                lock_for_inline(&cell).is_some(),
                "post-fence retry acquisition must clear task_wanted"
            );
        }

        // Poisoned io mutex is recovered by try_lock_io without panicking.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cell.io.lock().unwrap();
            panic!("poison io mutex");
        }));
        assert!(cell.try_lock_io().is_some());
    }

    #[test]
    fn next_buffered_frame_closed_while_reading_and_take_coalesce_buf() {
        let mut rx = BytesMut::new();
        assert_eq!(
            next_buffered_frame(&rx).unwrap(),
            BufferedFrame::Incomplete {
                needed: SMP_HEADER_SIZE
            }
        );
        match closed_while_reading(&rx).to_tds_error() {
            Error::ConnectionClosed(msg) => {
                assert_eq!(msg, "Connection closed by server while reading SMP header");
            }
            other => panic!("expected ConnectionClosed, got {other:?}"),
        }

        // Partial header.
        rx.extend_from_slice(&[0x53, 0x08, 0x00, 0x00, 0x20]);
        assert_eq!(
            next_buffered_frame(&rx).unwrap(),
            BufferedFrame::Incomplete { needed: 11 }
        );
        match closed_while_reading(&rx).to_tds_error() {
            Error::ConnectionClosed(msg) => {
                assert_eq!(msg, "Connection closed by server while reading SMP header");
            }
            other => panic!("expected ConnectionClosed, got {other:?}"),
        }

        // Complete header with partial DATA payload.
        let hdr = SmpHeader::data(0, 80, 1, 4).unwrap();
        let full = encode_frame(hdr, &[0xAA; 80]);
        rx.clear();
        rx.extend_from_slice(&full[..SMP_HEADER_SIZE + 20]);
        assert_eq!(
            next_buffered_frame(&rx).unwrap(),
            BufferedFrame::Incomplete { needed: 60 }
        );
        match closed_while_reading(&rx).to_tds_error() {
            Error::ConnectionClosed(msg) => {
                assert_eq!(
                    msg,
                    "Connection closed by server while reading SMP DATA payload"
                );
            }
            other => panic!("expected ConnectionClosed, got {other:?}"),
        }

        // Complete frame with trailing bytes from a following frame.
        rx.extend_from_slice(&full[SMP_HEADER_SIZE + 20..]);
        rx.extend_from_slice(&[0x53, 0x02]);
        assert_eq!(
            next_buffered_frame(&rx).unwrap(),
            BufferedFrame::Complete(hdr)
        );

        // Oversized LENGTH fails closed before any allocation.
        let mut oversized = [0u8; SMP_HEADER_SIZE];
        oversized[0] = 0x53;
        oversized[1] = 0x08; // DATA
        let bad_len = (MAX_SMP_FRAME_LENGTH as u32) + 1;
        oversized[4..8].copy_from_slice(&bad_len.to_le_bytes());
        rx.clear();
        rx.extend_from_slice(&oversized);
        assert!(matches!(
            next_buffered_frame(&rx),
            Err(Error::ProtocolError(_))
        ));

        // take_coalesce_buf preserves allocation and clears length.
        let mut backing = Vec::with_capacity(128);
        backing.extend_from_slice(b"frame-bytes");
        let ptr = backing.as_ptr();
        let cap = backing.capacity();
        let taken = take_coalesce_buf(&mut backing);
        assert!(backing.is_empty());
        assert_eq!(backing.capacity(), 0);
        assert!(taken.is_empty());
        assert_eq!(taken.as_ptr(), ptr);
        assert_eq!(taken.capacity(), cap);
    }

    /// A request start may not be sent over payload its session will receive,
    /// even a frame still arriving: the walk skips control frames, empty `DATA`
    /// and other sessions' frames, stops at a header it cannot decode, and
    /// names a header prefix once it holds kind, session and length.
    #[test]
    fn holds_payload_for_finds_a_sessions_payload_behind_other_frames() {
        let ack = encode_frame(SmpHeader::ack(1, 1, 4), &[]);
        let empty = encode_frame(SmpHeader::data(1, 0, 2, 4).unwrap(), &[]);
        let sibling = encode_frame(SmpHeader::data(2, 3, 1, 4).unwrap(), b"abc");
        let own = encode_frame(SmpHeader::data(1, 3, 3, 4).unwrap(), b"abc");
        let mut bad = own.clone();
        bad[0] = 0x00;
        let mut not_data = own.clone();
        not_data[1] = SmpFlags::Ack as u8;
        for (case, rx, holds) in [
            ("nothing", Vec::new(), false),
            (
                "controls and others",
                [&ack[..], &empty, &sibling].concat(),
                false,
            ),
            (
                "behind them",
                [&ack[..], &empty, &sibling, &own].concat(),
                true,
            ),
            ("header only", own[..SMP_HEADER_SIZE].to_vec(), true),
            (
                "header but one byte",
                own[..SMP_HEADER_SIZE - 1].to_vec(),
                true,
            ),
            ("kind, session and length", own[..8].to_vec(), true),
            (
                "the same behind a control",
                [&ack[..], &own[..8]].concat(),
                true,
            ),
            ("length unknown", own[..7].to_vec(), false),
            (
                "empty DATA prefix",
                empty[..SMP_HEADER_SIZE - 1].to_vec(),
                false,
            ),
            (
                "sibling's prefix",
                sibling[..SMP_HEADER_SIZE - 1].to_vec(),
                false,
            ),
            ("control prefix", ack[..SMP_HEADER_SIZE - 1].to_vec(), false),
            ("invalid prefix", bad[..SMP_HEADER_SIZE - 1].to_vec(), false),
            (
                "invalid kind prefix",
                not_data[..SMP_HEADER_SIZE - 1].to_vec(),
                false,
            ),
            ("behind an invalid header", [&bad[..], &own].concat(), false),
        ] {
            assert_eq!(holds_payload_for(&rx, 1), holds, "{case}");
        }
    }

    #[test]
    fn reserve_rx_and_poll_read_rx_track_initialized_memory_safely() {
        // 1. Direct reserve_rx reclaim vs reallocation behavior.
        let (stream, _) = MockStream::new(false);
        let cell = SmpReadCell::new(Box::new(stream));
        {
            let mut io = cell.try_lock_io().unwrap();
            let spare = io.rx.spare_capacity_mut().as_ptr_range();
            let whole = spare.start as usize..spare.end as usize;
            io.rx_initialized = Some(whole.clone());

            reserve_rx(&mut io, 1);
            let kept = io.rx.spare_capacity_mut().as_ptr_range();
            assert_eq!(kept.start as usize..kept.end as usize, whole);
            assert_eq!(io.rx_initialized, Some(whole));

            io.rx.extend_from_slice(&[0; 100]);
            reserve_rx(&mut io, SMP_READ_CHUNK_SIZE + 1);
            assert_eq!(io.rx_initialized, None);
            assert!(io.rx.capacity() > 100 + SMP_READ_CHUNK_SIZE);
        }

        // 2. Zeroing TLS-style stream zeroes the initial allocation once (even across Pending),
        //    then re-zeroes after a pinned slice forces a fresh allocation.
        let (mut tls_stream, tls_log) = MockStream::new(true);
        tls_stream.zeroes_unfilled = true;
        tls_stream.reads.push_back(ReadStep::Pending);
        tls_stream.reads.push_back(ReadStep::Bytes(vec![1; 32]));
        tls_stream.reads.push_back(ReadStep::Bytes(vec![2; 32]));
        tls_stream.reads.push_back(ReadStep::Bytes(vec![3; 32]));
        let tls_cell = SmpReadCell::new(Box::new(tls_stream));
        let waker = Waker::from(WakeCounter::new());
        let mut cx = Context::from_waker(&waker);
        let mut io = tls_cell.try_lock_io().unwrap();

        assert!(poll_read_rx(&mut io, &mut cx).is_pending());
        assert_eq!(
            poll_read_rx(&mut io, &mut cx).map(|r| r.unwrap()),
            Poll::Ready(32)
        );
        io.advance_rx(32);
        reserve_rx(&mut io, SMP_HEADER_SIZE);
        assert_eq!(
            poll_read_rx(&mut io, &mut cx).map(|r| r.unwrap()),
            Poll::Ready(32)
        );
        // Pin the buffer with a split slice so reserve_rx must allocate a new buffer.
        let _pinned = io.rx.split_to(32).freeze();
        reserve_rx(&mut io, SMP_HEADER_SIZE);
        assert_eq!(
            poll_read_rx(&mut io, &mut cx).map(|r| r.unwrap()),
            Poll::Ready(32)
        );

        let reads = tls_log.lock().unwrap().reads.clone();
        assert_eq!(reads.len(), 4);
        assert_eq!(reads[0], (0, SMP_READ_CHUNK_SIZE));
        assert_eq!(reads[1], (SMP_READ_CHUNK_SIZE, SMP_READ_CHUNK_SIZE));
        assert_eq!(reads[2], (SMP_READ_CHUNK_SIZE, SMP_READ_CHUNK_SIZE));
        assert_eq!(
            reads[3].0, 0,
            "fresh allocation after pin must not be assumed initialized: {reads:?}"
        );

        // 3. Socket-style stream that only initializes filled bytes never sets rx_initialized.
        let (mut sock_stream, sock_log) = MockStream::new(false);
        sock_stream.reads.push_back(ReadStep::Bytes(vec![9; 16]));
        sock_stream.reads.push_back(ReadStep::Bytes(vec![8; 16]));
        let sock_cell = SmpReadCell::new(Box::new(sock_stream));
        let mut sock_io = sock_cell.try_lock_io().unwrap();
        assert_eq!(
            poll_read_rx(&mut sock_io, &mut cx).map(|r| r.unwrap()),
            Poll::Ready(16)
        );
        sock_io.advance_rx(16);
        reserve_rx(&mut sock_io, SMP_HEADER_SIZE);
        assert_eq!(
            poll_read_rx(&mut sock_io, &mut cx).map(|r| r.unwrap()),
            Poll::Ready(16)
        );
        assert!(
            sock_log
                .lock()
                .unwrap()
                .reads
                .iter()
                .all(|&(init, _)| init == 0)
        );
    }

    #[test]
    fn dispatch_frame_routes_data_ack_fin_and_rejects_syn_and_unknown_sid() {
        let shared = SmpShared::new();
        let entry = open_session(&shared);

        // Server SYN is always rejected (MC-SMP 3.3.3.1).
        let syn_err = dispatch_frame(
            &shared,
            SmpHeader::syn(0, 4),
            FramePayload::Buffered(&[]),
            None,
        )
        .unwrap_err();
        assert!(matches!(syn_err, Error::ProtocolError(_)));

        // Unknown SID is a fatal protocol error (MC-SMP 3.1.5.1).
        let unknown_err = dispatch_frame(
            &shared,
            SmpHeader::ack(99, 0, 4),
            FramePayload::Buffered(&[]),
            None,
        )
        .unwrap_err();
        assert!(matches!(unknown_err, Error::ProtocolError(_)));

        // Sibling DATA wakes recv_waker, ends reader_waiting, and wakes senders when wndw advances.
        let recv_wake = WakeCounter::new();
        entry
            .recv_waker
            .register(&Waker::from(Arc::clone(&recv_wake)));
        let send_wake = WakeCounter::new();
        let send_notif = entry.send_window_notify.notified();
        tokio::pin!(send_notif);
        send_notif.as_mut().enable();
        assert!(
            send_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &send_wake
                ))))
                .is_pending()
        );
        {
            let mut core = entry.core.lock().unwrap();
            assert!(core.begin_reader_wait());
            shared.add_read_waiter();
        }
        assert!(shared.has_read_waiters());

        let for_reader = dispatch_frame(
            &shared,
            SmpHeader::data(0, 4, 1, 6).unwrap(),
            FramePayload::Buffered(b"abcd"),
            Some(99),
        )
        .unwrap();
        assert!(!for_reader);
        assert!(!shared.has_read_waiters());
        assert_eq!(recv_wake.count(), 1);
        assert_eq!(send_wake.count(), 1);

        // Own DATA with Taken payload and unchanged wndw does NOT wake recv_waker or senders.
        let unchanged_send_wake = WakeCounter::new();
        let unchanged_notif = entry.send_window_notify.notified();
        tokio::pin!(unchanged_notif);
        unchanged_notif.as_mut().enable();
        assert!(
            unchanged_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &unchanged_send_wake
                ))))
                .is_pending()
        );
        let for_own = dispatch_frame(
            &shared,
            SmpHeader::data(0, 3, 2, 6).unwrap(),
            FramePayload::Taken(Bytes::from_static(b"xyz")),
            Some(0),
        )
        .unwrap();
        assert!(for_own);
        assert_eq!(recv_wake.count(), 1);
        assert_eq!(unchanged_send_wake.count(), 0);

        // Out-of-order DATA SEQNUM propagates ProtocolError from SmpSessionCore.
        let ooo_err = dispatch_frame(
            &shared,
            SmpHeader::data(0, 1, 9, 6).unwrap(),
            FramePayload::Buffered(b"!"),
            None,
        )
        .unwrap_err();
        assert!(matches!(ooo_err, Error::ProtocolError(_)));

        // ACK wakes senders on window advance and never wakes readers.
        let ack_send_wake = WakeCounter::new();
        let ack_notif = entry.send_window_notify.notified();
        tokio::pin!(ack_notif);
        ack_notif.as_mut().enable();
        assert!(
            ack_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &ack_send_wake
                ))))
                .is_pending()
        );
        assert!(
            !dispatch_frame(
                &shared,
                SmpHeader::ack(0, 2, 8),
                FramePayload::Buffered(&[]),
                Some(0),
            )
            .unwrap()
        );
        assert_eq!(ack_send_wake.count(), 1);
        assert_eq!(recv_wake.count(), 1);

        // FIN on Established transitions to FinReceived, wakes both reader (sibling)
        // and senders, and keeps SID registered until local FIN is stamped.
        let fin_recv_wake = WakeCounter::new();
        entry
            .recv_waker
            .register(&Waker::from(Arc::clone(&fin_recv_wake)));
        let fin_send_wake = WakeCounter::new();
        let fin_notif = entry.send_window_notify.notified();
        tokio::pin!(fin_notif);
        fin_notif.as_mut().enable();
        assert!(
            fin_notif
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(Arc::clone(
                    &fin_send_wake
                ))))
                .is_pending()
        );
        assert!(
            !dispatch_frame(
                &shared,
                SmpHeader::fin(0, 2, 8),
                FramePayload::Buffered(&[]),
                Some(99),
            )
            .unwrap()
        );
        assert_eq!(
            entry.core.lock().unwrap().state(),
            SmpSessionState::FinReceived
        );
        assert_eq!(fin_recv_wake.count(), 1);
        assert_eq!(fin_send_wake.count(), 1);
        assert!(shared.get_session(0).is_some());

        // FIN on FinSent transitions to Closed and recycles SID.
        let entry1 = open_session(&shared);
        {
            let mut core = entry1.core.lock().unwrap();
            let _ = core.stamp_fin();
            assert_eq!(core.state(), SmpSessionState::FinSent);
        }
        assert!(
            dispatch_frame(
                &shared,
                SmpHeader::fin(entry1.sid, 0, 4),
                FramePayload::Buffered(&[]),
                Some(entry1.sid),
            )
            .unwrap()
        );
        assert_eq!(entry1.core.lock().unwrap().state(), SmpSessionState::Closed);
        assert!(shared.get_session(entry1.sid).is_none());
    }

    #[tokio::test]
    async fn read_inline_delivers_own_zero_copy_dispatches_sibling_and_catches_up() {
        let shared = Arc::new(SmpShared::new());
        let s0 = open_session(&shared);
        let s1 = open_session(&shared);

        let driver_wake = WakeCounter::new();
        let driver_wake_handle = Waker::from(Arc::clone(&driver_wake));
        let driver_cx = Context::from_waker(&driver_wake_handle);
        assert!(!shared.poll_abort_requested(&driver_cx));
        let driver = Waker::from(Arc::clone(&shared));

        let s0_wake = WakeCounter::new();
        let s1_wake = WakeCounter::new();
        s0.recv_waker.register(&Waker::from(Arc::clone(&s0_wake)));
        s1.recv_waker.register(&Waker::from(Arc::clone(&s1_wake)));

        // Coalesce sibling DATA (SID 1) + own DATA (SID 0) in a single stream read,
        // followed by EINTR and partial chunks for a second frame, then Pending.
        let mut chunk1 = encode_frame(SmpHeader::data(1, 5, 1, 4).unwrap(), b"other");
        chunk1.extend_from_slice(&encode_frame(
            SmpHeader::data(0, 8, 1, 4).unwrap(),
            b"own-data",
        ));
        let empty_own = encode_frame(SmpHeader::data(0, 0, 2, 4).unwrap(), &[]);
        let fin_own = encode_frame(SmpHeader::fin(0, 2, 4), &[]);

        let (mut stream, _) = MockStream::new(false);
        stream
            .reads
            .push_back(ReadStep::Err(ErrorKind::Interrupted));
        stream
            .reads
            .push_back(ReadStep::Bytes(chunk1[..7].to_vec()));
        stream
            .reads
            .push_back(ReadStep::Bytes(chunk1[7..].to_vec()));
        stream.reads.push_back(ReadStep::Pending);
        stream.reads.push_back(ReadStep::Bytes(empty_own));
        stream.reads.push_back(ReadStep::Bytes(fin_own));

        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);

        shared.end_stream();
        let epoch = shared.catch_up_epoch();
        assert!(!shared.caught_up_to(epoch));

        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::OwnData
        );
        // 1 Interrupted retry + 1 incomplete 7-byte read + 2 completed frames = 4 ops.
        assert_eq!(budget, MAX_INLINE_FRAMES - 4);
        assert_eq!(s0_wake.count(), 0, "own reader is running, not woken");
        assert_eq!(s1_wake.count(), 1, "sibling reader was woken");
        assert_eq!(driver_wake.count(), 0);

        let (s1_bytes, _) = s1
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .expect("sibling payload");
        assert_eq!(s1_bytes.as_ref(), b"other");

        let (s0_bytes, _) = s0
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .expect("own payload");
        assert_eq!(s0_bytes.as_ref(), b"own-data");
        // Own payload was split zero-copy straight off the live `rx` allocation
        // (checked against `unread_at()` post-read so a reallocation during the
        // fragmented read cannot invalidate the pointer oracle).
        let rx_after = cell.unread_at() as usize;
        assert_eq!(
            s0_bytes.as_ptr() as usize + s0_bytes.len(),
            rx_after,
            "own payload should end immediately at rx's post-split unread pointer"
        );
        drop(s0_bytes);

        // Next poll hits Pending with coop budget remaining -> WouldBlock + caught_up!
        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::WouldBlock
        );
        assert!(shared.caught_up_to(epoch));
        assert_eq!(driver_wake.count(), 0);

        // Zero-byte DATA frame for own session takes the buffered arm and delivers empty payload.
        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::OwnData
        );
        assert!(s0.core.lock().unwrap().front_recv_is_empty());
        let (empty, _) = s0
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .unwrap();
        assert!(empty.is_empty());

        // Own FIN returns OwnData and transitions session to FinReceived.
        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::OwnData
        );
        assert_eq!(
            s0.core.lock().unwrap().state(),
            SmpSessionState::FinReceived
        );
    }

    #[tokio::test]
    async fn read_inline_enforces_budget_and_wakes_driver_on_buffered_backlog() {
        let shared = Arc::new(SmpShared::new());
        let s0 = open_session(&shared);
        let s1 = open_session(&shared);

        let driver_wake = WakeCounter::new();
        let driver_wake_handle = Waker::from(Arc::clone(&driver_wake));
        let driver_cx = Context::from_waker(&driver_wake_handle);
        assert!(!shared.poll_abort_requested(&driver_cx));
        let driver = Waker::from(Arc::clone(&shared));

        let mut three_sibling_frames = encode_frame(SmpHeader::data(1, 2, 1, 4).unwrap(), b"f1");
        three_sibling_frames
            .extend_from_slice(&encode_frame(SmpHeader::data(1, 2, 2, 4).unwrap(), b"f2"));
        three_sibling_frames
            .extend_from_slice(&encode_frame(SmpHeader::data(1, 2, 3, 4).unwrap(), b"f3"));

        let (mut stream, _) = MockStream::new(false);
        stream
            .reads
            .push_back(ReadStep::Bytes(three_sibling_frames));
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);

        // Budget of 2 dispatches 2 frames, leaves 3rd buffered, and wakes driver.
        let mut budget = 2;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::Budget
        );
        assert_eq!(budget, 0);
        assert_eq!(driver_wake.count(), 1);
        assert!(s1.core.lock().unwrap().has_recv_data());

        // Own frame consumed with budget hitting 0 while another frame remains buffered
        // returns OwnData and wakes driver for the backlog.
        assert!(!shared.poll_abort_requested(&driver_cx));
        let mut own_then_sibling = encode_frame(SmpHeader::data(0, 2, 1, 4).unwrap(), b"me");
        own_then_sibling
            .extend_from_slice(&encode_frame(SmpHeader::data(1, 2, 4, 4).unwrap(), b"f4"));
        {
            let mut io = cell.try_lock_io().unwrap();
            io.rx.clear();
            io.rx.extend_from_slice(&own_then_sibling);
        }
        let mut budget = 1;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::OwnData
        );
        assert_eq!(budget, 0);
        assert_eq!(driver_wake.count(), 2);
        assert!(s0.core.lock().unwrap().has_recv_data());

        // Zero budget with no complete buffered frame returns Budget without polling stream.
        {
            let mut io = cell.try_lock_io().unwrap();
            io.rx.clear();
        }
        let mut zero_budget = 0;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut zero_budget),
            InlineRead::Budget
        );
        assert_eq!(driver_wake.count(), 2);
    }

    #[tokio::test]
    async fn read_inline_reports_stopped_on_eof_io_err_oversized_protocol_err_and_lifecycle() {
        // Dropped cell Weak returns Stopped without panic.
        let shared = Arc::new(SmpShared::new());
        let driver = Waker::from(Arc::clone(&shared));
        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&Weak::new(), &shared, &driver, None, &mut budget),
            InlineRead::Stopped
        );

        // Clean frame-boundary EOF.
        {
            let shared = Arc::new(SmpShared::new());
            let driver_wake = WakeCounter::new();
            let _ = shared
                .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
            let (mut stream, _) = MockStream::new(false);
            stream.reads.push_back(ReadStep::Eof);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );
            assert_eq!(driver_wake.count(), 1);
            let fatal = cell.try_lock_io().unwrap().fatal.take().unwrap();
            match fatal.to_tds_error() {
                Error::ConnectionClosed(msg) => {
                    assert_eq!(msg, "Connection closed by server while reading SMP header");
                }
                other => panic!("expected header EOF, got {other:?}"),
            }
        }

        // Mid-frame DATA payload EOF.
        {
            let shared = Arc::new(SmpShared::new());
            let _ = open_session(&shared);
            let driver_wake = WakeCounter::new();
            let _ = shared
                .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
            let partial = encode_frame(SmpHeader::data(0, 20, 1, 4).unwrap(), &[0x11; 4]);
            let (mut stream, _) = MockStream::new(false);
            stream.reads.push_back(ReadStep::Bytes(partial));
            stream.reads.push_back(ReadStep::Eof);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    Some(0),
                    &mut budget
                ),
                InlineRead::Stopped
            );
            assert_eq!(driver_wake.count(), 1);
            let fatal = cell.try_lock_io().unwrap().fatal.take().unwrap();
            match fatal.to_tds_error() {
                Error::ConnectionClosed(msg) => {
                    assert_eq!(
                        msg,
                        "Connection closed by server while reading SMP DATA payload"
                    );
                }
                other => panic!("expected DATA payload EOF, got {other:?}"),
            }
        }

        // Stream I/O error preserves ErrorKind.
        {
            let shared = Arc::new(SmpShared::new());
            let (mut stream, _) = MockStream::new(false);
            stream
                .reads
                .push_back(ReadStep::Err(ErrorKind::ConnectionReset));
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );
            let fatal = cell.try_lock_io().unwrap().fatal.take().unwrap();
            match fatal.to_tds_error() {
                Error::Io(err) => assert_eq!(err.kind(), ErrorKind::ConnectionReset),
                other => panic!("expected Error::Io, got {other:?}"),
            }
        }

        // Oversized LENGTH > MAX_SMP_FRAME_LENGTH fails closed without growing rx.
        {
            let shared = Arc::new(SmpShared::new());
            let _ = open_session(&shared);
            let mut bad = [0u8; SMP_HEADER_SIZE];
            bad[0] = 0x53;
            bad[1] = 0x08;
            bad[4..8].copy_from_slice(&((MAX_SMP_FRAME_LENGTH as u32) + 1).to_le_bytes());
            let (mut stream, _) = MockStream::new(false);
            stream.reads.push_back(ReadStep::Bytes(bad.to_vec()));
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let initial_cap = cell.try_lock_io().unwrap().rx().capacity();
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    Some(0),
                    &mut budget
                ),
                InlineRead::Stopped
            );
            let io = cell.try_lock_io().unwrap();
            assert_eq!(io.rx().capacity(), initial_cap);
            assert!(matches!(
                io.fatal.as_ref().unwrap().to_tds_error(),
                Error::ProtocolError(_)
            ));
        }

        // Dispatch protocol error (unknown SID) and pre-stopped/dead gates.
        {
            let shared = Arc::new(SmpShared::new());
            let (mut stream, _) = MockStream::new(false);
            stream
                .reads
                .push_back(ReadStep::Bytes(encode_frame(SmpHeader::ack(77, 0, 4), &[])));
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );
            assert!(matches!(
                cell.try_lock_io()
                    .unwrap()
                    .fatal
                    .as_ref()
                    .unwrap()
                    .to_tds_error(),
                Error::ProtocolError(_)
            ));
            // Subsequent call with fatal already present immediately returns Stopped.
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );

            // Clearing fatal and setting stopped / shared.dead also returns Stopped.
            {
                let mut io = cell.try_lock_io().unwrap();
                io.fatal = None;
                io.stopped = true;
            }
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );
            {
                cell.try_lock_io().unwrap().stopped = false;
            }
            shared.request_abort();
            assert_eq!(
                read_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    None,
                    &mut budget
                ),
                InlineRead::Stopped
            );
        }
    }

    #[tokio::test]
    async fn read_inline_without_coop_budget_returns_budget_and_does_not_mark_caught_up() {
        let shared = Arc::new(SmpShared::new());
        shared.end_stream();
        let epoch = shared.catch_up_epoch();
        let (stream, _) = MockStream::new(false); // returns Pending
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);
        let driver = Waker::from(Arc::clone(&shared));

        // Exhaust tokio's per-poll cooperative budget inside a single poll_fn.
        std::future::poll_fn(|cx| {
            let mut consumed = 0;
            while tokio::task::coop::has_budget_remaining() {
                let mut fut = Box::pin(tokio::task::coop::consume_budget());
                let _ = fut.as_mut().poll(cx);
                consumed += 1;
                assert!(consumed < 10_000, "coop budget should exhaust");
            }
            let mut budget = MAX_INLINE_FRAMES;
            assert_eq!(
                read_inline(&weak, &shared, &driver, None, &mut budget),
                InlineRead::Budget
            );
            assert!(!shared.caught_up_to(epoch));
            Poll::Ready(())
        })
        .await;
    }

    #[test]
    fn write_inline_writes_exact_wire_bytes_reuses_buffer_and_enforces_all_guards() {
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        let driver_wake = WakeCounter::new();
        let _ = shared
            .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
        let driver = Waker::from(Arc::clone(&shared));

        let (stream, log) = MockStream::new(false);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);

        // Guard 1: dropped cell Weak -> NotNow.
        assert!(matches!(
            write_inline(
                &Weak::new(),
                &shared,
                &driver,
                &entry,
                b"x",
                WriteGate::default(),
            ),
            InlineWrite::NotNow
        ));

        // Guard 2: !syn_stamped -> NotNow.
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        assert!(log.lock().unwrap().written.is_empty());

        // Stamp SYN so session is eligible for inline DATA writes.
        let _ = entry.core.lock().unwrap().stamp_syn();

        // Guard 3: cell locked -> NotNow.
        {
            let _guard = cell.try_lock_io().unwrap();
            assert!(matches!(
                write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
                InlineWrite::NotNow
            ));
        }

        // Guard 4: queued commands -> NotNow.
        shared.cmd_queued();
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        shared.cmd_taken();

        // Guard 5: writer not Idle -> NotNow.
        {
            cell.try_lock_io().unwrap().write = WriteState::Flushing { deadline: None };
        }
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        {
            cell.try_lock_io().unwrap().write = WriteState::Idle;
        }

        // Guard 6: io.stopped / io.fatal -> NotNow.
        {
            cell.try_lock_io().unwrap().stopped = true;
        }
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        {
            let mut io = cell.try_lock_io().unwrap();
            io.stopped = false;
            io.fatal = Some(FatalSmpError::Closed("err".to_string()));
        }
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        {
            cell.try_lock_io().unwrap().fatal = None;
        }

        // Guard 7: reserved_sends != 0 -> NotNow (does not overtake queued DATA).
        assert!(entry.core.lock().unwrap().try_reserve_send());
        assert!(matches!(
            write_inline(&weak, &shared, &driver, &entry, b"x", WriteGate::default()),
            InlineWrite::NotNow
        ));
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 1);
        entry.core.lock().unwrap().release_reserved_send();

        // Happy path: writes exact fixed-bytes MC-SMP DATA frame (SEQNUM=1, WNDW=4, LENGTH=21).
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &entry,
                b"hello",
                WriteGate::default(),
            ),
            InlineWrite::Written
        ));
        let expected: [u8; 21] = [
            0x53, // SMID
            0x08, // DATA
            0x00, 0x00, // SID = 0
            0x15, 0x00, 0x00, 0x00, // LENGTH = 21 (16 + 5)
            0x01, 0x00, 0x00, 0x00, // SEQNUM = 1
            0x04, 0x00, 0x00, 0x00, // WNDW = 4
            b'h', b'e', b'l', b'l', b'o',
        ];
        {
            let l = log.lock().unwrap();
            assert_eq!(l.written, expected);
            assert_eq!(l.flush_calls, 1);
        }
        assert_eq!(driver_wake.count(), 0);
        let buf_ptr = cell.try_lock_io().unwrap().coalesce_buf.as_ptr();

        // Second inline write reuses coalesce_buf and stamps SEQNUM = 2.
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &entry,
                b"world",
                WriteGate::default(),
            ),
            InlineWrite::Written
        ));
        assert_eq!(cell.try_lock_io().unwrap().coalesce_buf.as_ptr(), buf_ptr);

        // Exhaust remaining 2 credits of INITIAL_SMP_WINDOW (4), then 5th write returns NotNow.
        for payload in [b"333", b"444"] {
            assert!(matches!(
                write_inline(
                    &weak,
                    &shared,
                    &driver,
                    &entry,
                    payload,
                    WriteGate::default(),
                ),
                InlineWrite::Written
            ));
        }
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &entry,
                b"555",
                WriteGate::default(),
            ),
            InlineWrite::NotNow
        ));
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);

        // Guard 8: closing session returns NotNow even with available send credit.
        let closing_entry = open_session(&shared);
        {
            let mut core = closing_entry.core.lock().unwrap();
            let _ = core.stamp_syn();
            assert!(core.mark_closing());
        }
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &closing_entry,
                b"c",
                WriteGate::default(),
            ),
            InlineWrite::NotNow
        ));

        // Guard 9: shared.is_dead() -> NotNow (on a fresh session with available send
        // credit and an unacked receive window so neither try_reserve_send nor ACK
        // elision can mask the death guard in writer_idle).
        let live_entry = open_session(&shared);
        {
            let mut core = live_entry.core.lock().unwrap();
            let _ = core.stamp_syn();
            core.on_recv_data(&SmpHeader::data(live_entry.sid, 1, 1, 4).unwrap(), b"p")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
            assert!(core.can_reserve_send());
        }
        shared.request_abort();
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &live_entry,
                b"z",
                WriteGate::default(),
            ),
            InlineWrite::NotNow
        ));
        assert!(!write_ack_inline(&weak, &shared, &driver, &live_entry));
    }

    #[test]
    fn write_inline_rejects_expired_deadline_without_writing_or_advancing_seq() {
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        let _ = entry.core.lock().unwrap().stamp_syn();
        let driver_wake = WakeCounter::new();
        let driver_wake_handle = Waker::from(Arc::clone(&driver_wake));
        assert!(!shared.poll_abort_requested(&Context::from_waker(&driver_wake_handle)));
        let driver = Waker::from(Arc::clone(&shared));

        let (stream, log) = MockStream::new(false);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);

        let expired = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &entry,
                b"late",
                WriteGate {
                    deadline: Some(expired),
                    ..WriteGate::default()
                },
            ),
            InlineWrite::NotNow
        ));
        {
            let l = log.lock().unwrap();
            assert!(l.written.is_empty());
            assert_eq!(l.write_calls, 0);
            assert_eq!(l.flush_calls, 0);
        }
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);
        assert_eq!(driver_wake.count(), 0);

        // Next valid send emits SEQNUM = 1 (sequence accounting remained untouched).
        let valid_dl = Instant::now() + Duration::from_secs(30);
        assert!(matches!(
            write_inline(
                &weak,
                &shared,
                &driver,
                &entry,
                b"ok",
                WriteGate {
                    deadline: Some(valid_dl),
                    ..WriteGate::default()
                },
            ),
            InlineWrite::Written
        ));
        let expected: [u8; 18] = [
            0x53, // SMID
            0x08, // DATA
            0x00, 0x00, // SID = 0
            0x12, 0x00, 0x00, 0x00, // LENGTH = 18 (16 + 2)
            0x01, 0x00, 0x00, 0x00, // SEQNUM = 1
            0x04, 0x00, 0x00, 0x00, // WNDW = 4
            b'o', b'k',
        ];
        let l = log.lock().unwrap();
        assert_eq!(l.written, expected);
        assert_eq!(l.flush_calls, 1);
    }

    #[test]
    fn write_inline_hands_over_pending_write_pending_flush_and_io_errors_without_mid_write_flush() {
        let dl = Instant::now() + Duration::from_secs(5);

        // 1. Partial write followed by Pending -> WriteState::Writing, zero flushes, driver woken.
        {
            let shared = Arc::new(SmpShared::new());
            let entry = open_session(&shared);
            let _ = entry.core.lock().unwrap().stamp_syn();
            let driver_wake = WakeCounter::new();
            let _ = shared
                .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
            let (mut stream, log) = MockStream::new(true);
            stream.writes.push_back(WriteStep::Accept(7));
            stream.writes.push_back(WriteStep::Pending);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));

            let rx = match write_inline(
                &Arc::downgrade(&cell),
                &shared,
                &Waker::from(Arc::clone(&shared)),
                &entry,
                b"payload",
                WriteGate {
                    deadline: Some(dl),
                    watchdog_deadline: Some(dl),
                    ..WriteGate::default()
                },
            ) {
                InlineWrite::HandedOver(rx) => rx,
                _ => panic!("expected HandedOver"),
            };
            assert_eq!(driver_wake.count(), 1);
            assert_eq!(log.lock().unwrap().flush_calls, 0);
            let mut io = cell.try_lock_io().unwrap();
            match &io.write {
                WriteState::Writing {
                    buf,
                    cursor,
                    deadline,
                    reusable,
                } => {
                    assert_eq!(*cursor, 7);
                    assert_eq!(*deadline, Some(dl));
                    assert!(*reusable);
                    assert_eq!(buf.len(), SMP_HEADER_SIZE + 7);
                    assert_eq!(&buf[SMP_HEADER_SIZE..], b"payload");
                }
                _ => panic!("expected WriteState::Writing"),
            }
            assert_eq!(io.batch_done.len(), 1);
            io.batch_done.pop().unwrap().send(Ok(())).unwrap();
            assert!(rx.blocking_recv().unwrap().is_ok());
        }

        // 2. Multi-chunk write completed, then Pending flush -> WriteState::Flushing.
        {
            let shared = Arc::new(SmpShared::new());
            let entry = open_session(&shared);
            let _ = entry.core.lock().unwrap().stamp_syn();
            let driver_wake = WakeCounter::new();
            let _ = shared
                .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
            let (mut stream, log) = MockStream::new(false);
            stream.writes.push_back(WriteStep::Accept(10));
            stream.writes.push_back(WriteStep::AcceptAll);
            stream.flushes.push_back(FlushStep::Pending);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));

            let _rx = match write_inline(
                &Arc::downgrade(&cell),
                &shared,
                &Waker::from(Arc::clone(&shared)),
                &entry,
                b"hello",
                WriteGate {
                    deadline: Some(dl),
                    watchdog_deadline: Some(dl),
                    ..WriteGate::default()
                },
            ) {
                InlineWrite::HandedOver(rx) => rx,
                _ => panic!("expected HandedOver"),
            };
            assert_eq!(driver_wake.count(), 1);
            assert_eq!(log.lock().unwrap().flush_calls, 1);
            let io = cell.try_lock_io().unwrap();
            assert!(matches!(
                io.write,
                WriteState::Flushing { deadline } if deadline == Some(dl)
            ));
            assert!(io.coalesce_buf.capacity() >= SMP_HEADER_SIZE + 5);
            assert_eq!(io.batch_done.len(), 1);
        }

        // 3. Zero-byte write, write error, and flush error each record io.fatal and wake driver.
        for (write_step, flush_step, check) in [
            (
                WriteStep::Zero,
                FlushStep::Ok,
                Box::new(
                    |err: Error| matches!(err, Error::ConnectionClosed(msg) if msg.contains("zero bytes")),
                ) as Box<dyn Fn(Error) -> bool>,
            ),
            (
                WriteStep::Err(ErrorKind::BrokenPipe),
                FlushStep::Ok,
                Box::new(
                    |err: Error| matches!(err, Error::Io(e) if e.kind() == ErrorKind::BrokenPipe && e.to_string().contains("SMP write failed")),
                ),
            ),
            (
                WriteStep::AcceptAll,
                FlushStep::Err(ErrorKind::ConnectionReset),
                Box::new(
                    |err: Error| matches!(err, Error::Io(e) if e.kind() == ErrorKind::ConnectionReset && e.to_string().contains("SMP flush failed")),
                ),
            ),
        ] {
            let shared = Arc::new(SmpShared::new());
            let entry = open_session(&shared);
            let _ = entry.core.lock().unwrap().stamp_syn();
            let driver_wake = WakeCounter::new();
            let _ = shared
                .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
            let (mut stream, _) = MockStream::new(false);
            stream.writes.push_back(write_step);
            stream.flushes.push_back(flush_step);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));

            assert!(matches!(
                write_inline(
                    &Arc::downgrade(&cell),
                    &shared,
                    &Waker::from(Arc::clone(&shared)),
                    &entry,
                    b"err",
                    WriteGate::default(),
                ),
                InlineWrite::HandedOver(_)
            ));
            assert_eq!(driver_wake.count(), 1);
            let io = cell.try_lock_io().unwrap();
            assert_eq!(io.batch_done.len(), 1);
            let err = io.fatal.as_ref().unwrap().to_tds_error();
            assert!(check(err));
        }
    }

    #[test]
    fn write_ack_inline_elides_writes_hands_over_and_returns_false_when_not_idle() {
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        let driver_wake = WakeCounter::new();
        let _ = shared
            .poll_abort_requested(&Context::from_waker(&Waker::from(Arc::clone(&driver_wake))));
        let driver = Waker::from(Arc::clone(&shared));

        let (mut stream, log) = MockStream::new(false);
        stream.flushes.push_back(FlushStep::Ok);
        stream.flushes.push_back(FlushStep::Pending);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let weak = Arc::downgrade(&cell);

        // Dropped cell Weak, locked cell, or non-idle writer return false.
        assert!(!write_ack_inline(&Weak::new(), &shared, &driver, &entry));
        {
            let _held = cell.try_lock_io().unwrap();
            assert!(!write_ack_inline(&weak, &shared, &driver, &entry));
        }
        shared.cmd_queued();
        assert!(!write_ack_inline(&weak, &shared, &driver, &entry));
        shared.cmd_taken();

        // No window advance -> elided (returns true, 0 bytes written, no driver wake).
        assert!(write_ack_inline(&weak, &shared, &driver, &entry));
        assert!(log.lock().unwrap().written.is_empty());
        assert_eq!(driver_wake.count(), 0);

        // Receive & consume 2 packets to advance high_water_for_recv from 4 to 6.
        for seq in 1..=2u32 {
            let mut core = entry.core.lock().unwrap();
            core.on_recv_data(&SmpHeader::data(0, 1, seq, 4).unwrap(), b"a")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        assert!(write_ack_inline(&weak, &shared, &driver, &entry));
        let expected_ack: [u8; 16] = [
            0x53, // SMID
            0x02, // ACK
            0x00, 0x00, // SID = 0
            0x10, 0x00, 0x00, 0x00, // LENGTH = 16
            0x00, 0x00, 0x00, 0x00, // SEQNUM = 0
            0x06, 0x00, 0x00, 0x00, // WNDW = 6
        ];
        assert_eq!(log.lock().unwrap().written, expected_ack);
        assert_eq!(driver_wake.count(), 0);

        // Second call immediately elides since last_high_water_for_recv == 6.
        assert!(write_ack_inline(&weak, &shared, &driver, &entry));
        assert_eq!(log.lock().unwrap().written.len(), 16);

        // Advance window again and hit Pending flush -> returns true (committed) and wakes driver.
        {
            let mut core = entry.core.lock().unwrap();
            core.on_recv_data(&SmpHeader::data(0, 1, 3, 4).unwrap(), b"b")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        assert!(write_ack_inline(&weak, &shared, &driver, &entry));
        assert_eq!(driver_wake.count(), 1);
        assert!(matches!(
            cell.try_lock_io().unwrap().write,
            WriteState::Flushing { deadline: None }
        ));

        // While writer is Flushing, another ACK returns false so caller queues it.
        assert!(!write_ack_inline(&weak, &shared, &driver, &entry));

        // Write error on ACK records io.fatal, returns true (committed), and wakes driver.
        let (mut err_stream, _) = MockStream::new(false);
        err_stream
            .writes
            .push_back(WriteStep::Err(ErrorKind::BrokenPipe));
        let err_cell = Arc::new(SmpReadCell::new(Box::new(err_stream)));
        let err_shared = Arc::new(SmpShared::new());
        let err_entry = open_session(&err_shared);
        let err_wake = WakeCounter::new();
        let err_wake_handle = Waker::from(Arc::clone(&err_wake));
        assert!(!err_shared.poll_abort_requested(&Context::from_waker(&err_wake_handle)));
        {
            let mut core = err_entry.core.lock().unwrap();
            core.on_recv_data(&SmpHeader::data(0, 1, 1, 4).unwrap(), b"x")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        assert!(write_ack_inline(
            &Arc::downgrade(&err_cell),
            &err_shared,
            &Waker::from(Arc::clone(&err_shared)),
            &err_entry,
        ));
        assert_eq!(err_wake.count(), 1);
        assert!(matches!(
            err_cell
                .try_lock_io()
                .unwrap()
                .fatal
                .as_ref()
                .unwrap()
                .to_tds_error(),
            Error::Io(e) if e.kind() == ErrorKind::BrokenPipe
        ));
    }

    #[tokio::test]
    async fn read_inline_bounds_partial_reads_and_interrupted_retries_without_marking_caught_up() {
        // 1. Immediately-ready 1-byte partial reads stop after `MAX_INLINE_FRAMES`
        // read ops without marking `caught_up`, and subsequent bounded polls finish
        // reassembling the full frame intact.
        let payload = vec![0x5Au8; 64];
        let frame = encode_frame(SmpHeader::data(0, payload.len(), 1, 4).unwrap(), &payload);
        let (mut stream, log) = MockStream::new(false);
        for &byte in &frame {
            stream.reads.push_back(ReadStep::Bytes(vec![byte]));
        }
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        let epoch = shared.request_catch_up();
        let weak = Arc::downgrade(&cell);
        let driver = Waker::from(Arc::clone(&shared));

        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, Some(0), &mut budget),
            InlineRead::Budget
        );
        assert_eq!(budget, 0);
        assert_eq!(log.lock().unwrap().reads.len(), MAX_INLINE_FRAMES);
        assert_eq!(cell.try_lock_io().unwrap().rx().len(), MAX_INLINE_FRAMES);
        assert!(
            !shared.caught_up_to(epoch),
            "budget exhaustion on partial reads must not mark caught_up"
        );

        // Drain the rest across bounded polls until the 80-byte frame completes.
        let mut polls = 1usize;
        loop {
            let mut b = MAX_INLINE_FRAMES;
            match read_inline(&weak, &shared, &driver, Some(0), &mut b) {
                InlineRead::OwnData => break,
                InlineRead::Budget => {
                    assert_eq!(b, 0);
                    polls += 1;
                    assert!(polls <= frame.len(), "must make bounded progress");
                }
                other => panic!("unexpected outcome while reassembling partial frame: {other:?}"),
            }
        }
        assert_eq!(log.lock().unwrap().reads.len(), frame.len());
        let (got, _) = entry
            .core
            .lock()
            .unwrap()
            .consume_recv_packet(Instant::now)
            .expect("reassembled payload delivered");
        assert_eq!(got.as_ref(), payload.as_slice());

        // 2. Repeated ErrorKind::Interrupted retries charge the shared budget and
        // yield `InlineRead::Budget` instead of spinning indefinitely.
        let (mut int_stream, int_log) = MockStream::new(false);
        for _ in 0..(MAX_INLINE_FRAMES * 3) {
            int_stream
                .reads
                .push_back(ReadStep::Err(ErrorKind::Interrupted));
        }
        let int_cell = Arc::new(SmpReadCell::new(Box::new(int_stream)));
        let int_shared = Arc::new(SmpShared::new());
        let _int_entry = open_session(&int_shared);
        let int_epoch = int_shared.request_catch_up();
        let mut int_budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(
                &Arc::downgrade(&int_cell),
                &int_shared,
                &Waker::from(Arc::clone(&int_shared)),
                Some(0),
                &mut int_budget,
            ),
            InlineRead::Budget
        );
        assert_eq!(int_budget, 0);
        assert_eq!(int_log.lock().unwrap().reads.len(), MAX_INLINE_FRAMES);
        assert!(
            !int_shared.caught_up_to(int_epoch),
            "budget exhaustion on Interrupted must not mark caught_up"
        );

        // 3. Partial reads followed by frame completion share one operation budget
        // (3 incomplete 1-byte reads + 1 completing read = 4 units charged out of 8).
        let small = encode_frame(SmpHeader::data(0, 4, 1, 4).unwrap(), b"abcd");
        let (mut mix_stream, mix_log) = MockStream::new(false);
        for &byte in &small[..3] {
            mix_stream.reads.push_back(ReadStep::Bytes(vec![byte]));
        }
        mix_stream
            .reads
            .push_back(ReadStep::Bytes(small[3..].to_vec()));
        let mix_cell = Arc::new(SmpReadCell::new(Box::new(mix_stream)));
        let mix_shared = Arc::new(SmpShared::new());
        let _mix_entry = open_session(&mix_shared);
        let mut mix_budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(
                &Arc::downgrade(&mix_cell),
                &mix_shared,
                &Waker::from(Arc::clone(&mix_shared)),
                Some(0),
                &mut mix_budget,
            ),
            InlineRead::OwnData
        );
        assert_eq!(mix_log.lock().unwrap().reads.len(), 4);
        assert_eq!(
            mix_budget,
            MAX_INLINE_FRAMES - 4,
            "3 incomplete reads + 1 completed frame share one budget"
        );
    }

    #[test]
    fn write_inline_and_ack_bound_partial_writes_and_hand_over_to_driver() {
        // 1. write_inline on an immediately-ready 1-byte-per-write stream stops
        // after MAX_INLINE_FRAMES writes, leaves WriteState::Writing with cursor == 8,
        // never flushes mid-write, and wakes the driver task.
        let (mut stream, log) = MockStream::new(false);
        for _ in 0..64 {
            stream.writes.push_back(WriteStep::Accept(1));
        }
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        entry.core.lock().unwrap().stamp_syn();
        let wake = WakeCounter::new();
        let wake_handle = Waker::from(Arc::clone(&wake));
        assert!(!shared.poll_abort_requested(&Context::from_waker(&wake_handle)));
        let weak = Arc::downgrade(&cell);
        let driver = Waker::from(Arc::clone(&shared));

        let payload = [0x33u8; 32];
        let outcome = write_inline(
            &weak,
            &shared,
            &driver,
            &entry,
            &payload,
            WriteGate::default(),
        );
        assert!(
            matches!(outcome, InlineWrite::HandedOver(_)),
            "1-byte partial writes must hand over after MAX_INLINE_FRAMES"
        );
        {
            let log = log.lock().unwrap();
            assert_eq!(log.write_calls, MAX_INLINE_FRAMES);
            assert_eq!(log.written.len(), MAX_INLINE_FRAMES);
            assert_eq!(log.flush_calls, 0, "must never flush mid-write");
        }
        assert_eq!(wake.count(), 1, "driver woken to finish remaining bytes");
        assert!(matches!(
            cell.try_lock_io().unwrap().write,
            WriteState::Writing {
                cursor: MAX_INLINE_FRAMES,
                ..
            }
        ));

        // 2. write_ack_inline obeys the exact same partial-write operation cap.
        let (mut ack_stream, ack_log) = MockStream::new(false);
        for _ in 0..32 {
            ack_stream.writes.push_back(WriteStep::Accept(1));
        }
        let ack_cell = Arc::new(SmpReadCell::new(Box::new(ack_stream)));
        let ack_shared = Arc::new(SmpShared::new());
        let ack_entry = open_session(&ack_shared);
        let ack_wake = WakeCounter::new();
        let ack_wake_handle = Waker::from(Arc::clone(&ack_wake));
        assert!(!ack_shared.poll_abort_requested(&Context::from_waker(&ack_wake_handle)));
        {
            let mut core = ack_entry.core.lock().unwrap();
            core.on_recv_data(&SmpHeader::data(0, 1, 1, 4).unwrap(), b"a")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        assert!(write_ack_inline(
            &Arc::downgrade(&ack_cell),
            &ack_shared,
            &Waker::from(Arc::clone(&ack_shared)),
            &ack_entry,
        ));
        {
            let log = ack_log.lock().unwrap();
            assert_eq!(log.write_calls, MAX_INLINE_FRAMES);
            assert_eq!(log.written.len(), MAX_INLINE_FRAMES);
            assert_eq!(log.flush_calls, 0, "must never flush ACK mid-write");
        }
        assert_eq!(ack_wake.count(), 1);
        assert!(matches!(
            ack_cell.try_lock_io().unwrap().write,
            WriteState::Writing {
                cursor: MAX_INLINE_FRAMES,
                ..
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn write_inline_rechecks_deadline_under_core_lock_after_contention() {
        let (stream, log) = MockStream::new(false);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        entry.core.lock().unwrap().stamp_syn();
        let weak = Arc::downgrade(&cell);
        let driver = Waker::from(Arc::clone(&shared));

        // Hold `entry.core` on a helper thread across the deadline after
        // `write_inline` passes its entry check, proving lock contention cannot
        // stamp or write DATA past expiry.
        let deadline = Instant::now() + Duration::from_millis(10);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
        let lock_holder = std::thread::spawn({
            let entry = Arc::clone(&entry);
            move || {
                let _core_guard = entry.core.lock().unwrap();
                locked_tx.send(()).unwrap();
                unlock_rx.recv().unwrap();
            }
        });
        locked_rx.recv().unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let handle = tokio::runtime::Handle::current();
        let worker = std::thread::spawn({
            let weak = weak.clone();
            let shared = Arc::clone(&shared);
            let driver = driver.clone();
            let entry = Arc::clone(&entry);
            move || {
                let _rt = handle.enter();
                set_before_write_inline_core_lock(move || {
                    entered_tx.send(()).unwrap();
                });
                write_inline(
                    &weak,
                    &shared,
                    &driver,
                    &entry,
                    b"late",
                    WriteGate {
                        deadline: Some(deadline),
                        ..WriteGate::default()
                    },
                )
            }
        });

        entered_rx.recv().unwrap();
        tokio::time::advance(Duration::from_millis(15)).await;
        unlock_tx.send(()).unwrap();
        lock_holder.join().unwrap();

        let outcome = worker.join().unwrap();
        assert!(
            matches!(outcome, InlineWrite::NotNow),
            "expired deadline under core lock must return NotNow"
        );
        {
            let log = log.lock().unwrap();
            assert_eq!(log.write_calls, 0);
            assert!(log.written.is_empty());
        }
        assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0);

        // Follow-up valid inline write emits unskipped SEQNUM = 1.
        let valid = write_inline(&weak, &shared, &driver, &entry, b"ok", WriteGate::default());
        assert!(matches!(valid, InlineWrite::Written));
        let raw = log.lock().unwrap().written.clone();
        let hdr = SmpHeader::decode(raw[..SMP_HEADER_SIZE].try_into().unwrap()).unwrap();
        assert_eq!(hdr, SmpHeader::data(0, 2, 1, 4).unwrap());
        assert_eq!(&raw[SMP_HEADER_SIZE..], b"ok");
    }

    #[tokio::test]
    async fn read_inline_returns_incomplete_without_marking_caught_up_on_partial_frame() {
        let fin = encode_frame(SmpHeader::fin(0, 0, 4), &[]);
        let (mut stream, _) = MockStream::new(false);
        stream.reads.push_back(ReadStep::Bytes(fin[..8].to_vec()));
        stream.reads.push_back(ReadStep::Pending);
        stream.reads.push_back(ReadStep::Bytes(fin[8..].to_vec()));
        stream.reads.push_back(ReadStep::Pending);

        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let entry = open_session(&shared);
        let epoch = shared.request_catch_up();
        let weak = Arc::downgrade(&cell);
        let driver = Waker::from(Arc::clone(&shared));

        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, None, &mut budget),
            InlineRead::Incomplete
        );
        assert!(!shared.caught_up_to(epoch));
        assert_eq!(cell.try_lock_io().unwrap().rx().len(), 8);
        assert_eq!(
            entry.core.lock().unwrap().state(),
            SmpSessionState::Established
        );

        // Once the second half arrives and drains rx cleanly, WouldBlock marks caught_up.
        let mut budget = MAX_INLINE_FRAMES;
        assert_eq!(
            read_inline(&weak, &shared, &driver, None, &mut budget),
            InlineRead::WouldBlock
        );
        assert!(shared.caught_up_to(epoch));
        assert!(cell.try_lock_io().unwrap().rx().is_empty());
        assert_eq!(
            entry.core.lock().unwrap().state(),
            SmpSessionState::FinReceived
        );
    }

    #[test]
    fn write_inline_and_ack_recheck_is_dead_under_core_lock_after_contention() {
        // 1. write_inline: abort, retire, mark_dead, or cancel arriving while blocked on
        // entry.core.lock() must return NotNow with zero wire bytes and zero
        // reserved sends.
        for kind in ["abort", "retire", "mark_dead", "cancel"] {
            let (stream, log) = MockStream::new(false);
            let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
            let shared = Arc::new(SmpShared::new());
            let entry = open_session(&shared);
            entry.core.lock().unwrap().stamp_syn();
            let weak = Arc::downgrade(&cell);
            let driver = Waker::from(Arc::clone(&shared));
            let cancel = Arc::new(CancelHandle::new());

            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
            let lock_holder = std::thread::spawn({
                let entry = Arc::clone(&entry);
                move || {
                    let _core_guard = entry.core.lock().unwrap();
                    locked_tx.send(()).unwrap();
                    unlock_rx.recv().unwrap();
                }
            });
            locked_rx.recv().unwrap();

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn({
                let weak = weak.clone();
                let shared = Arc::clone(&shared);
                let driver = driver.clone();
                let entry = Arc::clone(&entry);
                let cancel = Arc::clone(&cancel);
                move || {
                    set_before_write_inline_core_lock(move || {
                        entered_tx.send(()).unwrap();
                    });
                    write_inline(
                        &weak,
                        &shared,
                        &driver,
                        &entry,
                        b"after-abort",
                        WriteGate {
                            cancel: Some(cancel.as_ref()),
                            ..WriteGate::default()
                        },
                    )
                }
            });

            entered_rx.recv().unwrap();
            match kind {
                "abort" => shared.request_abort(),
                "retire" => shared.request_retire(),
                "mark_dead" => {
                    shared.mark_dead(FatalSmpError::Closed("transport died".to_string()))
                }
                "cancel" => cancel.cancel(),
                _ => unreachable!(),
            }
            unlock_tx.send(()).unwrap();
            lock_holder.join().unwrap();

            let outcome = worker.join().unwrap();
            assert!(
                matches!(outcome, InlineWrite::NotNow),
                "{kind}: interruption during core-lock contention must return NotNow, not transmit DATA"
            );
            {
                let log = log.lock().unwrap();
                assert_eq!(log.write_calls, 0, "{kind}");
                assert!(log.written.is_empty(), "{kind}");
            }
            assert_eq!(entry.core.lock().unwrap().reserved_sends(), 0, "{kind}");
        }

        // 2. write_ack_inline: abort arriving while blocked on entry.core.lock()
        // must return false with zero wire bytes written.
        let (ack_stream, ack_log) = MockStream::new(false);
        let ack_cell = Arc::new(SmpReadCell::new(Box::new(ack_stream)));
        let ack_shared = Arc::new(SmpShared::new());
        let ack_entry = open_session(&ack_shared);
        {
            let mut core = ack_entry.core.lock().unwrap();
            core.on_recv_data(&SmpHeader::data(0, 1, 1, 4).unwrap(), b"a")
                .unwrap();
            let _ = core.consume_recv_packet(Instant::now).unwrap();
        }
        let ack_weak = Arc::downgrade(&ack_cell);
        let ack_driver = Waker::from(Arc::clone(&ack_shared));

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
        let ack_holder = std::thread::spawn({
            let ack_entry = Arc::clone(&ack_entry);
            move || {
                let _core_guard = ack_entry.core.lock().unwrap();
                locked_tx.send(()).unwrap();
                unlock_rx.recv().unwrap();
            }
        });
        locked_rx.recv().unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let ack_worker = std::thread::spawn({
            let ack_weak = ack_weak.clone();
            let ack_shared = Arc::clone(&ack_shared);
            let ack_driver = ack_driver.clone();
            let ack_entry = Arc::clone(&ack_entry);
            move || {
                set_before_write_ack_inline_core_lock(move || {
                    entered_tx.send(()).unwrap();
                });
                write_ack_inline(&ack_weak, &ack_shared, &ack_driver, &ack_entry)
            }
        });

        entered_rx.recv().unwrap();
        ack_shared.request_abort();
        unlock_tx.send(()).unwrap();
        ack_holder.join().unwrap();

        assert!(
            !ack_worker.join().unwrap(),
            "abort during core-lock contention must prevent inline ACK write"
        );
        {
            let log = ack_log.lock().unwrap();
            assert_eq!(log.write_calls, 0);
            assert!(log.written.is_empty());
        }
    }

    #[test]
    fn probe_rx_holds_payload_for_wakes_driver_via_release_notice_and_defers_on_task_wanted() {
        struct CountWaker(AtomicUsize);
        impl Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let (stream, _) = MockStream::new(false);
        let cell = Arc::new(SmpReadCell::new(Box::new(stream)));
        let shared = Arc::new(SmpShared::new());
        let counter = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let cx = Context::from_waker(&waker);
        let _ = shared.poll_abort_requested(&cx);

        // 1. While `probe_rx_holds_payload_for` holds the cell, driver contention
        // (`lock_for_driver()`) fails both try-locks and sets `task_wanted = true`.
        // Dropping `InlineIo` must unlock FIRST and wake the driver via `ReleaseNotice`.
        let cell_for_hook = Arc::clone(&cell);
        set_before_probe_rx_unlock(move || {
            assert!(
                cell_for_hook.lock_for_driver().is_none(),
                "driver must see contended cell and set task_wanted"
            );
            assert!(cell_for_hook.is_task_wanted());
        });
        let weak = Arc::downgrade(&cell);
        assert_eq!(probe_rx_holds_payload_for(&weak, &shared, 0), Some(false));
        assert!(
            counter.0.load(Ordering::SeqCst) >= 1,
            "ReleaseNotice must wake SmpDriver once probe unlocks"
        );
        // Driver can immediately acquire the cell now with no follow-up command.
        assert!(cell.lock_for_driver().is_some());
        assert!(!cell.is_task_wanted());

        // 2. When `task_wanted` is already set, `probe_rx_holds_payload_for`
        // defers to the driver (`lock_for_inline` -> `None`) rather than starving it.
        cell.set_task_wanted(true);
        assert_eq!(probe_rx_holds_payload_for(&weak, &shared, 0), None);
    }
}
