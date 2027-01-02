// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared physical MARS connection lifecycle, request admission, reset
//! coordination, session-cache checkout/checkin, and unified session disposal.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::Notify;

use super::DEFAULT_MARS_SESSION_CACHE_CAPACITY;
#[cfg(any(test, feature = "test-util"))]
use super::state::MarsSettlementCounts;
use super::state::{
    ActiveRequestToken, AdmittedMarsOp, CachedMarsSession, ConnectionLifecycleState, Lifecycle,
    LifecycleGuard, MarsSessionCache, MarsSessionDisposition, RequestInterval, ResetCarrierGuard,
    ResetPhase, SharedEnvState, SharedPreparedState, TransactionState, bounded_wait,
    classify_transport_for_disposal,
};
use crate::connection::execution_context::ExecutionContext;
use crate::connection::session_recovery::RecoveryContext;
use crate::connection::tds_client::TdsClient;
use crate::connection::transport::any_transport::AnyTransport;
#[cfg(any(test, feature = "test-util"))]
use crate::connection::transport::network_transport::SmpSettlement;
use crate::connection::transport::network_transport::{NetworkTransport, SmpTransportTemplate};
use crate::connection::transport::smp::{ReuseProbe, SmpMultiplexer};
use crate::core::{CancelHandle, TdsResult};
use crate::error::{Error, TimeoutErrorType};
use crate::handler::handler_factory::NegotiatedSettings;
use crate::message::messages::ResetConnectionMode;

/// Recovers from a poisoned mutex rather than cascading panics on cleanup paths.
fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shared physical MARS connection backing logical `[MC-SMP]` sessions.
///
/// Lock order (outermost to innermost; never drop evicted cached sessions or
/// call `mux.abort()` while holding any lock):
/// `lifecycle` → `internal_txn` / `txn_state` / `shared_recovery` /
/// `shared_prepared` → `shared_env` / `session_cache` / `multiplexer`
/// (`template`, `negotiated_template`, `spare_settings`, and
/// `unparsed_settlements` are leaf locks).
#[allow(dead_code)]
pub(crate) struct MarsConnection {
    pub(super) multiplexer: Mutex<Arc<SmpMultiplexer>>,
    pub(super) template: Mutex<SmpTransportTemplate>,
    pub(super) session_cache: Mutex<MarsSessionCache>,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) reset_notify: Notify,
    pub(crate) idle_notify: Notify,
    pub(crate) txn_state: Mutex<TransactionState>,
    /// Owner of an open internal bulk-copy transaction. Enforced as a
    /// caller-side pre-dispatch gate via [`Self::check_internal_transaction`],
    /// blocks [`Self::try_revoke_if_idle`] and [`Self::try_prepare_reset`]
    /// while live, and causes invalidation disposal to retire the connection
    /// (not enforced inside [`Self::admit_request_until`]).
    pub(super) internal_txn: Mutex<Weak<()>>,
    pub(crate) shared_env: Mutex<SharedEnvState>,
    pub(crate) shared_prepared: Mutex<SharedPreparedState>,
    pub(crate) shared_recovery: Mutex<Box<RecoveryContext>>,
    pub(super) negotiated_template: Mutex<NegotiatedSettings>,
    /// Settings of dropped (non-cached) session clients reused within the same login.
    pub(super) spare_settings: Mutex<Vec<NegotiatedSettings>>,
    #[cfg(any(test, feature = "test-util"))]
    pub(super) unparsed_settlements: Mutex<MarsSettlementCounts>,
}

impl std::fmt::Debug for MarsConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarsConnection")
            .field("generation", &self.current_generation())
            .field("dead", &self.is_dead())
            .finish()
    }
}

