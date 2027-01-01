// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Core [`MarsConnection`] lifecycle, session pool, admission, and carrier hooks.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::Notify;

use crate::connection::client_context::ClientContext;
use crate::connection::execution_context::ExecutionContext;
use crate::connection::session_recovery::RecoveryContext;
use crate::connection::tds_client::{MarsClientCheckin, TdsClient};
use crate::connection::transport::any_transport::AnyTransport;
use crate::connection::transport::network_transport::{
    NetworkTransport, SmpSettlement, SmpTransportTemplate,
};
use crate::connection::transport::smp::{ReuseProbe, SmpMultiplexer};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};
use crate::handler::handler_factory::NegotiatedSettings;
use crate::message::messages::ResetConnectionMode;

use super::DEFAULT_MARS_SESSION_CACHE_CAPACITY;
#[cfg(any(test, feature = "test-util"))]
use super::state::MarsSettlementCounts;
#[cfg(test)]
use super::state::command_deadline;
use super::state::{
    ActiveRequestToken, AdmittedMarsOp, CachePushOutcome, CachedMarsSession,
    ConnectionLifecycleState, Lifecycle, LifecycleGuard, MarsSessionCache, RequestInterval,
    ResetCarrierGuard, ResetPhase, SharedEnvState, SharedPreparedState, TransactionState,
    bounded_wait,
};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Unwind-safe RAII finisher for child disposal (`checkin_client` and
/// `dispose_classified_client`): fails closed via `mark_unrecoverable()` before
/// clearing `InProgress` if an unwind interrupts disposal before completion,
/// and releases any deferred carrier re-arm atomically under `lifecycle -> phase`
/// on normal completion.
struct FinishDisposal<'a> {
    mars: &'a MarsConnection,
    disposition: Option<Arc<super::MarsClientDisposition>>,
    session: Option<Arc<crate::connection::transport::smp::SmpSession>>,
    classified_epochs: Option<(u64, u64)>,
    checkout_gen: Option<u64>,
    /// Authoritative transport fatal scanner cloned before disposal so
    /// detached/ordinary children never rely on unmirrored carrier dequeue
    /// epochs (`Round-20 #4`).
    base_scanner:
        Option<crate::connection::transport::network_transport::UnframedTdsServerErrorScanner>,
    completed: bool,
    /// Set once clean `checkin_client` atomically completed disposal inside
    /// `finish_cache_push_inner`'s `lifecycle` lock (`#1`), preventing
    /// any duplicate post-unlock check.
    disarmed: bool,
}

impl Drop for FinishDisposal<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if !self.completed {
            self.mars.mark_unrecoverable();
            if let Some(disp) = self.disposition.as_ref() {
                let _ = disp.finish_disposal();
            }
            return;
        }
        if let Some(disp) = self.disposition.as_ref() {
            self.mars.finish_disposal_and_rearm(
                disp,
                self.session.as_ref(),
                self.classified_epochs,
                self.checkout_gen,
                self.base_scanner.as_ref(),
            );
        }
    }
}

/// Shared physical MARS connection backing logical `[MC-SMP]` sessions.
///
/// Lock order (outermost to innermost; never drop evicted cached sessions or
/// clients while holding any lock):
/// `lifecycle` → `internal_txn` / `txn_state` / `shared_recovery` /
/// `shared_prepared` → `shared_env` / `session_cache` / `multiplexer`
/// (`template`, `negotiated_template`, `spare_settings`, and
/// `unparsed_settlements` are leaf locks).
#[allow(dead_code)]
pub(crate) struct MarsConnection {
    self_weak: Weak<Self>,
    pub(super) multiplexer: Mutex<Arc<SmpMultiplexer>>,
    pub(super) template: Mutex<SmpTransportTemplate>,
    pub(super) session_cache: Mutex<MarsSessionCache>,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) reset_notify: Notify,
    pub(crate) idle_notify: Notify,
    pub(crate) txn_state: Mutex<TransactionState>,
    /// Owner of an open internal bulk-copy transaction. Enforced as a mandatory
    /// caller-side pre-dispatch gate via [`Self::check_internal_transaction`]
    /// before request dispatch, not inside [`Self::admit_request_until`].
    pub(super) internal_txn: Mutex<Weak<()>>,
    pub(crate) shared_env: Mutex<SharedEnvState>,
    pub(crate) shared_prepared: Mutex<SharedPreparedState>,
    pub(crate) shared_recovery: Mutex<Box<RecoveryContext>>,
    pub(super) login_context: Option<Arc<ClientContext>>,
    pub(super) negotiated_template: Mutex<NegotiatedSettings>,
    /// Settings of dropped (non-cached) session clients reused within the same login.
    pub(super) spare_settings: Mutex<Vec<NegotiatedSettings>>,
    #[cfg(any(test, feature = "test-util"))]
    pub(super) unparsed_settlements: Mutex<MarsSettlementCounts>,
    /// Test-only deterministic pause hook run after a successful entry bounds
    /// check and immediately before acquiring `lifecycle` in `admit_request_until`
    /// and `wait_until_idle`.
    #[cfg(test)]
    pub(super) before_lifecycle_lock_for_test: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(super) after_checkin_session_rx_probe_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) before_session_cache_lock_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) before_reconcile_rejected_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) after_cache_push_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) after_stale_pop_reconcile_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) before_resolve_inconclusive_rx_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) before_redefer_drop_step_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(super) before_publish_unrecoverable_mux_lock_for_test:
        Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl std::fmt::Debug for MarsConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lc = {
            let mut guard = self.lifecycle.lock();
            self.effective_lifecycle_locked(&mut guard)
        };
        f.debug_struct("MarsConnection")
            .field("lifecycle", &lc)
            .field("cached_sessions", &self.cached_session_count())
            .finish()
    }
}

/// Context carried across deferred `SmpReadCell` RX verification callbacks
/// (`Round-20 #1/#6`).
pub(super) struct DeferredRxContext {
    pub(super) disp: Arc<super::MarsClientDisposition>,
    pub(super) sess: Arc<crate::connection::transport::smp::SmpSession>,
    pub(super) obs_epochs: (u64, u64),
    pub(super) expected_checkout_gen: u64,
    pub(super) verifier_gen: u64,
    pub(super) mode: Option<ResetConnectionMode>,
    pub(super) base_scanner:
        Option<crate::connection::transport::network_transport::UnframedTdsServerErrorScanner>,
}

/// Disposal context carried atomically into `finish_cache_push_inner` under
/// `lifecycle` so check-in disposal completes before releasing the lock (`#1`).
struct CachePushDisposal<'a> {
    disp: &'a Arc<super::MarsClientDisposition>,
    session: Option<&'a Arc<crate::connection::transport::smp::SmpSession>>,
    classified_epochs: Option<(u64, u64)>,
    expected_cg: Option<u64>,
}

/// Exact `(session_ptr, (enqueued, dequeued))` payload epochs scanned for a
/// specific logical session instance so replacement check-ins never import an
/// evicted session's epochs (`Round-21 #2`).
type SessionPayloadEpochs = (usize, (u64, u64));

/// Entry queued for post-`lifecycle` drop in [`DeferredCacheAction::Drop`],
/// carrying its exact scanned epoch baseline (`Round-24 #3`) and whether drop
/// must wait for unlocked RX verification before emitting `FIN` (`Round-25 #6`).
struct DeferredDropDisposition {
    disp: Arc<super::MarsClientDisposition>,
    verifier_gen: u64,
    mode: Option<ResetConnectionMode>,
}

struct DeferredDropEntry {
    entry: CachedMarsSession,
    baseline: Option<(u64, u64)>,
    defer_rx_verify: bool,
    disposition: Option<DeferredDropDisposition>,
}

/// Unlocked post-`lifecycle` action produced by
/// [`MarsConnection::reconcile_rejected_cached_entry_locked`] and
/// [`MarsConnection::finish_cache_push`].
enum DeferredCacheAction {
    None,
    Retire {
        entry: CachedMarsSession,
        cached: Vec<CachedMarsSession>,
        mux: Arc<SmpMultiplexer>,
    },
    /// Lifecycle transitioned to `BrokenUnrecoverable` because the physical
    /// multiplexer was already stopping/dead (e.g., graceful `shutdown(true)`
    /// drain): drop entries and wake BOTH `reset_notify` and `idle_notify`
    /// waiters WITHOUT calling `mux.abort()` (`Round-24 #5`).
    RetireWithoutAbort(Vec<CachedMarsSession>),
    /// Disqualifiers (if any) were already reconciled under `lifecycle`;
    /// drop (or defer-verify before drop) outside all locks.
    Drop(Vec<DeferredDropEntry>),
}

#[allow(dead_code)]
pub(super) type DeferredRxStepResult = (
    bool,
    bool,
    Vec<CachedMarsSession>,
    Option<Arc<SmpMultiplexer>>,
    Option<(u64, u64)>,
);

impl MarsConnection {
    pub(crate) fn new(
        multiplexer: Arc<SmpMultiplexer>,
        template: SmpTransportTemplate,
        negotiated_settings: &NegotiatedSettings,
        mut recovery_context: RecoveryContext,
    ) -> Arc<Self> {
        let shared_env = SharedEnvState::from_negotiated(negotiated_settings);
        let negotiated_clone = Self::clone_negotiated_settings(negotiated_settings);
        let login_context = recovery_context.client_context.take().map(Arc::from);
        let conn = Arc::new_cyclic(|weak| Self {
            self_weak: weak.clone(),
            multiplexer: Mutex::new(Arc::clone(&multiplexer)),
            template: Mutex::new(template),
            session_cache: Mutex::new(MarsSessionCache::new(DEFAULT_MARS_SESSION_CACHE_CAPACITY)),
            lifecycle: Lifecycle::new(ConnectionLifecycleState::Live {
                active_requests: 0,
                reset: ResetPhase::Idle,
                generation: 1,
            }),
            reset_notify: Notify::new(),
            idle_notify: Notify::new(),
            txn_state: Mutex::new(TransactionState::default()),
            internal_txn: Mutex::new(Weak::new()),
            shared_env: Mutex::new(shared_env),
            shared_prepared: Mutex::new(SharedPreparedState::new()),
            shared_recovery: Mutex::new(Box::new(recovery_context)),
            login_context,
            negotiated_template: Mutex::new(negotiated_clone),
            spare_settings: Mutex::new(Vec::new()),
            #[cfg(any(test, feature = "test-util"))]
            unparsed_settlements: Mutex::new(MarsSettlementCounts::default()),
            #[cfg(test)]
            before_lifecycle_lock_for_test: Mutex::new(None),
            #[cfg(test)]
            after_checkin_session_rx_probe_for_test: Mutex::new(None),
            #[cfg(test)]
            before_session_cache_lock_for_test: Mutex::new(None),
            #[cfg(test)]
            before_reconcile_rejected_for_test: Mutex::new(None),
            #[cfg(test)]
            after_cache_push_for_test: Mutex::new(None),
            #[cfg(test)]
            after_stale_pop_reconcile_for_test: Mutex::new(None),
            #[cfg(test)]
            before_resolve_inconclusive_rx_for_test: Mutex::new(None),
            #[cfg(test)]
            before_redefer_drop_step_for_test: Mutex::new(None),
            #[cfg(test)]
            before_publish_unrecoverable_mux_lock_for_test: Mutex::new(None),
        });
        Self::install_failure_hook(&conn, &multiplexer);
        conn
    }

    fn install_failure_hook(conn: &Arc<Self>, mux: &Arc<SmpMultiplexer>) {
        let weak = Arc::downgrade(conn);
        mux.set_on_physical_failure(move |retired| {
            if let Some(mars) = weak.upgrade() {
                mars.on_physical_transport_failure(retired);
            }
        });
    }

    pub(super) fn clone_negotiated_settings(ns: &NegotiatedSettings) -> NegotiatedSettings {
        ns.clone_for_mars_session()
    }

    pub(super) fn multiplexer_is_dead_locked(&self) -> bool {
        lock_unpoisoned(&self.multiplexer).is_stopping_or_dead()
    }

    /// Promotes `BrokenIdle -> BrokenUnrecoverable` in place whenever the
    /// current multiplexer was explicitly retired (for example, via a late raw
    /// `receive_token(ERROR 20)` or `Drop` after physical EOF already published
    /// `BrokenIdle`), keeping every lifecycle observer, `current_generation()`,
    /// `claim_internal_transaction()`, `wait_until_idle()`, reset/revoke, and
    /// admission strictly consistent.
    fn effective_lifecycle_locked(
        &self,
        lc: &mut super::LifecycleGuard<'_>,
    ) -> ConnectionLifecycleState {
        if matches!(**lc, ConnectionLifecycleState::BrokenIdle { .. })
            && lock_unpoisoned(&self.multiplexer).is_retired()
        {
            lc.publish_unrecoverable();
        }
        **lc
    }

