// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Lifecycle, environment, transaction, prepared-statement, and session-cache
//! state machines shared across a physical MARS connection.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::connection::tds_client::{StatementId, TdsClient};
use crate::connection::transport::network_transport::NetworkTransport;
use crate::connection::transport::smp::shared::TrackedSendHandle;
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};
use crate::handler::handler_factory::NegotiatedSettings;
use crate::message::messages::ResetConnectionMode;
use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
use crate::security::query_metadata_cache::QueryMetadataCache;
use crate::token::tokens::{EnvChangeTokenSubType, SqlCollation};

use super::MarsConnection;

/// Spawns `task` into `set` after dropping tasks that already finished. Only
/// graceful shutdown joins the set, so without this a long-lived connection
/// would retain one entry per dirty-drop settlement.
pub(super) fn spawn_reaping_finished(
    set: &mut JoinSet<()>,
    task: impl Future<Output = ()> + Send + 'static,
    runtime: &tokio::runtime::Handle,
) {
    while set.try_join_next().is_some() {}
    set.spawn_on(task, runtime);
}

/// `RESETCONNECTION` handshake phase within [`ConnectionLifecycleState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetPhase {
    Idle,
    Armed(ResetConnectionMode),
    InFlight(ResetConnectionMode),
}

/// Unified connection lifecycle state machine coordinating admission, liveness,
/// `checkout_generation`, `RESETCONNECTION`, and idle `SessionRecovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionLifecycleState {
    Live {
        /// Active user requests PLUS in-flight dirty-drop cleanup tasks.
        active_requests: u32,
        reset: ResetPhase,
        generation: u64,
    },
    /// Entered ONLY when a physical failure occurs while `active_requests == 0`,
    /// no transaction is active, no reset is in flight, and session recovery is
    /// eligible. A reset of this state is satisfied by the recovery login.
    BrokenIdle { generation: u64 },
    /// Single caller rebuilding physical transport under `reconnect_mutex`.
    Recovering { generation: u64 },
    /// Terminal state: physical failure during active work/txn, fatal server error,
    /// failed/abandoned reset, ambiguous txn state, or explicit `close_connection`.
    BrokenUnrecoverable,
}

impl ConnectionLifecycleState {
    /// The checkout generation, or 0 once the connection is unrecoverable.
    pub(super) fn generation(&self) -> u64 {
        match *self {
            Self::Live { generation, .. }
            | Self::BrokenIdle { generation }
            | Self::Recovering { generation } => generation,
            Self::BrokenUnrecoverable => 0,
        }
    }
}

/// [`ConnectionLifecycleState`] behind a mutex, with its generation mirrored in an
/// atomic so per-row generation checks and liveness reads never take the lock.
pub(crate) struct Lifecycle {
    state: Mutex<ConnectionLifecycleState>,
    /// Republished by every [`LifecycleGuard`] drop while the lock is still held.
    generation: AtomicU64,
    /// Requests admitted so far. Read and written only while the lock is held,
    /// so an environment change is judged entirely before or after any
    /// admission (see [`RequestInterval`]).
    admissions: AtomicU64,
    #[cfg(test)]
    lock_count: AtomicU64,
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

impl Lifecycle {
    pub(super) fn new(state: ConnectionLifecycleState) -> Self {
        Self {
            generation: AtomicU64::new(state.generation()),
            state: Mutex::new(state),
            admissions: AtomicU64::new(0),
            #[cfg(test)]
            lock_count: AtomicU64::new(0),
            #[cfg(test)]
            waiting: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) fn lock(&self) -> LifecycleGuard<'_> {
        #[cfg(test)]
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            self.lock_count.fetch_add(1, Ordering::Relaxed);
        }
        LifecycleGuard {
            state,
            generation: &self.generation,
        }
    }

    #[cfg(test)]
    pub(super) fn lock_count_for_test(&self) -> u64 {
        self.lock_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn waiting_count_for_test(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn try_lock_state_is_contended(&self) -> bool {
        self.state.try_lock().is_err()
    }

    /// The generation as of the last released lock; 0 once unrecoverable.
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Stamps the admission interval of a request just counted in
    /// `active_requests`. Caller must hold the lifecycle lock.
    pub(super) fn next_interval(&self, active_requests: u32) -> RequestInterval {
        RequestInterval {
            admission: self
                .admissions
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1),
            others_running: active_requests > 1,
        }
    }

    /// Whether another request's interval overlaps the one `interval` describes,
    /// so that an environment change it made may have raced that request. A change
    /// without an interval is assumed raced. Called with the lock held.
    pub(super) fn overlapped(&self, interval: Option<RequestInterval>) -> bool {
        interval.is_none_or(|interval| {
            interval.others_running || self.admissions.load(Ordering::Relaxed) != interval.admission
        })
    }

    /// [`Self::overlapped`], taking the lock.
    pub(crate) fn overlapped_now(&self, interval: Option<RequestInterval>) -> bool {
        let _lc = self.lock();
        self.overlapped(interval)
    }

    /// Whether the calling admitted session is the only active request on the
    /// live connection (`active_requests == 1`, counting only itself).
    pub(crate) fn only_this_request_active(&self) -> bool {
        matches!(
            *self.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 1,
                ..
            }
        )
    }
}

/// When a request ran, from its admission to the end of its response, relative
/// to the connection's other requests.
///
/// SQL Server copies a request's whole environment back to the connection when
/// it ends (see [`SharedEnvState`]). A request that overlaps no other one starts
/// on the server after every earlier request ended and ends before any later one
/// starts, so its copy is the environment the client last published and its
/// changes are final. Once requests overlap, the server's order is unknown.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RequestInterval {
    /// Its number among the connection's admissions.
    admission: u64,
    /// Another request was running when it was admitted.
    others_running: bool,
}

impl RequestInterval {
    /// No other request was running when this one was admitted: nothing that
    /// started before it can still copy an older environment back.
    pub(crate) fn admitted_alone(self) -> bool {
        !self.others_running
    }
}

pub(crate) struct LifecycleGuard<'a> {
    state: std::sync::MutexGuard<'a, ConnectionLifecycleState>,
    generation: &'a AtomicU64,
}

impl std::ops::Deref for LifecycleGuard<'_> {
    type Target = ConnectionLifecycleState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for LifecycleGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl LifecycleGuard<'_> {
    /// Transitions to `BrokenUnrecoverable` and immediately publishes terminal
    /// `generation = 0` with `Release` ordering so lock-free observers
    /// (`MarsConnection::is_dead()`) observe retirement before any subsequent
    /// `Done` exposure or `session_cache` lock wait (`Round-22 #2`).
    pub(super) fn publish_unrecoverable(&mut self) {
        *self.state = ConnectionLifecycleState::BrokenUnrecoverable;
        self.generation.store(0, Ordering::Release);
    }
}

impl Drop for LifecycleGuard<'_> {
    fn drop(&mut self) {
        // Runs before the `state` field releases the mutex.
        self.generation
            .store(self.state.generation(), Ordering::Release);
    }
}

/// RAII token for one active request or dirty-drop cleanup task.
///
/// Decrements `active_requests` on drop and wakes `idle_notify` at 0. Callers
/// must check in or drop any dirty session before dropping this token so
/// retirement is marked before `active_requests` reaches 0.
pub(crate) struct ActiveRequestToken {
    mars: Arc<MarsConnection>,
    interval: RequestInterval,
}

impl std::fmt::Debug for ActiveRequestToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveRequestToken").finish()
    }
}

impl ActiveRequestToken {
    /// Called with the lifecycle lock held right after incrementing `active_requests`.
    pub(super) fn admitted(mars: &Arc<MarsConnection>, active_requests: u32) -> Self {
        Self {
            mars: Arc::clone(mars),
            interval: mars.lifecycle.next_interval(active_requests),
        }
    }

    pub(crate) fn interval(&self) -> RequestInterval {
        self.interval
    }
}