#[allow(dead_code)]
impl MarsConnection {
    /// Creates a new `Live` MARS connection at generation `1` and installs the
    /// physical transport failure hook on `multiplexer`.
    pub(crate) fn new(
        multiplexer: Arc<SmpMultiplexer>,
        template: SmpTransportTemplate,
        negotiated: &NegotiatedSettings,
        recovery_context: RecoveryContext,
    ) -> Arc<Self> {
        let conn = Arc::new(Self {
            multiplexer: Mutex::new(Arc::clone(&multiplexer)),
            template: Mutex::new(template),
            session_cache: Mutex::new(MarsSessionCache::new(DEFAULT_MARS_SESSION_CACHE_CAPACITY)),
            lifecycle: Lifecycle::new(ConnectionLifecycleState::Live {
                generation: 1,
                active_requests: 0,
                reset: ResetPhase::Idle,
            }),
            reset_notify: Notify::new(),
            idle_notify: Notify::new(),
            txn_state: Mutex::new(TransactionState::default()),
            internal_txn: Mutex::new(Weak::new()),
            shared_env: Mutex::new(SharedEnvState::from_negotiated(negotiated)),
            shared_prepared: Mutex::new(SharedPreparedState::new()),
            shared_recovery: Mutex::new(Box::new(recovery_context)),
            negotiated_template: Mutex::new(Self::clone_negotiated_settings(negotiated)),
            spare_settings: Mutex::new(Vec::new()),
            #[cfg(any(test, feature = "test-util"))]
            unparsed_settlements: Mutex::new(MarsSettlementCounts::default()),
        });
        Self::install_failure_hook(&conn, &multiplexer);
        conn
    }

    fn install_failure_hook(conn: &Arc<Self>, mux: &Arc<SmpMultiplexer>) {
        let weak = Arc::downgrade(conn);
        let expected_mux = Arc::downgrade(mux);
        mux.set_on_physical_failure(move |retired| {
            let Some(conn) = weak.upgrade() else {
                return;
            };
            let current = Arc::clone(&lock_unpoisoned(&conn.multiplexer));
            if expected_mux
                .upgrade()
                .is_none_or(|expected| !Arc::ptr_eq(&current, &expected))
            {
                return;
            }
            conn.on_physical_transport_failure(retired);
        });
    }

    pub(super) fn clone_negotiated_settings(ns: &NegotiatedSettings) -> NegotiatedSettings {
        ns.clone_for_mars_session()
    }

    fn is_recovery_eligible_locked(&self) -> bool {
        let rec = lock_unpoisoned(&self.shared_recovery);
        rec.session_recovery_negotiated
            && !rec.validation_failed
            && rec.session_state_table.is_session_recoverable()
            && rec
                .client_context
                .as_deref()
                .is_some_and(|ctx| ctx.connect_retry_count > 0)
    }

    fn has_active_transaction_locked(&self) -> bool {
        lock_unpoisoned(&self.txn_state).descriptor() != 0
            || lock_unpoisoned(&self.internal_txn).upgrade().is_some()
    }

    pub(super) fn multiplexer_is_dead_locked(&self) -> bool {
        lock_unpoisoned(&self.multiplexer).is_dead()
    }

    pub(super) fn clear_session_cache_locked(&self) -> Vec<CachedMarsSession> {
        lock_unpoisoned(&self.session_cache).clear()
    }

    /// Publishes `BrokenUnrecoverable`, requests lock-free multiplexer
    /// retirement, and returns the current multiplexer to abort strictly after
    /// releasing `lifecycle`.
    fn publish_unrecoverable_locked(&self, lc: &mut LifecycleGuard<'_>) -> Arc<SmpMultiplexer> {
        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        mux.request_retire();
        lc.publish_unrecoverable();
        mux
    }