    /// Publishes the lock-free multiplexer stop gate (`request_abort_lock_free`)
    /// and terminal `generation = 0` (`BrokenUnrecoverable`) strictly BEFORE
    /// any `Done` publication (`with_finish_disposal`) or `session_cache` lock
    /// acquisition (`Round-22 #2`).
    pub(super) fn publish_unrecoverable_locked(
        &self,
        lc: &mut super::LifecycleGuard<'_>,
    ) -> Arc<SmpMultiplexer> {
        #[cfg(test)]
        {
            let hook = lock_unpoisoned(&self.before_publish_unrecoverable_mux_lock_for_test).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let mux = self.clone_multiplexer_and_request_abort_locked();
        lc.publish_unrecoverable();
        mux
    }

    pub(super) fn mark_pending_rx_locked(
        &self,
        sess: &Arc<crate::connection::transport::smp::SmpSession>,
        checkout_gen: u64,
        disp: Arc<super::MarsClientDisposition>,
    ) {
        lock_unpoisoned(&self.session_cache).mark_pending_rx(
            Arc::as_ptr(sess) as usize,
            checkout_gen,
            disp,
        );
    }

    pub(super) fn clear_session_cache_locked(&self) -> Vec<CachedMarsSession> {
        lock_unpoisoned(&self.session_cache).clear()
    }

    pub(super) fn clone_multiplexer_and_request_abort_locked(&self) -> Arc<SmpMultiplexer> {
        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        mux.request_abort_lock_free();
        mux
    }

    fn is_recovery_eligible_locked(&self) -> bool {
        self.login_context
            .as_deref()
            .is_some_and(|c| c.connect_retry_count > 0)
            && {
                let rec = lock_unpoisoned(&self.shared_recovery);
                rec.session_recovery_negotiated
                    && !rec.validation_failed
                    && rec.session_state_table.is_session_recoverable()
            }
    }

    /// Atomically records physical transport failure (`MS-TDS 2.2.6.4`): enters
    /// `BrokenIdle` only when idle with no active transaction, no in-flight reset,
    /// recovery negotiated and eligible, and not retired by an unsettled session.
    /// Evaluates every guard under `lifecycle` (`lifecycle` -> `txn_state` ->
    /// `shared_recovery`) and asks `retired` under the same lock.
    pub(crate) fn on_physical_transport_failure(&self, retired: &dyn Fn() -> bool) {
        let cached = {
            let mut lc = self.lifecycle.lock();
            match *lc {
                ConnectionLifecycleState::Live {
                    active_requests: 0,
                    reset: ResetPhase::Idle | ResetPhase::Armed(_),
                    generation,
                } => {
                    let has_active_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                    let recovery_eligible = self.is_recovery_eligible_locked();
                    // Detach and inspect cached sessions under `lifecycle -> session_cache`
                    // before publishing `BrokenIdle`: unsolicited unread/fatal `DATA`
                    // queued on an idle cached session or a truncated frame left in
                    // `io.rx` at physical EOF disqualifies recovery (entries are still
                    // dropped outside all locks).
                    let cached = lock_unpoisoned(&self.session_cache).clear();
                    let has_dirty_cached = cached
                        .iter()
                        .any(CachedMarsSession::has_unread_or_fatal_data);
                    let has_truncated_rx =
                        lock_unpoisoned(&self.multiplexer).had_truncated_rx_on_failure();
                    *lc = if !has_dirty_cached
                        && !has_truncated_rx
                        && !has_active_txn
                        && recovery_eligible
                        && !retired()
                    {
                        ConnectionLifecycleState::BrokenIdle { generation }
                    } else {
                        ConnectionLifecycleState::BrokenUnrecoverable
                    };
                    cached
                }
                ConnectionLifecycleState::Live { .. }
                | ConnectionLifecycleState::BrokenIdle { .. } => {
                    lc.publish_unrecoverable();
                    lock_unpoisoned(&self.session_cache).clear()
                }
                ConnectionLifecycleState::Recovering { .. }
                | ConnectionLifecycleState::BrokenUnrecoverable => {
                    lock_unpoisoned(&self.session_cache).clear()
                }
            }
        };
        drop(cached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    /// Permanently enters `BrokenUnrecoverable` and aborts the physical multiplexer.
    pub(crate) fn mark_unrecoverable(&self) {
        let (cached, mux) = {
            let mut lc = self.lifecycle.lock();
            let mux = self.publish_unrecoverable_locked(&mut lc);
            let cached = lock_unpoisoned(&self.session_cache).clear();
            (cached, mux)
        };
        mux.abort();
        drop(cached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    /// True once `BrokenUnrecoverable` (or `BrokenIdle` whose current mux was
    /// subsequently retired via late `request_retire`); unretired `BrokenIdle`
    /// is not reported dead.
    pub(crate) fn is_dead(&self) -> bool {
        if self.lifecycle.generation() == 0 {
            return true;
        }
        if !lock_unpoisoned(&self.multiplexer).is_retired() {
            return false;
        }
        let mut lc = self.lifecycle.lock();
        matches!(
            self.effective_lifecycle_locked(&mut lc),
            ConnectionLifecycleState::BrokenUnrecoverable
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn abort_transport(&self) {
        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        mux.abort();
    }

    pub(crate) fn awaits_recovery(&self) -> bool {
        let mut lc = self.lifecycle.lock();
        matches!(
            self.effective_lifecycle_locked(&mut lc),
            ConnectionLifecycleState::BrokenIdle { .. }
        )
    }

    pub(crate) fn current_generation(&self) -> u64 {
        let generation = self.lifecycle.generation();
        if generation == 0 || !lock_unpoisoned(&self.multiplexer).is_retired() {
            return generation;
        }
        let mut lc = self.lifecycle.lock();
        self.effective_lifecycle_locked(&mut lc).generation()
    }

    pub(crate) fn cached_session_count(&self) -> usize {
        lock_unpoisoned(&self.session_cache).len()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn window_growths(&self) -> u64 {
        lock_unpoisoned(&self.multiplexer).window_growths()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn unparsed_settlements(&self) -> MarsSettlementCounts {
        *lock_unpoisoned(&self.unparsed_settlements)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn session_recovery_disabled(&self) -> bool {
        lock_unpoisoned(&self.shared_recovery)
            .session_state_table
            .master_recovery_disabled
    }

    pub(crate) fn active_request_count(&self) -> usize {
        match *self.lifecycle.lock() {
            ConnectionLifecycleState::Live {
                active_requests, ..
            } => active_requests as usize,
            _ => 0,
        }
    }

    /// Claims the connection for an internal bulk-copy transaction, requiring
    /// no active requests beyond the claimant's own `own_requests`.
    pub(crate) fn claim_internal_transaction(&self, own_requests: usize) -> TdsResult<Arc<()>> {
        let usage = |msg: &str| Err(Error::UsageError(msg.to_string()));
        const EXCLUSIVE_MSG: &str = "UseInternalTransaction requires exclusive use of a MARS \
             connection: other requests are active, and a transaction begun on one session is \
             shared by all.";
        let mut lc = self.lifecycle.lock();
        match self.effective_lifecycle_locked(&mut lc) {
            ConnectionLifecycleState::Live {
                active_requests,
                reset,
                ..
            } => {
                let active = active_requests as usize;
                if own_requests > active {
                    return usage(
                        "Cannot claim an internal transaction for more requests than are admitted",
                    );
                }
                if matches!(reset, ResetPhase::InFlight(_)) && own_requests == 0 {
                    return usage(
                        "Cannot claim an internal transaction while another request carries an in-flight connection reset",
                    );
                }
                if active > own_requests {
                    return usage(EXCLUSIVE_MSG);
                }
            }
            ConnectionLifecycleState::BrokenIdle { .. } if own_requests > 0 => {
                return usage(
                    "Cannot claim an internal transaction for an active request on an idle-broken connection",
                );
            }
            ConnectionLifecycleState::BrokenIdle { .. } => {}
            ConnectionLifecycleState::Recovering { .. } => {
                return usage(
                    "Cannot claim an internal transaction while MARS connection recovery is in progress",
                );
            }
            ConnectionLifecycleState::BrokenUnrecoverable => {
                return Err(Error::ConnectionClosed(
                    "MARS connection is closed or broken".into(),
                ));
            }
        }
        let mut owner = lock_unpoisoned(&self.internal_txn);
        if owner.strong_count() > 0 {
            return usage(EXCLUSIVE_MSG);
        }
        let claim = Arc::new(());
        *owner = Arc::downgrade(&claim);
        Ok(claim)
    }

    /// Mandatory caller-side pre-dispatch gate refusing any session other than
    /// `owner` while an internal bulk-copy transaction is open (checked both
    /// before and after admission by request-stamping and transaction callers).
    pub(crate) fn check_internal_transaction(&self, owner: &Weak<()>) -> TdsResult<()> {
        let open = lock_unpoisoned(&self.internal_txn);
        if open.strong_count() > 0 && !open.ptr_eq(owner) {
            return Err(Error::UsageError(
                "A bulk copy's internal transaction is open on this MARS connection; \
                 retry when the bulk copy finishes."
                    .to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn reset_pending(&self) -> bool {
        matches!(
            *self.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                reset: ResetPhase::Armed(_) | ResetPhase::InFlight(_),
                ..
            }
        )
    }

    #[cfg(test)]
    pub(crate) fn reset_is_in_flight(&self) -> bool {
        matches!(
            *self.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                reset: ResetPhase::InFlight(_),
                ..
            }
        )
    }

    /// Verifies quiescence under `lifecycle`, bumps generation (skipping 0),
    /// and optionally arms `reset_mode` without downgrading an already-armed
    /// full `Reset` to `ResetSkipTran`. Returns the held guard so callers can
    /// invalidate session state before publishing the new generation.
    fn bump_generation_if_idle(
        &self,
        reset_mode: Option<ResetConnectionMode>,
        action: &str,
    ) -> TdsResult<(LifecycleGuard<'_>, u64)> {
        let mut lc = self.lifecycle.lock();
        let _ = self.effective_lifecycle_locked(&mut lc);
        let new_gen = match &mut *lc {
            ConnectionLifecycleState::Live {
                active_requests,
                reset,
                generation,
            } => {
                if *active_requests > 0 {
                    return Err(Error::UsageError(format!(
                        "Cannot {action} MARS connection while {} request(s) or cleanup task(s) are active",
                        *active_requests
                    )));
                }
                if matches!(reset, ResetPhase::InFlight(_)) {
                    return Err(Error::UsageError(format!(
                        "Cannot {action} MARS connection while a connection reset is in flight"
                    )));
                }
                if self.multiplexer_is_dead_locked() {
                    // Physical transport already died while a deferred failure
                    // hook has not yet run: never wipe `txn_state` or
                    // `shared_recovery` disqualifiers before RX classification.
                    let has_active_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                    let recovery_eligible = self.is_recovery_eligible_locked();
                    let has_dirty_cached =
                        lock_unpoisoned(&self.session_cache).has_any_unread_or_fatal_data();
                    let detached = if has_active_txn || !recovery_eligible || has_dirty_cached {
                        lc.publish_unrecoverable();
                        lock_unpoisoned(&self.session_cache).clear()
                    } else {
                        Vec::new()
                    };
                    drop(lc);
                    drop(detached);
                    self.reset_notify.notify_waiters();
                    self.idle_notify.notify_waiters();
                    return Err(Error::ConnectionClosed(format!(
                        "Cannot {action} on a closed or broken MARS connection"
                    )));
                }
                if let Some(mode) = reset_mode {
                    let effective = match (*reset, mode) {
                        (
                            ResetPhase::Armed(ResetConnectionMode::Reset),
                            ResetConnectionMode::ResetSkipTran,
                        ) => ResetConnectionMode::Reset,
                        _ => mode,
                    };
                    *reset = ResetPhase::Armed(effective);
                }
                *generation = generation.wrapping_add(1).max(1);
                *generation
            }
            ConnectionLifecycleState::BrokenIdle { generation } => {
                if lock_unpoisoned(&self.multiplexer).is_retired() {
                    lc.publish_unrecoverable();
                    return Err(Error::ConnectionClosed(format!(
                        "Cannot {action} on a retired MARS connection"
                    )));
                }
                *generation = generation.wrapping_add(1).max(1);
                *generation
            }
            ConnectionLifecycleState::Recovering { .. } => {
                return Err(Error::UsageError(format!(
                    "Cannot {action} MARS connection while connection recovery is in progress"
                )));
            }
            ConnectionLifecycleState::BrokenUnrecoverable => {
                return Err(Error::ConnectionClosed(format!(
                    "Cannot {action} on a closed or broken MARS connection"
                )));
            }
        };
        Ok((lc, new_gen))
    }

    /// Verifies quiescence and bumps `generation` to revoke idle handles.
    pub(crate) fn try_revoke_if_idle(&self) -> TdsResult<u64> {
        let (_lc, new_gen) = self.bump_generation_if_idle(None, "recycle/revoke")?;
        Ok(new_gen)
    }

    /// Verifies quiescence, bumps `generation`, invalidates session-bound state
    /// under `lifecycle` before publishing the new generation, and arms
    /// `RESETCONNECTION` (`MS-TDS 2.2.3.1.2`, `2.2.6.4`). On `BrokenIdle`,
    /// nothing is armed because the recovery login resets to initial state.
    pub(crate) fn try_prepare_reset(&self, preserve_transaction: bool) -> TdsResult<u64> {
        let mode = if preserve_transaction {
            ResetConnectionMode::ResetSkipTran
        } else {
            ResetConnectionMode::Reset
        };
        let (lc, new_gen) = self.bump_generation_if_idle(Some(mode), "prepare RESETCONNECTION")?;
        if !preserve_transaction {
            lock_unpoisoned(&self.txn_state).reset();
        }
        lock_unpoisoned(&self.shared_recovery)
            .session_state_table
            .reset();
        lock_unpoisoned(&self.shared_prepared).clear_for_reset_or_reconnect();
        lock_unpoisoned(&self.shared_env).restore_login_defaults();
        drop(lc);
        self.reset_notify.notify_waiters();
        Ok(new_gen)
    }

    fn check_bounds(
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
        what: &str,
    ) -> TdsResult<()> {
        if cancel.is_some_and(|handle| handle.cancel_token.is_cancelled()) {
            return Err(Error::OperationCancelledError(format!(
                "Request cancelled while {what}"
            )));
        }
        if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
            return Err(Error::TimeoutError(TimeoutErrorType::String(format!(
                "Timed out {what}"
            ))));
        }
        Ok(())
    }

    fn check_generation(expected: Option<u64>, actual: u64) -> TdsResult<()> {
        if expected.is_some_and(|exp| exp != actual) {
            return Err(Error::UsageError(
                "MARS request handle was revoked after connection reset, recycle, or reconnect"
                    .to_string(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn pause_before_lifecycle_lock(&self) {
        let hook = lock_unpoisoned(&self.before_lifecycle_lock_for_test).take();
        if let Some((entered_tx, release_rx)) = hook {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        }
    }

    /// Waits until no request/cleanup or reset is in flight, or until `BrokenIdle`.
    pub(crate) async fn wait_until_idle(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        const WHAT: &str = "waiting for MARS requests to finish";
        loop {
            Self::check_bounds(deadline, cancel, WHAT)?;
            #[cfg(test)]
            self.pause_before_lifecycle_lock().await;
            let idle = self.idle_notify.notified();
            let settled = self.reset_notify.notified();
            tokio::pin!(idle, settled);
            idle.as_mut().enable();
            settled.as_mut().enable();
            let state = {
                let mut lc = self.lifecycle.lock();
                Self::check_bounds(deadline, cancel, WHAT)?;
                self.effective_lifecycle_locked(&mut lc)
            };
            match state {
                ConnectionLifecycleState::Live {
                    active_requests: 0,
                    reset: ResetPhase::Idle | ResetPhase::Armed(_),
                    ..
                }
                | ConnectionLifecycleState::BrokenIdle { .. } => return Ok(()),
                ConnectionLifecycleState::BrokenUnrecoverable => {
                    return Err(Error::ConnectionClosed(
                        "MARS connection is closed or broken".to_string(),
                    ));
                }
                ConnectionLifecycleState::Live { .. }
                | ConnectionLifecycleState::Recovering { .. } => {}
            }
            bounded_wait(
                async {
                    tokio::select! {
                        () = idle => {}
                        () = settled => {}
                    }
                },
                deadline,
                cancel,
                WHAT,
            )
            .await?;
        }
    }

    /// True if `mux` is still current and its failure hook has not left `Live`.
    fn failure_unpublished(&self, mux: &Arc<SmpMultiplexer>) -> bool {
        let current = Arc::ptr_eq(&lock_unpoisoned(&self.multiplexer), mux);
        current
            && matches!(
                *self.lifecycle.lock(),
                ConnectionLifecycleState::Live { .. }
            )
    }

    /// Invalidates shared env and recovery after a session skipped unread
    /// response tokens, atomically transitioning to `BrokenUnrecoverable` under
    /// the same `lifecycle` lock if a transaction is active OR the connection
    /// was in `BrokenIdle` (ensuring `awaits_recovery() && session_recovery_disabled()`
    /// is structurally impossible; aborting and dropping cached sessions outside
    /// all locks).
    pub(crate) fn invalidate_skipped_response(&self) {
        let retire = {
            let mut lc = self.lifecycle.lock();
            let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
            lock_unpoisoned(&self.shared_recovery)
                .session_state_table
                .master_recovery_disabled = true;
            lock_unpoisoned(&self.shared_prepared)
                .query_metadata_cache
                .clear();
            lock_unpoisoned(&self.shared_env).mark_uncertain();
            if has_txn || matches!(*lc, ConnectionLifecycleState::BrokenIdle { .. }) {
                let mux = self.publish_unrecoverable_locked(&mut lc);
                let cached = lock_unpoisoned(&self.session_cache).clear();
                Some((cached, mux))
            } else {
                None
            }
        };
        if let Some((cached, mux)) = retire {
            mux.abort();
            drop(cached);
            self.reset_notify.notify_waiters();
            self.idle_notify.notify_waiters();
        }
    }

    /// Atomically finishes disposal under `lifecycle -> phase`, revalidating
    /// monotonic (`io.rx` -> `entry.core`) session state against
    /// `classified_epochs` (guarded by `expected_checkout_gen` so re-checked-out
    /// SIDs are never attributed back to an old checkout, `#1`), recording exact
    /// scanned `reconciled_epochs` (`#2`/`#7`/`#5115587153`), and independently
    /// requiring busy-RX verification even after nonfatal queue reconciliation
    /// (`#7`, `#9`).
    pub(super) fn finish_disposal_and_rearm(
        &self,
        disp: &Arc<super::MarsClientDisposition>,
        session: Option<&Arc<crate::connection::transport::smp::SmpSession>>,
        classified_epochs: Option<(u64, u64)>,
        expected_checkout_gen: Option<u64>,
        base_scanner: Option<
            &crate::connection::transport::network_transport::UnframedTdsServerErrorScanner,
        >,
    ) {
        let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
        let (should_notify, retired, detached, abort_mux, defer_rx_verify) = {
            let mut lc = self.lifecycle.lock();
            let mux_dead = self.multiplexer_is_dead_locked();
            let mut retired = false;
            let mut should_notify = false;
            let mut defer_rx_verify = None;
            let mut reconciled = classified_epochs;
            let mut late_must_retire = false;
            let mut late_unscannable = false;

            if let (Some(sess), Some(obs_epochs)) = (session, classified_epochs)
                && expected_checkout_gen.is_none_or(|cg| sess.checkout_generation() == cg)
            {
                // Monotonic tier order (#6): probe `io.rx` BEFORE `entry.core`
                // and read `(rx_unscannable, late_payload)` atomically under
                // one `entry.core` lock (`Round-25 #5`); fall back to the direct
                // non-I/O probe on `None` (`Round-28 #1`) so `task_wanted` on a
                // free cell never spuriously defers.
                let late_rx = sess
                    .mux_rx_holds_payload_into(&mut deferred_hook)
                    .or_else(|| sess.mux_rx_holds_payload_direct_into(&mut deferred_hook));
                let still_owned =
                    expected_checkout_gen.is_none_or(|cg| sess.checkout_generation() == cg);
                let (late_rx_unscannable, late_payload) = if still_owned {
                    sess.rx_unscannable_and_late_since(late_rx, obs_epochs)
                } else {
                    (false, false)
                };
                if still_owned && late_rx == Some(true) {
                    late_must_retire = true;
                } else if late_payload {
                    // Always prefer the transport's authoritative `base_scanner`
                    // when available (`Round-21 #3`), because detaching on
                    // `ENVCHANGE 18` ACK clears `disp`'s mirror without changing
                    // `synced_dequeue_epoch` while the transport retains any
                    // already-consumed next-packet header!
                    let (unscanned, fatal, exact_epochs) = if let Some(sc) = base_scanner {
                        let (f, ep) = sess.scan_recv_queue_with_exact_epochs(sc);
                        (false, f, Some(ep))
                    } else {
                        let (in_flight, _, fatal_disp, _, exact_disp) =
                            disp.inspect_queue_and_exact_epochs(Some(sess.as_ref()));
                        if !in_flight {
                            (false, fatal_disp, exact_disp)
                        } else {
                            (true, false, None)
                        }
                    };
                    #[cfg(test)]
                    disp.maybe_pause_after_finisher_scan_for_test();
                    let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                    if unscanned
                        || fatal
                        || has_txn
                        || matches!(*lc, ConnectionLifecycleState::BrokenIdle { .. })
                    {
                        late_must_retire = true;
                    } else {
                        // Nonfatal skipped DATA arrived after classification with
                        // no active transaction: invalidate shared state under
                        // `lifecycle` and record ONLY the exact epochs covered
                        // by the scan (`#2`, `#13`).
                        lock_unpoisoned(&self.shared_recovery)
                            .session_state_table
                            .master_recovery_disabled = true;
                        lock_unpoisoned(&self.shared_prepared)
                            .query_metadata_cache
                            .clear();
                        lock_unpoisoned(&self.shared_env).mark_uncertain();
                        reconciled = exact_epochs.or(reconciled);
                        // Revalidate monotonically against `reconciled` right
                        // before deferred re-arm publication (`Round-20 #8`,
                        // `Round-23 #5` direct non-I/O probe, `Round-25 #5`
                        // atomic core lock) so a post-scan fatal arrival never
                        // slips ahead of `Armed`.
                        let post_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                        let (post_unscannable, post_late) = match reconciled {
                            Some(r) => sess.rx_unscannable_and_late_since(post_rx, r),
                            None => (sess.rx_probe_is_unscannable(post_rx), false),
                        };
                        if post_rx == Some(true) || post_late {
                            late_must_retire = true;
                        } else if post_unscannable {
                            late_unscannable = true;
                        }
                    }
                }
                // Independently check busy RX even after nonfatal queue
                // reconciliation (`#7`): a held cell may still conceal a real
                // same-SID prefix for the next frame!
                if still_owned && !late_must_retire && late_rx_unscannable {
                    late_unscannable = true;
                }
            }

            let mut abort_mux = None;
            if late_must_retire {
                // Publish mux stop gate + terminal `generation = 0` BEFORE
                // exposing `Done` or locking `session_cache` (`Round-22 #2`).
                abort_mux = Some(self.publish_unrecoverable_locked(&mut lc));
                let _ = disp.with_finish_disposal(reconciled, |_| {});
                retired = true;
            } else if late_unscannable {
                let (mode, verifier_gen) = disp.finish_disposal_deferring_rx(reconciled);
                if let (Some(sess), Some(obs_epochs)) = (session, reconciled) {
                    let cg = expected_checkout_gen.unwrap_or_else(|| sess.checkout_generation());
                    self.mark_pending_rx_locked(sess, cg, Arc::clone(disp));
                    defer_rx_verify = Some((Arc::clone(sess), obs_epochs, cg, verifier_gen, mode));
                }
            } else {
                should_notify = disp.with_finish_disposal(reconciled, |mode| {
                    if let ConnectionLifecycleState::Live {
                        reset: reset @ ResetPhase::InFlight(_),
                        ..
                    } = &mut *lc
                    {
                        if mux_dead {
                            lc.publish_unrecoverable();
                            retired = true;
                        } else {
                            *reset = ResetPhase::Armed(mode);
                        }
                    }
                });
            }
            let (detached, abort_mux) = if retired {
                let mux =
                    abort_mux.unwrap_or_else(|| self.clone_multiplexer_and_request_abort_locked());
                let cached = self.clear_session_cache_locked();
                (cached, Some(mux))
            } else {
                (Vec::new(), None)
            };
            (should_notify, retired, detached, abort_mux, defer_rx_verify)
        };
        deferred_hook.fire();
        if let Some(mux) = abort_mux {
            mux.abort();
        }
        drop(detached);
        if let Some((sess, obs_epochs, expected_cg, verifier_gen, mode)) = defer_rx_verify {
            if let Some(mars_arc) = self.self_weak.upgrade() {
                let ctx = DeferredRxContext {
                    disp: Arc::clone(disp),
                    sess: Arc::clone(&sess),
                    obs_epochs,
                    expected_checkout_gen: expected_cg,
                    verifier_gen,
                    mode,
                    base_scanner: base_scanner.cloned(),
                };
                if !sess.verify_rx_or_defer(obs_epochs, expected_cg, move |outcome| {
                    mars_arc.resolve_inconclusive_rearm_rx(&ctx, outcome);
                }) && disp.clear_rx_verification_if_active(verifier_gen)
                    && (!sess.mux_terminal_rx_finalized_clean()
                        || sess.has_late_payload_since(obs_epochs))
                {
                    self.mark_unrecoverable();
                }
            } else if disp.clear_rx_verification_if_active(verifier_gen) {
                self.mark_unrecoverable();
            }
        }
        if should_notify || retired {
            self.reset_notify.notify_waiters();
        }
        if retired {
            self.idle_notify.notify_waiters();
        }
    }

    /// Scans and reconciles a fenced cached OR uncached `Done` session inside
    /// an already-held `lifecycle` lock (`Round-25 #3/#4/#5`, `Round-28 #3`,
    /// `Round-29 #1`), publishing stop/terminal immediately on fatal,
    /// active-txn, unscanned in-flight dequeue, or prefix evidence, or
    /// invalidating once and re-deferring only unresolved open-SID RX.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile_fenced_cached_entry_locked(
        &self,
        lc: &mut super::LifecycleGuard<'_>,
        current_mux: &Arc<SmpMultiplexer>,
        disp: &Arc<super::MarsClientDisposition>,
        sess: &Arc<crate::connection::transport::smp::SmpSession>,
        evicted: Option<CachedMarsSession>,
        base_scanner: Option<
            &crate::connection::transport::network_transport::UnframedTdsServerErrorScanner,
        >,
        effective_obs: (u64, u64),
        verifier_gen: u64,
        mode: Option<ResetConnectionMode>,
        deferred_hook: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> DeferredRxStepResult {
        let (unscanned, fatal, exact_epochs) = if let Some(ref ev) = evicted {
            let (f, ep) = ev.unread_has_fatal_error_with_exact_epochs();
            (false, f, ep)
        } else if let Some(sc) = base_scanner {
            let (f, ep) = sess.scan_recv_queue_with_exact_epochs(sc);
            (ep.1 != effective_obs.1, f, Some(ep))
        } else {
            let (in_flight, _, fatal_disp, _, exact_disp) =
                disp.inspect_queue_and_exact_epochs(Some(sess.as_ref()));
            (in_flight, fatal_disp, exact_disp)
        };
        let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
        let nonfatal_reconcilable = !unscanned
            && !fatal
            && !has_txn
            && !matches!(**lc, ConnectionLifecycleState::BrokenIdle { .. })
            && !current_mux.is_stopping_or_dead();
        if nonfatal_reconcilable {
            // Only charge `shared_env` when new queued payload was actually
            // scanned beyond `effective_obs` (`Round-25 #4`).
            if exact_epochs != Some(effective_obs) {
                lock_unpoisoned(&self.shared_recovery)
                    .session_state_table
                    .master_recovery_disabled = true;
                lock_unpoisoned(&self.shared_prepared)
                    .query_metadata_cache
                    .clear();
                lock_unpoisoned(&self.shared_env).mark_uncertain();
            }
            let post_rx = sess.mux_rx_holds_payload_direct_into(deferred_hook);
            let watermark = exact_epochs.unwrap_or(effective_obs);
            let (post_unscannable, post_late) =
                sess.rx_unscannable_and_late_since(post_rx, watermark);
            if post_rx == Some(true) || post_late {
                let _ = disp.clear_rx_verification_if_active(verifier_gen);
                let mux = self.publish_unrecoverable_locked(lc);
                let mut cached = self.clear_session_cache_locked();
                if let Some(ev) = evicted {
                    cached.push(ev);
                }
                (false, true, cached, Some(mux), None)
            } else if !post_unscannable {
                let mux_dead = current_mux.is_stopping_or_dead();
                let mut retired = false;
                let should_notify =
                    disp.complete_deferred_rx_rearm(verifier_gen, mode, Some(watermark), |m| {
                        if let ConnectionLifecycleState::Live {
                            reset: reset @ ResetPhase::InFlight(_),
                            ..
                        } = &mut **lc
                        {
                            if mux_dead {
                                **lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                retired = true;
                            } else {
                                *reset = ResetPhase::Armed(m);
                            }
                        }
                    });
                let (mut detached, abort_mux) = if retired {
                    let mux = self.publish_unrecoverable_locked(lc);
                    let cached = self.clear_session_cache_locked();
                    (cached, Some(mux))
                } else {
                    (Vec::new(), None)
                };
                if let Some(ev) = evicted {
                    detached.push(ev);
                }
                (should_notify, retired, detached, abort_mux, None)
            } else {
                // Unresolved open-SID RX behind a second empty-cell hold
                // (`Round-23 #3`, `Round-24 #1/#2`): record `redefer_evict_epochs`
                // so clean retry discards ONLY this already-scanned entry without
                // double-invalidating, keep any cached `evicted` fenced in
                // `session_cache`, and re-defer!
                disp.record_redefer_evict_epochs(watermark);
                if let Some(ev) = evicted {
                    lock_unpoisoned(&self.session_cache).push_fenced_redefer(ev);
                }
                (false, false, Vec::new(), None, Some(watermark))
            }
        } else {
            let _ = disp.clear_rx_verification_if_active(verifier_gen);
            let mux = self.publish_unrecoverable_locked(lc);
            let mut cached = self.clear_session_cache_locked();
            if let Some(ev) = evicted {
                cached.push(ev);
            }
            (false, true, cached, Some(mux), None)
        }
    }

    pub(super) fn remove_cached_by_identity_locked(
        &self,
        sid: u16,
        session_ptr: usize,
        checkout_gen: u64,
    ) -> Option<CachedMarsSession> {
        lock_unpoisoned(&self.session_cache).remove_by_identity(sid, session_ptr, checkout_gen)
    }

    /// Resolves a deferred `SmpReadCell` RX verification registered when a
    /// transient busy cell rolled `Armed` back to `InFlight(mode)` (`#9`, `#5`):
    /// - Keeps confirmed positive RX prefixes (`ConfirmedRxPrefix`) strictly
    ///   separate from queued epoch changes (`EpochChanged`, `Round-25 #4`),
    ///   retiring immediately for completed disposals even under a second cell
    ///   hold while keeping open-child handoffs fenced until child disposal.
    /// - Reconciles cached nonfatal class-16 payloads under the SAME `lifecycle`
    ///   lock (including fresh epochs observed during a re-deferred retry,
    ///   `Round-25 #3`), publishing exact scanned epochs atomically under `phase`.
    /// - When clean (`Clean`, unchanged epochs): revalidates monotonically
    ///   (`io.rx -> entry.core`) under `lifecycle` BEFORE releasing
    ///   `ResetPhase::InFlight(mode) -> Armed(mode)`.
    pub(super) fn resolve_inconclusive_rearm_rx(
        &self,
        ctx: &DeferredRxContext,
        mut outcome: crate::connection::transport::smp::io::DeferredRxOutcome,
    ) {
        use crate::connection::transport::smp::io::DeferredRxOutcome;

        #[cfg(test)]
        {
            let hook = lock_unpoisoned(&self.before_resolve_inconclusive_rx_for_test).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let DeferredRxContext {
            disp,
            sess,
            obs_epochs,
            expected_checkout_gen,
            verifier_gen,
            mode,
            base_scanner,
        } = ctx;
        let mut obs_epochs = *obs_epochs;
        let expected_checkout_gen = *expected_checkout_gen;
        let verifier_gen = *verifier_gen;
        let mode = *mode;
        loop {
            if sess.checkout_generation() != expected_checkout_gen {
                return;
            }
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            let (should_notify, retired, detached, abort_mux, re_defer) = {
                let mut lc = self.lifecycle.lock();
                if sess.checkout_generation() != expected_checkout_gen
                    || !disp.is_active_rx_verifier(verifier_gen)
                {
                    (false, false, Vec::new(), None, None)
                } else {
                    // Snapshot current mux BEFORE final RX/epoch checks (`Round-27 #5`)
                    // so commit reads `is_stopping_or_dead()` lock-free with zero
                    // post-snapshot blocking mutex acquisition.
                    let current_mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                    // Revalidate monotonically under `lifecycle` BEFORE
                    // publishing `Armed` (`#5`!) using the direct non-I/O cell
                    // probe (`Round-20 #1`) and atomic core lock (`Round-25 #5`).
                    let effective_obs = disp
                        .reconciled_epochs()
                        .map(|rec| (obs_epochs.0.max(rec.0), obs_epochs.1.max(rec.1)))
                        .unwrap_or(obs_epochs);
                    let late_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                    let still_owned = sess.checkout_generation() == expected_checkout_gen;
                    let (rx_unscannable, late_payload) = if still_owned {
                        sess.rx_unscannable_and_late_since(late_rx, effective_obs)
                    } else {
                        (false, false)
                    };
                    let confirmed_prefix = still_owned
                        && (outcome == DeferredRxOutcome::ConfirmedRxPrefix
                            || late_rx == Some(true));
                    let confirmed_epoch =
                        still_owned && (outcome == DeferredRxOutcome::EpochChanged || late_payload);
                    let busy_again =
                        still_owned && !confirmed_prefix && !confirmed_epoch && rx_unscannable;
                    if confirmed_prefix {
                        if !disp.disposal_is_done() {
                            let _ = disp.clear_rx_verification_if_active(verifier_gen);
                            (false, false, Vec::new(), None, None)
                        } else if !disp.clear_rx_verification_if_active(verifier_gen) {
                            (false, false, Vec::new(), None, None)
                        } else {
                            // Confirmed positive same-SID `io.rx` prefix (`Round-25 #4`):
                            // retire immediately even under a second cell hold without
                            // scanning an empty queue or charging `shared_env`!
                            let mux = self.publish_unrecoverable_locked(&mut lc);
                            let cached = self.clear_session_cache_locked();
                            (false, true, cached, Some(mux), None)
                        }
                    } else if confirmed_epoch {
                        if !disp.disposal_is_done() {
                            // Child disposal still open: clear pending flag and
                            // leave `deferred_rearm` fenced on `disp`!
                            let _ = disp.clear_rx_verification_if_active(verifier_gen);
                            (false, false, Vec::new(), None, None)
                        } else {
                            let evicted = lock_unpoisoned(&self.session_cache).remove_by_identity(
                                sess.sid(),
                                Arc::as_ptr(sess) as usize,
                                expected_checkout_gen,
                            );
                            self.reconcile_fenced_cached_entry_locked(
                                &mut lc,
                                &current_mux,
                                disp,
                                sess,
                                evicted,
                                base_scanner.as_ref(),
                                effective_obs,
                                verifier_gen,
                                mode,
                                &mut deferred_hook,
                            )
                        }
                    } else if busy_again {
                        (false, false, Vec::new(), None, Some(effective_obs))
                    } else if let Some(redefer_ep) = disp.redefer_evict_epochs() {
                        // Already nonfatally scanned & invalidated on an earlier
                        // pass before a second empty-cell hold (`Round-24 #1`):
                        // revalidate RX then atomic `(unscannable, late)` under
                        // `entry.core` (`Round-25 #5`) BEFORE clearing
                        // `rx_verification_pending` or discarding `evicted`!
                        let evicted = lock_unpoisoned(&self.session_cache).remove_by_identity(
                            sess.sid(),
                            Arc::as_ptr(sess) as usize,
                            expected_checkout_gen,
                        );
                        let post_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                        let (post_unscannable, post_late) =
                            sess.rx_unscannable_and_late_since(post_rx, redefer_ep);
                        if post_rx == Some(true) {
                            let _ = disp.clear_rx_verification_if_active(verifier_gen);
                            let mux = self.publish_unrecoverable_locked(&mut lc);
                            let mut cached = self.clear_session_cache_locked();
                            if let Some(ev) = evicted {
                                cached.push(ev);
                            }
                            (false, true, cached, Some(mux), None)
                        } else if post_late {
                            // Fresh payload arrived since `redefer_ep`: scan and
                            // reconcile inside THIS SAME `lifecycle` lock
                            // (`Round-25 #3`, `Round-29 #1`, never unlocking before scanning)!
                            self.reconcile_fenced_cached_entry_locked(
                                &mut lc,
                                &current_mux,
                                disp,
                                sess,
                                evicted,
                                base_scanner.as_ref(),
                                redefer_ep,
                                verifier_gen,
                                mode,
                                &mut deferred_hook,
                            )
                        } else if post_unscannable {
                            if let Some(ev) = evicted {
                                lock_unpoisoned(&self.session_cache).push_fenced_redefer(ev);
                            }
                            (false, false, Vec::new(), None, Some(redefer_ep))
                        } else {
                            let mux_dead = current_mux.is_stopping_or_dead();
                            let mut retired = false;
                            let should_notify = disp.complete_deferred_rx_rearm(
                                verifier_gen,
                                mode,
                                Some(redefer_ep),
                                |m| {
                                    if let ConnectionLifecycleState::Live {
                                        reset: reset @ ResetPhase::InFlight(_),
                                        ..
                                    } = &mut *lc
                                    {
                                        if mux_dead {
                                            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                            retired = true;
                                        } else {
                                            *reset = ResetPhase::Armed(m);
                                        }
                                    }
                                },
                            );
                            let (mut detached, abort_mux) = if retired {
                                let mux = self.publish_unrecoverable_locked(&mut lc);
                                let cached = self.clear_session_cache_locked();
                                (cached, Some(mux))
                            } else {
                                (Vec::new(), None)
                            };
                            if let Some(ev) = evicted {
                                detached.push(ev);
                            }
                            (should_notify, retired, detached, abort_mux, None)
                        }
                    } else {
                        // First-pass clean verifier (`redefer_evict_epochs == None`):
                        // NEVER detach from `session_cache` without locked
                        // reconciliation (`Round-24 #1`).
                        let mux_dead = current_mux.is_stopping_or_dead();
                        let mut retired = false;
                        let should_notify = disp.complete_deferred_rx_rearm(
                            verifier_gen,
                            mode,
                            Some(effective_obs),
                            |m| {
                                if let ConnectionLifecycleState::Live {
                                    reset: reset @ ResetPhase::InFlight(_),
                                    ..
                                } = &mut *lc
                                {
                                    if mux_dead {
                                        *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                        retired = true;
                                    } else {
                                        *reset = ResetPhase::Armed(m);
                                    }
                                }
                            },
                        );
                        let (detached, abort_mux) = if retired {
                            let mux = self.publish_unrecoverable_locked(&mut lc);
                            let cached = self.clear_session_cache_locked();
                            (cached, Some(mux))
                        } else {
                            (Vec::new(), None)
                        };
                        (should_notify, retired, detached, abort_mux, None)
                    }
                }
            };
            deferred_hook.fire();
            if let Some(mux) = abort_mux {
                mux.abort();
            }
            drop(detached);
            if let Some(next_obs) = re_defer {
                if let Some(mars_arc) = self.self_weak.upgrade() {
                    let next_ctx = DeferredRxContext {
                        disp: Arc::clone(disp),
                        sess: Arc::clone(sess),
                        obs_epochs: next_obs,
                        expected_checkout_gen,
                        verifier_gen,
                        mode,
                        base_scanner: base_scanner.clone(),
                    };
                    match sess.try_verify_rx_or_defer_step(
                        next_obs,
                        expected_checkout_gen,
                        move |next_outcome| {
                            mars_arc.resolve_inconclusive_rearm_rx(&next_ctx, next_outcome);
                        },
                    ) {
                        Ok(Some(resolved_outcome)) => {
                            // Evaluated immediately after holder unlocked: loop
                            // iteratively with zero synchronous stack recursion!
                            obs_epochs = next_obs;
                            outcome = resolved_outcome;
                            continue;
                        }
                        Ok(None) => return,
                        Err(()) => {
                            if disp.clear_rx_verification_if_active(verifier_gen)
                                && (!sess.mux_terminal_rx_finalized_clean()
                                    || sess.has_late_payload_since(next_obs))
                            {
                                self.mark_unrecoverable();
                            }
                            return;
                        }
                    }
                } else {
                    if disp.clear_rx_verification_if_active(verifier_gen) {
                        self.mark_unrecoverable();
                    }
                    return;
                }
            }
            if should_notify || retired {
                self.reset_notify.notify_waiters();
            }
            if retired {
                self.idle_notify.notify_waiters();
            }
            return;
        }
    }

    /// Atomically finishes invalidation under `lifecycle -> phase` (keeping
    /// `phase` held across the `ResetPhase::InFlight -> Armed` write and
    /// retiring to `BrokenUnrecoverable` if the multiplexer already died while
    /// `InFlight`) and notifies waiters if a deferred re-arm or retirement was
    /// published.
    pub(super) fn finish_invalidation_and_rearm(&self, disp: &super::MarsClientDisposition) {
        let (should_notify, retired, detached) = {
            let mut lc = self.lifecycle.lock();
            let mux_dead = self.multiplexer_is_dead_locked();
            let mut retired = false;
            let should_notify = disp.with_finish_invalidation(|mode| {
                if let ConnectionLifecycleState::Live {
                    reset: reset @ ResetPhase::InFlight(_),
                    ..
                } = &mut *lc
                {
                    if mux_dead {
                        lc.publish_unrecoverable();
                        retired = true;
                    } else {
                        *reset = ResetPhase::Armed(mode);
                    }
                }
            });
            let detached = if retired {
                self.clear_session_cache_locked()
            } else {
                Vec::new()
            };
            (should_notify, retired, detached)
        };
        drop(detached);
        if should_notify || retired {
            self.reset_notify.notify_waiters();
        }
        if retired {
            self.idle_notify.notify_waiters();
        }
    }

    /// Runs strictly once-only non-caching disposition on a MARS child
    /// [`TdsClient`] before its transport drops, reconciling any confirmed
    /// zero-byte refused start first, skipping duplicate invalidation when
    /// reverse-order carrier drop already invalidated this checkout, and
    /// aborting the shared multiplexer *before* transport drop on
    /// [`MarsClientCheckin::Retire`] so zero `FIN` can race abort.
    pub(crate) fn dispose_non_clean_client(&self, client: &mut TdsClient) {
        self.dispose_classified_client(client, None);
    }

    /// Executes once-only non-caching disposition using an already-computed
    /// [`MarsClientCheckin`] verdict when the caller classified `client`
    /// beforehand (avoiding double classification across transient I/O-cell
    /// contention), or reconciles and classifies once when `preclassified` is
    /// `None`.
    pub(super) fn dispose_classified_client(
        &self,
        client: &mut TdsClient,
        preclassified: Option<(MarsClientCheckin, Option<(u64, u64)>)>,
    ) {
        if !client.claim_mars_disposal() {
            return;
        }
        let session = client
            .transport
            .as_network()
            .and_then(NetworkTransport::smp_session_weak)
            .and_then(|w| w.upgrade());
        let checkout_gen = session
            .as_deref()
            .map(crate::connection::transport::smp::SmpSession::checkout_generation);
        let mut finish = FinishDisposal {
            mars: self,
            disposition: client.mars_disposition(),
            session,
            classified_epochs: None,
            checkout_gen,
            base_scanner: client.smp_inbound_fatal_scanner_clone(),
            completed: false,
            disarmed: false,
        };
        let (verdict, inspected_epochs) = match preclassified {
            Some((verdict, pre_epochs)) => (
                verdict,
                pre_epochs.or_else(|| {
                    finish
                        .session
                        .as_deref()
                        .map(crate::connection::transport::smp::SmpSession::payload_epochs)
                }),
            ),
            None => {
                client.reconcile_mars_refused_start();
                client.classify_for_mars_cache_with_epochs()
            }
        };
        finish.classified_epochs = inspected_epochs;
        self.apply_disposal_verdict(client, verdict, finish);
    }

    fn apply_disposal_verdict(
        &self,
        client: &mut TdsClient,
        verdict: MarsClientCheckin,
        mut finish: FinishDisposal<'_>,
    ) {
        #[cfg(test)]
        if let Some(disp) = finish.disposition.as_ref() {
            disp.maybe_pause_in_disposal_for_test();
            disp.maybe_panic_in_disposal_for_test();
        }
        let recycled = match verdict {
            MarsClientCheckin::Clean | MarsClientCheckin::Reject => {
                Some(client.negotiated_settings.take())
            }
            MarsClientCheckin::DeferCleanOrphan => {
                // Delegate busy-cell RX/epoch verification strictly to
                // `FinishDisposal::drop -> finish_disposal_and_rearm` (the
                // single versioned `rx_verifier_gen` owner, `Round-21 #5`) so
                // no unversioned callback can kill a reconciled non-fatal mux
                // while still preserving finalized-clean weak-cell behavior.
                if finish.disposition.is_none() || finish.session.is_none() {
                    self.mark_unrecoverable();
                }
                Some(client.negotiated_settings.take())
            }
            MarsClientCheckin::Invalidate => {
                // Run shared invalidation / active-txn retirement *before*
                // taking `spare_settings` or completing any deferred reset
                // barrier release so retirement never parks on `spare_settings`.
                if client.claim_mars_invalidation() {
                    struct FinishInv<'a> {
                        mars: &'a MarsConnection,
                        disp: Option<&'a super::MarsClientDisposition>,
                        completed: bool,
                    }
                    impl Drop for FinishInv<'_> {
                        fn drop(&mut self) {
                            if !self.completed {
                                self.mars.mark_unrecoverable();
                                if let Some(d) = self.disp {
                                    let _ = d.finish_invalidation();
                                }
                                return;
                            }
                            if let Some(d) = self.disp {
                                self.mars.finish_invalidation_and_rearm(d);
                            }
                        }
                    }
                    let mut finish_inv = FinishInv {
                        mars: self,
                        disp: finish.disposition.as_deref(),
                        completed: false,
                    };
                    #[cfg(test)]
                    if let Some(disp) = finish.disposition.as_ref() {
                        disp.maybe_pause_after_claim_invalidation_for_test();
                    }
                    self.invalidate_skipped_response();
                    finish_inv.completed = true;
                }
                Some(client.negotiated_settings.take())
            }
            MarsClientCheckin::Retire => {
                if let Some(net) = client.transport.as_network() {
                    net.retire_if_request_may_be_active("child client dropped unsettled");
                }
                self.mark_unrecoverable();
                None
            }
        };
        // Mark disposal `Done` and release any deferred `InFlight -> Armed`
        // handoff strictly AFTER invalidation/retirement completed.
        finish.completed = true;
        drop(finish);
        if let Some(ns) = recycled {
            self.recycle_session_settings(ns);
        }
    }

    pub(crate) fn template(&self) -> SmpTransportTemplate {
        lock_unpoisoned(&self.template).clone()
    }

    pub(crate) fn current_transaction_descriptor(&self) -> u64 {
        lock_unpoisoned(&self.txn_state).descriptor()
    }

    pub(crate) fn with_env<R>(&self, read: impl FnOnce(&SharedEnvState) -> R) -> R {
        read(&lock_unpoisoned(&self.shared_env))
    }

    pub(crate) fn sync_env_into_settings(&self, ns: &mut NegotiatedSettings) -> u64 {
        self.with_env(|env| env.copy_into(ns))
    }

    pub(crate) fn sync_env_into_client(&self, client: &mut TdsClient) {
        let synced = client.mars_synced_env_version();
        let updated = self.with_env(|env| {
            if synced == Some(env.database_change_count()) {
                return None;
            }
            Some(env.copy_into(&mut client.negotiated_settings))
        });
        if let Some(version) = updated {
            client.set_mars_synced_env_version(Some(version));
        }
    }

    fn checkout_cached_or_open(&self) -> TdsResult<CachedMarsSession> {
        if self.is_dead() {
            return Err(Error::ConnectionClosed(
                "MARS connection is closed or broken".to_string(),
            ));
        }
        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        // Drain unread frames (such as a server FIN or unsolicited DATA for a
        // cached session) outside `lifecycle`; refuse to open a new SID on a
        // known-EOF mux.
        let probe = mux.probe_arrived();
        if matches!(probe, ReuseProbe::Stopped) {
            return Err(Error::ConnectionClosed(
                "SMP transport connection is closed".to_string(),
            ));
        }

        // Serialize cache pop / new `SYN` allocation AND stale-pop dirty
        // reconciliation with `lifecycle` so no concurrent pre-admitted sibling
        // can pop a replacement or open a fresh `SYN` carrying a stale active
        // transaction while a dirty entry is being reconciled. Deferred hooks,
        // `mux.abort()`, and entry drops always run strictly outside all locks.
        loop {
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            let action = {
                let mut lc = self.lifecycle.lock();
                if !matches!(
                    self.effective_lifecycle_locked(&mut lc),
                    ConnectionLifecycleState::Live { .. }
                ) || !Arc::ptr_eq(&lock_unpoisoned(&self.multiplexer), &mux)
                    || mux.is_stopping_or_dead()
                {
                    return Err(Error::ConnectionClosed(
                        "MARS connection is closed or broken".to_string(),
                    ));
                }
                let popped = if matches!(probe, ReuseProbe::Clean) {
                    lock_unpoisoned(&self.session_cache).pop()
                } else {
                    None
                };
                if let Some(entry) = popped {
                    if entry.is_smp_clean() {
                        entry.advance_checkout_generation();
                        return Ok(entry);
                    }
                    let (action, _) = self.reconcile_rejected_cached_entry_locked(
                        &mut lc,
                        &mux,
                        entry,
                        None,
                        &mut deferred_hook,
                    );
                    action
                } else {
                    let session = mux.open_session()?;
                    session.advance_checkout_generation();
                    return Ok(CachedMarsSession::Transport(Box::new(
                        NetworkTransport::from_smp_session(session, &self.template()),
                    )));
                }
            };
            #[cfg(test)]
            {
                let hook = lock_unpoisoned(&self.after_stale_pop_reconcile_for_test).take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let retired = self.execute_deferred_cache_action(action, deferred_hook);
            if retired {
                return Err(Error::ConnectionClosed(
                    "MARS connection is closed or broken".to_string(),
                ));
            }
        }
    }

    pub(crate) fn checkout_session(&self) -> TdsResult<NetworkTransport> {
        match self.checkout_cached_or_open()? {
            CachedMarsSession::Transport(net) => Ok(*net),
            CachedMarsSession::Client(mut client) => {
                let net = client
                    .take_network_transport_with_template(&self.template())
                    .expect("cached MARS client always holds a network transport");
                drop(client);
                Ok(net)
            }
        }
    }

    /// Reconciles a rejected, evicted, or stale-popped cached session **while
    /// `lifecycle` is already held**, publishing `BrokenUnrecoverable` + clearing
    /// `session_cache` + setting the lock-free mux stop gate on fatal, active-txn,
    /// unscannable, unsettled, or dead-mux dirty entries, and disabling session
    /// recovery on no-txn dirty entries — deferring `deferred_hook.fire()`,
    /// `mux.abort()`, and entry drops strictly outside all locks.
    fn reconcile_rejected_cached_entry_locked(
        &self,
        lc: &mut super::LifecycleGuard<'_>,
        current_mux: &Arc<SmpMultiplexer>,
        mut entry: CachedMarsSession,
        rx_probe: Option<Option<Option<bool>>>,
        deferred_sink: &mut crate::connection::transport::smp::DeferredFailureHook,
    ) -> (DeferredCacheAction, Option<SessionPayloadEpochs>) {
        #[cfg(test)]
        {
            let hook = lock_unpoisoned(&self.before_reconcile_rejected_for_test).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        entry.reconcile_refused_start();
        // Preserve ONLY an earlier positive (`Some(true)`) or non-SMP (`None`)
        // probe (`Round-26 #1b`); re-probe any missing, inconclusive (`Some(None)`),
        // or stale negative (`Some(false)`) probe freshly via the direct non-I/O
        // helper under `lifecycle` (`Round-24 #6`, `Round-26 #1b`) so neither
        // `task_wanted = true` on a free cell nor a prefix arriving between
        // eviction and reconciliation is misclassified.
        let rx_probe = match rx_probe {
            Some(p @ (Some(Some(true)) | None)) => p,
            _ => entry.probe_rx_payload_direct_into(deferred_sink),
        };
        let entry_sess_ptr = entry.session_identity().map(|(ptr, _)| ptr);
        let mut invalidated_epochs = None;
        // Capture `(has_fatal, scanned_epochs)` atomically under `entry.core`
        // BEFORE acquiring `shared_env` (`thread:5116536529`) so a fatal frame
        // arriving while waiting on `shared_env` is never marked inspected, and
        // tag with `entry_sess_ptr` (`Round-21 #2`) so evicted `A`'s epochs are
        // never imported into newly admitted replacement `B`.
        let (has_fatal, mut scanned_epochs) = entry.unread_has_fatal_error_with_exact_epochs();
        let mut already_post_validated = false;
        // Distinguish hard physical abort (`abort_mux`: fatal error, active
        // txn, same-SID prefix, unsettled/unscannable state, or post-wait
        // late arrival) from already-stopping/dead nonfatal entries
        // (`retire_lc`: `BrokenIdle` or in-progress graceful `shutdown(true)`),
        // which must retire `MarsConnection` to `BrokenUnrecoverable` and clear
        // `session_cache` WITHOUT calling `mux.abort()` and masking graceful
        // shutdown's own `Ok(())` / `Io(ErrorKind)` result!
        let (abort_mux, retire_lc) = if has_fatal || rx_probe == Some(Some(true)) {
            (true, true)
        } else {
            match entry.smp_settlement() {
                SmpSettlement::Clean | SmpSettlement::Ended | SmpSettlement::Tail => (false, false),
                SmpSettlement::Close
                    if entry.is_clean_peer_fin_without_payload_with_rx_probe(rx_probe)
                        || entry.is_clean_physically_dead_without_payload() =>
                {
                    (false, false)
                }
                SmpSettlement::Discard | SmpSettlement::Close => {
                    // Refresh inconclusive (`Some(None)`) RX directly here
                    // (`Round-27 #3`, preserving any earlier positive) so a
                    // class-16 frame arriving without `FIN` on a now-free cell
                    // re-scans and invalidates `+1` instead of aborting siblings
                    // on stale `None`!
                    let cur_rx = match rx_probe {
                        Some(Some(true)) | None => rx_probe,
                        _ => entry.probe_rx_payload_direct_into(deferred_sink),
                    };
                    if cur_rx == Some(Some(true)) {
                        (true, true)
                    } else {
                        let (pre_unscannable, pre_late) =
                            entry.rx_unscannable_and_late_since(cur_rx, scanned_epochs);
                        if pre_unscannable {
                            (true, true)
                        } else {
                            // If a frame landed between the initial scan and
                            // `smp_settlement()` (`Round-22 #5`), re-scan under
                            // `entry.core` BEFORE acquiring `shared_env` so
                            // `scanned_epochs` covers the frame that triggered
                            // `Discard`/`Close` (preventing double invalidation on
                            // class-16 and catching late fatal payload).
                            let pre_env_fatal = if pre_late {
                                let (f, ep) = entry.unread_has_fatal_error_with_exact_epochs();
                                scanned_epochs = ep;
                                f
                            } else {
                                false
                            };
                            if pre_env_fatal {
                                (true, true)
                            } else {
                                let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                                lock_unpoisoned(&self.shared_recovery)
                                    .session_state_table
                                    .master_recovery_disabled = true;
                                lock_unpoisoned(&self.shared_prepared)
                                    .query_metadata_cache
                                    .clear();
                                lock_unpoisoned(&self.shared_env).mark_uncertain();
                                invalidated_epochs = entry_sess_ptr.zip(scanned_epochs);
                                // Monotonic post-wait revalidation (`Round-22 #1`,
                                // `Round-23 #5` direct non-I/O probe, `Round-25 #5`
                                // atomic core lock): re-check `entry`'s own `io.rx`
                                // then atomic `(unscannable, late)` AFTER outer locks.
                                let post_rx = entry.probe_rx_payload_direct_into(deferred_sink);
                                let (post_unscannable, post_late) =
                                    entry.rx_unscannable_and_late_since(post_rx, scanned_epochs);
                                already_post_validated = true;
                                let need_abort = has_txn
                                    || post_rx == Some(Some(true))
                                    || post_unscannable
                                    || post_late;
                                let need_retire = need_abort
                                    || matches!(**lc, ConnectionLifecycleState::BrokenIdle { .. })
                                    || current_mux.is_stopping_or_dead();
                                (need_abort, need_retire)
                            }
                        }
                    }
                }
                SmpSettlement::Withdrawal
                | SmpSettlement::Attention
                | SmpSettlement::Unsettleable => (true, true),
            }
        };
        if abort_mux {
            let mux = self.publish_unrecoverable_locked(lc);
            let cached = lock_unpoisoned(&self.session_cache).clear();
            (
                DeferredCacheAction::Retire { entry, cached, mux },
                invalidated_epochs,
            )
        } else if retire_lc {
            lc.publish_unrecoverable();
            let mut cached = lock_unpoisoned(&self.session_cache).clear();
            cached.push(entry);
            (
                DeferredCacheAction::RetireWithoutAbort(cached),
                invalidated_epochs,
            )
        } else if already_post_validated {
            (
                DeferredCacheAction::Drop(vec![DeferredDropEntry {
                    entry,
                    baseline: scanned_epochs,
                    defer_rx_verify: false,
                    disposition: None,
                }]),
                invalidated_epochs,
            )
        } else {
            // Re-probe outgoing RX directly (`Round-26 #1b`) and evaluate
            // `(unscannable, late)` atomically under `entry.core` against
            // `scanned_epochs` (`Round-26 #1`) so a `DATA(16/20) + FIN` landing
            // before the final check can never exempt `Busy` without
            // reconciliation, and a stale negative `Some(false)` can never skip
            // verification of a newly buffered prefix!
            let final_rx = if rx_probe == Some(Some(true)) {
                rx_probe
            } else {
                entry.probe_rx_payload_direct_into(deferred_sink)
            };
            let (unscannable, late) = entry.rx_unscannable_and_late_since(final_rx, scanned_epochs);
            if final_rx == Some(Some(true)) {
                let mux = self.publish_unrecoverable_locked(lc);
                let cached = lock_unpoisoned(&self.session_cache).clear();
                (
                    DeferredCacheAction::Retire { entry, cached, mux },
                    invalidated_epochs,
                )
            } else if late {
                let (late_fatal, ep) = entry.unread_has_fatal_error_with_exact_epochs();
                scanned_epochs = ep;
                let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                let unsettled = matches!(
                    entry.smp_settlement(),
                    SmpSettlement::Withdrawal
                        | SmpSettlement::Attention
                        | SmpSettlement::Unsettleable
                );
                if late_fatal || has_txn || unsettled {
                    let mux = self.publish_unrecoverable_locked(lc);
                    let cached = lock_unpoisoned(&self.session_cache).clear();
                    (
                        DeferredCacheAction::Retire { entry, cached, mux },
                        invalidated_epochs,
                    )
                } else {
                    lock_unpoisoned(&self.shared_recovery)
                        .session_state_table
                        .master_recovery_disabled = true;
                    lock_unpoisoned(&self.shared_prepared)
                        .query_metadata_cache
                        .clear();
                    lock_unpoisoned(&self.shared_env).mark_uncertain();
                    invalidated_epochs = entry_sess_ptr.zip(scanned_epochs);
                    let post_rx = entry.probe_rx_payload_direct_into(deferred_sink);
                    let (post_unscannable, post_late) =
                        entry.rx_unscannable_and_late_since(post_rx, scanned_epochs);
                    if post_rx == Some(Some(true)) || post_late {
                        let mux = self.publish_unrecoverable_locked(lc);
                        let cached = lock_unpoisoned(&self.session_cache).clear();
                        (
                            DeferredCacheAction::Retire { entry, cached, mux },
                            invalidated_epochs,
                        )
                    } else if matches!(**lc, ConnectionLifecycleState::BrokenIdle { .. })
                        || current_mux.is_stopping_or_dead()
                    {
                        lc.publish_unrecoverable();
                        let mut cached = lock_unpoisoned(&self.session_cache).clear();
                        cached.push(entry);
                        (
                            DeferredCacheAction::RetireWithoutAbort(cached),
                            invalidated_epochs,
                        )
                    } else {
                        let defer_rx_verify = matches!(**lc, ConnectionLifecycleState::Live { .. })
                            && post_unscannable;
                        (
                            DeferredCacheAction::Drop(vec![DeferredDropEntry {
                                entry,
                                baseline: scanned_epochs,
                                defer_rx_verify,
                                disposition: None,
                            }]),
                            invalidated_epochs,
                        )
                    }
                }
            } else {
                // If an outgoing `Clean`/`Ended`/`Tail` or clean `Close` entry has
                // an unscannable held `SmpReadCell`, retain it through unlocked RX
                // verification BEFORE dropping and sending `FIN` (`Round-25 #6`)!
                let defer_rx_verify =
                    matches!(**lc, ConnectionLifecycleState::Live { .. }) && unscannable;
                (
                    DeferredCacheAction::Drop(vec![DeferredDropEntry {
                        entry,
                        baseline: scanned_epochs,
                        defer_rx_verify,
                        disposition: None,
                    }]),
                    invalidated_epochs,
                )
            }
        }
    }

    /// Handles a weak-cell miss when registering or re-deferring an outgoing
    /// drop entry (`Round-27 #2`): clears ONLY the active verifier token and
    /// preserves recoverable `BrokenIdle` for finalized-clean unchanged idle
    /// sessions (even for ordinary capacity-rejected children that carry a
    /// `MarsClientDisposition`), while still retiring partial/dirty RX,
    /// late-epoch arrivals, active requests, or in-flight resets.
    fn finish_weak_miss_drop_entry(
        &self,
        entry: CachedMarsSession,
        sess: &crate::connection::transport::smp::SmpSession,
        obs: (u64, u64),
        disposition: Option<DeferredDropDisposition>,
    ) {
        let active = disposition
            .as_ref()
            .is_none_or(|d| d.disp.clear_rx_verification_if_active(d.verifier_gen));
        if active {
            let need_retire =
                !sess.mux_terminal_rx_finalized_clean() || sess.has_late_payload_since(obs) || {
                    let lc = self.lifecycle.lock();
                    matches!(
                        *lc,
                        ConnectionLifecycleState::Live {
                            reset: ResetPhase::InFlight(_),
                            ..
                        }
                    ) || matches!(
                        *lc,
                        ConnectionLifecycleState::Live {
                            active_requests,
                            ..
                        } if active_requests > 0
                    )
                };
            if need_retire {
                self.mark_unrecoverable();
            }
        }
        drop(entry);
    }

    /// Retains an uncached outgoing `Clean`/`Ended`/`Tail` or clean `Close`
    /// session (and any single attached `DeferredDropDisposition` for a
    /// capacity-rejected client, `Round-26 #4`) whose `SmpReadCell` was held
    /// until unlocked verification confirms zero same-SID prefix before
    /// dropping the session and emitting `FIN` (`Round-25 #6`, `Round-26 #5`).
    fn defer_drop_entry_until_rx_verified(
        &self,
        entry: CachedMarsSession,
        baseline: Option<(u64, u64)>,
        disposition: Option<DeferredDropDisposition>,
    ) {
        let Some(sess) = entry.smp_session_weak().and_then(|w| w.upgrade()) else {
            // Defensive guard: `entry` owns a strong `Arc<SmpSession>` whenever
            // `defer_rx_verify == true`, so `None` is unreachable for SMP entries.
            if let Some(d) = disposition
                && d.disp.clear_rx_verification_if_active(d.verifier_gen)
            {
                self.mark_unrecoverable();
            }
            drop(entry);
            return;
        };
        let Some(mars_arc) = self.self_weak.upgrade() else {
            if let Some(d) = disposition
                && d.disp.clear_rx_verification_if_active(d.verifier_gen)
            {
                self.mark_unrecoverable();
            }
            drop(entry);
            return;
        };
        let obs = baseline.unwrap_or_else(|| sess.payload_epochs());
        let cg = sess.checkout_generation();
        let sess_for_cb = Arc::clone(&sess);
        let slot = Arc::new(Mutex::new(Some((entry, disposition))));
        let slot_for_cb = Arc::clone(&slot);
        if !sess.verify_rx_or_defer(obs, cg, move |outcome| {
            let taken = lock_unpoisoned(&slot_for_cb).take();
            if let Some((entry, disposition)) = taken {
                mars_arc.resolve_deferred_drop_entry(
                    entry,
                    sess_for_cb,
                    obs,
                    cg,
                    disposition,
                    outcome,
                );
            }
        }) {
            let taken = lock_unpoisoned(&slot).take();
            if let Some((entry, disposition)) = taken {
                self.finish_weak_miss_drop_entry(entry, &sess, obs, disposition);
            }
        }
    }

    fn resolve_deferred_drop_entry(
        &self,
        mut entry: CachedMarsSession,
        sess: Arc<crate::connection::transport::smp::SmpSession>,
        mut obs: (u64, u64),
        cg: u64,
        mut disposition: Option<DeferredDropDisposition>,
        mut outcome: crate::connection::transport::smp::io::DeferredRxOutcome,
    ) {
        use crate::connection::transport::smp::io::DeferredRxOutcome;

        enum DeferredDropStep {
            Done {
                entry: Option<CachedMarsSession>,
                detached: Vec<CachedMarsSession>,
                abort_mux: Option<Arc<SmpMultiplexer>>,
                should_notify: bool,
                retired: bool,
            },
            ReDefer {
                entry: CachedMarsSession,
                next_obs: (u64, u64),
                disposition: Option<DeferredDropDisposition>,
            },
        }

        loop {
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            let step = {
                let mut lc = self.lifecycle.lock();
                let _ = self.effective_lifecycle_locked(&mut lc);
                // Snapshot current mux BEFORE any RX/epoch probes (`Round-27 #5`)
                // so commits read `is_stopping_or_dead()` lock-free without
                // blocking on `self.multiplexer` after final validation.
                let current_mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                if disposition
                    .as_ref()
                    .is_some_and(|d| !d.disp.is_active_rx_verifier(d.verifier_gen))
                {
                    DeferredDropStep::Done {
                        entry: Some(entry),
                        detached: Vec::new(),
                        abort_mux: None,
                        should_notify: false,
                        retired: false,
                    }
                } else {
                    let immediate_step: Result<
                        DeferredDropStep,
                        (CachedMarsSession, Option<DeferredDropDisposition>),
                    > = match outcome {
                        DeferredRxOutcome::ConfirmedRxPrefix => {
                            if let Some(ref d) = disposition
                                && !d.disp.clear_rx_verification_if_active(d.verifier_gen)
                            {
                                Ok(DeferredDropStep::Done {
                                    entry: Some(entry),
                                    detached: Vec::new(),
                                    abort_mux: None,
                                    should_notify: false,
                                    retired: false,
                                })
                            } else {
                                let mux = self.publish_unrecoverable_locked(&mut lc);
                                let cached = self.clear_session_cache_locked();
                                Ok(DeferredDropStep::Done {
                                    entry: Some(entry),
                                    detached: cached,
                                    abort_mux: Some(mux),
                                    should_notify: true,
                                    retired: true,
                                })
                            }
                        }
                        DeferredRxOutcome::EpochChanged => Err((entry, disposition)),
                        DeferredRxOutcome::Clean => {
                            let post_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                            let (unscannable, late) =
                                sess.rx_unscannable_and_late_since(post_rx, obs);
                            if post_rx == Some(true) {
                                if let Some(ref d) = disposition
                                    && !d.disp.clear_rx_verification_if_active(d.verifier_gen)
                                {
                                    Ok(DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached: Vec::new(),
                                        abort_mux: None,
                                        should_notify: false,
                                        retired: false,
                                    })
                                } else {
                                    let mux = self.publish_unrecoverable_locked(&mut lc);
                                    let cached = self.clear_session_cache_locked();
                                    Ok(DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached: cached,
                                        abort_mux: Some(mux),
                                        should_notify: true,
                                        retired: true,
                                    })
                                }
                            } else if late {
                                // Scan fresh epoch inside THIS SAME `lifecycle`
                                // lock without unlocking first (`Round-25 #3`).
                                Err((entry, disposition))
                            } else if unscannable {
                                Ok(DeferredDropStep::ReDefer {
                                    entry,
                                    next_obs: obs,
                                    disposition,
                                })
                            } else if let Some(ref d) = disposition {
                                let mux_dead = current_mux.is_stopping_or_dead();
                                let mut retired = false;
                                let should_notify = d.disp.complete_deferred_rx_rearm(
                                    d.verifier_gen,
                                    d.mode,
                                    Some(obs),
                                    |m| {
                                        if let ConnectionLifecycleState::Live {
                                            reset: reset @ ResetPhase::InFlight(_),
                                            ..
                                        } = &mut *lc
                                        {
                                            if mux_dead {
                                                *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                                                retired = true;
                                            } else {
                                                *reset = ResetPhase::Armed(m);
                                            }
                                        }
                                    },
                                );
                                let (detached, abort_mux) = if retired {
                                    let mux = self.publish_unrecoverable_locked(&mut lc);
                                    let cached = self.clear_session_cache_locked();
                                    (cached, Some(mux))
                                } else {
                                    (Vec::new(), None)
                                };
                                Ok(DeferredDropStep::Done {
                                    entry: Some(entry),
                                    detached,
                                    abort_mux,
                                    should_notify,
                                    retired,
                                })
                            } else {
                                Ok(DeferredDropStep::Done {
                                    entry: Some(entry),
                                    detached: Vec::new(),
                                    abort_mux: None,
                                    should_notify: false,
                                    retired: false,
                                })
                            }
                        }
                    };
                    match immediate_step {
                        Ok(done) => done,
                        Err((entry, disposition)) => {
                            // Scan fatal/txn FIRST, invalidate nonfatal once at
                            // exact `cur_obs`, re-scan inside THIS SAME `lifecycle`
                            // lock if another frame lands during `shared_env`, and
                            // re-defer on a second empty cell hold (`Round-26 #4/#5`)
                            // with `FIN` suppressed until resolution!
                            let mut cur_obs = obs;
                            loop {
                                let rx_probe =
                                    entry.probe_rx_payload_direct_into(&mut deferred_hook);
                                let (has_fatal, exact_epochs) =
                                    entry.unread_has_fatal_error_with_exact_epochs();
                                let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                                let unsettled = matches!(
                                    entry.smp_settlement(),
                                    SmpSettlement::Withdrawal
                                        | SmpSettlement::Attention
                                        | SmpSettlement::Unsettleable
                                );
                                if rx_probe == Some(Some(true)) || has_fatal || has_txn || unsettled
                                {
                                    if let Some(ref d) = disposition {
                                        let _ =
                                            d.disp.clear_rx_verification_if_active(d.verifier_gen);
                                    }
                                    let mux = self.publish_unrecoverable_locked(&mut lc);
                                    let cached = self.clear_session_cache_locked();
                                    break DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached: cached,
                                        abort_mux: Some(mux),
                                        should_notify: true,
                                        retired: true,
                                    };
                                }
                                let new_obs = exact_epochs.unwrap_or(cur_obs);
                                if new_obs != cur_obs {
                                    lock_unpoisoned(&self.shared_recovery)
                                        .session_state_table
                                        .master_recovery_disabled = true;
                                    lock_unpoisoned(&self.shared_prepared)
                                        .query_metadata_cache
                                        .clear();
                                    lock_unpoisoned(&self.shared_env).mark_uncertain();
                                    cur_obs = new_obs;
                                }
                                let post_rx =
                                    entry.probe_rx_payload_direct_into(&mut deferred_hook);
                                let (post_unscannable, post_late) =
                                    entry.rx_unscannable_and_late_since(post_rx, Some(cur_obs));
                                if post_rx == Some(Some(true)) {
                                    if let Some(ref d) = disposition {
                                        let _ =
                                            d.disp.clear_rx_verification_if_active(d.verifier_gen);
                                    }
                                    let mux = self.publish_unrecoverable_locked(&mut lc);
                                    let cached = self.clear_session_cache_locked();
                                    break DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached: cached,
                                        abort_mux: Some(mux),
                                        should_notify: true,
                                        retired: true,
                                    };
                                }
                                if post_late {
                                    continue;
                                }
                                if matches!(*lc, ConnectionLifecycleState::BrokenIdle { .. })
                                    || current_mux.is_stopping_or_dead()
                                {
                                    if let Some(ref d) = disposition {
                                        let _ =
                                            d.disp.clear_rx_verification_if_active(d.verifier_gen);
                                    }
                                    lc.publish_unrecoverable();
                                    let cached = self.clear_session_cache_locked();
                                    break DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached: cached,
                                        abort_mux: None,
                                        should_notify: true,
                                        retired: true,
                                    };
                                }
                                if post_unscannable {
                                    break DeferredDropStep::ReDefer {
                                        entry,
                                        next_obs: cur_obs,
                                        disposition,
                                    };
                                }
                                if let Some(ref d) = disposition {
                                    let mux_dead = current_mux.is_stopping_or_dead();
                                    let mut retired = false;
                                    let should_notify = d.disp.complete_deferred_rx_rearm(
                                        d.verifier_gen,
                                        d.mode,
                                        Some(cur_obs),
                                        |m| {
                                            if let ConnectionLifecycleState::Live {
                                                reset: reset @ ResetPhase::InFlight(_),
                                                ..
                                            } = &mut *lc
                                            {
                                                if mux_dead {
                                                    *lc =
                                                        ConnectionLifecycleState::BrokenUnrecoverable;
                                                    retired = true;
                                                } else {
                                                    *reset = ResetPhase::Armed(m);
                                                }
                                            }
                                        },
                                    );
                                    let (detached, abort_mux) = if retired {
                                        let mux = self.publish_unrecoverable_locked(&mut lc);
                                        let cached = self.clear_session_cache_locked();
                                        (cached, Some(mux))
                                    } else {
                                        (Vec::new(), None)
                                    };
                                    break DeferredDropStep::Done {
                                        entry: Some(entry),
                                        detached,
                                        abort_mux,
                                        should_notify,
                                        retired,
                                    };
                                }
                                break DeferredDropStep::Done {
                                    entry: Some(entry),
                                    detached: Vec::new(),
                                    abort_mux: None,
                                    should_notify: false,
                                    retired: false,
                                };
                            }
                        }
                    }
                }
            };
            deferred_hook.fire();
            match step {
                DeferredDropStep::Done {
                    entry,
                    detached,
                    abort_mux,
                    should_notify,
                    retired,
                } => {
                    // Abort mux BEFORE dropping `entry` so ZERO `FIN` is emitted!
                    if let Some(mux) = abort_mux {
                        mux.abort();
                    }
                    drop(detached);
                    drop(entry);
                    if should_notify || retired {
                        self.reset_notify.notify_waiters();
                    }
                    if retired {
                        self.idle_notify.notify_waiters();
                    }
                    return;
                }
                DeferredDropStep::ReDefer {
                    entry: next_entry,
                    next_obs,
                    disposition: next_disp,
                } => {
                    #[cfg(test)]
                    {
                        let hook = lock_unpoisoned(&self.before_redefer_drop_step_for_test).take();
                        if let Some(hook) = hook {
                            hook();
                        }
                    }
                    if let Some(mars_arc) = self.self_weak.upgrade() {
                        let sess_for_cb = Arc::clone(&sess);
                        let slot = Arc::new(Mutex::new(Some((next_entry, next_disp))));
                        let slot_for_cb = Arc::clone(&slot);
                        match sess.try_verify_rx_or_defer_step(next_obs, cg, move |next_outcome| {
                            let taken = lock_unpoisoned(&slot_for_cb).take();
                            if let Some((entry, disposition)) = taken {
                                mars_arc.resolve_deferred_drop_entry(
                                    entry,
                                    sess_for_cb,
                                    next_obs,
                                    cg,
                                    disposition,
                                    next_outcome,
                                );
                            }
                        }) {
                            Ok(Some(next_outcome)) => {
                                let taken = lock_unpoisoned(&slot).take();
                                let Some((reclaimed_entry, reclaimed_disp)) = taken else {
                                    return;
                                };
                                entry = reclaimed_entry;
                                disposition = reclaimed_disp;
                                obs = next_obs;
                                outcome = next_outcome;
                                continue;
                            }
                            Ok(None) => return,
                            Err(()) => {
                                let taken = lock_unpoisoned(&slot).take();
                                if let Some((reclaimed_entry, reclaimed_disp)) = taken {
                                    self.finish_weak_miss_drop_entry(
                                        reclaimed_entry,
                                        &sess,
                                        next_obs,
                                        reclaimed_disp,
                                    );
                                }
                                return;
                            }
                        }
                    } else {
                        if let Some(d) = next_disp {
                            let _ = d.disp.clear_rx_verification_if_active(d.verifier_gen);
                        }
                        self.mark_unrecoverable();
                        drop(next_entry);
                        return;
                    }
                }
            }
        }
    }

    /// Runs the unlocked tail of a reconciled cache push or stale checkout pop.
    /// Returns `true` if the shared connection was retired.
    fn execute_deferred_cache_action(
        &self,
        action: DeferredCacheAction,
        deferred_hook: crate::connection::transport::smp::DeferredFailureHook,
    ) -> bool {
        match action {
            DeferredCacheAction::None => {
                deferred_hook.fire();
                false
            }
            DeferredCacheAction::Retire { entry, cached, mux } => {
                deferred_hook.fire();
                entry.retire_if_request_may_be_active(
                    "checked-in or popped cached session holds fatal or active-txn dirty payload",
                );
                mux.abort();
                drop(cached);
                drop(entry);
                self.reset_notify.notify_waiters();
                self.idle_notify.notify_waiters();
                true
            }
            DeferredCacheAction::RetireWithoutAbort(entries) => {
                deferred_hook.fire();
                drop(entries);
                self.reset_notify.notify_waiters();
                self.idle_notify.notify_waiters();
                true
            }
            DeferredCacheAction::Drop(entries) => {
                for DeferredDropEntry {
                    entry,
                    baseline,
                    defer_rx_verify,
                    disposition,
                } in entries
                {
                    if defer_rx_verify {
                        self.defer_drop_entry_until_rx_verified(entry, baseline, disposition);
                    } else {
                        drop(entry);
                    }
                }
                deferred_hook.fire();
                false
            }
        }
    }

    /// Pushes an entry into `session_cache` under an active `lifecycle` lock
    /// and reconciles any `Retire` or dirty `Dispose` (including evictions)
    /// *before* releasing `lifecycle`, optionally finishing `disp` atomically
    /// inside the same `lifecycle` lock (`#1`) so no concurrent sibling can pop
    /// the newly cached SID ahead of disposal completion.
    fn finish_cache_push<T>(
        &self,
        item: T,
        push: impl FnOnce(
            &mut MarsSessionCache,
            T,
            &mut crate::connection::transport::smp::DeferredFailureHook,
        ) -> CachePushOutcome,
        fallback_entry: impl FnOnce(T) -> CachePushOutcome,
        raw_pushed: Option<(
            &Arc<crate::connection::transport::smp::SmpSession>,
            (u64, u64),
        )>,
    ) {
        self.finish_cache_push_inner(item, push, fallback_entry, None, raw_pushed);
    }

    fn finish_cache_push_inner<T>(
        &self,
        item: T,
        push: impl FnOnce(
            &mut MarsSessionCache,
            T,
            &mut crate::connection::transport::smp::DeferredFailureHook,
        ) -> CachePushOutcome,
        fallback_entry: impl FnOnce(T) -> CachePushOutcome,
        disposal: Option<CachePushDisposal<'_>>,
        raw_pushed: Option<(
            &Arc<crate::connection::transport::smp::SmpSession>,
            (u64, u64),
        )>,
    ) {
        // Declared BEFORE `lifecycle` / `session_cache` locks and passed by
        // `&mut` into `SmpIoGuard` so even a panic unwind deposits the claimed
        // hook here and fires it strictly AFTER both outer locks drop.
        let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
        let (action, should_notify_reset, defer_rx_verify, late_abort_mux) = {
            let mut lc = self.lifecycle.lock();
            let _ = self.effective_lifecycle_locked(&mut lc);
            // Snapshot current mux BEFORE pushing / reconciling evicted `A`
            // (`Round-28 #2`) so no post-reconcile blocking `self.multiplexer`
            // mutex wait sits after evicted `A`'s last RX/epoch check!
            let current_mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
            let mut raw_b_admitted = false;
            let dispose_item = if matches!(*lc, ConnectionLifecycleState::Live { .. }) {
                #[cfg(test)]
                {
                    let hook = lock_unpoisoned(&self.before_session_cache_lock_for_test).take();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                let mut cache = lock_unpoisoned(&self.session_cache);
                match push(&mut cache, item, &mut deferred_hook) {
                    CachePushOutcome::Admitted => {
                        raw_b_admitted = raw_pushed.is_some();
                        None
                    }
                    CachePushOutcome::Retire(entry) => {
                        // Drop `session_cache` FIRST, then publish the lock-free
                        // mux stop gate BEFORE `generation = 0` (`Round-23 #2`)
                        // so `is_dead()` is never visible while an already-built
                        // sibling can still write!
                        let cached = cache.clear();
                        drop(cache);
                        let mux = self.publish_unrecoverable_locked(&mut lc);
                        Some(Err(DeferredCacheAction::Retire { entry, cached, mux }))
                    }
                    CachePushOutcome::Dispose { entry, rx_probe } => {
                        if let Some((sess, _)) = raw_pushed {
                            raw_b_admitted = entry.session_identity().map(|(p, _)| p)
                                != Some(Arc::as_ptr(sess) as usize);
                        }
                        Some(Ok((entry, rx_probe)))
                    }
                }
            } else {
                match fallback_entry(item) {
                    CachePushOutcome::Admitted => None,
                    CachePushOutcome::Retire(entry) => {
                        let mux = self.publish_unrecoverable_locked(&mut lc);
                        let cached = lock_unpoisoned(&self.session_cache).clear();
                        Some(Err(DeferredCacheAction::Retire { entry, cached, mux }))
                    }
                    CachePushOutcome::Dispose { entry, rx_probe } => Some(Ok((entry, rx_probe))),
                }
            };
            let (mut action, rejected_reconciled_epochs) = match dispose_item {
                None => (DeferredCacheAction::None, None),
                Some(Err(retire)) => (retire, None),
                Some(Ok((entry, rx_probe))) => self.reconcile_rejected_cached_entry_locked(
                    &mut lc,
                    &current_mux,
                    entry,
                    rx_probe,
                    &mut deferred_hook,
                ),
            };
            // Complete child disposal atomically under this SAME `lifecycle`
            // lock (`#1`) BEFORE releasing `lifecycle`, so no subsequent checkout
            // `B` can pop the cached SID and race with `A`'s finisher!
            let mut should_notify_reset = false;
            let mut defer_rx_verify = None;
            let mut late_abort_mux = None;
            if let Some(CachePushDisposal {
                disp,
                session,
                classified_epochs,
                expected_cg,
            }) = disposal
            {
                // Merge epochs already invalidated by `reconcile_rejected_cached_entry_locked`
                // ONLY when they belong to the exact same session instance (`Round-21 #2`),
                // so evicted `A`'s epochs are never imported into newly admitted `B` while
                // rejecting `A` itself still increments `shared_env` strictly once (`Round-20 #7`).
                let same_session_rejected = rejected_reconciled_epochs.and_then(|(ptr, ep)| {
                    session
                        .filter(|s| Arc::as_ptr(s) as usize == ptr)
                        .map(|_| ep)
                });
                let mut reconciled = match (classified_epochs, same_session_rejected) {
                    (Some(a), Some(b)) => Some((a.0.max(b.0), a.1.max(b.1))),
                    (a, b) => a.or(b),
                };
                let mut late_must_retire = false;
                let mut late_unscannable = false;
                let mut evict_dirty_from_cache = false;
                let mut ran_b_shared_env = false;
                let mut b_scanned_epochs = None;
                if let (Some(sess), Some(obs_epochs)) = (session, reconciled)
                    && matches!(*lc, ConnectionLifecycleState::Live { .. })
                {
                    let late_rx = sess
                        .mux_rx_holds_payload_into(&mut deferred_hook)
                        .or_else(|| sess.mux_rx_holds_payload_direct_into(&mut deferred_hook));
                    let (late_rx_unscannable, late_payload) =
                        sess.rx_unscannable_and_late_since(late_rx, obs_epochs);
                    if late_rx == Some(true) {
                        late_must_retire = true;
                    } else if late_payload {
                        // Verified clean cache boundary (`Round-20 #4`): scan
                        // `recv_queue` with a fresh byte-0 scanner under
                        // `entry.core` so detached/ordinary children never skip
                        // scanning due to unmirrored carrier dequeue epochs!
                        let fresh =
                            crate::connection::transport::network_transport::UnframedTdsServerErrorScanner::default();
                        let (fatal, exact_epochs) = sess.scan_recv_queue_with_exact_epochs(&fresh);
                        #[cfg(test)]
                        disp.maybe_pause_after_finisher_scan_for_test();
                        let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                        if fatal || has_txn {
                            late_must_retire = true;
                        } else {
                            lock_unpoisoned(&self.shared_recovery)
                                .session_state_table
                                .master_recovery_disabled = true;
                            lock_unpoisoned(&self.shared_prepared)
                                .query_metadata_cache
                                .clear();
                            lock_unpoisoned(&self.shared_env).mark_uncertain();
                            ran_b_shared_env = true;
                            reconciled = Some(exact_epochs);
                            b_scanned_epochs = Some(exact_epochs);
                            evict_dirty_from_cache = true;
                            // Revalidate monotonically against `exact_epochs`
                            // before publishing `Armed` (`Round-20 #8`,
                            // `Round-23 #5`, `Round-25 #5` atomic core lock).
                            let post_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                            let (post_unscannable, post_late) =
                                sess.rx_unscannable_and_late_since(post_rx, exact_epochs);
                            if post_rx == Some(true) || post_late {
                                late_must_retire = true;
                            } else if post_unscannable {
                                late_unscannable = true;
                            }
                        }
                    }
                    if !late_must_retire && !evict_dirty_from_cache && late_rx_unscannable {
                        late_unscannable = true;
                    }
                }
                if !late_must_retire
                    && evict_dirty_from_cache
                    && !late_unscannable
                    && let Some(sess) = session
                {
                    let evicted = lock_unpoisoned(&self.session_cache).remove_by_sid(sess.sid());
                    if let Some(evicted) = evicted {
                        // Allow BOTH evicted replacement `A` AND late-dirty `B` to
                        // be removed under `lifecycle` and dropped outside (`Round-21 #2`).
                        match &mut action {
                            DeferredCacheAction::None => {
                                action = DeferredCacheAction::Drop(vec![DeferredDropEntry {
                                    entry: evicted,
                                    baseline: b_scanned_epochs,
                                    defer_rx_verify: false,
                                    disposition: None,
                                }]);
                            }
                            DeferredCacheAction::Drop(entries) => {
                                entries.push(DeferredDropEntry {
                                    entry: evicted,
                                    baseline: b_scanned_epochs,
                                    defer_rx_verify: false,
                                    disposition: None,
                                });
                            }
                            DeferredCacheAction::Retire { cached, .. } => {
                                cached.push(evicted);
                            }
                            DeferredCacheAction::RetireWithoutAbort(entries) => {
                                entries.push(evicted);
                            }
                        }
                    }
                }
                // After `B`'s `shared_env` wait, revalidate ALL outgoing `Drop`
                // entries (including initially clean evicted `A`!) monotonically
                // (`io.rx -> atomic core lock`, `Round-24 #3`, `Round-25 #1/#2/#5`,
                // `Round-26 #2`) BEFORE exposing `Done` or unlocking `lifecycle`:
                // conclusive prefix or epoch advance is terminal; unchanged
                // `post_unscannable` marks the outgoing entry for deferred RX
                // verification before `FIN` without killing healthy siblings.
                if !late_must_retire
                    && ran_b_shared_env
                    && matches!(*lc, ConnectionLifecycleState::Live { .. })
                    && let DeferredCacheAction::Drop(ref mut entries) = action
                {
                    let b_sess_ptr = session.map(|s| Arc::as_ptr(s) as usize);
                    for drop_entry in entries.iter_mut() {
                        let is_self_b = b_sess_ptr.is_some()
                            && drop_entry.entry.session_identity().map(|(p, _)| p) == b_sess_ptr;
                        if is_self_b {
                            drop_entry.baseline = b_scanned_epochs.or(drop_entry.baseline);
                        }
                        let post_rx = drop_entry
                            .entry
                            .probe_rx_payload_direct_into(&mut deferred_hook);
                        let (post_unscannable, post_late) = drop_entry
                            .entry
                            .rx_unscannable_and_late_since(post_rx, drop_entry.baseline);
                        if post_rx == Some(Some(true)) || post_late {
                            late_must_retire = true;
                            break;
                        }
                        if post_unscannable {
                            drop_entry.defer_rx_verify = true;
                            if is_self_b {
                                late_unscannable = true;
                            }
                        } else {
                            drop_entry.defer_rx_verify = false;
                        }
                    }
                }
                // If `reconcile_rejected_cached_entry_locked` left a matching
                // rejected client `B` marked `defer_rx_verify = true` (e.g.
                // Hold 1 released before `B`'s later probe, `Round-27 #4`),
                // bind that deferred `Drop` entry to `disp` under this SAME
                // `lifecycle` lock so Hold 2 cannot create a dual verifier!
                if !late_must_retire
                    && !late_unscannable
                    && let Some(sess) = session
                    && let DeferredCacheAction::Drop(ref entries) = action
                {
                    let b_ptr = Arc::as_ptr(sess) as usize;
                    if entries.iter().any(|d| {
                        d.defer_rx_verify
                            && d.entry.session_identity().map(|(p, _)| p) == Some(b_ptr)
                    }) {
                        late_unscannable = true;
                    }
                }
                if late_must_retire {
                    // Publish mux stop gate + terminal `generation = 0` BEFORE
                    // exposing `Done` or locking `session_cache` (`Round-22 #2`).
                    let mux = self.publish_unrecoverable_locked(&mut lc);
                    let _ = disp.with_finish_disposal(reconciled, |_| {});
                    let mut cached = lock_unpoisoned(&self.session_cache).clear();
                    match action {
                        DeferredCacheAction::Retire {
                            entry,
                            cached: mut prev,
                            ..
                        } => {
                            prev.append(&mut cached);
                            action = DeferredCacheAction::Retire {
                                entry,
                                cached: prev,
                                mux,
                            };
                        }
                        DeferredCacheAction::Drop(entries) => {
                            let mut dropped: Vec<_> =
                                entries.into_iter().map(|d| d.entry).collect();
                            if let Some(entry) = dropped.pop() {
                                dropped.append(&mut cached);
                                action = DeferredCacheAction::Retire {
                                    entry,
                                    cached: dropped,
                                    mux,
                                };
                            } else if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                action = DeferredCacheAction::None;
                                late_abort_mux = Some(mux);
                            }
                        }
                        DeferredCacheAction::RetireWithoutAbort(mut dropped) => {
                            if let Some(entry) = dropped.pop() {
                                dropped.append(&mut cached);
                                action = DeferredCacheAction::Retire {
                                    entry,
                                    cached: dropped,
                                    mux,
                                };
                            } else if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                action = DeferredCacheAction::None;
                                late_abort_mux = Some(mux);
                            }
                        }
                        DeferredCacheAction::None => {
                            if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                late_abort_mux = Some(mux);
                            }
                        }
                    }
                    should_notify_reset = true;
                } else if late_unscannable {
                    // Record `pending_rx` in `MarsSessionCache` under this
                    // same `lifecycle` lock keyed by exact `(session_ptr, cg)`
                    // so `pop()` skips the session while `rx_verification_pending`
                    // is set (`Round-20 #5`, `Round-21 #1`). If `B` was already
                    // nonfatally invalidated (`b_scanned_epochs`), also mark
                    // `redefer_evict_epochs` (`Round-25 #1`) so clean unlock
                    // discards `B` without double-invalidating. If `B` was
                    // rejected from the cache and already lives in `Drop`,
                    // attach this single disposition onto `Drop`'s entry
                    // (`Round-26 #4`) so ONE verifier owns transport drop and
                    // reset re-arm instead of registering a dual cached verifier.
                    let (mode, verifier_gen) = disp.finish_disposal_deferring_rx(reconciled);
                    if let Some(ep) = b_scanned_epochs {
                        disp.record_redefer_evict_epochs(ep);
                    }
                    if let Some(sess) = session {
                        let b_ptr = Arc::as_ptr(sess) as usize;
                        let attached_to_drop =
                            if let DeferredCacheAction::Drop(ref mut entries) = action {
                                if let Some(self_entry) = entries.iter_mut().find(|d| {
                                    d.entry.session_identity().map(|(p, _)| p) == Some(b_ptr)
                                }) {
                                    self_entry.baseline = reconciled.or(self_entry.baseline);
                                    self_entry.defer_rx_verify = true;
                                    self_entry.disposition = Some(DeferredDropDisposition {
                                        disp: Arc::clone(disp),
                                        verifier_gen,
                                        mode,
                                    });
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                        if !attached_to_drop && let Some(obs_epochs) = reconciled {
                            let cg = expected_cg.unwrap_or_else(|| sess.checkout_generation());
                            self.mark_pending_rx_locked(sess, cg, Arc::clone(disp));
                            defer_rx_verify = Some((
                                Arc::clone(disp),
                                Arc::clone(sess),
                                obs_epochs,
                                cg,
                                verifier_gen,
                                mode,
                            ));
                        }
                    }
                } else {
                    let mux_dead = current_mux.is_stopping_or_dead();
                    should_notify_reset = disp.with_finish_disposal(reconciled, |mode| {
                        if let ConnectionLifecycleState::Live {
                            reset: reset @ ResetPhase::InFlight(_),
                            ..
                        } = &mut *lc
                        {
                            if mux_dead {
                                lc.publish_unrecoverable();
                            } else {
                                *reset = ResetPhase::Armed(mode);
                            }
                        }
                    });
                }
            } else if let Some((sess, obs_epochs)) = raw_pushed
                && raw_b_admitted
                && matches!(*lc, ConnectionLifecycleState::Live { .. })
            {
                // Raw `checkin_session` replacement / admission (`Round-23 #4`,
                // `Round-24 #3/#4`): revalidate newly admitted `B` under
                // `lifecycle` AFTER evicted `A` ran
                // `reconcile_rejected_cached_entry_locked`, revalidate ALL
                // outgoing `Drop` entries after any `B` `shared_env` wait, and
                // install the exact-instance `pending_rx` fence + unlocked
                // verifier when `B`'s cell is unscannable (`Round-24 #4`).
                let late_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                let (late_rx_unscannable, late_payload) =
                    sess.rx_unscannable_and_late_since(late_rx, obs_epochs);
                let mut late_must_retire = late_rx == Some(true);
                let mut late_unscannable = false;
                let mut evict_dirty_from_cache = false;
                let mut ran_b_shared_env = false;
                let mut b_scanned_epochs = None;
                if !late_must_retire && late_payload {
                    let fresh =
                        crate::connection::transport::network_transport::UnframedTdsServerErrorScanner::default();
                    let (fatal, exact_epochs) = sess.scan_recv_queue_with_exact_epochs(&fresh);
                    let has_txn = lock_unpoisoned(&self.txn_state).descriptor() != 0;
                    if fatal || has_txn {
                        late_must_retire = true;
                    } else {
                        lock_unpoisoned(&self.shared_recovery)
                            .session_state_table
                            .master_recovery_disabled = true;
                        lock_unpoisoned(&self.shared_prepared)
                            .query_metadata_cache
                            .clear();
                        lock_unpoisoned(&self.shared_env).mark_uncertain();
                        ran_b_shared_env = true;
                        b_scanned_epochs = Some(exact_epochs);
                        evict_dirty_from_cache = true;
                        let post_rx = sess.mux_rx_holds_payload_direct_into(&mut deferred_hook);
                        let (post_unscannable, post_late) =
                            sess.rx_unscannable_and_late_since(post_rx, exact_epochs);
                        if post_rx == Some(true) || post_late {
                            late_must_retire = true;
                        } else if post_unscannable {
                            late_unscannable = true;
                        }
                    }
                }
                if !late_must_retire && !evict_dirty_from_cache && late_rx_unscannable {
                    late_unscannable = true;
                }
                if !late_must_retire && evict_dirty_from_cache && !late_unscannable {
                    let evicted = lock_unpoisoned(&self.session_cache).remove_by_sid(sess.sid());
                    if let Some(evicted) = evicted {
                        match &mut action {
                            DeferredCacheAction::None => {
                                action = DeferredCacheAction::Drop(vec![DeferredDropEntry {
                                    entry: evicted,
                                    baseline: b_scanned_epochs,
                                    defer_rx_verify: false,
                                    disposition: None,
                                }]);
                            }
                            DeferredCacheAction::Drop(entries) => {
                                entries.push(DeferredDropEntry {
                                    entry: evicted,
                                    baseline: b_scanned_epochs,
                                    defer_rx_verify: false,
                                    disposition: None,
                                });
                            }
                            DeferredCacheAction::Retire { cached, .. } => {
                                cached.push(evicted);
                            }
                            DeferredCacheAction::RetireWithoutAbort(entries) => {
                                entries.push(evicted);
                            }
                        }
                    }
                }
                // After `B`'s `shared_env` wait, revalidate ALL outgoing `Drop`
                // entries (including initially clean evicted `A` and uncached
                // dirty raw `B`!) monotonically (`io.rx -> atomic core lock`,
                // `Round-24 #3`, `Round-25 #5`, `Round-26 #2`) BEFORE unlocking
                // `lifecycle`: conclusive prefix or epoch advance is terminal;
                // unchanged `post_unscannable` marks the outgoing entry for
                // deferred RX verification before `FIN` without killing siblings.
                if !late_must_retire
                    && ran_b_shared_env
                    && matches!(*lc, ConnectionLifecycleState::Live { .. })
                    && let DeferredCacheAction::Drop(ref mut entries) = action
                {
                    for drop_entry in entries.iter_mut() {
                        let post_rx = drop_entry
                            .entry
                            .probe_rx_payload_direct_into(&mut deferred_hook);
                        let (post_unscannable, post_late) = drop_entry
                            .entry
                            .rx_unscannable_and_late_since(post_rx, drop_entry.baseline);
                        if post_rx == Some(Some(true)) || post_late {
                            late_must_retire = true;
                            break;
                        }
                        drop_entry.defer_rx_verify = post_unscannable;
                    }
                }
                if late_must_retire {
                    let mux = self.publish_unrecoverable_locked(&mut lc);
                    let mut cached = lock_unpoisoned(&self.session_cache).clear();
                    match action {
                        DeferredCacheAction::Retire {
                            entry,
                            cached: mut prev,
                            ..
                        } => {
                            prev.append(&mut cached);
                            action = DeferredCacheAction::Retire {
                                entry,
                                cached: prev,
                                mux,
                            };
                        }
                        DeferredCacheAction::Drop(entries) => {
                            let mut dropped: Vec<_> =
                                entries.into_iter().map(|d| d.entry).collect();
                            if let Some(entry) = dropped.pop() {
                                dropped.append(&mut cached);
                                action = DeferredCacheAction::Retire {
                                    entry,
                                    cached: dropped,
                                    mux,
                                };
                            } else if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                action = DeferredCacheAction::None;
                                late_abort_mux = Some(mux);
                            }
                        }
                        DeferredCacheAction::RetireWithoutAbort(mut dropped) => {
                            if let Some(entry) = dropped.pop() {
                                dropped.append(&mut cached);
                                action = DeferredCacheAction::Retire {
                                    entry,
                                    cached: dropped,
                                    mux,
                                };
                            } else if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                action = DeferredCacheAction::None;
                                late_abort_mux = Some(mux);
                            }
                        }
                        DeferredCacheAction::None => {
                            if let Some(entry) = cached.pop() {
                                action = DeferredCacheAction::Retire { entry, cached, mux };
                            } else {
                                action = DeferredCacheAction::None;
                                late_abort_mux = Some(mux);
                            }
                        }
                    }
                } else if late_unscannable {
                    // Unscannable raw admission (`Round-24 #4`, `Round-25 #1`):
                    // install the exact same versioned `(session_ptr, checkout_gen)`
                    // `pending_rx` fence and unlocked verifier as client pushes,
                    // marking `redefer_evict_epochs` if `B` was already
                    // nonfatally invalidated so clean unlock discards `B`
                    // without double-invalidating.
                    let raw_disp = Arc::new(super::MarsClientDisposition::new());
                    let reconciled_b = b_scanned_epochs.unwrap_or(obs_epochs);
                    let (mode, verifier_gen) =
                        raw_disp.finish_disposal_deferring_rx(Some(reconciled_b));
                    if let Some(ep) = b_scanned_epochs {
                        raw_disp.record_redefer_evict_epochs(ep);
                    }
                    let cg = sess.checkout_generation();
                    self.mark_pending_rx_locked(sess, cg, Arc::clone(&raw_disp));
                    defer_rx_verify = Some((
                        raw_disp,
                        Arc::clone(sess),
                        reconciled_b,
                        cg,
                        verifier_gen,
                        mode,
                    ));
                }
            }
            (action, should_notify_reset, defer_rx_verify, late_abort_mux)
        };
        #[cfg(test)]
        {
            let hook = lock_unpoisoned(&self.after_cache_push_for_test).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let retired = self.execute_deferred_cache_action(action, deferred_hook);
        if let Some(mux) = late_abort_mux {
            mux.abort();
            self.reset_notify.notify_waiters();
            self.idle_notify.notify_waiters();
        }
        if let Some((disp_arc, sess, obs_epochs, expected_cg, verifier_gen, mode)) = defer_rx_verify
        {
            if let Some(mars_arc) = self.self_weak.upgrade() {
                let ctx = DeferredRxContext {
                    disp: Arc::clone(&disp_arc),
                    sess: Arc::clone(&sess),
                    obs_epochs,
                    expected_checkout_gen: expected_cg,
                    verifier_gen,
                    mode,
                    base_scanner: None,
                };
                if !sess.verify_rx_or_defer(obs_epochs, expected_cg, move |outcome| {
                    mars_arc.resolve_inconclusive_rearm_rx(&ctx, outcome);
                }) && disp_arc.clear_rx_verification_if_active(verifier_gen)
                    && (!sess.mux_terminal_rx_finalized_clean()
                        || sess.has_late_payload_since(obs_epochs))
                {
                    self.mark_unrecoverable();
                }
            } else if disp_arc.clear_rx_verification_if_active(verifier_gen) {
                self.mark_unrecoverable();
            }
        }
        if should_notify_reset && !retired {
            self.reset_notify.notify_waiters();
        }
    }

    /// Caches a clean transport (receiving arena release via
    /// `prepare_for_session_cache`), invalidates skipped unread responses, or
    /// retires active/unsettled sessions without `FIN` (`MC-SMP 3.1.4.4`).
    /// Call before dropping [`ActiveRequestToken`].
    pub(crate) fn checkin_session(&self, mut transport: NetworkTransport) {
        transport.reconcile_refused_start();
        let rx_probe = transport.probe_smp_rx_payload();
        #[cfg(test)]
        {
            let hook = lock_unpoisoned(&self.after_checkin_session_rx_probe_for_test).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if transport.unread_has_fatal_error() || rx_probe == Some(Some(true)) {
            transport.retire_if_request_may_be_active(
                "checked-in session holds fatal or confirmed inbound SMP prefix",
            );
            self.mark_unrecoverable();
            drop(transport);
            return;
        }
        let pushed_session = transport.smp_session_weak().and_then(|w| w.upgrade());
        let pushed_epochs = pushed_session.as_ref().map(|s| s.payload_epochs());
        if transport.smp_settlement() == SmpSettlement::Clean {
            self.finish_cache_push(
                transport,
                MarsSessionCache::push_with_outcome,
                |transport| CachePushOutcome::Dispose {
                    entry: CachedMarsSession::Transport(Box::new(transport)),
                    rx_probe: Some(rx_probe),
                },
                pushed_session.as_ref().zip(pushed_epochs),
            );
        } else {
            // Route initially dirty raw check-ins through locked reconciliation
            // (`Round-23 #4`) so they receive pre-`shared_env` re-scan, post-wait
            // direct RX/epoch revalidation, and stop-gate retirement BEFORE
            // unlocking `lifecycle`.
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            let action = {
                let mut lc = self.lifecycle.lock();
                let _ = self.effective_lifecycle_locked(&mut lc);
                let current_mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                let (action, _) = self.reconcile_rejected_cached_entry_locked(
                    &mut lc,
                    &current_mux,
                    CachedMarsSession::Transport(Box::new(transport)),
                    Some(rx_probe),
                    &mut deferred_hook,
                );
                action
            };
            #[cfg(test)]
            {
                let hook = lock_unpoisoned(&self.after_cache_push_for_test).take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            let _ = self.execute_deferred_cache_action(action, deferred_hook);
        }
    }

    /// Validates client and transport cleanliness before clearing per-command
    /// state and caching; claims `DisposalStage::InProgress` and arms
    /// `FinishDisposal` *before* inspecting mutable inbound state in
    /// `classify_for_mars_cache()` so a concurrent `ResetCarrierGuard::drop`
    /// cannot observe `Open` and wake siblings ahead of invalidation/retirement.
    /// Call before dropping [`ActiveRequestToken`].
    pub(super) fn checkin_client(&self, mut client: Box<TdsClient>) {
        if !client.claim_mars_disposal() {
            client.disarm_mars_drop();
            drop(client);
            return;
        }
        client.disarm_mars_drop();
        let session = client
            .transport
            .as_network()
            .and_then(NetworkTransport::smp_session_weak)
            .and_then(|w| w.upgrade());
        let checkout_gen = session
            .as_deref()
            .map(crate::connection::transport::smp::SmpSession::checkout_generation);
        let mut finish = FinishDisposal {
            mars: self,
            disposition: client.mars_disposition(),
            session,
            classified_epochs: None,
            checkout_gen,
            base_scanner: client.smp_inbound_fatal_scanner_clone(),
            completed: false,
            disarmed: false,
        };
        if client.negotiated_settings.case_sensitive_collation_seen {
            lock_unpoisoned(&self.shared_env).record_case_sensitive_collation();
        }
        client.reconcile_mars_refused_start();
        let (verdict, inspected_epochs) = client.classify_for_mars_cache_with_epochs();
        finish.classified_epochs = inspected_epochs;
        if verdict != MarsClientCheckin::Clean {
            self.apply_disposal_verdict(&mut client, verdict, finish);
            drop(client);
            return;
        }
        client.prepare_for_mars_cache();
        // Complete disposal atomically inside `finish_cache_push_inner`'s
        // `lifecycle` lock (`#1`) so no concurrent checkout can pop the cached
        // SID before disposal finishes, then disarm `finish`.
        let disp_for_push = finish.disposition.clone();
        let sess_for_push = finish.session.clone();
        let epochs_for_push = finish.classified_epochs;
        let cg_for_push = finish.checkout_gen;
        self.finish_cache_push_inner(
            client,
            MarsSessionCache::push_clean_client_with_outcome,
            |client| CachePushOutcome::Dispose {
                entry: CachedMarsSession::Client(client),
                rx_probe: None,
            },
            disp_for_push.as_ref().map(|disp| CachePushDisposal {
                disp,
                session: sess_for_push.as_ref(),
                classified_epochs: epochs_for_push,
                expected_cg: cg_for_push,
            }),
            None,
        );
        finish.disarmed = true;
        drop(finish);
    }

    pub(crate) fn build_session_client(
        self: &Arc<Self>,
        request: Option<RequestInterval>,
    ) -> TdsResult<Box<TdsClient>> {
        let transport = match self.checkout_cached_or_open()? {
            CachedMarsSession::Client(mut client) => {
                let refreshed = {
                    let tmpl = lock_unpoisoned(&self.negotiated_template);
                    let changed = client.negotiated_settings.client_connection_id
                        != tmpl.client_connection_id;
                    if changed {
                        client.negotiated_settings = Self::clone_negotiated_settings(&tmpl);
                    }
                    changed
                };
                if refreshed {
                    client.set_mars_synced_env_version(None);
                }
                self.sync_env_into_client(&mut client);
                client.reattach_cached_mars_client(
                    Arc::clone(self),
                    self.current_transaction_descriptor(),
                    request,
                );
                return Ok(client);
            }
            CachedMarsSession::Transport(net) => *net,
        };
        let spare = lock_unpoisoned(&self.spare_settings).pop();
        let mut ns = {
            let tmpl = lock_unpoisoned(&self.negotiated_template);
            match spare {
                Some(spare) if spare.client_connection_id == tmpl.client_connection_id => spare,
                _ => Self::clone_negotiated_settings(&tmpl),
            }
        };
        let synced_version = self.sync_env_into_settings(&mut ns);
        let mut exec = ExecutionContext::new();
        exec.set_transaction_descriptor(self.current_transaction_descriptor());
        let mut client = Box::new(TdsClient::new_mars_session(
            AnyTransport::network(transport),
            ns,
            exec,
            Arc::clone(self),
        ));
        client.set_mars_synced_env_version(Some(synced_version));
        client.bind_mars_request(request);
        Ok(client)
    }

    pub(crate) fn build_admitted_client(
        self: &Arc<Self>,
        admitted: &AdmittedMarsOp,
    ) -> TdsResult<Box<TdsClient>> {
        let mut client = self.build_session_client(Some(admitted.token.interval()))?;
        if let Some(guard) = admitted.reset_guard.as_ref() {
            let disposition = client.mars_disposition();
            if let Some(disp) = disposition.as_ref() {
                let weak_session = client
                    .transport
                    .as_network()
                    .and_then(NetworkTransport::smp_session_weak);
                if let Some(session) = weak_session.as_ref().and_then(std::sync::Weak::upgrade) {
                    disp.set_initial_dequeue_epoch(session.recv_payload_epoch());
                }
                guard.attach_client(weak_session, Arc::clone(disp));
                if let Some(net) = client.transport.as_network_mut() {
                    net.set_carrier_disposition(Some(Arc::clone(disp)));
                }
            }
            client.arm_mars_reset_carrier(
                guard.mode(),
                guard.dispatch_gate(),
                guard.dispatched_hook(),
            );
        }
        Ok(client)
    }

    pub(crate) fn recycle_session_settings(&self, settings: NegotiatedSettings) {
        if settings.case_sensitive_collation_seen {
            lock_unpoisoned(&self.shared_env).record_case_sensitive_collation();
        }
        if self.is_dead() {
            return;
        }
        let mut spare = lock_unpoisoned(&self.spare_settings);
        if spare.len() < DEFAULT_MARS_SESSION_CACHE_CAPACITY {
            spare.push(settings);
        }
    }

    /// Admits onto a `Live` connection (lifecycle lock held), claiming any armed reset.
    pub(super) fn admit_live(
        self: &Arc<Self>,
        active_requests: &mut u32,
        reset: &mut ResetPhase,
        generation: u64,
    ) -> Option<AdmittedMarsOp> {
        let reset_guard = match *reset {
            ResetPhase::Idle => None,
            ResetPhase::Armed(mode) => {
                *reset = ResetPhase::InFlight(mode);
                Some(ResetCarrierGuard {
                    mars: Arc::clone(self),
                    mode,
                    dispatch_gate: Arc::new(
                        crate::connection::transport::smp::shared::CarrierDispatchGate::new(),
                    ),
                    attached: Mutex::new(None),
                    settled_for_rearm: false,
                    acknowledged: false,
                })
            }
            ResetPhase::InFlight(_) => return None,
        };
        *active_requests = active_requests.saturating_add(1);
        Some(AdmittedMarsOp {
            reset_guard,
            token: ActiveRequestToken::admitted(self, *active_requests),
            generation,
        })
    }

    #[cfg(test)]
    pub(crate) async fn admit_request(
        self: &Arc<Self>,
        caller_generation: Option<u64>,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<AdmittedMarsOp> {
        self.admit_request_until(
            caller_generation,
            allow_recovery,
            command_deadline(timeout_sec),
            cancel_handle,
        )
        .await
    }

    /// Admits a MARS operation within an absolute `deadline`, checking
    /// cancellation and deadline at entry and under `lifecycle`, waiting for
    /// unpublished multiplexer failures, idle EOF probes, or idle catch-up
    /// before incrementing `active_requests`, claiming any armed reset, and
    /// failing explicitly on `BrokenIdle` with `allow_recovery = true` until
    /// W1-5 wires recovery. Internal bulk-copy transaction exclusivity is
    /// enforced by callers via [`Self::check_internal_transaction`], not here.
    pub(crate) async fn admit_request_until(
        self: &Arc<Self>,
        caller_generation: Option<u64>,
        allow_recovery: bool,
        deadline: Option<tokio::time::Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<AdmittedMarsOp> {
        const WHAT: &str = "waiting for MARS connection admission";

        loop {
            Self::check_bounds(deadline, cancel_handle, WHAT)?;
            #[cfg(test)]
            self.pause_before_lifecycle_lock().await;

            let notified = self.reset_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            enum Step {
                Admitted(AdmittedMarsOp),
                WaitFailure(Arc<SmpMultiplexer>),
                CatchUp(Arc<SmpMultiplexer>),
                WaitGate,
            }

            // Declared BEFORE `lifecycle` lock so `lc` drops before any
            // deferred failure hook fires (normal exit or unwind).
            let mut deferred_hook = crate::connection::transport::smp::DeferredFailureHook::none();
            let step = {
                let mut lc = self.lifecycle.lock();
                let _ = self.effective_lifecycle_locked(&mut lc);
                match &mut *lc {
                    ConnectionLifecycleState::Live {
                        active_requests,
                        reset,
                        generation,
                    } => {
                        Self::check_generation(caller_generation, *generation)?;
                        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                        Self::check_bounds(deadline, cancel_handle, WHAT)?;
                        if mux.is_stopping_or_dead() {
                            Step::WaitFailure(mux)
                        } else if *active_requests == 0 && mux.idle_catch_up_pending() {
                            Step::CatchUp(mux)
                        } else if *active_requests == 0 {
                            match mux.probe_arrived_into(&mut deferred_hook) {
                                ReuseProbe::Clean => {
                                    // `probe_arrived()` may invoke `poll_read`, inspect
                                    // the socket, and take session locks; recheck bounds
                                    // and mux liveness before counting the request or
                                    // claiming an armed reset.
                                    Self::check_bounds(deadline, cancel_handle, WHAT)?;
                                    if mux.is_stopping_or_dead() {
                                        Step::WaitFailure(mux)
                                    } else {
                                        match self.admit_live(active_requests, reset, *generation) {
                                            Some(op) => Step::Admitted(op),
                                            None => Step::WaitGate,
                                        }
                                    }
                                }
                                // `Busy` means the I/O lock was contended, a partial
                                // frame sat in `io.rx`, or read/coop budget expired, so
                                // an unread EOF may still be waiting; catch up outside
                                // `lifecycle` before incrementing `active_requests`.
                                ReuseProbe::Busy => Step::CatchUp(mux),
                                ReuseProbe::Stopped => Step::WaitFailure(mux),
                            }
                        } else {
                            match self.admit_live(active_requests, reset, *generation) {
                                Some(op) => Step::Admitted(op),
                                None => Step::WaitGate,
                            }
                        }
                    }
                    ConnectionLifecycleState::BrokenIdle { generation } => {
                        Self::check_generation(caller_generation, *generation)?;
                        Self::check_bounds(deadline, cancel_handle, WHAT)?;
                        if !allow_recovery || lock_unpoisoned(&self.multiplexer).is_retired() {
                            lc.publish_unrecoverable();
                            return Err(Error::ConnectionClosed(
                                "MARS connection closed and operation does not permit recovery"
                                    .to_string(),
                            ));
                        }
                        // W1-4/W1-5 seam: `recover_from_broken_idle` lands in W1-5.
                        return Err(Error::SessionNotRecoverable(
                            "MARS idle session recovery is not yet wired (deferred to W1-5)"
                                .to_string(),
                        ));
                    }
                    ConnectionLifecycleState::Recovering { generation } => {
                        Self::check_generation(caller_generation, *generation)?;
                        Step::WaitGate
                    }
                    ConnectionLifecycleState::BrokenUnrecoverable => {
                        return Err(Error::ConnectionClosed(
                            "MARS connection is closed or broken".to_string(),
                        ));
                    }
                }
            };
            deferred_hook.fire();

            let wait_failure = match step {
                Step::Admitted(op) => return Ok(op),
                Step::WaitFailure(mux) => Some(mux),
                Step::CatchUp(mux) => {
                    let seen = bounded_wait(
                        mux.see_arrived(),
                        deadline,
                        cancel_handle,
                        "reading what arrived on the MARS connection",
                    )
                    .await?;
                    (!seen).then_some(mux)
                }
                Step::WaitGate => {
                    bounded_wait(
                        notified.as_mut(),
                        deadline,
                        cancel_handle,
                        "awaiting MARS connection gate",
                    )
                    .await?;
                    None
                }
            };
            if let Some(mux) = wait_failure
                && self.failure_unpublished(&mux)
            {
                bounded_wait(
                    notified.as_mut(),
                    deadline,
                    cancel_handle,
                    "awaiting the MARS connection failure",
                )
                .await?;
            }
        }
    }
}