impl Drop for ActiveRequestToken {
    fn drop(&mut self) {
        let (became_idle, retired, detached) = {
            let mut lc = self.mars.lifecycle.lock();
            match &mut *lc {
                ConnectionLifecycleState::Live {
                    active_requests, ..
                } => {
                    if self.mars.multiplexer_is_dead_locked() {
                        // Physical failure already occurred while this request
                        // was active (deferred failure hook still pending):
                        // transition directly to `BrokenUnrecoverable` so
                        // decrementing `active_requests` to 0 cannot allow the
                        // delayed hook to publish `BrokenIdle`.
                        lc.publish_unrecoverable();
                        let detached = self.mars.clear_session_cache_locked();
                        (true, true, detached)
                    } else {
                        *active_requests = active_requests.saturating_sub(1);
                        (*active_requests == 0, false, Vec::new())
                    }
                }
                _ => (false, false, Vec::new()),
            }
        };
        drop(detached);
        if became_idle {
            self.mars.idle_notify.notify_waiters();
        }
        if retired {
            self.mars.reset_notify.notify_waiters();
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DisposalStage {
    #[default]
    Open,
    InProgress,
    Done,
}

#[derive(Debug, Default)]
struct DispositionPhase {
    disposal: DisposalStage,
    invalidation: DisposalStage,
    deferred_rearm: Option<ResetConnectionMode>,
    /// `(enqueued_payload_epoch, dequeued_payload_epoch)` reconciled when
    /// child disposal finished cleanly or via non-fatal invalidation (`Done`),
    /// distinguishing already-reconciled non-fatal class-16 bytes (`#7`) from
    /// newly arrived post-disposal/post-cache bytes (`#5115587153`).
    reconciled_epochs: Option<(u64, u64)>,
    /// Exact epochs of a cached entry that was already nonfatally scanned,
    /// invalidated, and temporarily returned to `session_cache` via
    /// `push_fenced_redefer` across a second empty-cell hold (`Round-24 #1`).
    /// Only when `Some` may a clean verifier retry discard that entry (and only
    /// after revalidating RX and unchanged epochs).
    redefer_evict_epochs: Option<(u64, u64)>,
    /// True while an asynchronous `SmpReadCell::verify_rx_or_defer` check is
    /// still outstanding for this checkout (including when child disposal
    /// finished BEFORE `ResetCarrierGuard::drop` while the cell was busy,
    /// `#10`), keeping `ResetCarrierGuard::drop` fenced until the verifier runs.
    rx_verification_pending: bool,
    /// Monotonic token incremented whenever a verifier is registered OR
    /// superseded by `with_finish_disposal` (`Round-20 #6`), ensuring at most
    /// one active owner has release/retire authority and stale pre-disposal
    /// callbacks can never abort a reconciled class-16 session or live sibling.
    rx_verifier_gen: u64,
    /// Monotonic counter bumped on every `feed_inbound_chunk`, `sync_fatal_scanner`,
    /// and `mark_fatal_inbound` update under `phase`, so `with_rearm_allowed`
    /// detects any late mirror/re-arm advance made by the child between
    /// `inspect_queue_and_epoch` and `lifecycle` acquisition.
    scanner_sync_gen: u64,
    /// Incremental scanner across dequeued SMP chunks so a `DONE_SRVERROR`
    /// split across two `DATA` frames (e.g. header split at byte 4 or split
    /// `DONE` token) is detected even when chunks are partially or fully
    /// dequeued before reverse `ResetCarrierGuard::drop`.
    fatal_scanner: crate::connection::transport::network_transport::UnframedTdsServerErrorScanner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CarrierDropAction {
    /// Child disposal has not started; `ResetCarrierGuard::drop` runs the
    /// reverse-drop dirty/fatal check before releasing `ResetPhase::InFlight`.
    CheckReverseDrop,
    /// Child disposal is currently `InProgress` on another thread; barrier
    /// release has been handed off to `finish_disposal` so `InFlight` stays
    /// held until invalidation/retirement completes.
    DeferredToDisposal,
    /// Child disposal has already completed; `ResetCarrierGuard::drop` may
    /// safely release `InFlight -> Armed` if the connection is still `Live`.
    DisposalFinished,
}

#[cfg(test)]
type PauseHook = Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>;

/// Shared once-only per-checkout disposition state between a child
/// [`TdsClient`], its [`ResetCarrierGuard`], and its `[MC-SMP]` transport.
///
/// Guarantees that across `settle_carrier_guard`, reverse-order
/// `ResetCarrierGuard::drop`, concurrent disposal + guard drop,
/// `checkin_client`, and `TdsClient::drop`:
/// - `dispose_classified_client` runs at most once, distinguishing `InProgress`
///   from `Done` so a concurrent `ResetCarrierGuard::drop` hands off
///   `InFlight -> Armed` release atomically under `lifecycle -> phase` instead
///   of waking siblings before invalidation;
/// - `invalidate_skipped_response()` runs at most once per checkout;
/// - pre-enqueue/dequeued dirty and fatal inbound data are visible on reverse drop.
#[derive(Debug, Default)]
pub(crate) struct MarsClientDisposition {
    /// Strictly a leaf mutex: never held while calling `MarsConnection` methods
    /// or acquiring any other lock.
    phase: Mutex<DispositionPhase>,
    dirty_inbound: AtomicBool,
    fatal_inbound: AtomicBool,
    /// Last `SmpSessionCore::recv_payload_epoch` mirrored into `phase.fatal_scanner`
    /// (initialized at carrier attachment and updated under `phase` inside
    /// `feed_inbound_chunk`). Comparing this against an atomic `(epoch, queue)`
    /// snapshot under `entry.core` detects any non-empty chunk currently
    /// in-flight between dequeue and mirror during reverse `ResetCarrierGuard::drop`.
    synced_dequeue_epoch: AtomicU64,
    #[cfg(test)]
    pause_in_disposal: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_open_in_guard: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_claim_invalidation: Mutex<PauseHook>,
    #[cfg(test)]
    pause_before_rearm_lifecycle: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_rearm_phase_check: Mutex<PauseHook>,
    #[cfg(test)]
    pause_between_rearm_tiers: Mutex<PauseHook>,
    #[cfg(test)]
    pause_before_mirror: Mutex<PauseHook>,
    #[cfg(test)]
    pause_before_defer: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_classify: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_finisher_scan: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_pre_epochs_in_guard: Mutex<PauseHook>,
    #[cfg(test)]
    pause_after_guard_queue_scan: Mutex<PauseHook>,
    #[cfg(test)]
    panic_in_disposal: AtomicBool,
}

impl MarsClientDisposition {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_disposed(&self) -> bool {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .disposal
            != DisposalStage::Open
    }

    pub(crate) fn claim_disposal(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if phase.disposal == DisposalStage::Open {
            phase.disposal = DisposalStage::InProgress;
            true
        } else {
            false
        }
    }

    pub(crate) fn finish_disposal(&self) -> Option<ResetConnectionMode> {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.disposal = DisposalStage::Done;
        if phase.invalidation == DisposalStage::InProgress {
            None
        } else {
            phase.deferred_rearm.take()
        }
    }

    pub(super) fn reconciled_epochs(&self) -> Option<(u64, u64)> {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reconciled_epochs
    }

    /// Marks `disposal = Done`, records `reconciled_epochs`, revokes any
    /// earlier pre-disposal deferred RX verifier (`Round-20 #6`), and while
    /// keeping `phase` held (caller holds `lifecycle` — strict `lifecycle ->
    /// phase` order), runs `on_rearm` if a deferred carrier re-arm is ready.
    pub(super) fn with_finish_disposal(
        &self,
        reconciled_epochs: Option<(u64, u64)>,
        on_rearm: impl FnOnce(ResetConnectionMode),
    ) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.disposal = DisposalStage::Done;
        phase.rx_verification_pending = false;
        phase.redefer_evict_epochs = None;
        phase.rx_verifier_gen = phase.rx_verifier_gen.wrapping_add(1);
        if let Some(ep) = reconciled_epochs {
            phase.reconciled_epochs = Some(ep);
        }
        if phase.invalidation != DisposalStage::InProgress
            && let Some(mode) = phase.deferred_rearm.take()
        {
            on_rearm(mode);
            true
        } else {
            false
        }
    }

    /// Marks `disposal = Done`, records `reconciled_epochs`, and sets
    /// `rx_verification_pending = true` with a fresh `rx_verifier_gen` token so
    /// ANY subsequent or already-deferred `ResetCarrierGuard::drop` stays
    /// fenced until THIS exact registered verifier resolves (`#9`, `#10`, `Round-20 #6`).
    pub(super) fn finish_disposal_deferring_rx(
        &self,
        reconciled_epochs: Option<(u64, u64)>,
    ) -> (Option<ResetConnectionMode>, u64) {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.disposal = DisposalStage::Done;
        if let Some(ep) = reconciled_epochs {
            phase.reconciled_epochs = Some(ep);
        }
        phase.rx_verification_pending = true;
        phase.rx_verifier_gen = phase.rx_verifier_gen.wrapping_add(1);
        let verifier_gen = phase.rx_verifier_gen;
        let mode = if phase.invalidation != DisposalStage::InProgress {
            phase.deferred_rearm
        } else {
            None
        };
        (mode, verifier_gen)
    }

    pub(super) fn is_active_rx_verifier(&self, expected_gen: u64) -> bool {
        let phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.rx_verification_pending && phase.rx_verifier_gen == expected_gen
    }

    pub(super) fn has_pending_rx_verification(&self) -> bool {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rx_verification_pending
    }

    /// Atomically revokes the active RX verifier token if `expected_gen` is
    /// still current; returns `false` if already superseded by `with_finish_disposal`
    /// or a newer verifier (`Round-20 #6`).
    pub(super) fn clear_rx_verification_if_active(&self, expected_gen: u64) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if phase.rx_verification_pending && phase.rx_verifier_gen == expected_gen {
            phase.rx_verification_pending = false;
            phase.redefer_evict_epochs = None;
            phase.rx_verifier_gen = phase.rx_verifier_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Updates `phase.reconciled_epochs` monotonically and marks the entry as
    /// already invalidated for eviction once the post-scan second empty-cell
    /// hold drops (`Round-23 #3`, `Round-24 #1`).
    pub(super) fn record_redefer_evict_epochs(&self, exact_epochs: (u64, u64)) {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.reconciled_epochs = Some(match phase.reconciled_epochs {
            Some(prev) => (prev.0.max(exact_epochs.0), prev.1.max(exact_epochs.1)),
            None => exact_epochs,
        });
        phase.redefer_evict_epochs = Some(exact_epochs);
    }

    pub(super) fn redefer_evict_epochs(&self) -> Option<(u64, u64)> {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .redefer_evict_epochs
    }

    /// Called when a deferred `SmpReadCell` RX check resolves `dirty == false`
    /// or reconciles a cached nonfatal payload (`#9`, `#10`, `Round-20 #6`,
    /// `Round-23 #1`): checks ownership of `expected_gen`, clears
    /// `rx_verification_pending` and publishes `reconciled_epochs` atomically
    /// under `lifecycle -> phase`, and releases any matching `deferred_rearm`
    /// if no fatal error or active disposal / invalidation took over meanwhile.
    pub(super) fn complete_deferred_rx_rearm(
        &self,
        expected_gen: u64,
        mode: Option<ResetConnectionMode>,
        reconciled_epochs: Option<(u64, u64)>,
        on_rearm: impl FnOnce(ResetConnectionMode),
    ) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if !phase.rx_verification_pending || phase.rx_verifier_gen != expected_gen {
            return false;
        }
        phase.rx_verification_pending = false;
        phase.redefer_evict_epochs = None;
        phase.rx_verifier_gen = phase.rx_verifier_gen.wrapping_add(1);
        if let Some(ep) = reconciled_epochs {
            phase.reconciled_epochs = Some(match phase.reconciled_epochs {
                Some(prev) => (prev.0.max(ep.0), prev.1.max(ep.1)),
                None => ep,
            });
        }
        if self.fatal_inbound.load(Ordering::Acquire)
            || phase.fatal_scanner.found
            || phase.disposal == DisposalStage::InProgress
            || phase.invalidation == DisposalStage::InProgress
        {
            return false;
        }
        let matching = match (mode, phase.deferred_rearm) {
            (Some(expected), Some(actual)) if expected == actual => Some(actual),
            (None, Some(actual)) => Some(actual),
            _ => None,
        };
        if let Some(m) = matching {
            phase.deferred_rearm = None;
            on_rearm(m);
            true
        } else {
            false
        }
    }

    /// Returns `true` when child disposal is already `Done` so a `dirty == true`
    /// deferred RX resolution must retire directly (nobody else will inspect).
    pub(super) fn disposal_is_done(&self) -> bool {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .disposal
            == DisposalStage::Done
    }

    pub(crate) fn claim_invalidation(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if phase.invalidation == DisposalStage::Open {
            phase.invalidation = DisposalStage::InProgress;
            true
        } else {
            false
        }
    }

    pub(crate) fn finish_invalidation(&self) -> Option<ResetConnectionMode> {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.invalidation = DisposalStage::Done;
        if phase.disposal == DisposalStage::InProgress || phase.rx_verification_pending {
            None
        } else {
            phase.deferred_rearm.take()
        }
    }

    /// Marks `invalidation = Done` and, while keeping `phase` held (caller
    /// holds `lifecycle` — strict `lifecycle -> phase` order), runs `on_rearm`
    /// if a deferred carrier re-arm is ready to release (keeping it fenced while
    /// disposal is `InProgress` OR `rx_verification_pending` is set, `#5116323065`).
    pub(super) fn with_finish_invalidation(
        &self,
        on_rearm: impl FnOnce(ResetConnectionMode),
    ) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.invalidation = DisposalStage::Done;
        if phase.disposal != DisposalStage::InProgress
            && !phase.rx_verification_pending
            && let Some(mode) = phase.deferred_rearm.take()
        {
            on_rearm(mode);
            true
        } else {
            false
        }
    }

    /// Atomically decides whether `ResetCarrierGuard::drop` may release
    /// `ResetPhase::InFlight -> Armed(mode)` now and runs `on_allowed(must_retire)`
    /// *while keeping `phase` locked* (caller holds `lifecycle` — strict
    /// `lifecycle -> phase` order), so no concurrent `claim_disposal`,
    /// `claim_invalidation`, late outbound reset commitment, late inbound
    /// `DATA` enqueue/pre-mirror dequeue, or late fatal mirror can slip between
    /// the check and the `Armed` write:
    /// - Calls `seal_carrier()` FIRST: if an unacknowledged outbound send won
    ///   `CARRIER_OPEN -> CARRIER_DISPATCHED`, calls `on_allowed(true)` so the
    ///   caller retires to `BrokenUnrecoverable` under `lifecycle`.
    /// - If `fatal_inbound` or `fatal_scanner.found` is set, calls `on_allowed(true)`.
    /// - If `disposal` or `invalidation` is `InProgress`, or if `disposal == Open`
    ///   and either `scanner_sync_gen` OR the session's lock-free
    ///   `(enqueued_payload_epoch, dequeued_payload_epoch)` advanced since the
    ///   snapshot, hands off `mode` in `deferred_rearm` and returns `false`.
    pub(super) fn with_rearm_allowed(
        &self,
        mode: ResetConnectionMode,
        observed_sync_gen: Option<u64>,
        session_epochs: Option<(&crate::connection::transport::smp::SmpSession, (u64, u64))>,
        seal_carrier: impl FnOnce() -> bool,
        on_allowed: impl FnOnce(bool) -> bool,
    ) -> (bool, Option<(u64, u64)>) {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if !seal_carrier() {
            return (on_allowed(true), phase.reconciled_epochs);
        }
        if self.fatal_inbound.load(Ordering::Acquire) || phase.fatal_scanner.found {
            return (on_allowed(true), phase.reconciled_epochs);
        }
        let late_payload =
            session_epochs.is_some_and(|(session, observed)| session.payload_epochs() != observed);
        if phase.disposal == DisposalStage::InProgress
            || phase.invalidation == DisposalStage::InProgress
            || phase.rx_verification_pending
            || (phase.disposal == DisposalStage::Open
                && (observed_sync_gen.is_some_and(|g| phase.scanner_sync_gen != g) || late_payload))
        {
            phase.deferred_rearm = Some(mode);
            (false, phase.reconciled_epochs)
        } else {
            #[cfg(test)]
            self.maybe_pause_after_rearm_phase_check_for_test();
            // Revalidate after any pause/preemption before committing `Armed`:
            // if fatal data mirrored or `payload_epochs()` advanced meanwhile,
            // retire or defer instead of publishing `Armed`.
            if self.fatal_inbound.load(Ordering::Acquire) || phase.fatal_scanner.found {
                return (on_allowed(true), phase.reconciled_epochs);
            }
            let late_after_pause = session_epochs
                .is_some_and(|(session, observed)| session.payload_epochs() != observed);
            if phase.disposal == DisposalStage::Open && late_after_pause {
                phase.deferred_rearm = Some(mode);
                return (false, phase.reconciled_epochs);
            }
            (on_allowed(false), phase.reconciled_epochs)
        }
    }

    /// Called under `lifecycle` (after `phase` dropped and `SmpReadCell` /
    /// `entry.core` detected late inbound payload or contended RX) to either
    /// report fatal (`Some((true, 0, _))`), defer `mode` (`Some((false, vgen, was_done))`)
    /// when child disposal has not yet finished (or when `allow_when_done` is
    /// true for a transient busy-cell or non-prefix late-epoch deferral), or
    /// return `None` if disposal already finished with confirmed prefix bytes.
    /// Sets `rx_verification_pending` ONLY when `arm_verifier_while_open` is
    /// true OR `phase.disposal == DisposalStage::Done` (`Round-28 #3`).
    pub(super) fn rollback_rearm_to_deferred(
        &self,
        mode: ResetConnectionMode,
        allow_when_done: bool,
        arm_verifier_while_open: bool,
    ) -> Option<(bool, u64, bool)> {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if self.fatal_inbound.load(Ordering::Acquire) || phase.fatal_scanner.found {
            return Some((true, 0, phase.disposal == DisposalStage::Done));
        }
        let was_done = phase.disposal == DisposalStage::Done;
        if !was_done || allow_when_done {
            phase.deferred_rearm = Some(mode);
            let verifier_gen = if arm_verifier_while_open || (allow_when_done && was_done) {
                phase.rx_verification_pending = true;
                phase.rx_verifier_gen = phase.rx_verifier_gen.wrapping_add(1);
                phase.rx_verifier_gen
            } else {
                0
            };
            Some((false, verifier_gen, was_done))
        } else {
            None
        }
    }

    pub(super) fn on_carrier_guard_drop(&self, mode: ResetConnectionMode) -> CarrierDropAction {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if phase.disposal == DisposalStage::InProgress
            || phase.invalidation == DisposalStage::InProgress
            || phase.rx_verification_pending
        {
            phase.deferred_rearm = Some(mode);
            return CarrierDropAction::DeferredToDisposal;
        }
        match phase.disposal {
            DisposalStage::Open => CarrierDropAction::CheckReverseDrop,
            DisposalStage::Done => CarrierDropAction::DisposalFinished,
            DisposalStage::InProgress => unreachable!("handled above"),
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_in_disposal_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_in_disposal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_finisher_scan_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_finisher_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_finisher_scan_for_test(&self) {
        let hook = self
            .pause_after_finisher_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv_timeout(Duration::from_secs(5));
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_classify_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_classify
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_classify_for_test(&self) {
        let hook = self
            .pause_after_classify
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv_timeout(Duration::from_secs(5));
        }
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_in_disposal_for_test(&self) {
        let hook = self
            .pause_in_disposal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_open_in_guard_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_open_in_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_pre_epochs_in_guard_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_pre_epochs_in_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_pre_epochs_in_guard_for_test(&self) {
        let hook = self
            .pause_after_pre_epochs_in_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_guard_queue_scan_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_guard_queue_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_guard_queue_scan_for_test(&self) {
        let hook = self
            .pause_after_guard_queue_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_open_in_guard_for_test(&self) {
        let hook = self
            .pause_after_open_in_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_claim_invalidation_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_claim_invalidation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_claim_invalidation_for_test(&self) {
        let hook = self
            .pause_after_claim_invalidation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_before_rearm_lifecycle_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_before_rearm_lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_before_rearm_lifecycle_for_test(&self) {
        let hook = self
            .pause_before_rearm_lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_after_rearm_phase_check_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_after_rearm_phase_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_after_rearm_phase_check_for_test(&self) {
        let hook = self
            .pause_after_rearm_phase_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    /// Non-blocking attempt to acquire `phase` and claim `disposal = InProgress`.
    /// Returns `false` if `phase` is currently locked by another thread or if
    /// disposal was already claimed.
    #[cfg(test)]
    pub(crate) fn try_claim_disposal_nonblocking_for_test(&self) -> bool {
        let Ok(mut phase) = self.phase.try_lock() else {
            return false;
        };
        if phase.disposal == DisposalStage::Open {
            phase.disposal = DisposalStage::InProgress;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_panic_in_disposal_for_test(&self) {
        self.panic_in_disposal.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn maybe_panic_in_disposal_for_test(&self) {
        if self.panic_in_disposal.swap(false, Ordering::AcqRel) {
            panic!("injected unwind mid-disposal");
        }
    }

    pub(super) fn defer_rearm_until_disposal(&self, mode: ResetConnectionMode) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if phase.disposal != DisposalStage::Done {
            phase.deferred_rearm = Some(mode);
            true
        } else {
            false
        }
    }

    pub(crate) fn set_initial_dequeue_epoch(&self, epoch: u64) {
        let _phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        self.synced_dequeue_epoch.store(epoch, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_between_rearm_tiers_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_between_rearm_tiers
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_between_rearm_tiers_for_test(&self) {
        let hook = self
            .pause_between_rearm_tiers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv_timeout(Duration::from_secs(5));
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_before_mirror_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_before_mirror
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_before_mirror_for_test(&self) {
        let hook = self
            .pause_before_mirror
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_pause_before_defer_for_test(
        &self,
        entered: std::sync::mpsc::Sender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    ) {
        *self
            .pause_before_defer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((entered, resume));
    }

    #[cfg(test)]
    pub(crate) fn maybe_pause_before_defer_for_test(&self) {
        let hook = self
            .pause_before_defer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((entered, resume)) = hook {
            let _ = entered.send(());
            let _ = resume.recv();
        }
    }

    pub(crate) fn feed_inbound_chunk(&self, bytes: &[u8], recv_epoch: u64) {
        self.dirty_inbound.store(true, Ordering::Release);
        let found = {
            let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
            phase.fatal_scanner.feed(bytes);
            phase.scanner_sync_gen = phase.scanner_sync_gen.wrapping_add(1);
            self.synced_dequeue_epoch
                .store(recv_epoch, Ordering::Release);
            phase.fatal_scanner.found
        };
        if found {
            self.fatal_inbound.store(true, Ordering::Release);
        }
    }

    /// Atomically compares `synced_dequeue_epoch` against `session`'s
    /// `(recv_payload_epoch, recv_queue)` snapshot under `entry.core`:
    /// - Returns `(in_flight_dequeue, has_queued_bytes, fatal, scanner_sync_gen)`:
    ///   when `in_flight_dequeue` is `true`, a non-empty chunk was dequeued by
    ///   the child and has not yet finished mirroring into `phase.fatal_scanner`,
    ///   so reverse-order `ResetCarrierGuard::drop` defers re-arm to child
    ///   disposal rather than waking siblings ahead of fatal inspection.
    pub(super) fn inspect_queue_and_epoch(
        &self,
        session: Option<&crate::connection::transport::smp::SmpSession>,
    ) -> (bool, bool, bool, u64) {
        let (in_flight, has_queued, fatal, sync_gen, _) =
            self.inspect_queue_and_exact_epochs(session);
        (in_flight, has_queued, fatal, sync_gen)
    }

    /// As [`Self::inspect_queue_and_epoch`], also returning the exact
    /// synchronized `(enqueued_payload_epoch, dequeued_payload_epoch)` snapshot
    /// observed under the same `entry.core` lock as the queue scan (`#2`).
    pub(crate) fn inspect_queue_and_exact_epochs(
        &self,
        session: Option<&crate::connection::transport::smp::SmpSession>,
    ) -> (bool, bool, bool, u64, Option<(u64, u64)>) {
        let (synced_before, mut scanner, already_fatal, sync_gen) = {
            let phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
            (
                self.synced_dequeue_epoch.load(Ordering::Acquire),
                phase.fatal_scanner.clone(),
                self.fatal_inbound.load(Ordering::Acquire) || phase.fatal_scanner.found,
                phase.scanner_sync_gen,
            )
        };
        let Some(session) = session else {
            return (false, false, already_fatal, sync_gen, None);
        };
        session.inspect_recv_queue_with_exact_epochs(|exact_epochs, recv_queue| {
            let has_queued = recv_queue.iter().any(|f| !f.is_empty());
            if already_fatal {
                return (false, has_queued, true, sync_gen, Some(exact_epochs));
            }
            if exact_epochs.1 != synced_before {
                // Never certify unscanned epochs as reconciled (`Round-20 #4`).
                return (true, has_queued, false, sync_gen, None);
            }
            for frame in recv_queue {
                scanner.feed(frame);
                if scanner.found || scanner.malformed {
                    break;
                }
            }
            (
                false,
                has_queued,
                scanner.found,
                sync_gen,
                Some(exact_epochs),
            )
        })
    }

    /// Continues the incremental scanner across any frames still sitting in
    /// `session.recv_queue` (without mutating the stored scanner), so a fatal
    /// `DONE_SRVERROR` split between dequeued chunks and `recv_queue` is caught.
    pub(crate) fn has_fatal_including_queue(
        &self,
        session: Option<&crate::connection::transport::smp::SmpSession>,
    ) -> bool {
        self.inspect_queue_and_epoch(session).2
    }

    /// Clears inbound dirty/fatal history once a MARS `EOM | IGNORE` withdrawal
    /// has been proven clean through EOM with zero trailing bytes across all
    /// buffer tiers, so the withdrawal's own `[INFO*] DONE(DONE_ERROR)` reply is
    /// not misclassified as stale inbound `DATA` during subsequent `checkin_client`.
    pub(crate) fn clear_inbound_for_clean_withdrawal(&self) {
        self.dirty_inbound.store(false, Ordering::Release);
        self.fatal_inbound.store(false, Ordering::Release);
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fatal_scanner =
            crate::connection::transport::network_transport::UnframedTdsServerErrorScanner::default(
            );
    }

    pub(crate) fn mark_fatal_inbound(&self) {
        self.dirty_inbound.store(true, Ordering::Release);
        self.fatal_inbound.store(true, Ordering::Release);
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        phase.fatal_scanner.found = true;
        phase.scanner_sync_gen = phase.scanner_sync_gen.wrapping_add(1);
    }

    /// Mirrors a verified boundary re-arm from `SmpTransportIo::inbound_fatal_scanner`
    /// into this carrier disposition so reverse-order `ResetCarrierGuard::drop`
    /// (`op` dropped before child) catches post-`COLMETADATA` / post-row fatal
    /// tokens (including split suffixes still in `session.recv_queue`).
    pub(crate) fn sync_fatal_scanner(
        &self,
        scanner: &crate::connection::transport::network_transport::UnframedTdsServerErrorScanner,
    ) {
        let found = {
            let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
            phase.fatal_scanner = scanner.clone();
            phase.scanner_sync_gen = phase.scanner_sync_gen.wrapping_add(1);
            phase.fatal_scanner.found
        };
        if found {
            self.dirty_inbound.store(true, Ordering::Release);
            self.fatal_inbound.store(true, Ordering::Release);
        }
    }

    pub(crate) fn mark_dirty_inbound(&self) {
        self.dirty_inbound.store(true, Ordering::Release);
    }

    pub(crate) fn is_dirty_inbound(&self) -> bool {
        self.dirty_inbound.load(Ordering::Acquire)
    }

    pub(crate) fn is_fatal_inbound(&self) -> bool {
        self.fatal_inbound.load(Ordering::Acquire)
    }
}

type AttachedCarrierClient = (
    Option<std::sync::Weak<crate::connection::transport::smp::SmpSession>>,
    u64,
    Arc<MarsClientDisposition>,
);

/// RAII guard for the single carrier of `RESETCONNECTION` /
/// `RESETCONNECTIONSKIPTRAN` (`MS-TDS 2.2.3.1.2`): re-arms if dropped before
/// `SmpDriver` commit (`!dispatched`) or after confirmed zero-byte stamp/FIN
/// refusal (`TrackedSendHandle::was_refused()`), and fails closed
/// (`BrokenUnrecoverable`) if still `Pending` or written without
/// `ResetConnection` `ENVCHANGE` (type 18).
pub(crate) struct ResetCarrierGuard {
    pub(super) mars: Arc<MarsConnection>,
    pub(super) mode: ResetConnectionMode,
    pub(super) dispatch_gate: Arc<crate::connection::transport::smp::shared::CarrierDispatchGate>,
    /// Weak handle to the carrier's `[MC-SMP]` session and shared per-checkout
    /// disposition so reverse-order `drop(op); drop(client);` runs fatal scan /
    /// once-only invalidation before releasing `ResetPhase::InFlight`.
    pub(super) attached: Mutex<Option<AttachedCarrierClient>>,
    /// Set by `release_withdrawn()` once clean withdrawal (`EOM | IGNORE`) has
    /// already verified client disposition, so `Drop` re-arms without
    /// re-running the reverse-drop dirty probe on the withdrawal's own `DONE_ERROR`.
    pub(super) settled_for_rearm: bool,
    pub(super) acknowledged: bool,
}

impl std::fmt::Debug for ResetCarrierGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResetCarrierGuard")
            .field("mode", &self.mode)
            .field("dispatched", &self.is_dispatched())
            .field("acknowledged", &self.acknowledged)
            .finish()
    }
}

impl ResetCarrierGuard {
    pub(crate) fn mode(&self) -> ResetConnectionMode {
        self.mode
    }

    pub(crate) fn dispatch_gate(
        &self,
    ) -> Arc<crate::connection::transport::smp::shared::CarrierDispatchGate> {
        Arc::clone(&self.dispatch_gate)
    }

    fn is_dispatched(&self) -> bool {
        self.dispatch_gate.is_dispatched()
    }

    /// Lock-free atomic seal (`CARRIER_OPEN -> CARRIER_RELEASED`) when
    /// undispatched (or confirmed zero-byte refused / cleanly withdrawn),
    /// returning `true` iff re-arm is permitted and `false` iff an
    /// unacknowledged outbound send won `CARRIER_DISPATCHED`.
    fn seal_undispatched_carrier(&self, refused_unstamped: bool) -> bool {
        if self.settled_for_rearm || refused_unstamped {
            self.dispatch_gate.force_released();
            return true;
        }
        self.dispatch_gate.try_seal_released()
    }

    pub(crate) fn dispatched_hook(&self) -> Arc<dyn Fn(Option<TrackedSendHandle>) + Send + Sync> {
        let gate = Arc::clone(&self.dispatch_gate);
        Arc::new(move |handle| {
            if handle.is_some() {
                gate.set_stamp_track(handle);
            }
            let _ = gate.try_claim_dispatch();
        })
    }

    #[cfg(test)]
    pub(super) fn is_dispatched_for_test(&self) -> bool {
        self.is_dispatched()
    }

    /// True iff this carrier's reset frame was queued to `SmpDriver` and then
    /// definitively refused with zero wire bytes written (lock-free).
    pub(super) fn was_refused_unstamped(&self) -> bool {
        self.dispatch_gate.was_refused_unstamped()
    }

    pub(super) fn was_refused_dirty(&self) -> bool {
        self.dispatch_gate.was_refused_dirty()
    }

    pub(crate) fn mark_acknowledged(&mut self) {
        if self.acknowledged {
            return;
        }
        self.acknowledged = true;
        let (retired, detached) = {
            let mut lc = self.mars.lifecycle.lock();
            if let ConnectionLifecycleState::Live {
                reset: reset @ ResetPhase::InFlight(_),
                ..
            } = &mut *lc
            {
                if self.mars.multiplexer_is_dead_locked() {
                    lc.publish_unrecoverable();
                    (true, self.mars.clear_session_cache_locked())
                } else {
                    *reset = ResetPhase::Idle;
                    (false, Vec::new())
                }
            } else {
                (false, Vec::new())
            }
        };
        drop(detached);
        self.mars.reset_notify.notify_waiters();
        if retired {
            self.mars.idle_notify.notify_waiters();
        }
    }

    pub(super) fn attach_client(
        &self,
        session: Option<std::sync::Weak<crate::connection::transport::smp::SmpSession>>,
        disposition: Arc<MarsClientDisposition>,
    ) {
        let checkout_gen = session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map_or(0, |s| s.checkout_generation());
        *self.attached.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((session, checkout_gen, disposition));
    }

    pub(super) fn disarm(&mut self) {
        self.acknowledged = true;
    }

    /// Re-arms the reset after the server discarded the carrying message whole
    /// (`EOM | IGNORE`, `MS-TDS 2.2.3.1.2`).
    pub(crate) fn release_withdrawn(mut self) {
        if !self.acknowledged {
            self.settled_for_rearm = true;
            self.dispatch_gate.force_released();
        }
    }
}

impl Drop for ResetCarrierGuard {
    fn drop(&mut self) {
        if self.acknowledged {
            return;
        }
        let refused_unstamped = self.was_refused_unstamped();
        if !self.is_dispatched() || refused_unstamped {
            let mut disp_for_rearm: Option<Arc<MarsClientDisposition>> = None;
            let mut observed_sync_gen: Option<u64> = None;
            let mut session_epochs: Option<(
                Arc<crate::connection::transport::smp::SmpSession>,
                (u64, u64),
                u64,
            )> = None;
            let mut wake_session: Option<Arc<crate::connection::transport::smp::SmpSession>> = None;
            if !self.settled_for_rearm {
                let attached = self
                    .attached
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if let Some((weak_session, attached_checkout_gen, disp)) = attached {
                    let upgraded_session = weak_session.as_ref().and_then(std::sync::Weak::upgrade);
                    wake_session = upgraded_session.clone();
                    match disp.on_carrier_guard_drop(self.mode) {
                        CarrierDropAction::DeferredToDisposal => {
                            if !self.seal_undispatched_carrier(refused_unstamped) {
                                self.mars.mark_unrecoverable();
                            }
                            if let Some(sess) = wake_session {
                                sess.wake_send_waiters();
                            }
                            return;
                        }
                        CarrierDropAction::DisposalFinished => {
                            // Even after child disposal/caching finished, fatal
                            // ERROR DATA or skipped payload can arrive on the
                            // cached/closed SID before the guard drops
                            // (#5115587153). Only inspect if the SID still
                            // belongs to this checkout generation (`#1`), and
                            // use exact scanned epochs (`#2`).
                            if let Some(ref sess) = upgraded_session
                                && sess.checkout_generation() == attached_checkout_gen
                            {
                                let reconciled = disp.reconciled_epochs();
                                // Monotonic tier order (#6): probe `io.rx` BEFORE `entry.core`.
                                let rx_probe = sess.mux_rx_holds_payload();
                                if rx_probe == Some(true) {
                                    self.mars.mark_unrecoverable();
                                    return;
                                }
                                let (_, has_queued, fatal, _, exact_epochs) =
                                    disp.inspect_queue_and_exact_epochs(Some(sess.as_ref()));
                                let cur_epochs =
                                    exact_epochs.unwrap_or_else(|| sess.payload_epochs());
                                if sess.checkout_generation() == attached_checkout_gen {
                                    if reconciled != Some(cur_epochs) {
                                        if fatal {
                                            self.mars.mark_unrecoverable();
                                            return;
                                        }
                                        if has_queued || cur_epochs != reconciled.unwrap_or((0, 0))
                                        {
                                            self.mars.invalidate_skipped_response();
                                            if self.mars.is_dead() {
                                                return;
                                            }
                                        }
                                    }
                                    session_epochs =
                                        Some((Arc::clone(sess), cur_epochs, attached_checkout_gen));
                                }
                            }
                            disp_for_rearm = Some(disp);
                        }
                        CarrierDropAction::CheckReverseDrop => {
                            #[cfg(test)]
                            disp.maybe_pause_after_open_in_guard_for_test();
                            let session = upgraded_session;
                            let rx_probe = session.as_deref().map(
                                crate::connection::transport::smp::SmpSession::mux_rx_holds_payload,
                            );
                            let confirmed_rx = rx_probe == Some(Some(true));
                            let refused_dirty = self.was_refused_dirty();
                            let pre_epochs = session
                                .as_deref()
                                .map(crate::connection::transport::smp::SmpSession::payload_epochs);
                            #[cfg(test)]
                            disp.maybe_pause_after_pre_epochs_in_guard_for_test();
                            let (
                                in_flight_dequeue,
                                has_queued_bytes,
                                fatal_in_mirror_or_queue,
                                sync_gen,
                                exact_epochs,
                            ) = disp.inspect_queue_and_exact_epochs(session.as_deref());
                            let scanned_epochs = exact_epochs.or(pre_epochs);
                            #[cfg(test)]
                            disp.maybe_pause_after_guard_queue_scan_for_test();
                            // Confirmed positive terminal evidence (same-SID
                            // `io.rx` prefix or fatal scanner match) ALWAYS
                            // retires immediately rather than deferring to child
                            // disposal (where a later re-probe after the frame
                            // completes could lose the prefix!).
                            if confirmed_rx || fatal_in_mirror_or_queue {
                                self.mars.mark_unrecoverable();
                                return;
                            }
                            if in_flight_dequeue {
                                #[cfg(test)]
                                disp.maybe_pause_before_defer_for_test();
                                if !self.seal_undispatched_carrier(refused_unstamped) {
                                    self.mars.mark_unrecoverable();
                                    return;
                                }
                                if disp.defer_rearm_until_disposal(self.mode) {
                                    if let Some(sess) = wake_session {
                                        sess.wake_send_waiters();
                                    }
                                    // A non-empty chunk was dequeued on the child and
                                    // has not yet mirrored into `carrier_disposition`:
                                    // hold `ResetPhase::InFlight` until child disposal
                                    // inspects it (avoiding early sibling admission).
                                    return;
                                }
                                // `defer_rearm_until_disposal` returned `false` strictly
                                // because `disposal == DisposalStage::Done`: child
                                // disposal already ran full classification / invalidation
                                // or retirement, so honor `DisposalFinished` instead of
                                // spuriously retiring a healthy nonfatal class-16 mux.
                                disp_for_rearm = Some(disp);
                            } else {
                                let dirty =
                                    disp.is_dirty_inbound() || refused_dirty || has_queued_bytes;
                                if dirty {
                                    // Reverse drop order (`drop(op)` before `drop(client)`) on a
                                    // dirty carrier (`Round-27 #1`, `Round-28 #1`): refresh an
                                    // inconclusive (`Some(None)`) probe via the direct non-I/O
                                    // helper (preserving any earlier positive, which already
                                    // retired above) so a free cell with `task_wanted = true` or
                                    // a cleared transient hold never falsely retires healthy
                                    // siblings; evaluate `(unscannable, post_scan_late)`
                                    // atomically against *post-scan* `scanned_epochs`. Retire
                                    // only on genuinely unscannable RX; if another frame arrived
                                    // after the queue scan (`post_scan_late`), skip blind
                                    // invalidation/retirement and hand off to `with_rearm_allowed`
                                    // (which fences `InFlight` until child disposal if `Open` and
                                    // honors concurrent `Done`).
                                    let effective_rx = match rx_probe {
                                        Some(None) => session.as_deref().map(
                                            crate::connection::transport::smp::SmpSession::mux_rx_holds_payload_direct,
                                        ),
                                        other => other,
                                    };
                                    let (rx_unscannable, post_scan_late) = effective_rx
                                        .and_then(|probe| {
                                            session.as_deref().map(|s| {
                                                if let Some(ep) = scanned_epochs {
                                                    s.rx_unscannable_and_late_since(probe, ep)
                                                } else {
                                                    (s.rx_probe_is_unscannable(probe), false)
                                                }
                                            })
                                        })
                                        .unwrap_or((false, false));
                                    if rx_unscannable {
                                        self.mars.mark_unrecoverable();
                                        return;
                                    }
                                    if !post_scan_late && disp.claim_invalidation() {
                                        struct FinishInv<'a> {
                                            mars: &'a MarsConnection,
                                            disp: &'a MarsClientDisposition,
                                            completed: bool,
                                        }
                                        impl Drop for FinishInv<'_> {
                                            fn drop(&mut self) {
                                                if !self.completed {
                                                    self.mars.mark_unrecoverable();
                                                    let _ = self.disp.finish_invalidation();
                                                    return;
                                                }
                                                self.mars.finish_invalidation_and_rearm(self.disp);
                                            }
                                        }
                                        let mut finish_inv = FinishInv {
                                            mars: &self.mars,
                                            disp: &disp,
                                            completed: false,
                                        };
                                        self.mars.invalidate_skipped_response();
                                        finish_inv.completed = true;
                                    }
                                    if self.mars.is_dead() {
                                        return;
                                    }
                                }
                                #[cfg(test)]
                                disp.maybe_pause_before_rearm_lifecycle_for_test();
                                observed_sync_gen = Some(sync_gen);
                                if let (Some(sess), Some(ep)) = (session, scanned_epochs) {
                                    session_epochs = Some((sess, ep, attached_checkout_gen));
                                }
                                disp_for_rearm = Some(disp);
                            }
                        }
                    }
                }
            }
            // Declare `deferred_hook` BEFORE `lifecycle` so any failure hook
            // claimed by `mux_rx_holds_payload_into` fires strictly AFTER
            // `lifecycle` drops (including on unwind).
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            // Acquire `lifecycle` BEFORE leaf lock `phase` (`lifecycle -> phase`)
            // and keep `phase` locked across carrier sealing, payload-epoch
            // revalidation, and `ResetPhase::InFlight -> Armed`.
            let (rearmed, retired, detached, abort_mux, defer_rx_verify) = {
                let mut lc = self.mars.lifecycle.lock();
                let current_mux = Arc::clone(
                    &self
                        .mars
                        .multiplexer
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                let mux_dead = current_mux.is_stopping_or_dead();
                let mut retired = false;
                let mut apply_rearm = |must_retire: bool| {
                    if let ConnectionLifecycleState::Live {
                        reset: reset @ ResetPhase::InFlight(_),
                        ..
                    } = &mut *lc
                    {
                        if mux_dead || must_retire {
                            // Keep `generation != 0` until `publish_unrecoverable_locked`
                            // publishes the mux stop gate FIRST below (`Round-23 #2`).
                            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                            retired = true;
                            true
                        } else {
                            *reset = ResetPhase::Armed(self.mode);
                            true
                        }
                    } else {
                        false
                    }
                };
                let (mut rearmed, reconciled_epochs) = match disp_for_rearm.as_deref() {
                    Some(disp) => disp.with_rearm_allowed(
                        self.mode,
                        observed_sync_gen,
                        session_epochs
                            .as_ref()
                            .filter(|(s, _, cg)| s.checkout_generation() == *cg)
                            .map(|(s, ep, _)| (s.as_ref(), *ep)),
                        || self.seal_undispatched_carrier(refused_unstamped),
                        apply_rearm,
                    ),
                    None => {
                        let sealed = self.seal_undispatched_carrier(refused_unstamped);
                        (apply_rearm(!sealed), None)
                    }
                };
                // Monotonic tier order (#6): sample `io.rx` (`SmpReadCell`)
                // FIRST, THEN `entry.core` (`has_late_payload_since`) BEFORE
                // releasing `lifecycle` so bytes moving `io.rx -> entry.core`
                // can never slip unseen between tiers. Guard by per-checkout
                // ownership generation (`#1`) so re-checked-out SIDs are never
                // attributed back to an old guard.
                let mut defer_rx_verify = None;
                let mut reconciled_detached = Vec::new();
                let mut reconciled_abort_mux = None;
                if rearmed
                    && !retired
                    && let Some((ref sess, obs_epochs, expected_checkout_gen)) = session_epochs
                    && sess.checkout_generation() == expected_checkout_gen
                {
                    let effective_obs = reconciled_epochs
                        .map(|rec| (obs_epochs.0.max(rec.0), obs_epochs.1.max(rec.1)))
                        .unwrap_or(obs_epochs);
                    let late_rx = sess
                        .mux_rx_holds_payload_into(&mut deferred_hook)
                        .or_else(|| sess.mux_rx_holds_payload_direct_into(&mut deferred_hook));
                    #[cfg(test)]
                    if let Some(disp) = disp_for_rearm.as_deref() {
                        disp.maybe_pause_between_rearm_tiers_for_test();
                    }
                    let still_owned = sess.checkout_generation() == expected_checkout_gen;
                    let (rx_unscannable, late_payload) = if still_owned {
                        sess.rx_unscannable_and_late_since(late_rx, effective_obs)
                    } else {
                        (false, false)
                    };
                    let confirmed_prefix = still_owned && late_rx == Some(true);
                    let late_epoch = still_owned && !confirmed_prefix && late_payload;
                    let unscannable =
                        still_owned && !confirmed_prefix && !late_epoch && rx_unscannable;
                    if confirmed_prefix || late_epoch || unscannable {
                        let allow_when_done = unscannable || late_epoch;
                        match disp_for_rearm.as_deref().and_then(|disp| {
                            disp.rollback_rearm_to_deferred(self.mode, allow_when_done, unscannable)
                        }) {
                            Some((false, verifier_gen, was_done)) => {
                                if let ConnectionLifecycleState::Live {
                                    reset: reset @ ResetPhase::Armed(_),
                                    ..
                                } = &mut *lc
                                {
                                    *reset = ResetPhase::InFlight(self.mode);
                                }
                                rearmed = false;
                                if let Some(disp) = disp_for_rearm.as_ref() {
                                    if late_epoch && was_done {
                                        // Non-prefix late epoch after disposal `Done`
                                        // (`Round-28 #3`): reconcile the fenced cached
                                        // entry inside THIS SAME `lifecycle` lock so
                                        // nonfatal class-16 invalidates once, evicts
                                        // the dirty session, and re-arms `Reset` (or
                                        // defers cleanly if held) while fatal `ERROR(20)`
                                        // or active txn still retires immediately before
                                        // any held cell unlocks!
                                        let evicted = self.mars.remove_cached_by_identity_locked(
                                            sess.sid(),
                                            Arc::as_ptr(sess) as usize,
                                            expected_checkout_gen,
                                        );
                                        if let Some(evicted) = evicted {
                                            let (
                                                should_notify,
                                                step_retired,
                                                step_detached,
                                                step_abort_mux,
                                                step_re_defer,
                                            ) = self.mars.reconcile_fenced_cached_entry_locked(
                                                &mut lc,
                                                &current_mux,
                                                disp,
                                                sess,
                                                evicted,
                                                effective_obs,
                                                verifier_gen,
                                                Some(self.mode),
                                                &mut deferred_hook,
                                            );
                                            reconciled_detached = step_detached;
                                            reconciled_abort_mux = step_abort_mux;
                                            if step_retired {
                                                retired = true;
                                            } else if let Some(watermark) = step_re_defer {
                                                self.mars.mark_pending_rx_locked(
                                                    sess,
                                                    expected_checkout_gen,
                                                    Arc::clone(disp),
                                                );
                                                defer_rx_verify = Some((
                                                    Arc::clone(sess),
                                                    watermark,
                                                    expected_checkout_gen,
                                                    verifier_gen,
                                                    Arc::clone(disp),
                                                ));
                                            } else if should_notify {
                                                rearmed = true;
                                            } else {
                                                *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                                retired = true;
                                            }
                                        } else {
                                            let _ =
                                                disp.clear_rx_verification_if_active(verifier_gen);
                                            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                            retired = true;
                                        }
                                    } else if unscannable {
                                        // Fence any already-cached session instance
                                        // from `MarsSessionCache::pop()` under this
                                        // same `lifecycle` lock before unlocking
                                        // (`Round-21 #1`) so a raw `checkout_session`
                                        // cannot pop it and advance `checkout_generation`
                                        // ahead of the verifier callback.
                                        self.mars.mark_pending_rx_locked(
                                            sess,
                                            expected_checkout_gen,
                                            Arc::clone(disp),
                                        );
                                        defer_rx_verify = Some((
                                            Arc::clone(sess),
                                            effective_obs,
                                            expected_checkout_gen,
                                            verifier_gen,
                                            Arc::clone(disp),
                                        ));
                                    }
                                }
                            }
                            Some((true, _, _)) => {
                                *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                retired = true;
                                rearmed = false;
                            }
                            None if confirmed_prefix || late_epoch => {
                                *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                retired = true;
                                rearmed = false;
                            }
                            None => {}
                        }
                    }
                }
                // Keep `phase` a strict leaf lock: publish the lock-free mux
                // stop gate and terminal generation BEFORE waiting on
                // `session_cache` (`Round-22 #2`).
                let (detached, abort_mux) = if retired {
                    if let Some(mux) = reconciled_abort_mux {
                        (reconciled_detached, Some(mux))
                    } else {
                        let mux = self.mars.publish_unrecoverable_locked(&mut lc);
                        let mut cached = self.mars.clear_session_cache_locked();
                        cached.append(&mut reconciled_detached);
                        (cached, Some(mux))
                    }
                } else {
                    (reconciled_detached, None)
                };
                (rearmed, retired, detached, abort_mux, defer_rx_verify)
            };
            deferred_hook.fire();
            if let Some(mux) = abort_mux {
                mux.abort();
            }
            drop(detached);
            // If re-arm rolled back solely due to a transiently busy empty
            // `SmpReadCell` (`#9`), register a Dekker release verifier outside
            // all locks; callback revalidates monotonically under `lifecycle`
            // before publishing `Armed` (`#5`).
            if let Some((sess, obs_epochs, expected_checkout_gen, verifier_gen, disp)) =
                defer_rx_verify
            {
                let mars_arc = Arc::clone(&self.mars);
                let ctx = super::connection::DeferredRxContext {
                    disp: Arc::clone(&disp),
                    sess: Arc::clone(&sess),
                    obs_epochs,
                    expected_checkout_gen,
                    verifier_gen,
                    mode: Some(self.mode),
                };
                if !sess.verify_rx_or_defer(obs_epochs, expected_checkout_gen, move |outcome| {
                    mars_arc.resolve_inconclusive_rearm_rx(&ctx, outcome);
                }) && disp.clear_rx_verification_if_active(verifier_gen)
                    && (!sess.mux_terminal_rx_finalized_clean()
                        || sess.has_late_payload_since(obs_epochs))
                {
                    self.mars.mark_unrecoverable();
                }
            }
            // Wake any orphaned sender parked on `send_window_notify` (outside
            // all locks!) so it observes `CARRIER_RELEASED` immediately.
            if let Some(sess) = wake_session {
                sess.wake_send_waiters();
            }
            if rearmed || retired {
                self.mars.reset_notify.notify_waiters();
            }
            if retired {
                self.mars.idle_notify.notify_waiters();
            }
        } else {
            warn!(
                "MARS RESETCONNECTION carrier dropped after wire dispatch before acknowledgement; retiring physical connection"
            );
            self.mars.mark_unrecoverable();
        }
    }
}

/// Applies the reset outcome a session client recorded to its carrier guard.
#[allow(dead_code)]
pub(super) fn settle_carrier_guard(client: &mut TdsClient, guard: &mut Option<ResetCarrierGuard>) {
    if client.take_mars_reset_withdrawn() {
        if let Some(guard) = guard.take() {
            guard.release_withdrawn();
        }
    } else if client.mars_reset_was_acknowledged() {
        if client.has_unread_fatal_error() {
            if let Some(mut guard) = guard.take() {
                // Already-buffered/queued fatal `DONE_SRVERROR` or class-20+
                // `ERROR` on the carrier session: retire before releasing
                // `ResetPhase::InFlight` so no waiting sibling can be admitted
                // between settlement and check-in.
                client.disarm_mars_drop();
                guard.mars.dispose_classified_client(
                    client,
                    Some((
                        crate::connection::tds_client::MarsClientCheckin::Retire,
                        None,
                    )),
                );
                guard.disarm();
            }
        } else if let Some(guard) = guard.as_mut() {
            guard.mark_acknowledged();
        }
    } else if guard
        .as_ref()
        .is_some_and(ResetCarrierGuard::was_refused_unstamped)
    {
        client.reconcile_mars_refused_start();
        if guard
            .as_ref()
            .is_some_and(ResetCarrierGuard::was_refused_dirty)
            && let Some(disp) = client.mars_disposition()
        {
            disp.mark_dirty_inbound();
        }
        let _ = client.transport.as_writer().take_settled_reset_dispatched();
        client.clear_mars_refused_reset_state();
        if let Some(mut guard) = guard.take() {
            let (verdict, pre_epochs) = client.classify_for_mars_cache_with_epochs();
            match verdict {
                crate::connection::tds_client::MarsClientCheckin::Clean
                | crate::connection::tds_client::MarsClientCheckin::Reject => {
                    // Drop `guard` through normal `ResetCarrierGuard::drop`
                    // (keeping `release_withdrawn()` strictly for validated
                    // `EOM | IGNORE` withdrawals, `Round-21 nit`).
                    drop(guard);
                }
                crate::connection::tds_client::MarsClientCheckin::DeferCleanOrphan
                | crate::connection::tds_client::MarsClientCheckin::Invalidate
                | crate::connection::tds_client::MarsClientCheckin::Retire => {
                    // Run shared invalidation or retirement strictly ONCE using
                    // the chosen `verdict` and pre-classification epoch watermark
                    // while still holding `ResetPhase::InFlight`, disarming
                    // duplicate disposal on later `drop(client)`.
                    client.disarm_mars_drop();
                    guard
                        .mars
                        .dispose_classified_client(client, Some((verdict, pre_epochs)));
                    if guard.mars.is_dead() {
                        guard.disarm();
                    } else {
                        // Drop `guard` through normal `ResetCarrierGuard::drop`
                        // rather than `release_withdrawn()` (`Round-20 #3`) so
                        // `phase.rx_verification_pending` continues fencing
                        // `ResetPhase::InFlight` until any busy-cell verifier
                        // resolves (keeping `release_withdrawn()` strictly for
                        // validated `EOM | IGNORE` withdrawals).
                        drop(guard);
                    }
                }
            }
        }
    }
}

/// Admitted operation on [`MarsConnection`].
///
/// Field order is load-bearing: `reset_guard` drops before `token` so an
/// unacknowledged carrier settles while `active_requests` is still nonzero.
#[allow(dead_code)]
pub(crate) struct AdmittedMarsOp {
    pub(crate) reset_guard: Option<ResetCarrierGuard>,
    pub(crate) token: ActiveRequestToken,
    pub(crate) generation: u64,
}

/// The instant a command's `timeout_sec` budget runs out; `None` or `0` is unbounded.
pub(crate) fn command_deadline(timeout_sec: Option<u32>) -> Option<tokio::time::Instant> {
    timeout_sec
        .filter(|seconds| *seconds > 0)
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(u64::from(seconds)))
}

/// The whole seconds left before `deadline`, rounded up, for the timeout of a
/// request sent now, which the deadline then bounds exactly; `None` without one.
pub(super) fn seconds_until(
    deadline: Option<tokio::time::Instant>,
    what: &str,
) -> TdsResult<Option<u32>> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    if left.is_zero() {
        return Err(Error::TimeoutError(TimeoutErrorType::String(format!(
            "Timed out {what}"
        ))));
    }
    let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    Ok(Some(u32::try_from(seconds).unwrap_or(u32::MAX)))
}

/// The earlier of two optional deadlines; `None` only when neither is set.
pub(crate) fn earliest_deadline(
    a: Option<tokio::time::Instant>,
    b: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Awaits `wait` unless `deadline` passes or `cancel` fires first.
///
/// Checks cancellation and the exact clock (`Instant::now() >= deadline`) on
/// every poll before polling `wait`, because Tokio's timer wheel rounds
/// `sleep_until` deadlines up to millisecond ticks and could otherwise poll a
/// ready or re-polled future past a sub-millisecond expiry.
pub(crate) async fn bounded_wait<T>(
    wait: impl Future<Output = T>,
    deadline: Option<tokio::time::Instant>,
    cancel: Option<&CancelHandle>,
    what: &str,
) -> TdsResult<T> {
    let cancel_fut = async {
        match cancel {
            Some(handle) => handle.cancel_token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let sleep_fut = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(wait, cancel_fut, sleep_fut);
    std::future::poll_fn(|cx| {
        if cancel.is_some_and(|handle| handle.cancel_token.is_cancelled())
            || cancel_fut.as_mut().poll(cx).is_ready()
        {
            return std::task::Poll::Ready(Err(Error::OperationCancelledError(format!(
                "Request cancelled while {what}"
            ))));
        }
        if deadline.is_some_and(|at| tokio::time::Instant::now() >= at)
            || sleep_fut.as_mut().poll(cx).is_ready()
        {
            return std::task::Poll::Ready(Err(Error::TimeoutError(TimeoutErrorType::String(
                format!("Timed out {what}"),
            ))));
        }
        wait.as_mut().poll(cx).map(Ok)
    })
    .await
}

/// Connection-scoped transaction descriptor and epoch shared across MARS sessions
/// (`MS-TDS 2.2.7.9` `ENVCHANGE` types 8–12 and 17).
///
/// Over MARS, successful outer `TM_BEGIN_XACT`, full `TM_COMMIT_XACT`, and full
/// `TM_ROLLBACK_XACT` (`MS-TDS 2.2.6.9`) emit connection-scoped transaction
/// `ENVCHANGE`s (`8`/`9`/`10`, with DTC `11`/`12` and bound-session `17`
/// handled per `MS-TDS 2.2.7.9` and parser fixtures); nested
/// `TM_BEGIN_XACT`/`TM_COMMIT_XACT`, `TM_SAVE_XACT`, and plain successful
/// savepoint rollback return bare `DONE`, whereas savepoint rollback with
/// `fBeginXact` returns error 3978 + rollback `ENVCHANGE` 10
/// (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.6.9`) and
/// `TM_COMMIT_XACT`/`TM_SAVE_XACT`/savepoint `TM_ROLLBACK_XACT` beside pending
/// sibling output return error 3981 + rollback `ENVCHANGE` 10
/// (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.5.3.2`). Batch-owned
/// T-SQL transactions (opened with `BEGIN TRAN` inside a SQL batch over MARS)
/// emit no `ENVCHANGE` `8`/`9`/`10` and roll back any transaction left open at
/// batch end with error 3997 and `DONE_ERROR`, whereas T-SQL `COMMIT`/`ROLLBACK`
/// ending a TM-opened transaction emits `ENVCHANGE` `9`/`10` (OLD-side) — see
/// `docs/protocols/spec-ambiguities.md` (`MS-TDS 2.2.7.9`, "Transaction
/// `ENVCHANGE` emission under MARS"). Non-TM responses route all server-emitted
/// transaction `ENVCHANGE`s through [`Self::apply_envchange`] with CAS
/// verification.
#[derive(Debug, Default)]
pub(crate) struct TransactionState {
    descriptor: u64,
    epoch: u64,
}

impl TransactionState {
    pub(crate) fn descriptor(&self) -> u64 {
        self.descriptor
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Clears any active transaction descriptor on a full connection reset
    /// (`RESETCONNECTION`) or reconnect, advancing the transaction epoch.
    /// `RESETCONNECTIONSKIPTRAN` preserves the active transaction and must not
    /// call this.
    pub(crate) fn reset(&mut self) {
        *self = Self {
            descriptor: 0,
            epoch: self.epoch.wrapping_add(1),
        };
    }

    /// Applies a transaction `ENVCHANGE` (`MS-TDS 2.2.7.9`) with CAS descriptor
    /// verification matching `EnvChangeTokenParser`'s per-subtype `(old_val, new_val)`
    /// side layout.
    ///
    /// Returns `Err` when an unexpected non-TM `BeginTransaction` or
    /// `EnlistDtcTransaction` arrives with a different descriptor while another
    /// transaction descriptor is already active (caller fails closed).
    pub(crate) fn apply_envchange(
        &mut self,
        sub_type: EnvChangeTokenSubType,
        old_val: u64,
        new_val: u64,
        from_tm_request: bool,
    ) -> TdsResult<()> {
        match sub_type {
            EnvChangeTokenSubType::BeginTransaction
            | EnvChangeTokenSubType::EnlistDtcTransaction => {
                if from_tm_request || self.descriptor == 0 || self.descriptor == new_val {
                    self.descriptor = new_val;
                    self.epoch = self.epoch.wrapping_add(1);
                    Ok(())
                } else {
                    Err(Error::ProtocolError(format!(
                        "Ambiguous concurrent MARS transaction BEGIN (active=0x{:x}, incoming=0x{:x})",
                        self.descriptor, new_val
                    )))
                }
            }
            EnvChangeTokenSubType::CommitTransaction
            | EnvChangeTokenSubType::RollbackTransaction
            | EnvChangeTokenSubType::DefectTransaction
            | EnvChangeTokenSubType::TransactionEnded => {
                // Match the descriptor side emitted by `EnvChangeTokenParser`:
                // Commit (9) and Rollback (10) place it in OLDVALUE; Defect (12)
                // places it in NEWVALUE per the MS-TDS 2.2.7.9 type table;
                // TransactionEnded (17) accepts either side
                // (`docs/protocols/spec-ambiguities.md`, `MS-TDS 2.2.7.9`).
                let ended = match sub_type {
                    EnvChangeTokenSubType::CommitTransaction
                    | EnvChangeTokenSubType::RollbackTransaction => old_val,
                    EnvChangeTokenSubType::DefectTransaction => new_val,
                    EnvChangeTokenSubType::TransactionEnded => {
                        if old_val != 0 {
                            old_val
                        } else {
                            new_val
                        }
                    }
                    _ => unreachable!(),
                };
                // CAS check: a delayed notification for an older transaction must never
                // clobber a newer active transaction descriptor.
                if self.descriptor != 0 && (ended == self.descriptor || from_tm_request) {
                    self.descriptor = 0;
                    self.epoch = self.epoch.wrapping_add(1);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// The connection-default environment fields a batch's `ENVCHANGE`s (`MS-TDS 2.2.7.9`) set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EnvFields {
    database: bool,
    language: bool,
    char_set: bool,
    collation: bool,
}

impl EnvFields {
    pub(crate) fn any(self) -> bool {
        self.database || self.language || self.char_set || self.collation
    }

    pub(crate) fn mark(&mut self, sub_type: EnvChangeTokenSubType) {
        match sub_type {
            EnvChangeTokenSubType::Database => self.database = true,
            EnvChangeTokenSubType::Language => self.language = true,
            EnvChangeTokenSubType::CharacterSet => self.char_set = true,
            EnvChangeTokenSubType::SqlCollation => self.collation = true,
            _ => {}
        }
    }
}

/// Connection-default execution environment shared across MARS sessions
/// (`MS-TDS 2.2.7.9` `ENVCHANGE` subtypes Database 1, Language 2, CharacterSet 3,
/// SqlCollation 7).
///
/// SQL Server gives each MARS request a cloned copy of the connection's batch
/// execution environment when it starts and merges all of it back when the
/// request ends, changed or not, with no `ENVCHANGE` for that copy-back. A
/// batch's changes therefore stay with its session until its final `DONE`, and
/// then only the fields it changed are published. Whichever request ends last on
/// the server decides the outcome, which the client cannot see once requests
/// overlap, so a change whose request overlapped another ([`RequestInterval`])
/// sets `env_state_uncertain`. It stays set until a request admitted alone asks
/// the server: until then any running request may still copy an older
/// environment back.
#[derive(Debug, Clone)]
pub(crate) struct SharedEnvState {
    database: String,
    language: String,
    char_set: Option<String>,
    database_collation: SqlCollation,
    /// Sticky connection-wide mirror of
    /// [`NegotiatedSettings::case_sensitive_collation_seen`]: once any database
    /// collation on the connection compares case-sensitively (`!ignore_case()`),
    /// it stays `true` across subsequent switches, resets, and recovery.
    case_sensitive_collation_seen: bool,
    database_change_count: u64,
    login_database: String,
    login_language: String,
    login_char_set: Option<String>,
    login_database_collation: SqlCollation,
    /// Batches between their first environment `ENVCHANGE` and their end.
    active_env_mutators: u32,
    env_state_uncertain: bool,
}

impl SharedEnvState {
    pub(super) fn from_negotiated(ns: &NegotiatedSettings) -> Self {
        Self {
            database: ns.database.clone(),
            language: ns.language.clone(),
            char_set: ns.char_set.clone(),
            database_collation: ns.database_collation,
            case_sensitive_collation_seen: ns.case_sensitive_collation_seen
                || !ns.database_collation.ignore_case(),
            database_change_count: ns.database_change_count,
            login_database: ns.database.clone(),
            login_language: ns.language.clone(),
            login_char_set: ns.char_set.clone(),
            login_database_collation: ns.database_collation,
            active_env_mutators: 0,
            env_state_uncertain: false,
        }
    }

    pub(crate) fn database(&self) -> &str {
        &self.database
    }

    pub(crate) fn language(&self) -> &str {
        &self.language
    }

    pub(crate) fn char_set(&self) -> Option<&str> {
        self.char_set.as_deref()
    }

    pub(crate) fn database_collation(&self) -> SqlCollation {
        self.database_collation
    }

    pub(crate) fn case_sensitive_collation_seen(&self) -> bool {
        self.case_sensitive_collation_seen
    }

    pub(crate) fn database_change_count(&self) -> u64 {
        self.database_change_count
    }

    pub(crate) fn active_env_mutators(&self) -> u32 {
        self.active_env_mutators
    }

    pub(crate) fn is_uncertain(&self) -> bool {
        self.env_state_uncertain
    }

    /// Snapshot epoch eligible for an environment resync probe, or `None` while
    /// a batch with environment changes is still active.
    pub(super) fn resync_epoch(&self) -> Option<u64> {
        (self.active_env_mutators == 0).then_some(self.database_change_count)
    }

    /// Copies the connection-default environment fields (and ORs the sticky
    /// `case_sensitive_collation_seen` flag) into `ns`, reusing its string
    /// buffers, and returns the `database_change_count` copied.
    pub(super) fn copy_into(&self, ns: &mut NegotiatedSettings) -> u64 {
        let Self {
            database,
            language,
            char_set,
            database_collation,
            case_sensitive_collation_seen,
            database_change_count,
            login_database: _,
            login_language: _,
            login_char_set: _,
            login_database_collation: _,
            active_env_mutators: _,
            env_state_uncertain: _,
        } = self;
        ns.database.clone_from(database);
        ns.language.clone_from(language);
        ns.char_set.clone_from(char_set);
        ns.database_collation = *database_collation;
        ns.case_sensitive_collation_seen |= *case_sensitive_collation_seen;
        ns.database_change_count = *database_change_count;
        *database_change_count
    }

    pub(crate) fn begin_batch_mutation(&mut self) {
        self.active_env_mutators = self.active_env_mutators.saturating_add(1);
    }

    /// Publishes the `changed` fields of a finished batch's environment `batch`.
    /// Its other fields are a copy taken when the request was admitted, which
    /// another request may have changed since. A `raced` change also makes the
    /// environment uncertain; returns `raced`.
    pub(crate) fn commit_batch_mutation(
        &mut self,
        changed: EnvFields,
        batch: &NegotiatedSettings,
        raced: bool,
    ) -> bool {
        self.active_env_mutators = self.active_env_mutators.saturating_sub(1);
        self.database_change_count = self.database_change_count.wrapping_add(1);
        self.case_sensitive_collation_seen |= batch.case_sensitive_collation_seen;
        if changed.database {
            self.database.clone_from(&batch.database);
        }
        if changed.language {
            self.language.clone_from(&batch.language);
        }
        if changed.char_set {
            self.char_set.clone_from(&batch.char_set);
        }
        if changed.collation {
            self.database_collation = batch.database_collation;
            self.case_sensitive_collation_seen |= !batch.database_collation.ignore_case();
        }
        if raced {
            self.env_state_uncertain = true;
        }
        raced
    }

    /// Records an aborted/cancelled batch mutation, preserving sticky
    /// `case_sensitive_collation_seen` if the batch observed a case-sensitive
    /// collation before aborting.
    pub(crate) fn abort_batch_mutation(&mut self, case_sensitive_collation_seen: bool) {
        self.active_env_mutators = self.active_env_mutators.saturating_sub(1);
        self.case_sensitive_collation_seen |= case_sensitive_collation_seen;
        self.env_state_uncertain = true;
        self.database_change_count = self.database_change_count.wrapping_add(1);
    }

    /// Marks the shared environment uncertain (for example after an unparsed
    /// cancellation skipped response tokens) and advances `database_change_count`.
    pub(crate) fn mark_uncertain(&mut self) {
        self.env_state_uncertain = true;
        self.database_change_count = self.database_change_count.wrapping_add(1);
    }

    /// Records that a session observed a case-sensitive collation, advancing
    /// `database_change_count` on the `false -> true` transition so cached
    /// session clients re-sync the sticky flag on next reuse.
    pub(super) fn record_case_sensitive_collation(&mut self) {
        if !self.case_sensitive_collation_seen {
            self.case_sensitive_collation_seen = true;
            self.database_change_count = self.database_change_count.wrapping_add(1);
        }
    }

    pub(crate) fn restore_login_defaults(&mut self) {
        let Self {
            database,
            language,
            char_set,
            database_collation,
            case_sensitive_collation_seen: _,
            database_change_count,
            login_database,
            login_language,
            login_char_set,
            login_database_collation,
            active_env_mutators,
            env_state_uncertain,
        } = self;
        database.clone_from(login_database);
        language.clone_from(login_language);
        char_set.clone_from(login_char_set);
        *database_collation = *login_database_collation;
        *database_change_count = database_change_count.wrapping_add(1);
        *active_env_mutators = 0;
        *env_state_uncertain = false;
    }

    /// Adopts the environment reported by a recovered physical connection,
    /// advancing `database_change_count`, preserving sticky
    /// `case_sensitive_collation_seen`, and clearing uncertainty.
    pub(super) fn adopt_recovered(&mut self, ns: &NegotiatedSettings) {
        let Self {
            database,
            language,
            char_set,
            database_collation,
            case_sensitive_collation_seen,
            database_change_count,
            login_database: _,
            login_language: _,
            login_char_set: _,
            login_database_collation: _,
            active_env_mutators,
            env_state_uncertain,
        } = self;
        database.clone_from(&ns.database);
        language.clone_from(&ns.language);
        char_set.clone_from(&ns.char_set);
        *database_collation = ns.database_collation;
        *case_sensitive_collation_seen |=
            ns.case_sensitive_collation_seen || !ns.database_collation.ignore_case();
        *database_change_count = database_change_count.wrapping_add(1);
        *active_env_mutators = 0;
        *env_state_uncertain = false;
    }

    /// Publishes an environment resync probe result if no change occurred since
    /// `expected_epoch` and no batch mutator is active; returns `None` when
    /// applied or `Some(current_change_count)` when discarded as stale.
    ///
    /// Callers must have been admitted alone ([`RequestInterval::admitted_alone`]):
    /// `active_env_mutators == 0` cannot see a concurrent running request that
    /// has not emitted an `ENVCHANGE` yet and may still copy an older
    /// environment back to the connection when it ends.
    pub(super) fn apply_resync(
        &mut self,
        expected_epoch: Option<u64>,
        database: Option<String>,
        language: Option<String>,
        collation: Option<SqlCollation>,
    ) -> Option<u64> {
        if expected_epoch == Some(self.database_change_count) && self.active_env_mutators == 0 {
            if let Some(db) = database {
                self.database = db;
            }
            if let Some(lang) = language {
                self.language = lang;
            }
            if let Some(collation) = collation {
                self.database_collation = collation;
                self.case_sensitive_collation_seen |= !collation.ignore_case();
            }
            self.database_change_count = self.database_change_count.wrapping_add(1);
            self.env_state_uncertain = false;
            None
        } else {
            Some(self.database_change_count)
        }
    }

    /// Whether the connection's environment is known, and in `database`.
    pub(super) fn is_known_in_database(&self, database: &str) -> bool {
        !self.env_state_uncertain && self.database == database
    }
}

/// Connection-scoped prepared statement identity, handle map, and Always Encrypted caches.
#[derive(Debug)]
pub(crate) struct SharedPreparedState {
    pub(crate) prepared_handles: HashMap<StatementId, i32>,
    pub(crate) prepared_param_encryption:
        HashMap<StatementId, Arc<DescribeParameterEncryptionResult>>,
    pub(crate) query_metadata_cache: QueryMetadataCache,
}

impl SharedPreparedState {
    pub(super) fn new() -> Self {
        Self {
            prepared_handles: HashMap::new(),
            prepared_param_encryption: HashMap::new(),
            query_metadata_cache: QueryMetadataCache::new(),
        }
    }

    pub(crate) fn clear_for_reset_or_reconnect(&mut self) {
        *self = Self::new();
    }
}

/// What the connection's Always Encrypted describe cache holds for one client's
/// statement.
#[derive(Debug)]
pub(crate) enum CachedDescribe {
    Hit(Arc<DescribeParameterEncryptionResult>),
    /// Not cached. A describe made now may be cached while the environment is
    /// still at this epoch.
    Miss(u64),
    /// The connection is not known to be in the client's database, so the
    /// cache can neither serve nor keep its describe.
    Bypass,
}

/// How many sessions a MARS connection settled without parser state, by
/// settlement kind.
#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarsSettlementCounts {
    /// Responses whose final DONE was read, finished by reading their last packet.
    pub(crate) tails: u64,
    /// Messages withdrawn with `EOM | IGNORE`, answered with `DONE_ERROR`.
    pub(crate) withdrawals: u64,
    /// Requests cancelled with `ATTENTION`, read to the acknowledgement.
    pub(crate) attentions: u64,
}

/// An idle, clean `[MC-SMP]` session held in [`MarsSessionCache`]: either a
/// whole reset child [`TdsClient`] ready to reuse without heap allocation, or a
/// bare [`NetworkTransport`] returned by primary-client or background settlement.
pub(super) enum CachedMarsSession {
    Client(Box<TdsClient>),
    Transport(Box<NetworkTransport>),
}

impl CachedMarsSession {
    pub(super) fn advance_checkout_generation(&self) {
        let session = match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .and_then(NetworkTransport::smp_session_weak)
                .and_then(|w| w.upgrade()),
            Self::Transport(net) => net.smp_session_weak().and_then(|w| w.upgrade()),
        };
        if let Some(sess) = session {
            sess.advance_checkout_generation();
        }
    }

    pub(super) fn smp_settlement(
        &self,
    ) -> crate::connection::transport::network_transport::SmpSettlement {
        match self {
            Self::Client(client) => client.transport.as_network().map_or(
                crate::connection::transport::network_transport::SmpSettlement::Close,
                NetworkTransport::smp_settlement,
            ),
            Self::Transport(net) => net.smp_settlement(),
        }
    }

    pub(super) fn retire_if_request_may_be_active(&self, cause: &str) {
        match self {
            Self::Client(client) => {
                if let Some(net) = client.transport.as_network() {
                    net.retire_if_request_may_be_active(cause);
                }
            }
            Self::Transport(net) => net.retire_if_request_may_be_active(cause),
        }
    }

    pub(super) fn reconcile_refused_start(&mut self) {
        match self {
            Self::Client(client) => client.reconcile_mars_refused_start(),
            Self::Transport(net) => net.reconcile_refused_start(),
        }
    }

    pub(super) fn is_clean_peer_fin_without_payload_with_rx_probe(
        &self,
        rx_probe: Option<Option<bool>>,
    ) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(|net| net.is_clean_peer_fin_without_payload_with_rx_probe(rx_probe)),
            Self::Transport(net) => net.is_clean_peer_fin_without_payload_with_rx_probe(rx_probe),
        }
    }

    pub(super) fn is_clean_physically_dead_without_payload(&self) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(NetworkTransport::is_clean_physically_dead_without_payload),
            Self::Transport(net) => net.is_clean_physically_dead_without_payload(),
        }
    }

    pub(super) fn has_unread_or_fatal_data(&self) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(NetworkTransport::has_unread_or_fatal_smp_data),
            Self::Transport(net) => net.has_unread_or_fatal_smp_data(),
        }
    }

    pub(super) fn has_unread_fatal_error(&self) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(NetworkTransport::unread_has_fatal_error),
            Self::Transport(net) => net.unread_has_fatal_error(),
        }
    }

    pub(super) fn probe_rx_payload_into(
        &self,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> Option<Option<bool>> {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .and_then(|net| net.probe_smp_rx_payload_into(deferred_sink)),
            Self::Transport(net) => net.probe_smp_rx_payload_into(deferred_sink),
        }
    }

    /// Direct non-I/O counterpart to [`Self::probe_rx_payload_into`] that
    /// inspects a free cell even when driver demand (`task_wanted`) is set
    /// (`Round-23 #5`).
    pub(super) fn probe_rx_payload_direct_into(
        &self,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> Option<Option<bool>> {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .and_then(|net| net.probe_smp_rx_payload_direct_into(deferred_sink)),
            Self::Transport(net) => net.probe_smp_rx_payload_direct_into(deferred_sink),
        }
    }

    pub(super) fn probe_rx_payload(&self) -> Option<Option<bool>> {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .and_then(NetworkTransport::probe_smp_rx_payload),
            Self::Transport(net) => net.probe_smp_rx_payload(),
        }
    }

    pub(super) fn rx_probe_is_unscannable(&self, rx_probe: Option<Option<bool>>) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(|net| net.rx_probe_is_unscannable(rx_probe)),
            Self::Transport(net) => net.rx_probe_is_unscannable(rx_probe),
        }
    }

    pub(super) fn is_smp_clean(&self) -> bool {
        self.smp_settlement()
            == crate::connection::transport::network_transport::SmpSettlement::Clean
    }

    pub(super) fn granted_growth(&self) -> u32 {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .map_or(0, NetworkTransport::smp_granted_growth),
            Self::Transport(net) => net.smp_granted_growth(),
        }
    }

    pub(super) fn sid(&self) -> Option<u16> {
        let net = match self {
            Self::Client(client) => client.transport.as_network()?,
            Self::Transport(net) => net.as_ref(),
        };
        net.smp_session_weak()
            .and_then(|w| w.upgrade())
            .map(|s| s.sid())
    }

    pub(super) fn unread_has_fatal_error_with_exact_epochs(&self) -> (bool, Option<(u64, u64)>) {
        match self {
            Self::Client(client) => client.transport.as_network().map_or(
                (false, None),
                NetworkTransport::unread_has_fatal_error_with_exact_epochs,
            ),
            Self::Transport(net) => net.unread_has_fatal_error_with_exact_epochs(),
        }
    }

    pub(super) fn session_identity(&self) -> Option<(usize, u64)> {
        let net = match self {
            Self::Client(client) => client.transport.as_network()?,
            Self::Transport(net) => net.as_ref(),
        };
        let sess = net.smp_session_weak()?.upgrade()?;
        Some((Arc::as_ptr(&sess) as usize, sess.checkout_generation()))
    }

    pub(super) fn smp_session_weak(
        &self,
    ) -> Option<std::sync::Weak<crate::connection::transport::smp::SmpSession>> {
        let net = match self {
            Self::Client(client) => client.transport.as_network()?,
            Self::Transport(net) => net.as_ref(),
        };
        net.smp_session_weak()
    }

    pub(super) fn has_late_payload_since(&self, observed: (u64, u64)) -> bool {
        self.smp_session_weak()
            .and_then(|w| w.upgrade())
            .is_some_and(|s| s.has_late_payload_since(observed))
    }

    /// Atomically evaluates `(rx_probe_is_unscannable, has_late_payload_since)`
    /// under a single `entry.core` lock (`Round-25 #5`).
    pub(super) fn rx_unscannable_and_late_since(
        &self,
        rx_probe: Option<Option<bool>>,
        observed: Option<(u64, u64)>,
    ) -> (bool, bool) {
        let Some(sess) = self.smp_session_weak().and_then(|w| w.upgrade()) else {
            return (false, false);
        };
        match (rx_probe, observed) {
            (Some(probe), Some(obs)) => sess.rx_unscannable_and_late_since(probe, obs),
            (Some(probe), None) => (sess.rx_probe_is_unscannable(probe), false),
            (None, Some(obs)) => (false, sess.has_late_payload_since(obs)),
            (None, None) => (false, false),
        }
    }
}

/// How [`MarsSessionCache`] takes in a clean session.
pub(super) enum Admission {
    Push,
    /// Push, handing back the cached entry at this index to be closed.
    Replace(usize),
    /// Hand the session back to be closed.
    Reject,
}

/// Bounded cache of up to [`super::DEFAULT_MARS_SESSION_CACHE_CAPACITY`] clean
/// SMP sessions, handed out most recently cached first, except that a session
/// holding receive-window growth goes first.
///
/// Growth is credit a session already advertised: `WNDW` never regresses
/// (`MC-SMP 3.1.5.1`), so it returns to the connection's pool only when the
/// session closes. A cached session keeps it, sparing the next large read the
/// ramp from the base window (`docs/protocols/spec-ambiguities.md`,
/// `MC-SMP 3.1.3.1 / 3.1.5.2.3`); it has no request, so the server sends nothing
/// on it meanwhile. The cache keeps at most one grown session, the one holding
/// the most growth, and closes the other, so growth split across sessions while
/// they ran concurrently does not stay split once they idle.
pub(super) struct MarsSessionCache {
    sessions: Vec<CachedMarsSession>,
    /// Dispositions with active `rx_verification_pending` keyed by exact
    /// `(Arc::as_ptr(&SmpSession) as usize, checkout_generation)` so
    /// [`Self::pop`] keeps unverified sessions inaccessible even after
    /// `prepare_for_mars_cache()` detaches `client.mars_state` or on guard
    /// rollback (`Round-20 #5`, `Round-21 #1`).
    pending_rx: Vec<(usize, u64, Arc<MarsClientDisposition>)>,
    capacity: usize,
}

/// Typed outcome of attempting to admit a session into [`MarsSessionCache`],
/// carrying any confirmed `io.rx` prefix or known-fatal rejection straight to
/// unlocked retirement so callers never re-probe across transient contention.
pub(super) enum CachePushOutcome {
    /// Entry was cached cleanly with no eviction.
    Admitted,
    /// Incoming entry was rejected or an older entry was evicted; dispose
    /// unlocked using optional `rx_probe` (reused for incoming rejections to
    /// avoid double-probing).
    Dispose {
        entry: CachedMarsSession,
        rx_probe: Option<Option<Option<bool>>>,
    },
    /// Entry held a confirmed same-SID `io.rx` `DATA` prefix (`Some(true)`) or
    /// known-fatal unread/scanned error; caller MUST retire immediately without
    /// re-probing `io.rx`.
    Retire(CachedMarsSession),
}

impl MarsSessionCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            sessions: Vec::with_capacity(capacity),
            pending_rx: Vec::new(),
            capacity,
        }
    }

    pub(super) fn mark_pending_rx(
        &mut self,
        session_ptr: usize,
        checkout_gen: u64,
        disp: Arc<MarsClientDisposition>,
    ) {
        self.pending_rx.retain(|(p, g, d)| {
            !(*p == session_ptr && *g == checkout_gen) && d.has_pending_rx_verification()
        });
        self.pending_rx.push((session_ptr, checkout_gen, disp));
    }

    fn is_pending_rx(&self, cached: &CachedMarsSession) -> bool {
        cached.session_identity().is_some_and(|(ptr, cg)| {
            self.pending_rx
                .iter()
                .any(|(p, g, d)| *p == ptr && *g == cg && d.has_pending_rx_verification())
        })
    }

    /// The grown session if one is cached, else the most recently cached one,
    /// which the caller checks outside the lock: a transport is never dropped
    /// while the cache is locked, since dropping one can end the connection (see
    /// `NetworkTransport`'s `Drop`).
    pub(super) fn pop(&mut self) -> Option<CachedMarsSession> {
        self.pending_rx
            .retain(|(_, _, d)| d.has_pending_rx_verification());
        // Keep sessions with pending asynchronous RX verification inaccessible
        // to checkout until their verifier resolves or retires (`Round-20 #5`).
        if let Some(grown) = self
            .sessions
            .iter()
            .position(|cached| !self.is_pending_rx(cached) && cached.granted_growth() > 0)
        {
            return Some(self.sessions.remove(grown));
        }
        let pos = self
            .sessions
            .iter()
            .rposition(|cached| !self.is_pending_rx(cached))?;
        Some(self.sessions.remove(pos))
    }

    /// Removes and returns the cached entry matching `sid`, if present (used
    /// when a just-pushed session acquires pending RX verification or late
    /// inbound payload before `lifecycle` unlocks, `Round-20 #4/#5`).
    pub(super) fn remove_by_sid(&mut self, sid: u16) -> Option<CachedMarsSession> {
        let pos = self
            .sessions
            .iter()
            .position(|cached| cached.sid() == Some(sid))?;
        Some(self.sessions.remove(pos))
    }

    pub(super) fn remove_by_identity(
        &mut self,
        sid: u16,
        session_ptr: usize,
        checkout_gen: u64,
    ) -> Option<CachedMarsSession> {
        let pos = self.sessions.iter().position(|cached| {
            cached.sid() == Some(sid)
                && cached.session_identity() == Some((session_ptr, checkout_gen))
        })?;
        Some(self.sessions.remove(pos))
    }

    pub(super) fn contains_sid(&self, sid: u16) -> bool {
        self.sessions.iter().any(|cached| cached.sid() == Some(sid))
    }

    /// Re-inserts a fenced `pending_rx` entry back into `session_cache` when a
    /// post-scan second empty-cell hold forces re-deferral (`Round-23 #3`),
    /// avoiding dropping the transport while the second cell hold is active.
    pub(super) fn push_fenced_redefer(&mut self, entry: CachedMarsSession) {
        self.sessions.push(entry);
    }

    /// How a session holding `growth` is taken in: a grown session replaces a
    /// cached one holding less growth (it stays on a tie), and the least recently
    /// cached session when the cache is full. Entries with pending asynchronous
    /// RX verification are fenced from eviction/replacement (`Round-22 #4`) so
    /// their own verifier reconciles or retires them without colliding with a
    /// replacement check-in.
    fn admission(&self, growth: u32) -> Admission {
        if self.capacity == 0 {
            return Admission::Reject;
        }
        if growth > 0 {
            if let Some(grown) = self
                .sessions
                .iter()
                .position(|cached| cached.granted_growth() > 0)
            {
                return if self.sessions[grown].granted_growth() < growth
                    && !self.is_pending_rx(&self.sessions[grown])
                {
                    Admission::Replace(grown)
                } else {
                    Admission::Reject
                };
            }
            if self.sessions.len() == self.capacity {
                return match self
                    .sessions
                    .iter()
                    .position(|cached| !self.is_pending_rx(cached))
                {
                    Some(victim) => Admission::Replace(victim),
                    None => Admission::Reject,
                };
            }
        }
        if self.sessions.len() < self.capacity {
            Admission::Push
        } else {
            Admission::Reject
        }
    }

    /// Caches `entry` as `admission` decides, handing back what is not kept for
    /// the caller to drop once the lock is released.
    fn admit(
        &mut self,
        entry: CachedMarsSession,
        admission: Admission,
    ) -> Option<CachedMarsSession> {
        let replaced = match admission {
            Admission::Reject => {
                debug!("Closing a MARS session the session cache does not keep");
                return Some(entry);
            }
            Admission::Push => None,
            Admission::Replace(index) => Some(self.sessions.remove(index)),
        };
        self.sessions.push(entry);
        replaced
    }

    /// Caches a clean transport, or hands back a dirty or unkept one, or the
    /// session it replaces, for the caller to drop once the lock is released.
    #[cfg(test)]
    pub(super) fn push(&mut self, transport: NetworkTransport) -> Option<CachedMarsSession> {
        let mut hook = crate::connection::transport::smp::DeferredFailureHook::none();
        let outcome = self.push_with_outcome(transport, &mut hook);
        hook.fire();
        match outcome {
            CachePushOutcome::Admitted => None,
            CachePushOutcome::Dispose { entry, .. } | CachePushOutcome::Retire(entry) => {
                Some(entry)
            }
        }
    }

    /// True if any cached session currently holds unread or fatal data.
    pub(super) fn has_any_unread_or_fatal_data(&self) -> bool {
        self.sessions
            .iter()
            .any(CachedMarsSession::has_unread_or_fatal_data)
    }

    /// Classifies a displaced cached entry *while `lifecycle` is still held*,
    /// promoting any fatal or confirmed-same-SID-`io.rx`-prefix entry straight
    /// to `CachePushOutcome::Retire` so `finish_cache_push` publishes
    /// `BrokenUnrecoverable` + the lock-free mux stop gate before releasing
    /// `lifecycle` (blocking pre-admitted sibling `SYN`s).
    fn classify_evicted(
        evicted: CachedMarsSession,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> CachePushOutcome {
        let rx_probe = evicted.probe_rx_payload_direct_into(deferred_sink);
        if evicted.has_unread_fatal_error() || rx_probe == Some(Some(true)) {
            CachePushOutcome::Retire(evicted)
        } else {
            CachePushOutcome::Dispose {
                entry: evicted,
                rx_probe: Some(rx_probe),
            }
        }
    }

    /// Caches a clean transport, returning a typed [`CachePushOutcome`] and
    /// depositing any deferred physical-failure hook into `deferred_sink`
    /// inside `SmpIoGuard::drop` (unwind-safe) so callers holding `lifecycle` +
    /// `session_cache` release both locks before firing the hook while retiring
    /// confirmed same-SID `io.rx` prefixes or known-fatal sessions without
    /// re-probing.
    pub(super) fn push_with_outcome(
        &mut self,
        mut transport: NetworkTransport,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> CachePushOutcome {
        let rx_probe = transport.probe_smp_rx_payload_into(deferred_sink);
        if transport.unread_has_fatal_error() || rx_probe == Some(Some(true)) {
            return CachePushOutcome::Retire(CachedMarsSession::Transport(Box::new(transport)));
        }
        if !transport.is_smp_clean() {
            return CachePushOutcome::Dispose {
                entry: CachedMarsSession::Transport(Box::new(transport)),
                rx_probe: Some(rx_probe),
            };
        }
        self.pending_rx
            .retain(|(_, _, d)| d.has_pending_rx_verification());
        let admission = self.admission(transport.smp_granted_growth());
        if matches!(admission, Admission::Reject) {
            return CachePushOutcome::Dispose {
                entry: CachedMarsSession::Transport(Box::new(transport)),
                rx_probe: Some(rx_probe),
            };
        }
        prepare_for_session_cache(&mut transport);
        match self.admit(CachedMarsSession::Transport(Box::new(transport)), admission) {
            None => CachePushOutcome::Admitted,
            Some(evicted) => Self::classify_evicted(evicted, deferred_sink),
        }
    }

    /// Caches a clean, already-reset child [`TdsClient`] whose settlement was
    /// already verified `Clean`, or hands back an unclean or unkept one, or the
    /// session it replaces, for the caller to drop once the lock is released.
    #[cfg(test)]
    pub(super) fn push_clean_client(
        &mut self,
        client: Box<TdsClient>,
    ) -> Option<CachedMarsSession> {
        let mut hook = crate::connection::transport::smp::DeferredFailureHook::none();
        let outcome = self.push_clean_client_with_outcome(client, &mut hook);
        hook.fire();
        match outcome {
            CachePushOutcome::Admitted => None,
            CachePushOutcome::Dispose { entry, .. } | CachePushOutcome::Retire(entry) => {
                Some(entry)
            }
        }
    }

    /// Caches a clean, already-reset child [`TdsClient`], returning a typed
    /// [`CachePushOutcome`] and depositing any deferred physical-failure hook
    /// into `deferred_sink` inside `SmpIoGuard::drop` (unwind-safe) so callers
    /// holding `lifecycle` + `session_cache` release both locks before firing.
    pub(super) fn push_clean_client_with_outcome(
        &mut self,
        mut client: Box<TdsClient>,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> CachePushOutcome {
        let Some(transport) = client.transport.as_network_mut() else {
            return CachePushOutcome::Dispose {
                entry: CachedMarsSession::Client(client),
                rx_probe: None,
            };
        };
        let rx_probe = transport.probe_smp_rx_payload_into(deferred_sink);
        if transport.unread_has_fatal_error() || rx_probe == Some(Some(true)) {
            return CachePushOutcome::Retire(CachedMarsSession::Client(client));
        }
        if !transport.is_smp_clean() {
            return CachePushOutcome::Dispose {
                entry: CachedMarsSession::Client(client),
                rx_probe: Some(rx_probe),
            };
        }
        self.pending_rx
            .retain(|(_, _, d)| d.has_pending_rx_verification());
        let admission = self.admission(transport.smp_granted_growth());
        if matches!(admission, Admission::Reject) {
            return CachePushOutcome::Dispose {
                entry: CachedMarsSession::Client(client),
                rx_probe: Some(rx_probe),
            };
        }
        prepare_for_session_cache(transport);
        match self.admit(CachedMarsSession::Client(client), admission) {
            None => CachePushOutcome::Admitted,
            Some(evicted) => Self::classify_evicted(evicted, deferred_sink),
        }
    }

    /// Empties the cache, handing the sessions back to be dropped unlocked.
    pub(super) fn clear(&mut self) -> Vec<CachedMarsSession> {
        let Self {
            sessions,
            pending_rx,
            capacity: _,
        } = self;
        pending_rx.clear();
        std::mem::take(sessions)
    }

    #[cfg(test)]
    pub(super) fn iter_sids_for_test(&self) -> impl Iterator<Item = u16> + '_ {
        self.sessions.iter().map(|entry| match entry {
            CachedMarsSession::Client(c) => c
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid(),
            CachedMarsSession::Transport(t) => t.smp_session_for_test().sid(),
        })
    }

    pub(super) fn len(&self) -> usize {
        self.sessions.len()
    }
}

/// Readies a transport to idle in the session cache: nothing left to read,
/// receive arenas released, and no reset hook or armed reset of the request
/// that used it.
pub(super) fn prepare_for_session_cache(transport: &mut NetworkTransport) {
    crate::io::packet_reader::TdsPacketReader::reset_reader(transport);
    transport.release_smp_recv_arena();
    transport.set_on_reset_enqueued(None);
    transport.set_carrier_disposition(None);
    transport.reset_inbound_fatal_scanner();
    transport.clear_reset_arm();
    transport.set_pending_bulk_load_preamble(false);
}