    /// Transitions lifecycle on physical SMP transport failure:
    /// `Live -> BrokenIdle { generation }` only when idle, unretired, with zero
    /// active/in-flight/txn/mutator/unread/truncated disqualifiers and recovery
    /// eligible; otherwise `BrokenUnrecoverable`.
    pub(crate) fn on_physical_transport_failure(&self, retired: &dyn Fn() -> bool) {
        let detached = {
            let mut lc = self.lifecycle.lock();
            let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
            match *lc {
                ConnectionLifecycleState::Live {
                    generation,
                    active_requests,
                    reset,
                } => {
                    let has_txn = self.has_active_transaction_locked();
                    let active_mutators = lock_unpoisoned(&self.shared_env).active_env_mutators();
                    let cache_dirty = lock_unpoisoned(&self.session_cache).has_unread_smp_data();
                    let can_recover_idle = !retired()
                        && !mux.is_retired()
                        && !mux.had_truncated_rx_on_failure()
                        && active_requests == 0
                        && !matches!(reset, ResetPhase::InFlight(_))
                        && !has_txn
                        && active_mutators == 0
                        && !cache_dirty
                        && self.is_recovery_eligible_locked();
                    if can_recover_idle {
                        *lc = ConnectionLifecycleState::BrokenIdle { generation };
                    } else {
                        lc.publish_unrecoverable();
                    }
                    lock_unpoisoned(&self.session_cache).clear()
                }
                ConnectionLifecycleState::BrokenIdle { .. } => {
                    if retired() || mux.is_retired() || mux.had_truncated_rx_on_failure() {
                        lc.publish_unrecoverable();
                    }
                    lock_unpoisoned(&self.session_cache).clear()
                }
                ConnectionLifecycleState::Recovering { .. }
                | ConnectionLifecycleState::BrokenUnrecoverable => Vec::new(),
            }
        };
        drop(detached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    /// Marks the connection permanently `BrokenUnrecoverable`, clears the
    /// session cache, aborts the physical multiplexer outside all locks, and
    /// wakes all parked admission / idle waiters.
    pub(crate) fn mark_unrecoverable(&self) {
        let (mux, detached) = {
            let mut lc = self.lifecycle.lock();
            let mux = self.publish_unrecoverable_locked(&mut lc);
            let detached = lock_unpoisoned(&self.session_cache).clear();
            (mux, detached)
        };
        mux.abort();
        drop(detached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.lifecycle.generation() == 0
    }

    /// Aborts the underlying physical multiplexer (for tests and abrupt close).
    pub(crate) fn abort_transport(&self) {
        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        mux.abort();
    }

    pub(crate) fn awaits_recovery(&self) -> bool {
        matches!(
            *self.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle { .. }
        )
    }

    pub(crate) fn current_generation(&self) -> u64 {
        self.lifecycle.generation()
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
    pub(super) fn count_unparsed_settlement(&self, settlement: SmpSettlement) {
        let mut counts = lock_unpoisoned(&self.unparsed_settlements);
        match settlement {
            SmpSettlement::Tail => counts.tails += 1,
            SmpSettlement::Withdrawal => counts.withdrawals += 1,
            SmpSettlement::Attention => counts.attentions += 1,
            SmpSettlement::Clean
            | SmpSettlement::Ended
            | SmpSettlement::Discard
            | SmpSettlement::Close
            | SmpSettlement::Unsettleable => {}
        }
    }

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
            ConnectionLifecycleState::BrokenIdle { .. }
            | ConnectionLifecycleState::Recovering { .. }
            | ConnectionLifecycleState::BrokenUnrecoverable => 0,
        }
    }

    /// Claims exclusive ownership of an internal bulk-copy transaction when no
    /// sibling requests or other internal transaction are active.
    pub(crate) fn claim_internal_transaction(&self, own_requests: usize) -> TdsResult<Arc<()>> {
        let lc = self.lifecycle.lock();
        match *lc {
            ConnectionLifecycleState::Live {
                active_requests, ..
            } => {
                if active_requests as usize != own_requests {
                    return Err(Error::UsageError(
                        "Cannot start an internal transaction unless the caller's own active requests account for all active MARS requests"
                            .to_string(),
                    ));
                }
                let mut slot = lock_unpoisoned(&self.internal_txn);
                if slot.upgrade().is_some() {
                    return Err(Error::UsageError(
                        "An internal transaction is already active on this MARS connection"
                            .to_string(),
                    ));
                }
                let token = Arc::new(());
                *slot = Arc::downgrade(&token);
                Ok(token)
            }
            ConnectionLifecycleState::BrokenIdle { .. }
            | ConnectionLifecycleState::Recovering { .. }
            | ConnectionLifecycleState::BrokenUnrecoverable => Err(Error::ConnectionClosed(
                "MARS connection is closed or broken".to_string(),
            )),
        }
    }

    /// Verifies no *other* caller currently owns an internal transaction.
    pub(crate) fn check_internal_transaction(&self, owner: &Weak<()>) -> TdsResult<()> {
        let slot = lock_unpoisoned(&self.internal_txn);
        if let Some(active) = slot.upgrade() {
            let owned = owner
                .upgrade()
                .is_some_and(|own| Arc::ptr_eq(&active, &own));
            if !owned {
                return Err(Error::UsageError(
                    "Another operation holds an active internal transaction on this MARS connection"
                        .to_string(),
                ));
            }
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

    /// Atomically verifies quiescence (`active_requests == 0`, no reset in
    /// flight, and no active internal transaction lease), then bumps
    /// `generation` to revoke all idle stale request handles while preserving
    /// any already-armed reset (`ResetPhase::Armed`).
    pub(crate) fn try_revoke_if_idle(&self) -> TdsResult<u64> {
        let mut lc = self.lifecycle.lock();
        match &mut *lc {
            ConnectionLifecycleState::Live {
                generation,
                active_requests,
                reset,
            } => {
                if *active_requests > 0 {
                    return Err(Error::UsageError(format!(
                        "Cannot recycle/revoke MARS connection while {} request(s) or cleanup task(s) are active",
                        *active_requests
                    )));
                }
                if matches!(reset, ResetPhase::InFlight(_)) {
                    return Err(Error::UsageError(
                        "Cannot recycle/revoke MARS connection while a connection reset is in flight"
                            .to_string(),
                    ));
                }
                if lock_unpoisoned(&self.internal_txn).upgrade().is_some() {
                    return Err(Error::UsageError(
                        "Cannot recycle/revoke MARS connection while an internal transaction is active"
                            .to_string(),
                    ));
                }
                *generation = generation.wrapping_add(1).max(1);
                Ok(*generation)
            }
            ConnectionLifecycleState::BrokenIdle { generation } => {
                *generation = generation.wrapping_add(1).max(1);
                Ok(*generation)
            }
            ConnectionLifecycleState::Recovering { .. } => Err(Error::UsageError(
                "Cannot revoke MARS requests while connection recovery is in progress".to_string(),
            )),
            ConnectionLifecycleState::BrokenUnrecoverable => Err(Error::ConnectionClosed(
                "MARS connection is closed or broken".to_string(),
            )),
        }
    }

    /// Atomically verifies quiescence (`active_requests == 0`, no reset in
    /// flight, and no active internal transaction lease), bumps `generation`
    /// to revoke prior handles, arms `RESETCONNECTION` (or
    /// `RESETCONNECTIONSKIPTRAN` without downgrading an already-armed full
    /// `Reset`), and clears `txn_state` (full reset only), `shared_recovery`
    /// session-state deltas, `shared_prepared`, and `shared_env` under
    /// `lifecycle` strictly *before* dropping the guard and publishing the new
    /// generation.
    pub(crate) fn try_prepare_reset(&self, preserve_transaction: bool) -> TdsResult<u64> {
        let requested_mode = if preserve_transaction {
            ResetConnectionMode::ResetSkipTran
        } else {
            ResetConnectionMode::Reset
        };

        let mut lc = self.lifecycle.lock();
        let (new_gen, clear_txn) = match &mut *lc {
            ConnectionLifecycleState::Live {
                generation,
                active_requests,
                reset,
            } => {
                if *active_requests > 0 {
                    return Err(Error::UsageError(format!(
                        "Cannot prepare RESETCONNECTION on MARS connection while {} request(s) or cleanup task(s) are active",
                        *active_requests
                    )));
                }
                if matches!(reset, ResetPhase::InFlight(_)) {
                    return Err(Error::UsageError(
                        "Cannot prepare RESETCONNECTION while another reset is in flight"
                            .to_string(),
                    ));
                }
                if lock_unpoisoned(&self.internal_txn).upgrade().is_some() {
                    return Err(Error::UsageError(
                        "Cannot prepare RESETCONNECTION while an internal transaction is active"
                            .to_string(),
                    ));
                }
                if self.multiplexer_is_dead_locked() {
                    return Err(Error::ConnectionClosed(
                        "Cannot prepare RESETCONNECTION on a closed or broken MARS connection"
                            .to_string(),
                    ));
                }
                let effective_mode = match (*reset, requested_mode) {
                    (
                        ResetPhase::Armed(ResetConnectionMode::Reset),
                        ResetConnectionMode::ResetSkipTran,
                    ) => ResetConnectionMode::Reset,
                    (_, m) => m,
                };
                *generation = generation.wrapping_add(1).max(1);
                *reset = ResetPhase::Armed(effective_mode);
                (*generation, effective_mode == ResetConnectionMode::Reset)
            }
            ConnectionLifecycleState::BrokenIdle { generation } => {
                *generation = generation.wrapping_add(1).max(1);
                (*generation, !preserve_transaction)
            }
            ConnectionLifecycleState::Recovering { .. } => {
                return Err(Error::UsageError(
                    "Cannot prepare RESETCONNECTION while MARS connection recovery is in progress"
                        .to_string(),
                ));
            }
            ConnectionLifecycleState::BrokenUnrecoverable => {
                return Err(Error::ConnectionClosed(
                    "Cannot prepare RESETCONNECTION on a closed or broken MARS connection"
                        .to_string(),
                ));
            }
        };

        if clear_txn {
            lock_unpoisoned(&self.txn_state).reset();
        }
        lock_unpoisoned(&self.shared_recovery)
            .session_state_table
            .reset();
        lock_unpoisoned(&self.shared_prepared).clear_for_reset_or_reconnect();
        lock_unpoisoned(&self.shared_env).restore_login_defaults();
        // Dropping `lc` publishes `new_gen` to lock-free `current_generation()`
        // strictly AFTER all session-bound invalidations completed.
        drop(lc);
        self.reset_notify.notify_waiters();
        Ok(new_gen)
    }

    fn check_bounds(
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
        what: &str,
    ) -> TdsResult<()> {
        if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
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

    fn check_generation(caller_generation: Option<u64>, current_generation: u64) -> TdsResult<()> {
        if let Some(expected) = caller_generation
            && expected != current_generation
        {
            return Err(Error::UsageError(
                "MARS request handle was revoked after connection reset, recycle, or reconnect"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Waits until no request or in-flight reset remains active, or until `BrokenIdle`.
    pub(crate) async fn wait_until_idle(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        const WHAT: &str = "waiting for MARS requests to finish";
        loop {
            Self::check_bounds(deadline, cancel, WHAT)?;
            let idle = self.idle_notify.notified();
            let settled = self.reset_notify.notified();
            tokio::pin!(idle, settled);
            idle.as_mut().enable();
            settled.as_mut().enable();
            let state = {
                let lc = self.lifecycle.lock();
                // Defensive recheck after mutex wait; pinned as a pair with the entry check (no pause hook isolates it).
                Self::check_bounds(deadline, cancel, WHAT)?;
                *lc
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

    fn failure_unpublished(&self, mux: &Arc<SmpMultiplexer>) -> bool {
        let current = Arc::clone(&lock_unpoisoned(&self.multiplexer));
        Arc::ptr_eq(&current, mux)
            && matches!(
                *self.lifecycle.lock(),
                ConnectionLifecycleState::Live { .. }
            )
    }

    /// Invalidates shared env/recovery/prepared state after a session skipped
    /// unread response bytes; upgrades immediately to `BrokenUnrecoverable` +
    /// `mux.abort()` if a transaction (wire descriptor or live `internal_txn`
    /// lease) is active or lifecycle is `BrokenIdle`.
    pub(crate) fn invalidate_skipped_response(&self) {
        let retire = {
            let mut lc = self.lifecycle.lock();
            self.invalidate_skipped_response_locked(&mut lc)
        };
        if let Some((mux, detached)) = retire {
            mux.abort();
            drop(detached);
            self.reset_notify.notify_waiters();
            self.idle_notify.notify_waiters();
        }
    }

    // Runs under the caller's single lifecycle lock; atomic retirement is structural (no test checks lock counts).
    fn invalidate_skipped_response_locked(
        &self,
        lc: &mut LifecycleGuard<'_>,
    ) -> Option<(Arc<SmpMultiplexer>, Vec<CachedMarsSession>)> {
        let has_txn = self.has_active_transaction_locked();
        lock_unpoisoned(&self.shared_recovery)
            .session_state_table
            .master_recovery_disabled = true;
        lock_unpoisoned(&self.shared_prepared)
            .query_metadata_cache
            .clear();
        lock_unpoisoned(&self.shared_env).mark_uncertain();
        if has_txn || matches!(**lc, ConnectionLifecycleState::BrokenIdle { .. }) {
            let mux = self.publish_unrecoverable_locked(lc);
            let cached = lock_unpoisoned(&self.session_cache).clear();
            Some((mux, cached))
        } else {
            None
        }
    }

    /// Single unified reconciliation path for every MARS session exit
    /// (`checkin_session`, `checkin_client`, stale cache pop, and cache eviction).
    ///
    /// Never locks `SmpReadCell` (preventing contention with concurrent sibling
    /// RX traffic), never drops entries while holding any lock, and aborts the
    /// multiplexer *before* dropping `entry` on `Retire` (zero `SMUX_FIN`).
    /// Returns `true` if the shared connection was retired.
    pub(super) fn reconcile_session_disposal(
        &self,
        entry: CachedMarsSession,
        disposition: MarsSessionDisposition,
        try_cache: bool,
    ) -> bool {
        let (abort_mux, to_drop, retired) = {
            let mut lc = self.lifecycle.lock();
            match disposition {
                MarsSessionDisposition::Cacheable if try_cache => {
                    if matches!(*lc, ConnectionLifecycleState::Live { .. })
                        && !self.multiplexer_is_dead_locked()
                    {
                        let displaced = {
                            let mut cache = lock_unpoisoned(&self.session_cache);
                            match entry {
                                CachedMarsSession::Transport(net) => cache.push(net),
                                CachedMarsSession::Client(cli) => cache.push_clean_client(cli),
                            }
                        };
                        match displaced {
                            None => (None, Vec::new(), false),
                            Some(evicted) => match evicted.classify_for_disposal() {
                                MarsSessionDisposition::Cacheable
                                | MarsSessionDisposition::DropClean => (None, vec![evicted], false),
                                MarsSessionDisposition::InvalidateAndDrop => {
                                    if let Some((mux, mut cached)) =
                                        self.invalidate_skipped_response_locked(&mut lc)
                                    {
                                        cached.push(evicted);
                                        (Some(mux), cached, true)
                                    } else {
                                        (None, vec![evicted], false)
                                    }
                                }
                                MarsSessionDisposition::Retire => {
                                    let mux = self.publish_unrecoverable_locked(&mut lc);
                                    let mut cached = lock_unpoisoned(&self.session_cache).clear();
                                    cached.push(evicted);
                                    (Some(mux), cached, true)
                                }
                            },
                        }
                    } else {
                        (None, vec![entry], false)
                    }
                }
                MarsSessionDisposition::Cacheable | MarsSessionDisposition::DropClean => {
                    (None, vec![entry], false)
                }
                MarsSessionDisposition::InvalidateAndDrop => {
                    if let Some((mux, mut cached)) =
                        self.invalidate_skipped_response_locked(&mut lc)
                    {
                        cached.push(entry);
                        (Some(mux), cached, true)
                    } else {
                        (None, vec![entry], false)
                    }
                }
                MarsSessionDisposition::Retire => {
                    let mux = self.publish_unrecoverable_locked(&mut lc);
                    let mut cached = lock_unpoisoned(&self.session_cache).clear();
                    cached.push(entry);
                    (Some(mux), cached, true)
                }
            }
        };
        if let Some(mux) = abort_mux {
            for item in &to_drop {
                item.retire_if_request_may_be_active("MARS session retired during disposal");
            }
            mux.abort();
        }
        drop(to_drop);
        if retired {
            self.reset_notify.notify_waiters();
            self.idle_notify.notify_waiters();
        }
        retired
    }

    /// Runs once-only disposal from `TdsClient::drop` strictly *before*
    /// `client.transport` drops, aborting the multiplexer first on `Retire` so
    /// zero `SMUX_FIN` reaches the wire, and recycling settings on non-retiring
    /// exits.
    pub(crate) fn dispose_dropped_client(&self, client: &mut TdsClient) {
        if client.negotiated_settings.case_sensitive_collation_seen {
            lock_unpoisoned(&self.shared_env).record_case_sensitive_collation();
        }
        match client.classify_for_mars_disposition() {
            MarsSessionDisposition::Cacheable | MarsSessionDisposition::DropClean => {
                let ns = client.negotiated_settings.take();
                self.recycle_session_settings(ns);
            }
            MarsSessionDisposition::InvalidateAndDrop => {
                self.invalidate_skipped_response();
                if !self.is_dead() {
                    let ns = client.negotiated_settings.take();
                    self.recycle_session_settings(ns);
                }
            }
            MarsSessionDisposition::Retire => {
                if let Some(net) = client.transport.as_network() {
                    net.retire_if_request_may_be_active("child client dropped unsettled");
                }
                self.mark_unrecoverable();
            }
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
        let probe = mux.probe_arrived();
        if matches!(probe, ReuseProbe::Stopped) {
            return Err(Error::ConnectionClosed(
                "SMP transport connection is closed".to_string(),
            ));
        }
        loop {
            let stale = {
                let lc = self.lifecycle.lock();
                // Defensive recheck under `lifecycle` if state or mux changed after `probe_arrived` (no pause hook isolates it).
                if !matches!(*lc, ConnectionLifecycleState::Live { .. })
                    || !Arc::ptr_eq(&lock_unpoisoned(&self.multiplexer), &mux)
                    || mux.is_dead()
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
                match popped {
                    Some(entry) if entry.is_smp_clean() => return Ok(entry),
                    Some(stale) => stale,
                    None => {
                        let session = mux.open_session()?;
                        return Ok(CachedMarsSession::Transport(
                            NetworkTransport::from_smp_session(session, &self.template()),
                        ));
                    }
                }
            };
            let disp = stale.classify_for_disposal();
            if self.reconcile_session_disposal(stale, disp, false) {
                return Err(Error::ConnectionClosed(
                    "MARS connection is closed or broken".to_string(),
                ));
            }
        }
    }

    pub(crate) fn checkout_session(&self) -> TdsResult<NetworkTransport> {
        match self.checkout_cached_or_open()? {
            CachedMarsSession::Transport(net) => Ok(net),
            CachedMarsSession::Client(mut client) => {
                let net = client
                    .take_network_transport_with_template(&self.template())
                    .expect("cached MARS client always holds a network transport");
                drop(client);
                Ok(net)
            }
        }
    }

    /// Returns a [`NetworkTransport`] to the session cache if clean, or runs
    /// unified disposal (`DropClean`, `InvalidateAndDrop`, or `Retire`).
    pub(crate) fn checkin_session(&self, transport: NetworkTransport) {
        let disp = classify_transport_for_disposal(&transport);
        let _ = self.reconcile_session_disposal(
            CachedMarsSession::Transport(transport),
            disp,
            disp == MarsSessionDisposition::Cacheable,
        );
    }

    /// Returns a child [`TdsClient`] to the session cache if clean, or runs
    /// unified disposal (`DropClean`, `InvalidateAndDrop`, or `Retire`).
    pub(crate) fn checkin_client(&self, mut client: Box<TdsClient>) {
        client.disarm_mars_drop();
        if client.negotiated_settings.case_sensitive_collation_seen {
            lock_unpoisoned(&self.shared_env).record_case_sensitive_collation();
        }
        let disp = client.classify_for_mars_disposition();
        if disp == MarsSessionDisposition::Cacheable {
            client.prepare_for_mars_cache();
            let _ = self.reconcile_session_disposal(CachedMarsSession::Client(client), disp, true);
            return;
        }
        let recycled = if disp != MarsSessionDisposition::Retire {
            Some(client.negotiated_settings.take())
        } else {
            None
        };
        let retired =
            self.reconcile_session_disposal(CachedMarsSession::Client(client), disp, false);
        if !retired && let Some(ns) = recycled {
            self.recycle_session_settings(ns);
        }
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
            CachedMarsSession::Transport(net) => net,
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
        let client_context = lock_unpoisoned(&self.shared_recovery)
            .client_context
            .clone();
        let mut client = Box::new(TdsClient::new_mars_session(
            AnyTransport::network(transport),
            ns,
            exec,
            client_context,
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
            client.arm_mars_reset_carrier(guard.mode(), guard.dispatch_gate());
        }
        Ok(client)
    }

    pub(crate) fn recycle_session_settings(&self, settings: NegotiatedSettings) {
        if self.is_dead() {
            return;
        }
        let mut spare = lock_unpoisoned(&self.spare_settings);
        if spare.len() < DEFAULT_MARS_SESSION_CACHE_CAPACITY {
            spare.push(settings);
        }
    }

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
                Some(ResetCarrierGuard::new(self, mode))
            }
            ResetPhase::InFlight(_) => return None,
        };
        *active_requests = active_requests
            .checked_add(1)
            .expect("MARS active_requests overflow");
        let interval = self.lifecycle.next_interval(*active_requests);
        Some(AdmittedMarsOp {
            reset_guard,
            token: ActiveRequestToken::admitted(self, interval),
            generation,
        })
    }

    pub(crate) async fn admit_request(
        self: &Arc<Self>,
        caller_generation: Option<u64>,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<AdmittedMarsOp> {
        let deadline = super::command_deadline(timeout_sec);
        self.admit_request_until(caller_generation, allow_recovery, deadline, cancel_handle)
            .await
    }

    pub(crate) async fn admit_request_until(
        self: &Arc<Self>,
        caller_generation: Option<u64>,
        allow_recovery: bool,
        deadline: Option<tokio::time::Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<AdmittedMarsOp> {
        enum Step {
            Admitted(AdmittedMarsOp),
            WaitGate,
            CatchUp(Arc<SmpMultiplexer>),
            WaitFailure(Arc<SmpMultiplexer>),
        }

        const WHAT: &str = "admitting a MARS request";
        loop {
            Self::check_bounds(deadline, cancel_handle, WHAT)?;
            let notified = self.reset_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let step = {
                let mut lc = self.lifecycle.lock();
                match &mut *lc {
                    ConnectionLifecycleState::Live {
                        generation,
                        active_requests,
                        reset,
                    } => {
                        Self::check_generation(caller_generation, *generation)?;
                        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                        // Recheck bounds after the blocking `multiplexer` lock so
                        // cancellation or expiry during contention never admits
                        // on the `active_requests != 0` path.
                        Self::check_bounds(deadline, cancel_handle, WHAT)?;
                        if mux.is_dead() {
                            Step::WaitFailure(mux)
                        } else if matches!(reset, ResetPhase::InFlight(_)) {
                            Step::WaitGate
                        } else if *active_requests == 0 {
                            match mux.probe_arrived() {
                                ReuseProbe::Clean => {
                                    // Defensive rechecks if bounds expired or mux died right after `ReuseProbe::Clean` (no pause hook isolates them).
                                    Self::check_bounds(deadline, cancel_handle, WHAT)?;
                                    if mux.is_dead() {
                                        Step::WaitFailure(mux)
                                    } else {
                                        match self.admit_live(active_requests, reset, *generation) {
                                            Some(op) => Step::Admitted(op),
                                            None => Step::WaitGate,
                                        }
                                    }
                                }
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
                        let mux = Arc::clone(&lock_unpoisoned(&self.multiplexer));
                        // Recheck bounds after the blocking `multiplexer` lock so
                        // cancellation or expiry during contention neither mutates
                        // `BrokenIdle` into `BrokenUnrecoverable` nor returns a
                        // recovery error.
                        Self::check_bounds(deadline, cancel_handle, WHAT)?;
                        if !allow_recovery || mux.is_retired() || mux.had_truncated_rx_on_failure()
                        {
                            lc.publish_unrecoverable();
                            drop(lc);
                            self.reset_notify.notify_waiters();
                            self.idle_notify.notify_waiters();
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
