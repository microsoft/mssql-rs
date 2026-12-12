// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Multiple Active Result Sets (MARS) session management, caching, and concurrent
//! request handles (`TdsRequest`).
//!
//! Public API follows an Option C surface (callers hold a single [`TdsClient`]
//! and open concurrent [`TdsRequest`] handles from `&TdsClient`), backed internally
//! by an Option A architecture: a shared [`MarsConnection`] multiplexing up to
//! [`DEFAULT_MARS_SESSION_CACHE_CAPACITY`] (10) cached logical `[MC-SMP]` sessions
//! over one physical transport.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::connection::bulk_copy::BulkCopy;
use crate::connection::client_context::ClientContext;
use crate::connection::execution_context::ExecutionContext;
use crate::connection::session_recovery::{RecoveryContext, SessionRecoveryData};
use crate::connection::tds_client::{
    BufferedRowPoll, CursorColumn, CursorPoll, ExecuteOptions, PlpChunk, PreparedStatement,
    ResultSet, ResultSetDescription, StatementId, StatementResult, StreamedParamStatus, TdsClient,
    reconnect_with_policy,
};
use crate::connection::transport::any_transport::AnyTransport;
use crate::connection::transport::network_transport::{
    NetworkTransport, SmpSettlement, SmpTransportTemplate,
};
use crate::connection::transport::smp::{
    INITIAL_SMP_WINDOW, MAX_GROWN_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW, SmpMultiplexer,
    SmpRecvWindow,
};
use crate::core::{CancelHandle, TdsResult, Version};
use crate::datatypes::column_values::ColumnValues;
use crate::datatypes::row_writer::RowWriter;
use crate::datatypes::sqltypes::SqlType;
use crate::error::{Error, SqlInfoMessage, TimeoutErrorType};
use crate::handler::handler_factory::NegotiatedSettings;
use crate::message::messages::ResetConnectionMode;
use crate::message::parameters::rpc_parameters::RpcParameter;
use crate::message::transaction_management::TransactionManagementType;
use crate::query::metadata::ColumnMetadata;
use crate::query::result::ReturnValue;
use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
use crate::security::query_metadata_cache::QueryMetadataCache;
use crate::token::data_classification::DataClassificationMetadata;
use crate::token::tokens::{EnvChangeTokenSubType, SessionStateToken, SqlCollation};

/// Maximum idle logical SMP sessions cached per physical MARS connection.
///
/// Matches `Microsoft.Data.SqlClient`'s `TdsParserSessionPool.MaxInactiveCount = 10`.
pub const DEFAULT_MARS_SESSION_CACHE_CAPACITY: usize = 10;

/// Bounded settlement timeout for an autocommit dirty-drop `ATTENTION` drain.
const DIRTY_DROP_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on a graceful `[MC-SMP]` shutdown before the physical stream is aborted.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// What the environment resync asks the server. A `varchar` cast takes the
/// current database's default collation, and its column metadata carries the
/// same five bytes `ENVCHANGE` type 7 (`SqlCollation`) reports.
const ENV_RESYNC_QUERY: &str = "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))";

/// First SQL Server major version (2017) verified to honor an `[MC-SMP]` receive
/// window wider than the four packets of `MC-SMP 3.1.3.1`, up to 1024 packets; see
/// `docs/protocols/spec-ambiguities.md`.
const MIN_SERVER_MAJOR_FOR_WIDE_SMP_WINDOW: u8 = 14;

/// Bytes of receive credit each MARS session starts with.
const MARS_RECV_WINDOW_BYTES: u32 = 512 * 1024;

/// Bytes of receive credit a MARS session grows to while its reader keeps up.
const MARS_MAX_RECV_WINDOW_BYTES: u32 = 8 * 1024 * 1024;

/// `[MC-SMP]` receive window bounds, in packets, of every MARS session of a
/// connection with the given negotiated packet size and LOGINACK server version.
///
/// Servers that are not verified to honor a wider window keep the spec default
/// and never grow.
pub(crate) fn mars_recv_window(packet_size: u32, server_version: Option<Version>) -> SmpRecvWindow {
    if !server_version.is_some_and(|v| v.major >= MIN_SERVER_MAJOR_FOR_WIDE_SMP_WINDOW) {
        return INITIAL_SMP_WINDOW.into();
    }
    let packet_size = packet_size.max(1);
    let base =
        (MARS_RECV_WINDOW_BYTES / packet_size).clamp(INITIAL_SMP_WINDOW, MAX_SMP_RECV_WINDOW);
    SmpRecvWindow {
        base,
        max: (MARS_MAX_RECV_WINDOW_BYTES / packet_size).clamp(base, MAX_GROWN_SMP_RECV_WINDOW),
    }
}

/// Spawns `task` into `set` after dropping tasks that already finished. Only
/// `close_graceful` joins the set, so without this a long-lived connection would
/// retain one entry per dirty-drop settlement.
fn spawn_reaping_finished(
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
    /// `!has_active_transaction()`, no reset is in flight, and session recovery is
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
    fn generation(&self) -> u64 {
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
}

impl Lifecycle {
    fn new(state: ConnectionLifecycleState) -> Self {
        Self {
            generation: AtomicU64::new(state.generation()),
            state: Mutex::new(state),
            admissions: AtomicU64::new(0),
        }
    }

    pub(crate) fn lock(&self) -> LifecycleGuard<'_> {
        LifecycleGuard {
            state: self.state.lock().unwrap_or_else(PoisonError::into_inner),
            generation: &self.generation,
        }
    }

    /// The generation as of the last released lock; 0 once unrecoverable.
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Whether another request's interval overlaps the one `interval` describes,
    /// so that an environment change it made may have raced that request. A change
    /// without an interval is assumed raced. Called with the lock held.
    fn overlapped(&self, interval: Option<RequestInterval>) -> bool {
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

/// When a request ran, from its admission to the end of its response
/// ([`ActiveRequestToken`]), relative to the connection's other requests.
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

impl Drop for LifecycleGuard<'_> {
    fn drop(&mut self) {
        // Runs before the `state` field releases the mutex.
        self.generation
            .store(self.state.generation(), Ordering::Release);
    }
}

/// RAII token accounting for one active request or dirty-drop cleanup task.
///
/// Decrements `active_requests` on drop and wakes `idle_notify` when reaching 0.
/// Its lifetime is the request's [`RequestInterval`].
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
    /// The token of a request just counted in `active_requests`; called with the
    /// lifecycle lock held.
    fn admitted(mars: &Arc<MarsConnection>, active_requests: u32) -> Self {
        Self {
            mars: Arc::clone(mars),
            interval: RequestInterval {
                admission: mars.lifecycle.admissions.fetch_add(1, Ordering::Relaxed) + 1,
                others_running: active_requests > 1,
            },
        }
    }

    pub(crate) fn interval(&self) -> RequestInterval {
        self.interval
    }
}

impl Drop for ActiveRequestToken {
    fn drop(&mut self) {
        let became_idle = {
            let mut lc = self.mars.lifecycle.lock();
            match &mut *lc {
                ConnectionLifecycleState::Live {
                    active_requests, ..
                } => {
                    *active_requests = active_requests.saturating_sub(1);
                    *active_requests == 0
                }
                _ => false,
            }
        };
        if became_idle {
            self.mars.idle_notify.notify_waiters();
        }
    }
}

/// RAII guard held by the single request carrying `RESETCONNECTION` /
/// `RESETCONNECTIONSKIPTRAN` across MARS sessions.
///
/// Conservative dispatch boundary:
/// - Dropped BEFORE the carrying packet is committed to `SmpDriver` (`!dispatched`):
///   restores `ResetPhase::Armed(mode)` and wakes one waiting sibling.
/// - Dropped AFTER the carrying packet is committed to `SmpDriver` (`dispatched`)
///   without receiving `ResetConnection` `ENVCHANGE` (type 18): fails closed by
///   marking `BrokenUnrecoverable` and aborting the physical transport.
pub(crate) struct ResetCarrierGuard {
    mars: Arc<MarsConnection>,
    mode: ResetConnectionMode,
    dispatched: Arc<AtomicBool>,
    acknowledged: bool,
}

impl std::fmt::Debug for ResetCarrierGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResetCarrierGuard")
            .field("mode", &self.mode)
            .field("dispatched", &self.dispatched.load(Ordering::Acquire))
            .field("acknowledged", &self.acknowledged)
            .finish()
    }
}

impl ResetCarrierGuard {
    pub(crate) fn mode(&self) -> ResetConnectionMode {
        self.mode
    }

    pub(crate) fn dispatched_hook(&self) -> Arc<dyn Fn() + Send + Sync> {
        let flag = Arc::clone(&self.dispatched);
        Arc::new(move || {
            flag.store(true, Ordering::Release);
        })
    }

    pub(crate) fn mark_acknowledged(&mut self) {
        if self.acknowledged {
            return;
        }
        self.acknowledged = true;
        {
            let mut lc = self.mars.lifecycle.lock();
            if let ConnectionLifecycleState::Live { reset, .. } = &mut *lc {
                *reset = ResetPhase::Idle;
            }
        }
        self.mars.reset_notify.notify_waiters();
    }

    /// Re-arms the reset on the connection after the server discarded the
    /// carrying message whole (`EOM | IGNORE`, MS-TDS 2.2.3.1.2), reset bit included.
    pub(crate) fn release_withdrawn(self) {
        self.dispatched.store(false, Ordering::Release);
    }
}

/// The instant a command's `timeout_sec` budget runs out; `None` or `0` is unbounded.
pub(crate) fn command_deadline(timeout_sec: Option<u32>) -> Option<tokio::time::Instant> {
    timeout_sec
        .filter(|seconds| *seconds > 0)
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(u64::from(seconds)))
}

/// The whole seconds left before `deadline`, rounded up, for the timeout of a
/// request sent now, which the deadline then bounds exactly; `None` without one.
fn seconds_until(deadline: Option<tokio::time::Instant>, what: &str) -> TdsResult<Option<u32>> {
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
async fn bounded_wait<T>(
    wait: impl Future<Output = T>,
    deadline: Option<tokio::time::Instant>,
    cancel: Option<&CancelHandle>,
    what: &str,
) -> TdsResult<T> {
    let cancelled = async {
        match cancel {
            Some(handle) => handle.cancel_token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let expired = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(Error::OperationCancelledError(format!(
            "Request cancelled while {what}"
        ))),
        () = expired => Err(Error::TimeoutError(TimeoutErrorType::String(format!(
            "Timed out {what}"
        )))),
        value = wait => Ok(value),
    }
}

/// Applies the reset outcome a session client recorded to its carrier guard.
fn settle_carrier_guard(client: &mut TdsClient, guard: &mut Option<ResetCarrierGuard>) {
    if client.take_mars_reset_withdrawn() {
        if let Some(guard) = guard.take() {
            guard.release_withdrawn();
        }
    } else if client.mars_reset_was_acknowledged()
        && let Some(guard) = guard.as_mut()
    {
        guard.mark_acknowledged();
    }
}

impl Drop for ResetCarrierGuard {
    fn drop(&mut self) {
        if self.acknowledged {
            return;
        }
        if !self.dispatched.load(Ordering::Acquire) {
            // Cancelled strictly before handing any packet to SmpDriver: safe to re-arm.
            {
                let mut lc = self.mars.lifecycle.lock();
                if let ConnectionLifecycleState::Live { reset, .. } = &mut *lc {
                    *reset = ResetPhase::Armed(self.mode);
                }
            }
            self.mars.reset_notify.notify_waiters();
        } else {
            // Conservative fail-closed: carrying packet reached SmpDriver without verified ack.
            warn!(
                "MARS RESETCONNECTION carrier dropped after wire dispatch before acknowledgement; retiring physical connection"
            );
            self.mars.mark_unrecoverable();
        }
    }
}

/// Holds a MARS connection in `Recovering` for one recovery attempt.
///
/// Unless the recovery is settled, dropping the guard (failure, cancellation,
/// or the recovering future being dropped) returns the connection to
/// `BrokenIdle` at the same generation and wakes the requests waiting on it,
/// so a later request recovers again. A connection closed meanwhile stays
/// closed.
struct RecoveringGuard<'a> {
    mars: &'a MarsConnection,
    generation: u64,
    settled: bool,
}

impl Drop for RecoveringGuard<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        {
            let mut lc = self.mars.lifecycle.lock();
            if matches!(
                *lc,
                ConnectionLifecycleState::Recovering { generation } if generation == self.generation
            ) {
                *lc = ConnectionLifecycleState::BrokenIdle {
                    generation: self.generation,
                };
            }
        }
        self.mars.reset_notify.notify_waiters();
    }
}

/// Connection-scoped transaction descriptor and epoch shared across MARS sessions.
#[derive(Debug, Default)]
pub(crate) struct TransactionState {
    pub(crate) descriptor: u64,
    pub(crate) epoch: u64,
}

impl TransactionState {
    /// Applies a transaction `ENVCHANGE` with CAS descriptor verification.
    ///
    /// Returns `Err` when an ambiguous asynchronous batch `Begin` arrives while
    /// another transaction descriptor is already active (caller fails closed).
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
                // CAS check: a delayed notification for an older transaction must never
                // clobber a newer active transaction descriptor.
                if self.descriptor != 0 && (old_val == self.descriptor || from_tm_request) {
                    self.descriptor = 0;
                    self.epoch = self.epoch.wrapping_add(1);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// The connection-default environment fields a batch's `ENVCHANGE`s set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EnvFields {
    pub(crate) database: bool,
    pub(crate) language: bool,
    pub(crate) char_set: bool,
    pub(crate) collation: bool,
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

/// Connection-default execution environment shared across MARS sessions.
///
/// SQL Server gives each MARS request a copy of the connection's environment
/// when it starts and copies all of it back when the request ends, changed or
/// not, with no `ENVCHANGE` for that overwrite (see
/// `docs/protocols/spec-ambiguities.md`, MS-TDS 2.2.7.9). A batch's changes
/// therefore stay with its session until its final `DONE`, and then only the
/// fields it changed are published. Whichever request ends last on the server
/// decides the outcome, which the client cannot see once requests overlap, so
/// a change whose request overlapped another ([`RequestInterval`]) sets
/// `env_state_uncertain`. It stays set until a request admitted alone asks the
/// server: until then any running request may still copy an older environment
/// back.
#[derive(Debug, Clone)]
pub(crate) struct SharedEnvState {
    pub(crate) database: String,
    pub(crate) language: String,
    pub(crate) char_set: Option<String>,
    pub(crate) database_collation: SqlCollation,
    pub(crate) database_change_count: u64,
    pub(crate) login_database: String,
    pub(crate) login_language: String,
    pub(crate) login_char_set: Option<String>,
    pub(crate) login_database_collation: SqlCollation,
    /// Batches between their first environment `ENVCHANGE` and their end.
    pub(crate) active_env_mutators: u32,
    pub(crate) env_state_uncertain: bool,
}

impl SharedEnvState {
    fn from_negotiated(ns: &NegotiatedSettings) -> Self {
        Self {
            database: ns.database.clone(),
            language: ns.language.clone(),
            char_set: ns.char_set.clone(),
            database_collation: ns.database_collation,
            database_change_count: ns.database_change_count,
            login_database: ns.database.clone(),
            login_language: ns.language.clone(),
            login_char_set: ns.char_set.clone(),
            login_database_collation: ns.database_collation,
            active_env_mutators: 0,
            env_state_uncertain: false,
        }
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
        }
        if raced {
            self.env_state_uncertain = true;
        }
        raced
    }

    pub(crate) fn abort_batch_mutation(&mut self) {
        self.active_env_mutators = self.active_env_mutators.saturating_sub(1);
        self.env_state_uncertain = true;
        self.database_change_count = self.database_change_count.wrapping_add(1);
    }

    pub(crate) fn restore_login_defaults(&mut self) {
        self.database = self.login_database.clone();
        self.language = self.login_language.clone();
        self.char_set = self.login_char_set.clone();
        self.database_collation = self.login_database_collation;
        self.database_change_count = self.database_change_count.wrapping_add(1);
        self.active_env_mutators = 0;
        self.env_state_uncertain = false;
    }

    /// Whether the connection's environment is known, and in `database`.
    fn is_known_in_database(&self, database: &str) -> bool {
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
    fn new() -> Self {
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

/// What the connection's describe cache holds for one client's statement
/// ([`MarsConnection::cached_describe`]).
#[derive(Debug)]
pub(crate) enum CachedDescribe {
    Hit(Arc<DescribeParameterEncryptionResult>),
    /// Not cached. A describe made now may be cached while the environment is
    /// still at this epoch ([`MarsConnection::cache_describe`]).
    Miss(u64),
    /// The connection is not known to be in the client's database, so the
    /// cache can neither serve nor keep its describe.
    Bypass,
}

/// How many sessions a MARS connection settled without parser state, by how
/// (see `MarsConnection::settle_session`).
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MarsSettlementCounts {
    /// Responses whose final DONE was read, finished by reading their last packet.
    pub tails: u64,
    /// Messages withdrawn with `EOM | IGNORE`, answered with DONE_ERROR.
    pub withdrawals: u64,
    /// Requests cancelled with ATTENTION, read to the acknowledgement.
    pub attentions: u64,
}

/// An idle, clean `[MC-SMP]` session held in [`MarsSessionCache`]: either a
/// whole reset child [`TdsClient`] ready to reuse without heap allocation, or a
/// bare [`NetworkTransport`] returned by primary-client or background settlement.
enum CachedMarsSession {
    Client(Box<TdsClient>),
    Transport(NetworkTransport),
}

impl CachedMarsSession {
    fn is_smp_clean(&self) -> bool {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .is_some_and(NetworkTransport::is_smp_clean),
            Self::Transport(net) => net.is_smp_clean(),
        }
    }

    fn granted_growth(&self) -> u32 {
        match self {
            Self::Client(client) => client
                .transport
                .as_network()
                .map_or(0, NetworkTransport::smp_granted_growth),
            Self::Transport(net) => net.smp_granted_growth(),
        }
    }
}

/// How [`MarsSessionCache`] takes in a clean session.
enum Admission {
    Push,
    /// Push, handing back the cached entry at this index to be closed.
    Replace(usize),
    /// Hand the session back to be closed.
    Reject,
}

/// Bounded cache of up to [`DEFAULT_MARS_SESSION_CACHE_CAPACITY`] clean SMP
/// sessions, handed out most recently cached first, except that a session
/// holding receive-window growth goes first.
///
/// Growth is credit a session already advertised: `WNDW` never regresses
/// (`MC-SMP 3.1.5.1`), so it returns to the connection's pool only when the
/// session closes. A cached session keeps it, sparing the next large read the
/// ramp from the base window (spec-ambiguities.md, MC-SMP 3.1.3.1); it has no
/// request, so the server sends nothing on it meanwhile. The cache keeps at most
/// one grown session, the one holding the most growth, and closes the other, so
/// growth split across sessions while they ran concurrently does not stay split
/// once they idle.
struct MarsSessionCache {
    sessions: Vec<CachedMarsSession>,
    capacity: usize,
}

impl MarsSessionCache {
    fn new(capacity: usize) -> Self {
        Self {
            sessions: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// The grown session if one is cached, else the most recently cached one,
    /// which the caller checks outside the lock: a transport is never dropped
    /// while the cache is locked, since dropping one can end the connection (see
    /// `NetworkTransport`'s `Drop`).
    fn pop(&mut self) -> Option<CachedMarsSession> {
        match self
            .sessions
            .iter()
            .position(|cached| cached.granted_growth() > 0)
        {
            Some(grown) => Some(self.sessions.remove(grown)),
            None => self.sessions.pop(),
        }
    }

    /// How a session holding `growth` is taken in: a grown session replaces a
    /// cached one holding less growth (it stays on a tie), and the least recently
    /// cached session when the cache is full.
    fn admission(&self, growth: u32) -> Admission {
        if growth > 0 {
            if let Some(grown) = self
                .sessions
                .iter()
                .position(|cached| cached.granted_growth() > 0)
            {
                return if self.sessions[grown].granted_growth() < growth {
                    Admission::Replace(grown)
                } else {
                    Admission::Reject
                };
            }
            if self.sessions.len() == self.capacity {
                return Admission::Replace(0);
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
    fn push(&mut self, mut transport: NetworkTransport) -> Option<CachedMarsSession> {
        if !transport.is_smp_clean() {
            return Some(CachedMarsSession::Transport(transport));
        }
        let admission = self.admission(transport.smp_granted_growth());
        if !matches!(admission, Admission::Reject) {
            prepare_for_session_cache(&mut transport);
        }
        self.admit(CachedMarsSession::Transport(transport), admission)
    }

    /// Caches a clean, already-reset child [`TdsClient`] whose settlement was
    /// already verified `Clean`, or hands back an unkept one, or the session it
    /// replaces, for the caller to drop once the lock is released.
    fn push_clean_client(&mut self, mut client: Box<TdsClient>) -> Option<CachedMarsSession> {
        let Some(transport) = client.transport.as_network_mut() else {
            return Some(CachedMarsSession::Client(client));
        };
        let admission = self.admission(transport.smp_granted_growth());
        if !matches!(admission, Admission::Reject) {
            prepare_for_session_cache(transport);
        }
        self.admit(CachedMarsSession::Client(client), admission)
    }

    /// Empties the cache, handing the sessions back to be dropped unlocked.
    fn clear(&mut self) -> Vec<CachedMarsSession> {
        std::mem::take(&mut self.sessions)
    }

    fn len(&self) -> usize {
        self.sessions.len()
    }
}

/// Readies a transport to idle in the session cache: nothing left to read, and
/// no reset hook or armed reset of the request that used it.
fn prepare_for_session_cache(transport: &mut NetworkTransport) {
    crate::io::packet_reader::TdsPacketReader::reset_reader(transport);
    transport.set_on_reset_enqueued(None);
    transport.clear_reset_arm();
    transport.set_pending_bulk_load_preamble(false);
}

/// Result of admitting an operation on [`MarsConnection`].
pub(crate) struct AdmittedMarsOp {
    pub(crate) token: ActiveRequestToken,
    pub(crate) reset_guard: Option<ResetCarrierGuard>,
    pub(crate) generation: u64,
}

/// Shared physical MARS connection backing [`TdsClient`] and all its [`TdsRequest`] handles.
///
/// Lock order (outermost to innermost; never drop evicted cached sessions or
/// clients while holding any lock):
/// `reconnect_mutex` / `resync_mutex` (async) → `lifecycle` → `txn_state` /
/// `shared_recovery` / `shared_prepared` → `shared_env` / `session_cache` /
/// `multiplexer`.
pub(crate) struct MarsConnection {
    multiplexer: Mutex<Arc<SmpMultiplexer>>,
    template: Mutex<SmpTransportTemplate>,
    session_cache: Mutex<MarsSessionCache>,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) reset_notify: Notify,
    pub(crate) idle_notify: Notify,
    reconnect_mutex: tokio::sync::Mutex<()>,
    resync_mutex: tokio::sync::Mutex<()>,
    pub(crate) txn_state: Mutex<TransactionState>,
    /// Held for reading from a request's transaction stamp to its end-of-message,
    /// and for writing by transaction manager requests (see
    /// `TdsClient::stamp_mars_transaction`).
    pub(crate) txn_barrier: Arc<RwLock<()>>,
    /// Owner of an open internal bulk-copy transaction. While it is alive,
    /// requests from every other session are refused instead of silently joining
    /// a transaction the bulk copy commits or rolls back per batch.
    internal_txn: Mutex<Weak<()>>,
    pub(crate) shared_env: Mutex<SharedEnvState>,
    pub(crate) shared_prepared: Mutex<SharedPreparedState>,
    /// Statement ids stay unique across resets and reconnects, so a handle
    /// prepared before one is never mistaken for one prepared after it.
    next_statement_id: AtomicU64,
    pub(crate) shared_recovery: Mutex<Box<RecoveryContext>>,
    /// The login's settings, fixed once it completed: the recovery login, Always
    /// Encrypted and secondary connections read them, from every client.
    login_context: Option<Arc<ClientContext>>,
    /// `sp_describe_parameter_encryption` round trips any client of the
    /// connection sent (see [`TdsClient::describe_round_trips`]).
    describe_round_trips: AtomicU64,
    /// Immutable template of negotiated session settings (packet size, features, versions).
    negotiated_template: Mutex<NegotiatedSettings>,
    /// Settings of dropped (non-cached) session clients, reused when building
    /// a fresh client over a new or bare-transport session instead of
    /// deep-cloning `negotiated_template`. Clean child clients are retained
    /// whole inside `session_cache`.
    spare_settings: Mutex<Vec<NegotiatedSettings>>,
    cleanup_tasks: Mutex<JoinSet<()>>,
    /// Settlements in flight: sessions of requests that finished or were
    /// dropped, whose response the server may still be sending. Transaction
    /// manager requests wait for them (see `lock_txn_barrier_settled`).
    settlements: AtomicUsize,
    /// Woken when the last settlement in flight ends.
    settled_notify: Notify,
    #[cfg(any(test, feature = "test-util"))]
    unparsed_settlements: Mutex<MarsSettlementCounts>,
}

impl std::fmt::Debug for MarsConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lc = *self.lifecycle.lock();
        f.debug_struct("MarsConnection")
            .field("lifecycle", &lc)
            .field("cached_sessions", &self.cached_session_count())
            .finish()
    }
}

impl MarsConnection {
    pub(crate) fn new(
        multiplexer: Arc<SmpMultiplexer>,
        template: SmpTransportTemplate,
        negotiated_settings: &NegotiatedSettings,
        mut recovery_context: RecoveryContext,
    ) -> Arc<Self> {
        let shared_env = SharedEnvState::from_negotiated(negotiated_settings);
        let negotiated_clone = Self::clone_negotiated_settings(negotiated_settings);
        let login_context = recovery_context
            .client_context
            .take()
            .map(|ctx| Arc::new(*ctx));
        let conn = Arc::new(Self {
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
            reconnect_mutex: tokio::sync::Mutex::new(()),
            resync_mutex: tokio::sync::Mutex::new(()),
            txn_state: Mutex::new(TransactionState::default()),
            txn_barrier: Arc::new(RwLock::new(())),
            internal_txn: Mutex::new(Weak::new()),
            shared_env: Mutex::new(shared_env),
            shared_prepared: Mutex::new(SharedPreparedState::new()),
            next_statement_id: AtomicU64::new(0),
            shared_recovery: Mutex::new(Box::new(recovery_context)),
            login_context,
            describe_round_trips: AtomicU64::new(0),
            negotiated_template: Mutex::new(negotiated_clone),
            spare_settings: Mutex::new(Vec::new()),
            cleanup_tasks: Mutex::new(JoinSet::new()),
            settlements: AtomicUsize::new(0),
            settled_notify: Notify::new(),
            #[cfg(any(test, feature = "test-util"))]
            unparsed_settlements: Mutex::new(MarsSettlementCounts::default()),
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

    fn clone_negotiated_settings(ns: &NegotiatedSettings) -> NegotiatedSettings {
        ns.clone_for_mars_session()
    }

    /// Atomically records physical transport failure at the exact moment `SmpDriver`
    /// observes EOF/error: enters `BrokenIdle` ONLY if completely idle with no open
    /// transaction, no in-flight reset, and recovery negotiated/eligible; otherwise
    /// permanently enters `BrokenUnrecoverable`.
    ///
    /// An armed reset does not prevent recovery: no request carried it yet, its
    /// client-side invalidation already happened, and the recovery login is
    /// itself the reset (see [`Self::try_prepare_reset`]).
    ///
    /// A connection a session `retired`, because its request may still run and
    /// could not be settled, is never recovered. `retired` is asked with the
    /// lifecycle lock held: such a session's request releases its admission, under
    /// that lock, only after the session retired the connection, so a failure
    /// published before the retirement still sees the admission or the retirement.
    pub(crate) fn on_physical_transport_failure(&self, retired: &dyn Fn() -> bool) {
        let cached = {
            let mut lc = self.lifecycle.lock();
            match *lc {
                ConnectionLifecycleState::Live {
                    active_requests: 0,
                    reset: ResetPhase::Idle | ResetPhase::Armed(_),
                    generation,
                } => {
                    // Evaluated under `lifecycle` (order: `lifecycle` -> `txn_state`
                    // -> `shared_recovery`) so a buffered BEGIN completion or
                    // SESSIONSTATE recovery-disable cannot slip in before `BrokenIdle`.
                    let has_active_txn = self
                        .txn_state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .descriptor
                        != 0;
                    let recovery_eligible = self
                        .login_context
                        .as_deref()
                        .is_some_and(|c| c.connect_retry_count > 0)
                        && {
                            let rec = self
                                .shared_recovery
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            rec.session_recovery_negotiated
                                && rec.session_state_table.is_session_recoverable()
                        };
                    if !has_active_txn && recovery_eligible && !retired() {
                        *lc = ConnectionLifecycleState::BrokenIdle { generation };
                    } else {
                        *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                    }
                }
                ConnectionLifecycleState::Live { .. }
                | ConnectionLifecycleState::BrokenIdle { .. } => {
                    *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                }
                ConnectionLifecycleState::Recovering { .. }
                | ConnectionLifecycleState::BrokenUnrecoverable => {}
            }
            self.session_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear()
        };
        drop(cached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    /// Permanently transitions this physical MARS connection to `BrokenUnrecoverable`
    /// and aborts the underlying `SmpMultiplexer`.
    pub(crate) fn mark_unrecoverable(&self) {
        let cached = {
            let mut lc = self.lifecycle.lock();
            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
            self.session_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear()
        };
        let mux = Arc::clone(
            &self
                .multiplexer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        mux.abort();
        drop(cached);
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();
    }

    /// True once the connection is `BrokenUnrecoverable`. An idle-broken connection
    /// eligible for recovery is not reported dead, matching non-MARS `TdsClient`.
    pub(crate) fn is_dead(&self) -> bool {
        self.lifecycle.generation() == 0
    }

    /// Aborts the physical transport as a network failure would.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn abort_transport(&self) {
        let mux = Arc::clone(
            &self
                .multiplexer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        mux.abort();
    }

    /// Whether the connection broke while idle and waits for a request to recover it.
    #[cfg(any(test, feature = "test-util"))]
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
        self.session_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Receive-window growth steps granted to this connection's sessions so far.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn window_growths(&self) -> u64 {
        self.multiplexer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .window_growths()
    }

    /// Sessions settled without parser state so far, by kind.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn unparsed_settlements(&self) -> MarsSettlementCounts {
        *self
            .unparsed_settlements
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn session_recovery_disabled(&self) -> bool {
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session_state_table
            .master_recovery_disabled
    }

    #[cfg(any(test, feature = "test-util"))]
    fn count_unparsed_settlement(&self, settlement: SmpSettlement) {
        let mut counts = self
            .unparsed_settlements
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match settlement {
            SmpSettlement::Tail => counts.tails += 1,
            SmpSettlement::Withdrawal => counts.withdrawals += 1,
            SmpSettlement::Attention => counts.attentions += 1,
            _ => {}
        }
    }

    pub(crate) fn active_request_count(&self) -> usize {
        match *self.lifecycle.lock() {
            ConnectionLifecycleState::Live {
                active_requests, ..
            } => active_requests as usize,
            _ => 0,
        }
    }

    /// Claims the connection for an internal bulk-copy transaction. A transaction
    /// begun on any session is connection-wide under MARS, so the claim requires
    /// that no request other than the claimant's own `own_requests` is active.
    pub(crate) fn claim_internal_transaction(&self, own_requests: usize) -> TdsResult<Arc<()>> {
        let mut owner = self
            .internal_txn
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let others = self.active_request_count().saturating_sub(own_requests);
        if owner.strong_count() > 0 || others > 0 {
            return Err(crate::error::Error::UsageError(
                "UseInternalTransaction requires exclusive use of a MARS connection: other \
                 requests are active, and a transaction begun on one session is shared by all."
                    .to_string(),
            ));
        }
        let claim = Arc::new(());
        *owner = Arc::downgrade(&claim);
        Ok(claim)
    }

    /// Refuses a request from any session other than `owner` while an internal
    /// bulk-copy transaction is open.
    pub(crate) fn check_internal_transaction(&self, owner: &Weak<()>) -> TdsResult<()> {
        let open = self
            .internal_txn
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if open.strong_count() > 0 && !open.ptr_eq(owner) {
            return Err(crate::error::Error::UsageError(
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

    /// Single lifecycle-locked atomic check that no active requests OR dirty-drop
    /// cleanup tasks remain, then bumps `checkout_generation` to revoke all idle
    /// stale [`TdsRequest`] handles. Used by both `Reset` and `Ping` pool recycle.
    pub(crate) fn try_revoke_if_idle(&self) -> TdsResult<u64> {
        let mut lc = self.lifecycle.lock();
        match &mut *lc {
            ConnectionLifecycleState::Live {
                active_requests,
                reset,
                generation,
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

    /// Atomically verifies quiescence (`active_requests == 0`), revokes idle
    /// handles by bumping `generation`, clears session-bound caches and defaults,
    /// and arms `ResetPhase::Armed(mode)`.
    ///
    /// On a connection that broke while idle nothing is armed: the next request
    /// recovers it, and a recovery login after these invalidations asks to restore
    /// only the initial session state, which is what a reset leaves (MS-TDS 2.2.6.4
    /// SESSIONRECOVERY: an acknowledged reset returns the session-state baseline to
    /// `InitSessionRecoveryData`). The plain connection treats a reset pending
    /// across a reconnect the same way.
    ///
    /// The lifecycle lock is held until the invalidations finish, so no admission
    /// or recovery snapshot can see the new generation with the old session state.
    pub(crate) fn try_prepare_reset(&self, preserve_transaction: bool) -> TdsResult<u64> {
        let mode = if preserve_transaction {
            ResetConnectionMode::ResetSkipTran
        } else {
            ResetConnectionMode::Reset
        };

        let mut lc = self.lifecycle.lock();
        let new_gen = match &mut *lc {
            ConnectionLifecycleState::Live {
                active_requests,
                reset,
                generation,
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
                *generation = generation.wrapping_add(1).max(1);
                *reset = ResetPhase::Armed(mode);
                *generation
            }
            ConnectionLifecycleState::BrokenIdle { generation } => {
                *generation = generation.wrapping_add(1).max(1);
                *generation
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

        if !preserve_transaction {
            let mut txn = self
                .txn_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            txn.descriptor = 0;
            txn.epoch = txn.epoch.wrapping_add(1);
        }
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session_state_table
            .reset();
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_for_reset_or_reconnect();
        self.shared_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restore_login_defaults();
        drop(lc);
        self.reset_notify.notify_waiters();
        Ok(new_gen)
    }

    /// Waits until no request or dirty-drop cleanup is active and no reset is in
    /// flight, or until the connection broke while idle.
    ///
    /// Both notifications are needed: the last request token wakes `idle_notify`,
    /// but an in-flight reset settles, and a recovery ends, only on `reset_notify`.
    pub(crate) async fn wait_until_idle(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        loop {
            let idle = self.idle_notify.notified();
            let settled = self.reset_notify.notified();
            tokio::pin!(idle, settled);
            idle.as_mut().enable();
            settled.as_mut().enable();
            let state = *self.lifecycle.lock();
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
                "waiting for MARS requests to finish",
            )
            .await?;
        }
    }

    /// Returns `true` while no response streams on the multiplexer and no read
    /// pass has caught up since its last streamed response ended.
    fn is_mux_catching_up(&self) -> bool {
        self.multiplexer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .idle_catch_up_pending()
    }

    /// The multiplexer, while no response streams on it and no read pass caught
    /// up since its last streamed response ended
    /// ([`SmpMultiplexer::idle_catch_up_pending`]).
    fn mux_catching_up(&self) -> Option<Arc<SmpMultiplexer>> {
        let mux = self
            .multiplexer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        mux.idle_catch_up_pending().then(|| Arc::clone(&mux))
    }

    /// `mux` stopped and its failure hook has not run yet: it is still the
    /// connection's multiplexer and the lifecycle is still `Live`, which the hook
    /// always leaves before it notifies `reset_notify`.
    fn failure_unpublished(&self, mux: &Arc<SmpMultiplexer>) -> bool {
        let current = Arc::ptr_eq(
            &self
                .multiplexer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            mux,
        );
        current
            && matches!(
                *self.lifecycle.lock(),
                ConnectionLifecycleState::Live { .. }
            )
    }

    /// Checks out a clean cached session entry or opens a fresh `[MC-SMP]`
    /// session (`SYN`) if the cache is empty.
    fn checkout_cached_or_open(&self) -> TdsResult<CachedMarsSession> {
        let mux = Arc::clone(
            &self
                .multiplexer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        // Frames that arrived while a response streamed may be unread, a FIN for a
        // cached session among them: read them first, and open a fresh session if
        // that cannot finish now.
        if mux.saw_arrived() {
            loop {
                let cached = self
                    .session_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop();
                match cached {
                    Some(entry) if entry.is_smp_clean() => return Ok(entry),
                    // A stale cached session (its session or connection failed meanwhile).
                    Some(stale) => drop(stale),
                    None => break,
                }
            }
        }
        let session = mux.open_session()?;
        let template = self
            .template
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(CachedMarsSession::Transport(
            NetworkTransport::from_smp_session(session, &template),
        ))
    }

    /// Checks out a clean cached [`NetworkTransport`] from the 10-session pool,
    /// or opens a new `[MC-SMP]` session (`SYN`) if the cache is empty.
    pub(crate) fn checkout_session(&self) -> TdsResult<NetworkTransport> {
        match self.checkout_cached_or_open()? {
            CachedMarsSession::Transport(net) => Ok(net),
            CachedMarsSession::Client(mut client) => {
                let template = self.template();
                let net = client
                    .take_network_transport_with_template(&template)
                    .expect("cached MARS client always holds a network transport");
                drop(client);
                Ok(net)
            }
        }
    }

    /// Returns a clean [`NetworkTransport`] to the 10-session cache, or drops it
    /// when the cache is full or it is dirty: a `FIN` closes it, unless its
    /// request may still run, which retires the connection instead.
    pub(crate) fn checkin_session(&self, transport: NetworkTransport) {
        let rejected = {
            let lc = self.lifecycle.lock();
            if matches!(*lc, ConnectionLifecycleState::Live { .. }) {
                transport.release_smp_recv_arena();
                self.session_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(transport)
            } else {
                Some(CachedMarsSession::Transport(transport))
            }
        };
        drop(rejected);
    }

    /// Returns a clean child [`TdsClient`] to the 10-session cache, keeping its
    /// allocations intact for the next checkout.
    fn checkin_client(&self, mut client: Box<TdsClient>) {
        client.prepare_for_mars_cache();
        let rejected = {
            let lc = self.lifecycle.lock();
            if matches!(*lc, ConnectionLifecycleState::Live { .. }) {
                self.session_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_clean_client(client)
            } else {
                Some(CachedMarsSession::Client(client))
            }
        };
        drop(rejected);
    }

    /// Builds or reuses an internal [`TdsClient`] backed by a checked-out SMP
    /// session and sharing `self` (`Arc<MarsConnection>`), for the request
    /// admitted with `request`.
    pub(crate) fn build_session_client(
        self: &Arc<Self>,
        request: Option<RequestInterval>,
    ) -> TdsResult<Box<TdsClient>> {
        let transport = match self.checkout_cached_or_open()? {
            CachedMarsSession::Client(mut client) => {
                let refreshed = {
                    let tmpl = self
                        .negotiated_template
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if client.negotiated_settings.client_connection_id != tmpl.client_connection_id
                    {
                        // Preserve the clean SMP session even if login settings changed.
                        client.negotiated_settings = Self::clone_negotiated_settings(&tmpl);
                        true
                    } else {
                        false
                    }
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
        let spare = self
            .spare_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let mut ns = {
            let tmpl = self
                .negotiated_template
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match spare {
                // Every PRELOGIN generates a new connection id, so this rejects
                // settings negotiated by an earlier login of a reconnected connection.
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

    /// [`Self::build_session_client`] for an admitted request, carrying the
    /// reset its admission claimed.
    pub(crate) fn build_admitted_client(
        self: &Arc<Self>,
        admitted: &AdmittedMarsOp,
    ) -> TdsResult<Box<TdsClient>> {
        let mut client = self.build_session_client(Some(admitted.token.interval()))?;
        if let Some(guard) = admitted.reset_guard.as_ref() {
            client.arm_mars_reset_carrier(guard.mode(), guard.dispatched_hook());
        }
        Ok(client)
    }

    /// Keeps a dropped (non-cached) session client's settings for the next
    /// freshly built client; only the environment fields differ and are re-synced.
    pub(crate) fn recycle_session_settings(&self, settings: NegotiatedSettings) {
        if self.is_dead() {
            return;
        }
        let mut spare = self
            .spare_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if spare.len() < DEFAULT_MARS_SESSION_CACHE_CAPACITY {
            spare.push(settings);
        }
    }

    /// Admits a request onto a `Live` connection at `generation`, making it the
    /// carrier of an armed reset; `None` while a reset is in flight. Called with
    /// the lifecycle lock held.
    fn admit_live(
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
                    dispatched: Arc::new(AtomicBool::new(false)),
                    acknowledged: false,
                })
            }
            ResetPhase::InFlight(_) => return None,
        };
        *active_requests = active_requests.saturating_add(1);
        Some(AdmittedMarsOp {
            token: ActiveRequestToken::admitted(self, *active_requests),
            reset_guard,
            generation,
        })
    }

    /// [`admit_request_until`](Self::admit_request_until) within `timeout_sec` from now.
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

    /// Admits a MARS operation within an absolute `deadline`, which also bounds
    /// a recovery it runs, so a command charges its waits before and after its
    /// admission to one deadline:
    /// 1. If `BrokenIdle` and `allow_recovery`: runs idle `SessionRecovery` under
    ///    `reconnect_mutex` BEFORE incrementing `active_requests`, rebinding ONLY
    ///    the initiating caller to the new generation `g + 1`.
    /// 2. Validates `caller_generation == generation` (unless caller is the primary
    ///    `TdsClient` with `caller_generation == 0` meaning always-current).
    /// 3. If `ResetPhase::Armed(mode)`: claims `ResetPhase::InFlight(mode)` under
    ///    [`ResetCarrierGuard`].
    /// 4. If `ResetPhase::InFlight(_)`: awaits `reset_notify` until reset settles.
    /// 5. Atomically increments `active_requests` and returns [`AdmittedMarsOp`].
    pub(crate) async fn admit_request_until(
        self: &Arc<Self>,
        caller_generation: Option<u64>,
        allow_recovery: bool,
        deadline: Option<tokio::time::Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<AdmittedMarsOp> {
        let mut bound_gen = caller_generation;

        loop {
            if cancel_handle.is_some_and(|h| h.cancel_token.is_cancelled()) {
                return Err(Error::OperationCancelledError(
                    "Request was cancelled".to_string(),
                ));
            }

            let notified = self.reset_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            enum Step {
                Admitted(AdmittedMarsOp),
                CatchUp(Arc<SmpMultiplexer>),
                WaitReset,
                NeedsRecovery(u64),
                WaitRecovery,
            }

            let step = {
                let mut lc = self.lifecycle.lock();
                match &mut *lc {
                    ConnectionLifecycleState::Live {
                        active_requests,
                        reset,
                        generation,
                    } => {
                        if let Some(expected) = bound_gen
                            && expected != *generation
                        {
                            return Err(Error::UsageError(
                                "MARS request handle was revoked after connection reset, recycle, or reconnect"
                                    .to_string(),
                            ));
                        }
                        // Checked with the lifecycle held: a stream that ends after
                        // this ends within a request still admitted.
                        if *active_requests == 0
                            && let Some(mux) = self.mux_catching_up()
                        {
                            Step::CatchUp(mux)
                        } else {
                            match self.admit_live(active_requests, reset, *generation) {
                                Some(op) => Step::Admitted(op),
                                None => Step::WaitReset,
                            }
                        }
                    }
                    ConnectionLifecycleState::BrokenIdle { generation } => {
                        if let Some(expected) = bound_gen
                            && expected != *generation
                        {
                            return Err(Error::UsageError(
                                "MARS request handle was revoked".to_string(),
                            ));
                        }
                        if !allow_recovery {
                            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
                            return Err(Error::ConnectionClosed(
                                "MARS connection closed and operation does not permit recovery"
                                    .to_string(),
                            ));
                        }
                        Step::NeedsRecovery(*generation)
                    }
                    ConnectionLifecycleState::Recovering { generation } => {
                        if let Some(expected) = bound_gen
                            && expected != *generation
                        {
                            return Err(Error::UsageError(
                                "MARS request handle was revoked".to_string(),
                            ));
                        }
                        Step::WaitRecovery
                    }
                    ConnectionLifecycleState::BrokenUnrecoverable => {
                        return Err(Error::ConnectionClosed(
                            "MARS connection is closed or broken".to_string(),
                        ));
                    }
                }
            };

            match step {
                Step::Admitted(op) => return Ok(op),
                Step::CatchUp(mux) => {
                    // An idle connection's end of stream may be unread since its last
                    // streamed response ended. It is published before admission, as
                    // the eager driver task would have published it, so the
                    // connection stays recoverable.
                    let seen = bounded_wait(
                        mux.see_arrived(),
                        deadline,
                        cancel_handle,
                        "reading what arrived on the MARS connection",
                    )
                    .await?;
                    if !seen && self.failure_unpublished(&mux) {
                        bounded_wait(
                            notified.as_mut(),
                            deadline,
                            cancel_handle,
                            "awaiting the MARS connection failure",
                        )
                        .await?;
                    }
                }
                Step::WaitReset | Step::WaitRecovery => {
                    bounded_wait(
                        notified.as_mut(),
                        deadline,
                        cancel_handle,
                        "awaiting MARS connection gate",
                    )
                    .await?;
                }
                Step::NeedsRecovery(broken_gen) => {
                    let recovered = Box::pin(self.recover_from_broken_idle(
                        broken_gen,
                        deadline,
                        cancel_handle,
                    ))
                    .await?;
                    // Atomically rebind ONLY the recovery initiator to the new generation
                    // while all other pre-reconnect handles stay at `broken_gen` and fail stale.
                    if let Some(new_gen) = recovered
                        && bound_gen.is_some()
                    {
                        bound_gen = Some(new_gen);
                    }
                }
            }
        }
    }

    /// Performs idle `SessionRecovery` serialized under `reconnect_mutex`, with
    /// the plain connection's retry policy ([`reconnect_with_policy`]) within
    /// what is left before the admitting command's `deadline` (the connect
    /// timeout when it has none).
    ///
    /// As on a plain connection, a recovery that fails, is cancelled, or is
    /// dropped leaves the connection for a later request to recover again; only
    /// a session that cannot be recovered retires it.
    ///
    /// Returns the new generation to the caller that recovered, or `None` when the
    /// connection changed while it waited (another caller recovered it, or a reset
    /// or recycle revoked `expected_gen`): the caller re-evaluates admission, so a
    /// revoked handle fails stale instead of being rebound.
    async fn recover_from_broken_idle(
        self: &Arc<Self>,
        expected_gen: u64,
        deadline: Option<tokio::time::Instant>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<Option<u64>> {
        let _guard = bounded_wait(
            self.reconnect_mutex.lock(),
            deadline,
            cancel_handle,
            "waiting for MARS connection recovery",
        )
        .await?;

        // Re-check under lock in case another waiter already recovered or failed.
        {
            let mut lc = self.lifecycle.lock();
            match *lc {
                ConnectionLifecycleState::BrokenIdle { generation }
                    if generation == expected_gen =>
                {
                    *lc = ConnectionLifecycleState::Recovering { generation };
                }
                ConnectionLifecycleState::Live { .. }
                | ConnectionLifecycleState::BrokenIdle { .. } => return Ok(None),
                _ => {
                    return Err(Error::ConnectionClosed(
                        "MARS connection is no longer recoverable".to_string(),
                    ));
                }
            }
        }
        let mut recovering = RecoveringGuard {
            mars: self,
            generation: expected_gen,
            settled: false,
        };

        let Some(client_context) = self.login_context.clone() else {
            self.mark_unrecoverable();
            return Err(Error::SessionNotRecoverable(
                "No client context available for MARS recovery".to_string(),
            ));
        };
        let snapshot = {
            let rec = self
                .shared_recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let env = self
                .shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rec.session_state_table.snapshot(
                Some(&env.database),
                Some(&env.language),
                Some(env.database_collation),
            )
        };
        let timeout = deadline.map_or(
            Duration::from_secs(u64::from(client_context.connect_timeout)),
            |at| at.saturating_duration_since(tokio::time::Instant::now()),
        );

        let reconnected = Box::pin(self.perform_mars_reconnect(
            &client_context,
            &snapshot,
            timeout,
            cancel_handle,
        ))
        .await;
        let (new_mux, new_template, new_settings, new_tokens) = match reconnected {
            Ok(parts) => parts,
            Err(err @ Error::SessionNotRecoverable(_)) => {
                warn!(%err, "MARS session cannot be recovered; marking connection unrecoverable");
                self.mark_unrecoverable();
                return Err(err);
            }
            Err(err) => {
                warn!(%err, "MARS idle session recovery failed");
                return Err(err);
            }
        };
        {
            let mut rec = self
                .shared_recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let adopted = rec
                .validate_reconnection(&new_settings)
                .and_then(|()| rec.adopt_reconnection(&new_settings, &new_tokens));
            if let Err(err) = adopted {
                drop(rec);
                warn!(%err, "MARS idle session recovery failed");
                new_mux.abort();
                return Err(err);
            }
        }

        // Clear stale sessions and prepared handles, install fresh multiplexer.
        let stale = self
            .session_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        drop(stale);
        self.spare_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_for_reset_or_reconnect();
        {
            let mut env = self
                .shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            env.database = new_settings.database.clone();
            env.language = new_settings.language.clone();
            env.char_set = new_settings.char_set.clone();
            env.database_collation = new_settings.database_collation;
            env.database_change_count = env.database_change_count.wrapping_add(1);
            env.env_state_uncertain = false;
        }
        *self
            .negotiated_template
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Self::clone_negotiated_settings(&new_settings);
        let Some(new_gen) = self.publish_recovered(expected_gen, &new_mux, new_template) else {
            new_mux.abort();
            return Err(Error::ConnectionClosed(
                "MARS connection was closed during recovery".to_string(),
            ));
        };
        if let Some(trace) = &client_context.connection_trace {
            trace.establish(new_settings.client_connection_id);
        }
        recovering.settled = true;
        self.reset_notify.notify_waiters();
        info!(new_gen, "MARS idle session recovery succeeded");
        Ok(Some(new_gen))
    }

    /// Installs a recovered connection's template and multiplexer and makes it
    /// `Live` at the next generation, unless a close while the login ran left
    /// `Recovering { expected_gen }`: `None` then. The failure hook goes in
    /// last: a failure it runs for under `Recovering` would be ignored and the
    /// connection would end `Live` on a dead transport, whereas one the
    /// multiplexer published before the hook was installed runs it at once.
    fn publish_recovered(
        self: &Arc<Self>,
        expected_gen: u64,
        new_mux: &Arc<SmpMultiplexer>,
        new_template: SmpTransportTemplate,
    ) -> Option<u64> {
        *self.template.lock().unwrap_or_else(PoisonError::into_inner) = new_template;
        *self
            .multiplexer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::clone(new_mux);

        let new_gen = expected_gen.wrapping_add(1).max(1);
        {
            let mut lc = self.lifecycle.lock();
            if !matches!(
                *lc,
                ConnectionLifecycleState::Recovering { generation } if generation == expected_gen
            ) {
                return None;
            }
            *lc = ConnectionLifecycleState::Live {
                active_requests: 0,
                reset: ResetPhase::Idle,
                generation: new_gen,
            };
        }
        Self::install_failure_hook(self, new_mux);
        Some(new_gen)
    }

    /// Logs in again under [`reconnect_with_policy`] and starts the new
    /// connection's `[MC-SMP]` multiplexer.
    async fn perform_mars_reconnect(
        &self,
        client_context: &ClientContext,
        snapshot: &SessionRecoveryData,
        timeout: Duration,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<(
        Arc<SmpMultiplexer>,
        SmpTransportTemplate,
        NegotiatedSettings,
        Vec<SessionStateToken>,
    )> {
        let (mut transport, negotiated_settings, _exec, _info, session_tokens) =
            reconnect_with_policy(client_context, snapshot, timeout, cancel_handle).await?;
        if !negotiated_settings.session_settings.mars_enabled {
            transport.abort_transport();
            return Err(Error::SessionNotRecoverable(
                "Server declined MARS during session recovery".to_string(),
            ));
        }
        let net = transport.as_network_mut().ok_or_else(|| {
            Error::ImplementationError("MARS recovery requires NetworkTransport".to_string())
        })?;
        let template = net.smp_transport_template();
        let raw = net.take_raw_stream()?;
        let mux = SmpMultiplexer::start(
            raw,
            mars_recv_window(
                template.packet_size,
                negotiated_settings.login_ack_server_version,
            ),
        );
        Ok((mux, template, negotiated_settings, session_tokens))
    }

    /// Settles the session of a request dropped before it finished. Only a
    /// request that ran inside or changed the shared transaction retires the
    /// connection: its transaction state after the cut is unknown.
    ///
    /// While its parser state is intact, a bounded task withdraws a streamed write
    /// or abandons the response, as the plain path does. An interrupted operation
    /// took that state with it, so its session is settled from transport facts
    /// alone (see [`Self::settle_session`]).
    pub(crate) fn settle_dropped_session(
        self: &Arc<Self>,
        mut client: Box<TdsClient>,
        token: Option<ActiveRequestToken>,
        mut guard: Option<ResetCarrierGuard>,
    ) {
        settle_carrier_guard(&mut client, &mut guard);
        let interrupted = client.mars_operation_interrupted();
        let streamed = client.has_active_streamed_write();
        let open_batch = client.has_open_batch();
        let settlement = client.smp_settlement();
        if !interrupted
            && !streamed
            && !open_batch
            && matches!(
                settlement,
                SmpSettlement::Clean | SmpSettlement::Tail | SmpSettlement::Ended
            )
        {
            client.commit_mars_batch_env_if_dirty();
            self.checkin_clean_client_or_settle(client, settlement, token, guard);
            return;
        }
        client.abort_mars_batch_env_if_dirty();
        if client.mars_request_in_transaction() {
            warn!(
                "MARS request dropped inside a transaction before settling; retiring physical connection"
            );
            self.mark_unrecoverable();
            return;
        }
        // An ATTENTION already outstanding (a lease's cancellation dropped while
        // it waited for the acknowledgement, say) must not be followed by
        // another: their acknowledgements cannot be told apart.
        if client.smp_settlement() == SmpSettlement::Unsettleable {
            warn!(
                "A dropped MARS request may still run and its session cannot be settled; retiring physical connection"
            );
            self.mark_unrecoverable();
            return;
        }
        if !interrupted && (streamed || open_batch) && settlement != SmpSettlement::Close {
            if let Some(token) = token.or_else(|| self.cleanup_admission()) {
                self.handoff_dirty_drop(client, token, guard);
            }
            return;
        }
        if let Some(net) = client.take_network_transport_for_mars_cache() {
            self.settle_session(net, token, guard);
        }
    }

    /// Fast-paths a clean child [`TdsClient`] directly into [`MarsSessionCache`]
    /// without destroying and rebuilding the client; falls back to
    /// [`Self::settle_session`] for any non-clean or non-cacheable session.
    fn checkin_clean_client_or_settle(
        self: &Arc<Self>,
        mut client: Box<TdsClient>,
        settlement: SmpSettlement,
        token: Option<ActiveRequestToken>,
        guard: Option<ResetCarrierGuard>,
    ) {
        if settlement == SmpSettlement::Clean && client.can_cache_mars_client() {
            // Drop the carrier guard first so an unacknowledged dispatched reset
            // retires the connection before deciding whether to cache.
            drop(guard);
            self.checkin_client(client);
            drop(token);
            return;
        }
        if let Some(net) = client.take_network_transport_for_mars_cache() {
            self.settle_session(net, token, guard);
        }
    }

    /// Settles `net`, the session of a request that ended or was dropped, from
    /// transport facts alone (see [`SmpSettlement`]), and caches it again when it
    /// can be. Nothing here closes a session whose request may still run: SQL
    /// Server would put the session in the kill state (spec-ambiguities.md, MC-SMP
    /// 3.1.4.4), so such a session is cancelled, or the connection retired.
    ///
    /// `guard` is the reset carrier of a message that may be withdrawn; it is
    /// handed back only once the withdrawal is answered. Response data skipped
    /// unread may have changed the environment or session state, so both are
    /// invalidated before anything else runs on the connection.
    pub(crate) fn settle_session(
        self: &Arc<Self>,
        mut net: NetworkTransport,
        token: Option<ActiveRequestToken>,
        guard: Option<ResetCarrierGuard>,
    ) {
        let settlement = net.smp_settlement();
        let guard = if settlement == SmpSettlement::Withdrawal {
            guard
        } else {
            // Fails closed if the reset went out unacknowledged, as before.
            drop(guard);
            None
        };
        if settlement.skips_response() || net.has_unapplied_attention_settlement() {
            self.invalidate_skipped_response();
        }
        match settlement {
            // The cache keeps only clean sessions, so it closes one the server ended.
            SmpSettlement::Clean | SmpSettlement::Ended => self.checkin_session(net),
            SmpSettlement::Discard => {
                net.discard_unread();
                self.checkin_session(net);
            }
            SmpSettlement::Close => drop(net),
            SmpSettlement::Unsettleable => {
                warn!(
                    "A MARS session whose request may still run cannot be settled; retiring physical connection"
                );
                self.mark_unrecoverable();
            }
            SmpSettlement::Tail | SmpSettlement::Withdrawal | SmpSettlement::Attention => {
                // Without a request's token the connection is no longer live, and
                // nothing on its old multiplexer is reused.
                let Some(token) = token.or_else(|| self.cleanup_admission()) else {
                    return;
                };
                #[cfg(any(test, feature = "test-util"))]
                self.count_unparsed_settlement(settlement);
                let mars = Arc::clone(self);
                self.spawn_settlement(token, async move {
                    let mut net = net;
                    let deadline = tokio::time::Instant::now() + DIRTY_DROP_SETTLEMENT_TIMEOUT;
                    match net.settle_smp_session(deadline).await {
                        Ok(()) => {
                            mars.checkin_session(net);
                            if let Some(guard) = guard {
                                // The server discarded the message, reset bit
                                // included; the request it wakes finds the
                                // session cached.
                                guard.release_withdrawn();
                            }
                        }
                        Err(error) => {
                            warn!(
                                %error,
                                ?settlement,
                                "Could not settle a MARS session; retiring physical connection"
                            );
                            mars.mark_unrecoverable();
                        }
                    }
                });
            }
        }
    }

    /// Response data was skipped unread: it may have changed the environment,
    /// which the next request admitted alone asks the server for, and may have
    /// carried session state, so session recovery can no longer replay it
    /// faithfully. Like a server's own disable, that lasts for the connection.
    fn invalidate_skipped_response(&self) {
        self.mark_env_uncertain();
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session_state_table
            .master_recovery_disabled = true;
    }

    /// Counts a settlement that has no request of its own (an internal probe's)
    /// as active, so resets and idle waits wait for it; `None` once the
    /// connection is no longer live.
    fn cleanup_admission(self: &Arc<Self>) -> Option<ActiveRequestToken> {
        let mut lc = self.lifecycle.lock();
        match &mut *lc {
            ConnectionLifecycleState::Live {
                active_requests, ..
            } => {
                *active_requests += 1;
                Some(ActiveRequestToken::admitted(self, *active_requests))
            }
            _ => None,
        }
    }

    /// Hands a dropped request's session and [`ActiveRequestToken`] to a
    /// bounded connection-owned task that settles its response with its parser
    /// state, as the plain path would.
    fn handoff_dirty_drop(
        self: &Arc<Self>,
        mut client: Box<TdsClient>,
        token: ActiveRequestToken,
        carrier: Option<ResetCarrierGuard>,
    ) {
        let mars = Arc::clone(self);
        self.spawn_settlement(token, async move {
            let mut carrier = carrier;
            let settled = if client.has_active_streamed_write() {
                client.cancel_streamed_write().await;
                true
            } else {
                // Drains a fully received response locally; otherwise ATTENTION.
                client
                    .abandon_query(DIRTY_DROP_SETTLEMENT_TIMEOUT.as_secs() as u32)
                    .await
                    .is_ok()
            };
            settle_carrier_guard(&mut client, &mut carrier);
            let finished =
                settled && !client.has_open_batch() && !client.has_active_streamed_write();
            let Some(mut net) = client.take_network_transport_for_mars_cache() else {
                return;
            };
            drop(carrier);
            // Only the packets framing the response's final DONE are left.
            if finished && net.smp_settlement() == SmpSettlement::Tail {
                let deadline = tokio::time::Instant::now() + DIRTY_DROP_SETTLEMENT_TIMEOUT;
                match net.settle_smp_session(deadline).await {
                    Ok(()) => mars.checkin_session(net),
                    Err(error) => {
                        warn!(%error, "Could not read a MARS response's last packet");
                        mars.mark_unrecoverable();
                    }
                }
                return;
            }
            mars.end_dirty_drop_cleanup(net, finished);
        });
    }

    /// Ends a dirty drop's cleanup, for any session but a finished response's
    /// tail: caches one that settled, retires the connection while its request
    /// may still run, and otherwise closes it with the environment invalidated.
    ///
    /// The retirement is the connection's own, before the cleanup releases its
    /// admission. The transport's retirement when it is dropped reaches the
    /// connection only once its driver runs, so an idle wait or a reset could
    /// still find the connection live meanwhile.
    fn end_dirty_drop_cleanup(self: &Arc<Self>, net: NetworkTransport, finished: bool) {
        match net.smp_settlement() {
            // The cache keeps only clean sessions, so it closes one the server ended.
            SmpSettlement::Clean | SmpSettlement::Ended if finished => self.checkin_session(net),
            SmpSettlement::Attention | SmpSettlement::Withdrawal | SmpSettlement::Unsettleable => {
                warn!(
                    "MARS dirty-drop cleanup did not settle a request that may still run; retiring physical connection"
                );
                self.mark_unrecoverable();
            }
            SmpSettlement::Clean
            | SmpSettlement::Tail
            | SmpSettlement::Discard
            | SmpSettlement::Close
            | SmpSettlement::Ended => {
                // Closed with its response not read to the end, which may have
                // changed the environment; the server is done with it.
                debug!("Closing a MARS session whose dropped request did not settle");
                self.invalidate_skipped_response();
            }
        }
    }

    /// Runs `settle` on the connection's runtime as a cleanup task counted by
    /// `token`, so idle waits, resets and graceful close account for it. A task
    /// that cannot be spawned, or is cancelled before it finishes, retires the
    /// connection.
    ///
    /// The tasks are not capped: each settles a session its request already
    /// held, so there are never more than the requests the application ran at
    /// once, and each is bounded by `DIRTY_DROP_SETTLEMENT_TIMEOUT` (a streamed
    /// write's withdrawal by its own write timeout). Retiring the connection past
    /// a cap would turn a burst of dropped requests into a failed connection.
    fn spawn_settlement(
        self: &Arc<Self>,
        token: ActiveRequestToken,
        settle: impl Future<Output = ()> + Send + 'static,
    ) {
        struct CleanupGuard {
            mars: Arc<MarsConnection>,
            _token: ActiveRequestToken,
            settled: bool,
        }
        impl Drop for CleanupGuard {
            fn drop(&mut self) {
                if !self.settled {
                    warn!("MARS session cleanup cancelled before settling; retiring connection");
                    self.mars.mark_unrecoverable();
                }
                if self.mars.settlements.fetch_sub(1, Ordering::AcqRel) == 1 {
                    self.mars.settled_notify.notify_waiters();
                }
            }
        }

        self.settlements.fetch_add(1, Ordering::AcqRel);
        let guard = CleanupGuard {
            mars: Arc::clone(self),
            _token: token,
            settled: false,
        };
        let task = async move {
            let mut guard = guard;
            settle.await;
            guard.settled = true;
        };
        let runtime_handle = self
            .multiplexer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .runtime_handle()
            .clone();

        // Use JoinSet bound to the captured Tokio runtime handle. If the runtime is
        // shutting down, JoinSet::spawn_on panics — catch via catch_unwind and fail closed!
        let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut set = self
                .cleanup_tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            spawn_reaping_finished(&mut set, task, &runtime_handle);
        }));
        if spawned.is_err() {
            warn!("Failed to spawn MARS session cleanup task; retiring physical connection");
            self.mark_unrecoverable();
        }
    }

    /// Gracefully closes the physical MARS connection: lets in-flight dirty-drop
    /// cleanup tasks settle, drains cached sessions, and shuts down `SmpDriver`.
    ///
    /// The one place a session whose request may still run is closed with a
    /// `FIN`: the shutdown `FIN`s every session. The connection is already
    /// closed for good by then, so no later request on it can find the server
    /// session in the kill state (spec-ambiguities.md, MC-SMP 3.1.4.4).
    pub(crate) async fn close_graceful(&self) -> TdsResult<()> {
        struct GracefulCloseGuard<'a> {
            mars: &'a MarsConnection,
            completed: bool,
        }
        impl Drop for GracefulCloseGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    let mux = Arc::clone(
                        &self
                            .mars
                            .multiplexer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                    mux.abort();
                }
            }
        }

        let cached = {
            let mut lc = self.lifecycle.lock();
            *lc = ConnectionLifecycleState::BrokenUnrecoverable;
            self.shared_recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .session_recovery_negotiated = false;
            self.session_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear()
        };
        drop(cached);
        // Armed before the first `.await`: if an outer timeout or cancellation
        // drops this future during cleanup join or `mux.shutdown(true)`, the
        // inner timer is dropped too and the queued shutdown cannot preempt a
        // mid-frame write, so `Drop` must abort the multiplexer.
        let mut close_guard = GracefulCloseGuard {
            mars: self,
            completed: false,
        };
        self.reset_notify.notify_waiters();
        self.idle_notify.notify_waiters();

        // A cleanup is bounded by DIRTY_DROP_SETTLEMENT_TIMEOUT itself; joining it
        // first lets its session end with a FIN. Aborting it instead would retire
        // the connection and abort the transport before the shutdown below runs.
        let mut tasks = {
            let mut set = self
                .cleanup_tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *set)
        };
        if !tasks.is_empty() {
            let settled = tokio::time::timeout(DIRTY_DROP_SETTLEMENT_TIMEOUT, async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            if settled.is_err() {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
            }
        }

        let cached = self
            .session_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        drop(cached);
        let mux = Arc::clone(
            &self
                .multiplexer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        // The shutdown command waits behind any frame the driver is writing; a
        // peer that stopped reading would otherwise hold close open forever.
        match tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, mux.shutdown(true)).await {
            Ok(result) => {
                close_guard.completed = true;
                result
            }
            Err(_) => {
                warn!("MARS graceful shutdown timed out; aborting the physical transport");
                mux.abort();
                close_guard.completed = true;
                Err(Error::TimeoutError(TimeoutErrorType::String(
                    "MARS graceful shutdown timed out; the transport was aborted".to_string(),
                )))
            }
        }
    }

    pub(crate) fn current_transaction_descriptor(&self) -> u64 {
        self.txn_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .descriptor
    }

    pub(crate) fn apply_transaction_envchange(
        &self,
        sub_type: EnvChangeTokenSubType,
        old_val: u64,
        new_val: u64,
        from_tm_request: bool,
    ) -> TdsResult<()> {
        let res = self
            .txn_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply_envchange(sub_type, old_val, new_val, from_tm_request);
        if res.is_err() {
            self.mark_unrecoverable();
        }
        res
    }

    /// Takes `txn_barrier` for a transaction manager request once every stamped
    /// request has sent its end-of-message, within `deadline` and `cancel`.
    pub(crate) async fn lock_txn_barrier(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<OwnedRwLockWriteGuard<()>> {
        const WHAT: &str = "waiting for other MARS requests to finish sending";
        if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
            return Err(Error::OperationCancelledError(format!(
                "Request cancelled while {WHAT}"
            )));
        }
        if deadline.is_none_or(|at| tokio::time::Instant::now() < at)
            && let Ok(guard) = Arc::clone(&self.txn_barrier).try_write_owned()
        {
            return Ok(guard);
        }
        bounded_wait(
            Arc::clone(&self.txn_barrier).write_owned(),
            deadline,
            cancel,
            WHAT,
        )
        .await
    }

    /// Waits until no settlement is in flight (see `settlements`).
    pub(crate) async fn wait_for_settlements(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<()> {
        if self.settlements.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        loop {
            let settled = self.settled_notify.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.settlements.load(Ordering::Acquire) == 0 {
                return Ok(());
            }
            bounded_wait(
                settled,
                deadline,
                cancel,
                "waiting for finished MARS requests to settle",
            )
            .await?;
        }
    }

    /// [`lock_txn_barrier`](Self::lock_txn_barrier) for a transaction manager
    /// request, taken once no settlement is in flight. A request that finished
    /// or was dropped can still be running server-side, or owe the packet that
    /// ends its response (`SmpSettlement::Tail`); SQL Server counts it as
    /// pending and refuses COMMIT and ROLLBACK with error 3981 then
    /// (spec-ambiguities.md, MS-TDS 2.2.5.3.2). Only work the application let go
    /// of is waited for: a request it still holds is its own to finish, as with
    /// msodbcsql. The wait happens outside the lock, which a withdrawal being
    /// settled may still hold for reading, and is checked again under it.
    pub(crate) async fn lock_txn_barrier_settled(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<OwnedRwLockWriteGuard<()>> {
        loop {
            self.wait_for_settlements(deadline, cancel).await?;
            let barrier = self.lock_txn_barrier(deadline, cancel).await?;
            if self.settlements.load(Ordering::Acquire) == 0 {
                return Ok(barrier);
            }
        }
    }

    /// Waits behind a transaction manager request holding the barrier, which can
    /// take as long as that request's send and response, within the waiting
    /// request's own bounds.
    pub(crate) async fn read_txn_barrier(
        &self,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&CancelHandle>,
    ) -> TdsResult<OwnedRwLockReadGuard<()>> {
        const WHAT: &str = "waiting for a MARS transaction request to finish";
        if cancel.is_some_and(|c| c.cancel_token.is_cancelled()) {
            return Err(Error::OperationCancelledError(format!(
                "Request cancelled while {WHAT}"
            )));
        }
        if deadline.is_none_or(|at| tokio::time::Instant::now() < at)
            && let Ok(guard) = Arc::clone(&self.txn_barrier).try_read_owned()
        {
            return Ok(guard);
        }
        bounded_wait(
            Arc::clone(&self.txn_barrier).read_owned(),
            deadline,
            cancel,
            WHAT,
        )
        .await
    }

    pub(crate) fn begin_batch_env_mutation(&self) {
        self.shared_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin_batch_mutation();
    }

    /// Publishes the `changed` fields of a finished batch's environment `batch`;
    /// a change whose request overlapped another one also makes the environment
    /// uncertain. `request` is the interval of the request that ran the batch.
    pub(crate) fn commit_batch_env(
        &self,
        request: Option<RequestInterval>,
        changed: EnvFields,
        batch: &NegotiatedSettings,
    ) {
        // Judged and published under the lifecycle lock, so an admission either
        // counts as overlapping this request or sees what it publishes.
        let raced = {
            let _lc = self.lifecycle.lock();
            let raced = self.lifecycle.overlapped(request);
            self.shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .commit_batch_mutation(changed, batch, raced)
        };
        if raced {
            self.clear_query_metadata_cache();
        }
    }

    pub(crate) fn abort_batch_env_mutation(&self) {
        {
            let _lc = self.lifecycle.lock();
            self.shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .abort_batch_mutation();
        }
        self.clear_query_metadata_cache();
    }

    /// A request whose response was abandoned unread may have changed the
    /// environment without the client seeing it.
    pub(crate) fn mark_env_uncertain(&self) {
        {
            let _lc = self.lifecycle.lock();
            let mut env = self
                .shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            env.env_state_uncertain = true;
            env.database_change_count = env.database_change_count.wrapping_add(1);
        }
        self.clear_query_metadata_cache();
    }

    fn clear_query_metadata_cache(&self) {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .query_metadata_cache = QueryMetadataCache::new();
    }

    /// Reads the current physical connection's login-negotiated settings under
    /// their lock without cloning them.
    pub(crate) fn with_negotiated<R>(&self, read: impl FnOnce(&NegotiatedSettings) -> R) -> R {
        read(
            &self
                .negotiated_template
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Returns whether the current physical MARS transport remains encrypted
    /// after login.
    pub(crate) fn is_encrypted(&self) -> bool {
        matches!(
            self.template
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .encryption,
            Some(
                crate::core::NegotiatedEncryptionSetting::Mandatory
                    | crate::core::NegotiatedEncryptionSetting::Strict
            )
        )
    }

    /// Refreshes login-negotiated identity and feature settings in `ns` when
    /// idle MARS recovery replaced the physical connection, then copies the
    /// shared environment fields into `ns`.
    pub(crate) fn sync_negotiated_and_env(&self, ns: &mut NegotiatedSettings) -> u64 {
        {
            let tmpl = self
                .negotiated_template
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if ns.client_connection_id != tmpl.client_connection_id {
                *ns = Self::clone_negotiated_settings(&tmpl);
            }
        }
        self.sync_env_into_settings(ns)
    }

    /// Reads the connection-default environment under its lock without cloning it.
    pub(crate) fn with_env<R>(&self, read: impl FnOnce(&SharedEnvState) -> R) -> R {
        read(
            &self
                .shared_env
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Copies the five connection-default environment fields into `ns`, reusing
    /// its string buffers, and returns the `database_change_count` synced.
    pub(crate) fn sync_env_into_settings(&self, ns: &mut NegotiatedSettings) -> u64 {
        self.with_env(|env| {
            ns.database.clone_from(&env.database);
            ns.language.clone_from(&env.language);
            ns.char_set.clone_from(&env.char_set);
            ns.database_collation = env.database_collation;
            ns.database_change_count = env.database_change_count;
            env.database_change_count
        })
    }

    /// Copies the five connection-default environment fields into `client` only
    /// when `SharedEnvState` has advanced since the client's last sync.
    pub(crate) fn sync_env_into_client(&self, client: &mut TdsClient) {
        let synced = client.mars_synced_env_version();
        let updated = self.with_env(|env| {
            if synced == Some(env.database_change_count) {
                return None;
            }
            let ns = &mut client.negotiated_settings;
            ns.database.clone_from(&env.database);
            ns.language.clone_from(&env.language);
            ns.char_set.clone_from(&env.char_set);
            ns.database_collation = env.database_collation;
            ns.database_change_count = env.database_change_count;
            Some(env.database_change_count)
        });
        if let Some(version) = updated {
            client.set_mars_synced_env_version(Some(version));
        }
    }

    pub(crate) fn template(&self) -> SmpTransportTemplate {
        self.template
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn is_session_recovery_enabled(&self) -> bool {
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session_recovery_negotiated
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn recovery_count(&self) -> u32 {
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recovery_count
    }

    pub(crate) fn contains_prepared_handle(&self, id: StatementId) -> bool {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_handles
            .contains_key(&id)
    }

    pub(crate) fn on_reset_connection_ack(&self) {
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .session_state_table
            .reset();
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_for_reset_or_reconnect();
        self.shared_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restore_login_defaults();
    }

    pub(crate) fn is_env_state_uncertain(&self) -> bool {
        self.shared_env
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .env_state_uncertain
    }

    pub(crate) fn login_context(&self) -> Option<&ClientContext> {
        self.login_context.as_deref()
    }

    /// Looks `key`, a statement in `database`, up in the connection's
    /// `sp_describe_parameter_encryption` cache for the request `request`
    /// describes.
    ///
    /// Bypasses the cache whenever `request` has overlapped another request
    /// (matching [`Self::cache_describe`]): a sibling may already have switched
    /// databases on the server while its final DONE remains unread, leaving the
    /// published environment still reporting `database`.
    pub(crate) fn cached_describe(
        &self,
        request: Option<RequestInterval>,
        database: &str,
        key: &str,
    ) -> CachedDescribe {
        let _lc = self.lifecycle.lock();
        if self.lifecycle.overlapped(request) {
            return CachedDescribe::Bypass;
        }
        let mut prepared = self
            .shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let epoch = self.with_env(|env| {
            env.is_known_in_database(database)
                .then_some(env.database_change_count)
        });
        let Some(epoch) = epoch else {
            return CachedDescribe::Bypass;
        };
        prepared
            .query_metadata_cache
            .get(key)
            .map_or(CachedDescribe::Miss(epoch), CachedDescribe::Hit)
    }

    /// Caches a describe made after a [`CachedDescribe::Miss`] at `epoch` by the
    /// request `request` describes, if it provably ran in the database of its
    /// key: the request overlapped no other one, so the connection's environment
    /// when it started on the server was the one the client last published, and
    /// that has not changed since the lookup.
    ///
    /// The epoch alone is not enough: another request may already have ended on
    /// the server, changing the environment the describe ran in, while its
    /// response is still unread (`docs/protocols/spec-ambiguities.md`,
    /// `MS-TDS 2.2.7.9` under MARS). Every environment event the client sees
    /// advances the epoch, and one that overlapped the describe's request also
    /// clears this cache. Holding `lifecycle` across the overlap check and
    /// `shared_prepared` -> `shared_env` check eliminates any TOCTOU window
    /// with a sibling admission.
    pub(crate) fn cache_describe(
        &self,
        request: Option<RequestInterval>,
        epoch: u64,
        key: String,
        describe: Arc<DescribeParameterEncryptionResult>,
    ) {
        let _lc = self.lifecycle.lock();
        if self.lifecycle.overlapped(request) {
            return;
        }
        let mut prepared = self
            .shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.with_env(|env| env.database_change_count == epoch) {
            prepared.query_metadata_cache.insert(key, describe);
        }
    }

    pub(crate) fn count_describe_round_trip(&self) {
        self.describe_round_trips.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn describe_round_trips(&self) -> u64 {
        self.describe_round_trips.load(Ordering::Relaxed)
    }

    /// The environment is uncertain and outside a transaction, so the next
    /// request admitted alone asks the server for it.
    fn env_awaits_resync(&self) -> bool {
        self.is_env_state_uncertain() && self.current_transaction_descriptor() == 0
    }

    /// Re-synchronizes an uncertain environment for a command starting when no
    /// other request runs (`MS-TDS 2.2.7.9` in `docs/protocols/spec-ambiguities.md`).
    ///
    /// Pass `Some(interval)` at admission (checks `interval.admitted_alone()`),
    /// or `None` for a retained child session starting a subsequent command
    /// (checks `only_this_request_active()` before and under `resync_mutex`).
    /// Inside a transaction the state stays uncertain until a later command,
    /// rather than sending a request outside it. Callers run it within the
    /// `deadline` that bounds their command; a timeout or cancellation leaves
    /// the state uncertain for the next command to settle.
    /// Returns `Ok(Some(database_change_count))` when a probe ran and its
    /// answer was discarded because a concurrent mutator advanced the
    /// environment while the probe was in flight, or `Ok(None)` otherwise.
    pub(crate) fn resync_uncertain_env_if_needed<'a>(
        self: &'a Arc<Self>,
        request: Option<RequestInterval>,
        deadline: Option<tokio::time::Instant>,
        cancel: Option<&'a CancelHandle>,
    ) -> std::pin::Pin<Box<dyn Future<Output = TdsResult<Option<u64>>> + Send + 'a>> {
        Box::pin(async move {
            let alone = match request {
                Some(interval) => interval.admitted_alone(),
                None => self.lifecycle.only_this_request_active(),
            };
            if !alone || !self.env_awaits_resync() {
                return Ok(None);
            }
            let _guard = bounded_wait(
                self.resync_mutex.lock(),
                deadline,
                cancel,
                "waiting for the MARS environment resync",
            )
            .await?;
            if !self.env_awaits_resync()
                || (request.is_none() && !self.lifecycle.only_this_request_active())
            {
                return Ok(None);
            }
            // A batch that changes the environment while the probe runs makes its
            // answer stale, so the answer is published only if none started or ended.
            let epoch = {
                let env = self
                    .shared_env
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                (env.active_env_mutators == 0).then_some(env.database_change_count)
            };
            let timeout = seconds_until(deadline, "resynchronizing the MARS environment")?;
            // Settled like a request's session however the probe ends, dropped
            // future included.
            let mut client = ConnectionSessionClient {
                mars: Arc::clone(self),
                client: Some(self.build_session_client(None)?),
            };
            client.begin_mars_operation();
            // The deadline ends the probe as a command's timeout ends a command: it
            // is cancelled with ATTENTION and its session settled before this
            // returns, so a timed-out command gives back all it holds. The probe's
            // own timeout, whole seconds rounded up, is defensive. Boxed, so every
            // request's command future does not carry the probe's state.
            let probe_cancel = cancel.map_or_else(CancelHandle::new, CancelHandle::child_handle);
            let (res, cut) = {
                let mut probe = Box::pin(async {
                    client
                        .execute_internal_resync(
                            ENV_RESYNC_QUERY.to_string(),
                            ExecuteOptions {
                                timeout,
                                cancel: Some(&probe_cancel),
                                ..Default::default()
                            },
                        )
                        .await?;
                    let collation = client
                        .get_metadata()
                        .get(2)
                        .and_then(ColumnMetadata::get_collation);
                    let row = client.next_row().await?;
                    client.close_query().await?;
                    Ok::<_, Error>(row.map(|row| (row, collation)))
                });
                match deadline {
                    Some(at) => match tokio::time::timeout_at(at, &mut probe).await {
                        Ok(res) => (res, false),
                        Err(_) => {
                            probe_cancel.cancel();
                            (probe.await, true)
                        }
                    },
                    None => (probe.await, false),
                }
            };
            client.end_mars_operation();
            let res = match res {
                Err(Error::OperationCancelledError(_)) if cut => {
                    Err(Error::TimeoutError(TimeoutErrorType::String(
                        "Timed out resynchronizing the MARS environment".into(),
                    )))
                }
                res => res,
            };
            match res {
                Ok(Some((row, collation))) => {
                    let db = match row.first() {
                        Some(ColumnValues::String(s)) => Some(s.to_utf8_string()),
                        _ => None,
                    };
                    let lang = match row.get(1) {
                        Some(ColumnValues::String(s)) => Some(s.to_utf8_string()),
                        _ => None,
                    };
                    let discarded_at = {
                        let mut env = self
                            .shared_env
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if epoch == Some(env.database_change_count) && env.active_env_mutators == 0
                        {
                            if let Some(db) = db {
                                env.database = db;
                            }
                            if let Some(lang) = lang {
                                env.language = lang;
                            }
                            if let Some(collation) = collation {
                                env.database_collation = collation;
                            }
                            env.database_change_count = env.database_change_count.wrapping_add(1);
                            env.env_state_uncertain = false;
                            None
                        } else {
                            Some(env.database_change_count)
                        }
                    };
                    Ok(discarded_at)
                }
                Ok(None) => {
                    self.mark_unrecoverable();
                    Err(Error::ProtocolError(
                        "The MARS environment resync query returned no row".to_string(),
                    ))
                }
                // The core settled its own timeout or cancellation with ATTENTION; a
                // session it could not settle is settled, or the connection retired,
                // by the guard.
                Err(err @ (Error::TimeoutError(_) | Error::OperationCancelledError(_))) => Err(err),
                Err(err) => {
                    self.mark_unrecoverable();
                    Err(err)
                }
            }
        })
    }

    pub(crate) fn process_session_state(&self, token: &SessionStateToken) -> TdsResult<()> {
        self.shared_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .process_session_state(token)
    }

    pub(crate) fn alloc_statement_id(&self) -> StatementId {
        StatementId::from_raw(self.next_statement_id.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn get_prepared_handle(&self, id: StatementId) -> Option<i32> {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_handles
            .get(&id)
            .copied()
    }

    pub(crate) fn insert_prepared_handle(&self, id: StatementId, handle: i32) -> Option<i32> {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_handles
            .insert(id, handle)
    }

    pub(crate) fn remove_prepared_handle(&self, id: StatementId) -> Option<i32> {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_handles
            .remove(&id)
    }

    pub(crate) fn clear_prepared_handles(&self) {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_for_reset_or_reconnect();
    }

    pub(crate) fn get_prepared_param_encryption(
        &self,
        id: StatementId,
    ) -> Option<Arc<DescribeParameterEncryptionResult>> {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_param_encryption
            .get(&id)
            .cloned()
    }

    pub(crate) fn insert_prepared_param_encryption(
        &self,
        id: StatementId,
        meta: Arc<DescribeParameterEncryptionResult>,
    ) {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_param_encryption
            .insert(id, meta);
    }

    pub(crate) fn remove_prepared_param_encryption(
        &self,
        id: StatementId,
    ) -> Option<Arc<DescribeParameterEncryptionResult>> {
        self.shared_prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepared_param_encryption
            .remove(&id)
    }

    /// As [`send_shared_transaction_request`](Self::send_shared_transaction_request),
    /// for callers with nowhere to keep the informational messages: they are
    /// discarded.
    pub(crate) fn execute_shared_transaction_request(
        self: &Arc<Self>,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        owner: &Weak<()>,
    ) -> impl Future<Output = TdsResult<()>> + Send + '_ {
        let sent = self.send_shared_transaction_request(
            transaction_params,
            options,
            owner,
            None,
            false,
            None,
        );
        async move { sent.await.result.map(|_| ()) }
    }

    /// Sends a transaction manager request on a session of its own, serialized
    /// under `txn_barrier`'s write lock. With `unless_active`, nothing is sent
    /// and `false` returned if a transaction is active once the lock is held, so
    /// concurrent callers begin at most one transaction between them.
    ///
    /// `caller_generation` binds the admission to a [`TdsRequest`]'s checkout
    /// generation, as [`admit_request_until`](Self::admit_request_until) does: a BEGIN that
    /// recovers the connection reports the new generation in
    /// [`SharedTransactionOutcome::generation`] so that request alone is rebound,
    /// and a request revoked meanwhile fails as revoked. `None` for callers
    /// without a generation (the primary client and [`MarsHandle`]).
    ///
    /// One deadline, the earlier of the command timeout's and
    /// `operation_deadline`, bounds admission, the wait for settlements, the
    /// lock, the send and the response.
    pub(crate) fn send_shared_transaction_request(
        self: &Arc<Self>,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'_>,
        owner: &Weak<()>,
        caller_generation: Option<u64>,
        unless_active: bool,
        operation_deadline: Option<std::time::Instant>,
    ) -> impl Future<Output = SharedTransactionOutcome> + Send + '_ {
        let allow_recovery = matches!(transaction_params, TransactionManagementType::Begin(_));
        let timeout = options.timeout;
        let cancel = options.cancel.map(|c| c.child_handle());
        let deadline = earliest_deadline(
            command_deadline(timeout),
            operation_deadline.map(tokio::time::Instant::from_std),
        );
        let owner = owner.clone();
        async move {
            let mut info_messages = Vec::new();
            let mut began_transaction = false;
            let mut generation = None;
            let result = async {
                self.check_internal_transaction(&owner)?;
                // Admitted before locking: a reset carrier this request waits for
                // needs the read lock to send, so holding the write lock across
                // admission deadlocks.
                let admitted = self
                    .admit_request_until(
                        caller_generation,
                        allow_recovery,
                        deadline,
                        cancel.as_ref(),
                    )
                    .await?;
                generation = Some(admitted.generation);
                // A bulk copy's claim counts only admitted requests, so a claim
                // taken while this one waited above left it unseen. Checked again
                // now that it is counted, one of the two refuses the other.
                self.check_internal_transaction(&owner)?;
                // Serialize TM transition against concurrent request snapshot-to-EOM dispatches.
                let _txn_write = self
                    .lock_txn_barrier_settled(deadline, cancel.as_ref())
                    .await?;
                let active = self.current_transaction_descriptor() != 0;
                if unless_active && active {
                    return Ok(false);
                }
                let mut client = self.build_admitted_client(&admitted)?;
                let opts = ExecuteOptions {
                    timeout,
                    cancel: cancel.as_ref(),
                    ..Default::default()
                };
                let mut in_flight = TmRequestInFlight {
                    mars: self,
                    armed: true,
                };
                let begin = matches!(transaction_params, TransactionManagementType::Begin(_));
                let (res, send_attempted) =
                    Box::pin(client.execute_transaction_request_mars_direct(
                        transaction_params,
                        opts,
                        deadline.map(tokio::time::Instant::into_std),
                    ))
                    .await;
                let confirmed_or_unsent = match &res {
                    Ok(()) | Err(Error::SqlServerError { .. }) => true,
                    Err(_) if !send_attempted => true,
                    Err(error) => client.take_settled_drain_interruption(error),
                };
                if confirmed_or_unsent {
                    in_flight.armed = false;
                }
                // Judged under the lock, so no other transaction request ran since.
                began_transaction = begin && !active && self.current_transaction_descriptor() != 0;
                info_messages = client.take_info_messages();
                let mut reset_guard = admitted.reset_guard;
                settle_carrier_guard(&mut client, &mut reset_guard);
                let mut token = Some(admitted.token);
                // Drop `in_flight` before releasing `token` or `_txn_write` so
                // an unconfirmed transaction outcome (e.g. a malformed complete
                // EOM response) retires the connection atomically while
                // admission and the transaction barrier are still held.
                drop(in_flight);
                // A server error is read to the end of its response; any other error
                // can leave the session out of step with the server. The response's
                // final DONE can still be followed by the packet that ends its
                // message: settled like a request's, the session keeps its
                // admission until that packet is read, then is cached again.
                if matches!(res, Ok(()) | Err(Error::SqlServerError { .. })) {
                    let settlement = client.smp_settlement();
                    self.checkin_clean_client_or_settle(
                        client,
                        settlement,
                        token.take(),
                        reset_guard.take(),
                    );
                } else {
                    // A session the error left with a request that may still run retires
                    // the connection when it is dropped, which must happen while the
                    // admission still counts it: released first, a failure published
                    // meanwhile could find the connection idle and recover it.
                    drop(client);
                    drop(reset_guard);
                    drop(token);
                }
                res.map(|()| true)
            }
            .await;
            SharedTransactionOutcome {
                result,
                info_messages,
                began_transaction,
                generation,
            }
        }
    }
}

/// What [`MarsConnection::send_shared_transaction_request`] reports.
pub(crate) struct SharedTransactionOutcome {
    pub(crate) result: TdsResult<bool>,
    /// The informational messages the response carried, failed or not: its
    /// session goes back to the cache, so they are the caller's only copy.
    pub(crate) info_messages: Vec<SqlInfoMessage>,
    /// The request began a transaction, even if it then failed: a BEGIN whose
    /// transaction ENVCHANGE arrived before its timeout did.
    pub(crate) began_transaction: bool,
    /// The connection generation the request was admitted at, `None` if it was
    /// not admitted: a BEGIN that recovered the connection was admitted at the
    /// new one.
    pub(crate) generation: Option<u64>,
}

/// Retires the connection when a transaction manager request is dropped or
/// fails with an unconfirmed outcome after it may have reached the server (e.g.
/// a malformed complete-EOM response or unsettled timeout): the server can have
/// changed the connection-wide transaction without the client seeing it.
/// Disarmed only after a confirmed response (`Ok(())`, `SqlServerError`, or a
/// `DONE_ATTN`-settled drain interruption) or a proven-unsent error.
/// Declared after the `txn_barrier` write guard (and dropped before releasing
/// admission tokens), so the connection is retired before the barrier or
/// admission is released.
pub(crate) struct TmRequestInFlight<'a> {
    pub(crate) mars: &'a MarsConnection,
    pub(crate) armed: bool,
}

impl Drop for TmRequestInFlight<'_> {
    fn drop(&mut self) {
        if self.armed {
            warn!(
                "MARS transaction request ended without a confirmed outcome; retiring physical connection"
            );
            self.mars.mark_unrecoverable();
        }
    }
}

/// One bulk-copy batch's claim on a MARS connection for its internal
/// transaction (see [`MarsConnection::claim_internal_transaction`]). The
/// transaction is connection-wide, so once the batch may have begun it the claim
/// ends only with it: dropped while the connection still tracks an open
/// transaction (the bulk copy's future dropped, or an error left it open), it
/// retires the connection rather than let other sessions' requests run inside a
/// transaction no one will finish. A `BEGIN` dropped before its response was
/// read retires the connection through [`TmRequestInFlight`].
pub(crate) struct InternalTransactionClaim {
    mars: Arc<MarsConnection>,
    _claim: Arc<()>,
    armed: bool,
}

impl InternalTransactionClaim {
    pub(crate) fn new(mars: Arc<MarsConnection>, claim: Arc<()>) -> Self {
        Self {
            mars,
            _claim: claim,
            armed: false,
        }
    }

    /// Called before the batch's `BEGIN` is sent. The claim keeps every other
    /// session out, so a transaction open from here on is the batch's.
    pub(crate) fn arm(&mut self) {
        self.armed = true;
    }
}

impl Drop for InternalTransactionClaim {
    fn drop(&mut self) {
        if self.armed && self.mars.current_transaction_descriptor() != 0 {
            warn!(
                "A bulk copy's internal transaction may still be open on a MARS connection; retiring physical connection"
            );
            self.mars.mark_unrecoverable();
        }
    }
}

/// A session client the connection runs a request of its own on (the
/// environment resync's probe). However that request ends, its session is
/// settled like a dropped request's; if its future is dropped first, this
/// runs while the admission it borrowed is still held (the awaited future is
/// dropped before the awaiting one's locals), so the settlement's own admission
/// keeps the connection counted as busy throughout.
struct ConnectionSessionClient {
    mars: Arc<MarsConnection>,
    client: Option<Box<TdsClient>>,
}

impl std::ops::Deref for ConnectionSessionClient {
    type Target = TdsClient;

    fn deref(&self) -> &TdsClient {
        self.client
            .as_deref()
            .expect("the client is only taken in Drop")
    }
}

impl std::ops::DerefMut for ConnectionSessionClient {
    fn deref_mut(&mut self) -> &mut TdsClient {
        self.client
            .as_deref_mut()
            .expect("the client is only taken in Drop")
    }
}

impl Drop for ConnectionSessionClient {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            self.mars.settle_dropped_session(client, None, None);
        }
    }
}

/// Cheaply cloneable handle to a live MARS connection, enabling low-level
/// consumers (such as `mssql-odbc`'s `ConnectionWire`) to check out
/// [`MarsSessionLease`] instances without holding any parent connection mutex
/// across async admission or I/O.
#[derive(Clone, Debug)]
pub struct MarsHandle {
    mars: Arc<MarsConnection>,
}

impl MarsHandle {
    pub(crate) fn new(mars: Arc<MarsConnection>) -> Self {
        Self { mars }
    }

    /// Non-blocking fast-path session checkout for the steady-state `Live` /
    /// `Idle` / `Armed` path.
    ///
    /// Returns:
    /// - `Ok(Some(lease))` when a session was checked out synchronously without I/O.
    /// - `Ok(None)` when async admission is required (`ResetPhase::InFlight` wait,
    ///   `BrokenIdle` session recovery, or `env_state_uncertain` re-sync).
    /// - `Err(_)` when the connection is dead/broken or cannot open a session.
    pub fn try_acquire_session_now(&self) -> TdsResult<Option<MarsSessionLease>> {
        let admitted = {
            let mut lc = self.mars.lifecycle.lock();
            match &mut *lc {
                ConnectionLifecycleState::Live {
                    active_requests,
                    reset,
                    generation,
                } => {
                    // Admitted alone, this lease would have to resync first, or
                    // first read what arrived since the last streamed response.
                    if *active_requests == 0
                        && (self.mars.env_awaits_resync() || self.mars.is_mux_catching_up())
                    {
                        return Ok(None);
                    }
                    match self.mars.admit_live(active_requests, reset, *generation) {
                        Some(op) => op,
                        None => return Ok(None),
                    }
                }
                ConnectionLifecycleState::BrokenIdle { .. }
                | ConnectionLifecycleState::Recovering { .. } => return Ok(None),
                ConnectionLifecycleState::BrokenUnrecoverable => {
                    return Err(Error::ConnectionClosed(
                        "MARS connection is closed or broken".to_string(),
                    ));
                }
            }
        };
        self.lease(admitted).map(Some)
    }

    /// Full async session checkout (handles `ResetPhase::InFlight` wait,
    /// `BrokenIdle` idle session recovery, and `env_state_uncertain` resync).
    ///
    /// `timeout_sec` and `cancel_handle` bound the checkout. A lease runs many
    /// commands, so the checkout's time is not charged to any of them: a caller
    /// whose budget covers it starts its clock before this call.
    pub async fn acquire_session(
        &self,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<MarsSessionLease> {
        let deadline = command_deadline(timeout_sec);
        let admitted =
            Box::pin(
                self.mars
                    .admit_request_until(None, allow_recovery, deadline, cancel_handle),
            )
            .await?;
        let discarded_at = if self.mars.is_env_state_uncertain() {
            self.mars
                .resync_uncertain_env_if_needed(
                    Some(admitted.token.interval()),
                    deadline,
                    cancel_handle,
                )
                .await?
        } else {
            None
        };
        let mut lease = self.lease(admitted)?;
        if discarded_at.is_some() {
            lease.set_mars_skip_resync_at_env_version(discarded_at);
        }
        Ok(lease)
    }

    fn lease(&self, admitted: AdmittedMarsOp) -> TdsResult<MarsSessionLease> {
        let mut client = self.mars.build_admitted_client(&admitted)?;
        client.install_mars_lease(admitted.token, admitted.reset_guard, admitted.generation);
        Ok(MarsSessionLease {
            client: Some(client),
        })
    }

    /// Executes a shared transaction manager request (`BEGIN`/`COMMIT`/`ROLLBACK`/`SAVE`)
    /// serialized under `txn_barrier` over a cached SMP session without requiring
    /// sibling statements to close their cursors.
    pub async fn execute_shared_transaction_request<'a>(
        &self,
        transaction_params: TransactionManagementType,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<()> {
        Box::pin(self.mars.execute_shared_transaction_request(
            transaction_params,
            options,
            &Weak::new(),
        ))
        .await
    }

    /// Returns `true` if the underlying physical MARS connection is known dead.
    pub fn is_dead(&self) -> bool {
        self.mars.is_dead()
    }
}

/// An owned, checked-out `[MC-SMP]` logical session exposing [`TdsClient`] directly
/// via [`std::ops::Deref`] / [`std::ops::DerefMut`].
///
/// Designed for low-level drivers (like `mssql-odbc`) that drive the full
/// `TdsClient` pull-cursor, DAE, and prepared-statement surface directly through
/// a lease. Dropping a dirty lease settles its session like a dropped
/// [`TdsRequest`].
#[derive(Debug)]
pub struct MarsSessionLease {
    client: Option<Box<TdsClient>>,
}

impl MarsSessionLease {
    /// Synchronizes post-token reset acknowledgement and batch-local env changes.
    #[inline]
    pub fn sync_post_token_state(&mut self) {
        if let Some(client) = self.client.as_deref_mut() {
            client.sync_mars_lease_post_token_state();
        }
    }

    /// Returns `true` if this lease's checkout generation still matches its
    /// own physical MARS connection. It says nothing about whether a consumer
    /// has since replaced that connection; use [`Self::is_from`] for that.
    pub fn is_generation_current(&self) -> bool {
        self.client
            .as_deref()
            .is_some_and(TdsClient::mars_lease_is_generation_current)
    }

    /// Returns `true` if this lease was issued by the physical connection
    /// behind `handle`. A consumer that waits for admission without holding its
    /// own lock must check this before adopting the lease, since the connection
    /// it waited on may have been replaced meanwhile.
    pub fn is_from(&self, handle: &MarsHandle) -> bool {
        self.client
            .as_deref()
            .is_some_and(|client| client.mars_lease_is_from(&handle.mars))
    }

    /// Cleanly releases this session, returning its reset session client to the
    /// 10-session cache when clean, or settling via dirty-drop otherwise.
    pub fn release(mut self) {
        self.sync_post_token_state();
        drop(self);
    }
}

impl std::ops::Deref for MarsSessionLease {
    type Target = TdsClient;

    #[inline]
    fn deref(&self) -> &Self::Target {
        // Invariant: `self.client` is only taken in `Drop`.
        self.client
            .as_deref()
            .expect("MarsSessionLease client is always present until Drop")
    }
}

impl std::ops::DerefMut for MarsSessionLease {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // Invariant: `self.client` is only taken in `Drop`.
        self.client
            .as_deref_mut()
            .expect("MarsSessionLease client is always present until Drop")
    }
}

impl Drop for MarsSessionLease {
    #[inline]
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            drop_mars_session_lease(client);
        }
    }
}

#[inline(never)]
fn drop_mars_session_lease(mut client: Box<TdsClient>) {
    if let Some((mars, token, guard)) = client.take_mars_lease_parts() {
        mars.settle_dropped_session(client, token, guard);
    }
}

/// A request handle on one `[MC-SMP]` session of a MARS connection.
///
/// A handle dropped before its response is settled hands its session to a
/// bounded background settlement, which caches it again, or closes it once the
/// server has finished the request. A request that ran inside or changed the
/// shared transaction retires the connection, and so does a session that cannot
/// be settled: closing one whose request may still run would leave the server
/// session in the kill state (spec-ambiguities.md, MC-SMP 3.1.4.4).
#[derive(Debug)]
pub struct TdsRequest {
    mars: Arc<MarsConnection>,
    checkout_generation: u64,
    inner: Option<Box<TdsClient>>,
    active_token: Option<ActiveRequestToken>,
    reset_guard: Option<ResetCarrierGuard>,
    empty_metadata: Vec<ColumnMetadata>,
    /// The last response's results once its session went back to the cache;
    /// boxed only when there is something to keep.
    outputs: Option<Box<RequestOutputs>>,
    /// A call was dropped mid-operation and its session settled then; the next
    /// call reports it as it would an interrupted session it found.
    interrupted: bool,
    /// Whether the last automatically released session finished with its
    /// current result set read to end, preserving `complete_current_result()`
    /// parity with [`TdsClient`] after `inner` returns to the cache.
    current_result_completed: bool,
}

/// One public call on a [`TdsRequest`], which gives the request's session back
/// when the call returns, however it returns, as
/// [`PrimaryCall`](crate::connection::tds_client::PrimaryCall) does for a primary
/// client: through the release where its response ended, on an error exit too,
/// or by settling it at once when the call's future is dropped mid-operation.
struct RequestCall<'a>(&'a mut TdsRequest);

impl std::ops::Deref for RequestCall<'_> {
    type Target = TdsRequest;

    fn deref(&self) -> &TdsRequest {
        self.0
    }
}

impl std::ops::DerefMut for RequestCall<'_> {
    fn deref_mut(&mut self) -> &mut TdsRequest {
        self.0
    }
}

impl Drop for RequestCall<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.0.inner.as_deref_mut() {
            client.set_mars_in_request_command(false);
        }
        // While unwinding the request's state may be mid-change; its own drop
        // settles the session then.
        if std::thread::panicking() {
            return;
        }
        if self.0.settle_interrupted() {
            self.0.interrupted = true;
        } else {
            self.0.release_session_if_clean();
        }
    }
}

/// What a finished response leaves for its request to read: it describes the
/// request, not the session the request borrowed for it.
#[derive(Debug)]
struct RequestOutputs {
    return_values: Vec<ReturnValue>,
    return_status: Option<i32>,
    info_messages: Vec<SqlInfoMessage>,
    last_rows_affected: i64,
    dml_result_counts: Vec<i64>,
    code_page_conversion_loss: bool,
    /// The last result set's metadata and classification, readable after the
    /// response ended as on a client.
    description: Option<ResultSetDescription>,
}

impl RequestOutputs {
    fn empty() -> Self {
        Self {
            return_values: Vec::new(),
            return_status: None,
            info_messages: Vec::new(),
            last_rows_affected: -1,
            dml_result_counts: Vec::new(),
            code_page_conversion_loss: false,
            description: None,
        }
    }

    /// Moves a finished response's results out of its session client; `None`
    /// when it left nothing to report.
    fn take_from(client: &mut TdsClient) -> Option<Box<Self>> {
        let outputs = Self {
            return_values: client.take_return_values(),
            return_status: client.get_return_status(),
            info_messages: client.take_info_messages(),
            last_rows_affected: client.last_rows_affected(),
            dml_result_counts: client.take_dml_result_counts(),
            code_page_conversion_loss: client.take_code_page_conversion_loss(),
            description: client.take_result_set_description(),
        };
        let empty = outputs.return_values.is_empty()
            && outputs.return_status.is_none()
            && outputs.info_messages.is_empty()
            && outputs.last_rows_affected == -1
            && outputs.dml_result_counts.is_empty()
            && !outputs.code_page_conversion_loss
            && outputs.description.is_none();
        (!empty).then(|| Box::new(outputs))
    }

    /// Clears saved data-classification metadata while retaining column
    /// metadata, matching `TdsClient::advance_impl` / `reset_statement_walk_state`
    /// after a batch has already ended.
    fn clear_classification(&mut self) {
        if let Some(description) = self.description.as_mut() {
            description.clear_classification();
        }
    }

    /// Mirrors `TdsClient::normalize_after_attention` on detached outputs:
    /// clears result metadata, counts, and return values while preserving
    /// `info_messages` and `code_page_conversion_loss`.
    fn normalize_after_attention(&mut self) {
        self.description = None;
        self.last_rows_affected = -1;
        self.dml_result_counts.clear();
        self.return_values.clear();
        self.return_status = None;
    }
}

impl TdsRequest {
    pub(crate) fn new(mars: Arc<MarsConnection>, checkout_generation: u64) -> Self {
        Self {
            mars,
            checkout_generation,
            inner: None,
            active_token: None,
            reset_guard: None,
            empty_metadata: Vec::new(),
            outputs: None,
            interrupted: false,
            current_result_completed: false,
        }
    }

    /// Starts a public call that gives the session back when it returns (see
    /// [`RequestCall`]).
    fn call(&mut self) -> RequestCall<'_> {
        RequestCall(self)
    }

    /// Returns the connection checkout generation this handle is bound to.
    pub fn checkout_generation(&self) -> u64 {
        self.checkout_generation
    }

    /// Whether this request can still run a command: its connection is not
    /// closed or broken for good, and no reset, recycle or other request's
    /// recovery has revoked it since its checkout. A connection that broke while
    /// idle still counts, as this request's next command recovers it.
    ///
    /// It reads the published generation without a lock, so a binding can ask
    /// before each command and renew only a revoked request. A request revoked
    /// after the answer fails its command as revoked.
    pub fn is_generation_current(&self) -> bool {
        let current = self.mars.current_generation();
        current != 0 && current == self.checkout_generation
    }

    fn verify_generation(&self) -> TdsResult<()> {
        let current = self.mars.current_generation();
        if current == 0 {
            return Err(Error::ConnectionClosed(
                "MARS connection is closed or broken".to_string(),
            ));
        }
        if self.checkout_generation != current {
            return Err(Error::UsageError(
                "MARS request handle was revoked after connection reset, recycle, or reconnect"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Releases this request's session once its command's response ended: back to
    /// the 10-session cache when clean/tail/ended, or through
    /// `settle_dropped_session` (preserving diagnostics/outputs) when a terminal
    /// or non-reusable settlement (`Close`, `Discard`, `Withdrawal`, `Attention`,
    /// `Unsettleable`) or a known-dead transport leaves no usable open work.
    fn release_session_if_clean(&mut self) {
        let Some((settlement, open, dead)) = self.inner.as_ref().and_then(|c| {
            if c.mars_operation_interrupted() {
                return None;
            }
            let open = c.has_open_batch() || c.has_active_streamed_write();
            let dead = c.transport.connection_known_dead();
            if open && !dead {
                return None;
            }
            Some((c.smp_settlement(), open, dead))
        }) else {
            return;
        };
        let clean = !open
            && !dead
            && matches!(
                settlement,
                SmpSettlement::Clean | SmpSettlement::Tail | SmpSettlement::Ended
            );
        if clean {
            self.settle_reset_guard();
            if let Some(mut client) = self.inner.take() {
                client.commit_mars_batch_env_if_dirty();
                self.current_result_completed = client.current_result_set_has_been_read_till_end;
                self.outputs = RequestOutputs::take_from(&mut client);
                self.mars.checkin_clean_client_or_settle(
                    client,
                    settlement,
                    self.active_token.take(),
                    self.reset_guard.take(),
                );
            }
        } else if let Some(mut client) = self.inner.take() {
            if dead && open {
                client.clear_dead_open_state();
            }
            self.current_result_completed = client.current_result_set_has_been_read_till_end;
            self.outputs = RequestOutputs::take_from(&mut client);
            self.mars.settle_dropped_session(
                client,
                self.active_token.take(),
                self.reset_guard.take(),
            );
        }
        self.reset_guard = None;
        self.active_token = None;
    }

    /// Applies the reset outcome the session client recorded to this request's
    /// carrier guard.
    fn settle_reset_guard(&mut self) {
        if let Some(client) = self.inner.as_deref_mut() {
            settle_carrier_guard(client, &mut self.reset_guard);
        }
    }

    /// Whether an operation whose future was dropped was interrupted, retiring the
    /// session it left behind; reported once.
    fn discard_interrupted(&mut self) -> bool {
        std::mem::take(&mut self.interrupted) || self.settle_interrupted()
    }

    /// Retires the session an operation whose future was dropped left behind:
    /// its parser and send state went with that future.
    fn settle_interrupted(&mut self) -> bool {
        if !self
            .inner
            .as_ref()
            .is_some_and(|client| client.mars_operation_interrupted())
        {
            return false;
        }
        if let Some(client) = self.inner.take() {
            self.current_result_completed = false;
            self.mars.settle_dropped_session(
                client,
                self.active_token.take(),
                self.reset_guard.take(),
            );
        }
        true
    }

    /// The attached session client for a call that continues the current
    /// response, which an interrupted operation has discarded.
    fn client_for_read(&mut self) -> TdsResult<Option<&mut TdsClient>> {
        self.verify_generation()?;
        if self.discard_interrupted() {
            return Err(Error::UsageError(
                "An earlier operation on this MARS request was interrupted before it returned; \
                 its results were discarded"
                    .to_string(),
            ));
        }
        Ok(self.inner.as_deref_mut())
    }

    /// Admits a new command on this `TdsRequest`, checking out a cached SMP
    /// session if none is currently attached.
    async fn prepare_for_command(
        &mut self,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
        for_request_wrapper: bool,
    ) -> TdsResult<&mut TdsClient> {
        self.discard_interrupted();
        if let Some(ref client) = self.inner
            && !client.transport.connection_known_dead()
            && (client.has_open_batch() || client.has_active_streamed_write())
        {
            return Err(Error::UsageError(
                crate::connection::execution_context::ALREADY_EXECUTING_ERROR.to_string(),
            ));
        }
        self.release_session_if_clean();
        if let Some(client) = self.inner.take() {
            // The last command left its session unfinished (its response was cut
            // short by an error, say): settled like a dropped request's, since
            // replacing it would close a session whose request may still run.
            self.mars.settle_dropped_session(
                client,
                self.active_token.take(),
                self.reset_guard.take(),
            );
        }
        // A new command's results replace the last one's, as on `TdsClient`.
        self.outputs = None;
        self.current_result_completed = false;
        let started = std::time::Instant::now();
        let deadline = command_deadline(timeout_sec);

        let admitted = self
            .mars
            .admit_request_until(
                Some(self.checkout_generation),
                allow_recovery,
                deadline,
                cancel_handle,
            )
            .await?;
        self.checkout_generation = admitted.generation;
        // Under this request's admission, so no reset can be armed beneath the probe.
        let discarded_at = self
            .mars
            .resync_uncertain_env_if_needed(
                Some(admitted.token.interval()),
                deadline,
                cancel_handle,
            )
            .await?;

        let mut client = self.mars.build_admitted_client(&admitted)?;
        if for_request_wrapper {
            client.set_mars_in_request_command(true);
        } else {
            client.set_mars_skip_resync_at_env_version(discarded_at);
        }
        client.charge_mars_admission(started.elapsed());
        self.active_token = Some(admitted.token);
        self.reset_guard = admitted.reset_guard;
        self.inner = Some(client);
        Ok(self.inner.as_deref_mut().expect("just inserted"))
    }

    /// [`Self::prepare_for_command`] for `TdsRequest` command wrappers whose
    /// `RequestCall` guard clears `in_request_command` on every exit so the
    /// immediate inner `TdsClient::check_connection` does not fire a second
    /// `ENV_RESYNC_QUERY` after admission already ran.
    async fn prepare_for_request_command(
        &mut self,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<&mut TdsClient> {
        self.prepare_for_command(allow_recovery, timeout_sec, cancel_handle, true)
            .await
    }

    fn sync_post_token_state(&mut self) {
        self.settle_reset_guard();
        if let Some(client) = self.inner.as_mut()
            && !client.has_open_batch()
            && !client.has_active_streamed_write()
        {
            client.commit_mars_batch_env_if_dirty();
        }
    }

    /// Executes a SQL batch on this MARS request handle.
    pub async fn execute<'a>(
        &mut self,
        sql_command: String,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client.execute(sql_command, opts).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Executes a parameterized `sp_executesql` RPC on this MARS request handle.
    pub async fn execute_sp_executesql<'a>(
        &mut self,
        sql_command: String,
        parameters: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client
            .execute_sp_executesql(sql_command, parameters, opts)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Executes a stored procedure RPC on this MARS request handle.
    pub async fn execute_stored_procedure<'a>(
        &mut self,
        proc_name: String,
        positional_params: Option<Vec<RpcParameter>>,
        named_params: Option<Vec<RpcParameter>>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client
            .execute_stored_procedure(proc_name, positional_params, named_params, opts)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Executes a managed prepared statement on this MARS request handle.
    ///
    /// Prepared statement IDs and server handles are shared across all MARS
    /// sessions on the same connection.
    pub async fn execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        parameters: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StatementResult> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client
            .execute_prepared(statement, parameters, orphaned, opts)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Releases a managed prepared statement handle on this MARS connection.
    pub async fn unprepare<'a>(
        &mut self,
        statement_id: StatementId,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client.unprepare(statement_id, opts).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Begins an incremental (data-at-execution) streamed `sp_executesql` RPC on
    /// this MARS request handle.
    pub async fn begin_sp_executesql<'a>(
        &mut self,
        sql_command: String,
        parameters: Vec<RpcParameter>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let opts = options.into();
        let timeout = opts.timeout;
        let client = this
            .prepare_for_request_command(true, timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client
            .begin_sp_executesql(sql_command, parameters, opts)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Begins a streamed execution of a managed prepared statement.
    ///
    /// Pass the same statement and orphan slot to each prepared parameter end.
    pub async fn begin_execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        parameters: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let opts = options.into();
        let client = this
            .prepare_for_request_command(true, opts.timeout, opts.cancel)
            .await?;
        client.begin_mars_operation();
        let res = client
            .begin_execute_prepared(statement, parameters, orphaned, opts)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Writes a chunk for the currently open streamed parameter on this MARS request.
    pub async fn write_streamed_chunk(&mut self, bytes: &[u8]) -> TdsResult<()> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.write_streamed_chunk(bytes).await;
        client.end_mars_operation();
        // RequestCall::drop also settles a terminal session on return.
        this.sync_post_token_state();
        res
    }

    /// Marks the currently open streamed parameter as SQL NULL.
    pub fn write_streamed_null(&mut self) -> TdsResult<()> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        let res = client.write_streamed_null();
        this.sync_post_token_state();
        res
    }

    /// Writes consecutive cells to the currently streamed table parameter.
    pub async fn write_streamed_tvp_cells(&mut self, cells: &[SqlType]) -> TdsResult<()> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.write_streamed_tvp_cells(cells).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Begins an incrementally streamed cell in the current table parameter.
    pub async fn begin_streamed_tvp_cell(&mut self) -> TdsResult<()> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.begin_streamed_tvp_cell().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Finishes an incrementally streamed table parameter cell.
    pub async fn end_streamed_tvp_cell(&mut self) -> TdsResult<()> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.end_streamed_tvp_cell().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Finishes the currently open streamed parameter on this MARS request.
    pub async fn end_streamed_param(&mut self) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.end_streamed_param().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Supplies a deferred value in an open streamed RPC.
    pub async fn end_streamed_param_with_deferred_value(
        &mut self,
        value: RpcParameter,
    ) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.end_streamed_param_with_deferred_value(value).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Finishes a streamed parameter of a prepared execution.
    pub async fn end_execute_prepared_param(
        &mut self,
        statement: &mut PreparedStatement,
        orphaned: &mut Option<StatementId>,
    ) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client.end_execute_prepared_param(statement, orphaned).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Supplies a deferred value in an open prepared streamed RPC.
    pub async fn end_execute_prepared_param_with_deferred_value(
        &mut self,
        statement: &mut PreparedStatement,
        orphaned: &mut Option<StatementId>,
        value: RpcParameter,
    ) -> TdsResult<StreamedParamStatus> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No streamed parameter write is active on this MARS request".into())
        })?;
        client.begin_mars_operation();
        let res = client
            .end_execute_prepared_param_with_deferred_value(statement, orphaned, value)
            .await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Cancels an in-progress streamed parameter write on this MARS request.
    pub async fn cancel_streamed_write(&mut self) -> TdsResult<()> {
        let mut this = self.call();
        this.verify_generation()?;
        if this.discard_interrupted() {
            return Ok(());
        }
        if let Some(client) = this.inner.as_deref_mut() {
            client.begin_mars_operation();
            client.cancel_streamed_write().await;
            client.end_mars_operation();
            this.sync_post_token_state();
        }
        Ok(())
    }

    /// Returns `true` if a command or streamed write is active on this request.
    pub fn command_is_busy(&self) -> bool {
        self.inner.as_ref().is_some_and(|c| c.command_is_busy())
    }

    /// Returns `true` if positioned on a row-returning result set.
    pub fn on_rows(&self) -> bool {
        match &self.inner {
            Some(client) => client.on_rows(),
            None => self
                .outputs
                .as_ref()
                .is_some_and(|outputs| outputs.description.is_some()),
        }
    }

    /// Drains the remainder of the current result set.
    pub async fn complete_current_result(&mut self) -> TdsResult<bool> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(this.current_result_completed);
        };
        client.begin_mars_operation();
        let res = client.complete_current_result().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Completes a failed statement under `BatchErrorMode::Continue`.
    pub async fn complete_failed_statement(&mut self) -> TdsResult<bool> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(false);
        };
        client.begin_mars_operation();
        let res = client.complete_failed_statement().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Returns the stored-procedure `RETURNSTATUS` captured on this request.
    pub fn get_return_status(&self) -> Option<i32> {
        match &self.inner {
            Some(client) => client.get_return_status(),
            None => self
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.return_status),
        }
    }

    /// Returns informational messages captured on this request.
    pub fn info_messages(&self) -> &[crate::error::SqlInfoMessage] {
        match &self.inner {
            Some(client) => client.info_messages(),
            None => self
                .outputs
                .as_ref()
                .map_or(&[], |outputs| &outputs.info_messages),
        }
    }

    /// Abandons the current query on this request via per-SID `ATTENTION`.
    pub async fn abandon_query(&mut self, timeout_secs: u32) -> TdsResult<()> {
        let mut this = self.call();
        this.verify_generation()?;
        if this.discard_interrupted() {
            return Ok(());
        }
        if let Some(client) = this.inner.as_deref_mut() {
            client.begin_mars_operation();
            let res = client.abandon_query(timeout_secs).await;
            client.end_mars_operation();
            this.sync_post_token_state();
            res
        } else {
            if let Some(outputs) = this.outputs.as_deref_mut() {
                outputs.clear_classification();
            }
            Ok(())
        }
    }

    /// Acquires a mutable [`TdsClient`] session bound to this MARS request for
    /// advanced protocol operations (e.g. `BulkCopy::new`, cursor RPCs, or ODBC
    /// statement execution) while enforcing checkout generation and admission.
    ///
    /// The session stays with this request after those operations end, until its
    /// next call ([`close_query`](Self::close_query) gives it back) or its drop.
    pub async fn acquire_session_mut(
        &mut self,
        allow_recovery: bool,
        timeout_sec: Option<u32>,
        cancel_handle: Option<&CancelHandle>,
    ) -> TdsResult<&mut TdsClient> {
        if self.inner.is_some()
            && !self.discard_interrupted()
            && !self
                .inner
                .as_ref()
                .is_some_and(|c| c.transport.connection_known_dead())
        {
            self.verify_generation()?;
            return Ok(self.inner.as_deref_mut().expect("checked Some"));
        }
        self.prepare_for_command(allow_recovery, timeout_sec, cancel_handle, false)
            .await
    }

    /// Opens a [`BulkCopy`] operation running on this MARS request handle so bulk
    /// loads can run concurrently with open `SELECT` requests on the same connection.
    ///
    /// Admission has no deadline here, because the bulk copy's timeout is set
    /// afterwards. To bound it, admit with
    /// [`acquire_session_mut`](Self::acquire_session_mut) and pass the client to
    /// [`BulkCopy::new`]; to count it in the copy's timeout, start that timeout
    /// with [`BulkCopy::start_timeout_at`] at an instant before the admission. As
    /// there, the session stays with this request after the bulk copy, until its
    /// next call or its drop.
    pub async fn bulk_copy<'a>(
        &'a mut self,
        table_name: impl Into<String>,
    ) -> TdsResult<BulkCopy<'a>> {
        let client = self.acquire_session_mut(true, None, None).await?;
        Ok(BulkCopy::new(client, table_name))
    }

    /// Advances to the next navigable result boundary in the current batch.
    pub async fn advance(&mut self) -> TdsResult<StatementResult> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            if let Some(outputs) = this.outputs.as_deref_mut() {
                outputs.clear_classification();
            }
            return Ok(StatementResult::End);
        };
        client.begin_mars_operation();
        let res = client.advance().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Advances directly to the next row-returning result set.
    pub async fn advance_to_rows(&mut self) -> TdsResult<bool> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            if let Some(outputs) = this.outputs.as_deref_mut() {
                outputs.clear_classification();
            }
            return Ok(false);
        };
        client.begin_mars_operation();
        let res = client.advance_to_rows().await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Decodes the next row directly into `writer`.
    pub async fn next_row_into<W>(&mut self, writer: &mut W) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(false);
        };
        client.begin_mars_operation();
        let res = client.next_row_into(writer).await;
        client.end_mars_operation();
        res
    }

    /// Non-blocking attempt to decode the next row from transport-buffered bytes.
    pub fn try_next_buffered_row_into<W>(&mut self, writer: &mut W) -> TdsResult<BufferedRowPoll>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(BufferedRowPoll::Exhausted);
        };
        client.try_next_buffered_row_into(writer)
    }

    /// Finishes a partially decoded buffered row into `writer`.
    pub async fn finish_row_into<W>(&mut self, writer: &mut W) -> TdsResult<()>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut this = self.call();
        let client = this
            .client_for_read()?
            .ok_or_else(|| Error::UsageError("No active row on this MARS request".to_string()))?;
        client.begin_mars_operation();
        let res = client.finish_row_into(writer).await;
        client.end_mars_operation();
        res
    }

    /// Positions the pull cursor on the next row.
    pub async fn next_row_cursor(&mut self) -> TdsResult<bool> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(false);
        };
        client.begin_mars_operation();
        let res = client.next_row_cursor().await;
        client.end_mars_operation();
        res
    }

    /// Non-blocking pull-cursor positioning attempt from buffered bytes.
    pub fn try_next_row_cursor(&mut self) -> TdsResult<CursorPoll<bool>> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(CursorPoll::Ready(false));
        };
        client.try_next_row_cursor()
    }

    /// Reads column `target` from the positioned pull-cursor row.
    pub async fn read_row_column(&mut self, target: usize) -> TdsResult<CursorColumn> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(CursorColumn::RowEnded);
        };
        client.begin_mars_operation();
        let res = client.read_row_column(target).await;
        client.end_mars_operation();
        res
    }

    /// Reads the next chunk of an active PLP column stream.
    pub async fn read_active_plp_chunk(&mut self, out: &mut [u8]) -> TdsResult<PlpChunk> {
        let mut this = self.call();
        let client = this.client_for_read()?.ok_or_else(|| {
            Error::UsageError("No active PLP stream on this MARS request".to_string())
        })?;
        client.begin_mars_operation();
        let res = client.read_active_plp_chunk(out).await;
        client.end_mars_operation();
        res
    }

    /// Drains any remaining results on this MARS request and returns its clean
    /// SMP session to the connection's 10-session cache.
    pub async fn close_query(&mut self) -> TdsResult<()> {
        let mut this = self.call();
        if this.discard_interrupted() {
            return Ok(());
        }
        if let Some(client) = this.inner.as_deref_mut() {
            client.begin_mars_operation();
            let res = client.close_query().await;
            client.end_mars_operation();
            this.sync_post_token_state();
            res
        } else {
            if let Some(outputs) = this.outputs.as_deref_mut() {
                outputs.clear_classification();
            }
            Ok(())
        }
    }

    /// Sends TDS `ATTENTION` on this MARS request's SID only and drains to `DONE_ATTN`.
    pub async fn send_attention_with_timeout(&mut self, timeout: Duration) -> TdsResult<bool> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            if let Some(outputs) = this.outputs.as_deref_mut() {
                outputs.normalize_after_attention();
            }
            this.current_result_completed = true;
            return Ok(true);
        };
        client.begin_mars_operation();
        let res = client.send_attention_with_timeout(timeout).await;
        client.end_mars_operation();
        this.sync_post_token_state();
        res
    }

    /// Drains any remaining results and closes this request handle, returning its
    /// SMP session to the 10-session cache.
    pub async fn close(mut self) -> TdsResult<()> {
        self.close_query().await
    }

    /// Rows affected by the most recent statement on this request.
    pub fn last_rows_affected(&self) -> i64 {
        match &self.inner {
            Some(client) => client.last_rows_affected(),
            None => self
                .outputs
                .as_ref()
                .map_or(-1, |outputs| outputs.last_rows_affected),
        }
    }

    /// Drains per-statement affected-row counts captured on this request.
    pub fn take_dml_result_counts(&mut self) -> Vec<i64> {
        match &mut self.inner {
            Some(client) => client.take_dml_result_counts(),
            None => self.outputs.as_mut().map_or_else(Vec::new, |outputs| {
                std::mem::take(&mut outputs.dml_result_counts)
            }),
        }
    }

    /// Drains informational messages (`PRINT` / low-severity `RAISERROR`) captured on this request.
    pub fn take_info_messages(&mut self) -> Vec<SqlInfoMessage> {
        match &mut self.inner {
            Some(client) => client.take_info_messages(),
            None => self.outputs.as_mut().map_or_else(Vec::new, |outputs| {
                std::mem::take(&mut outputs.info_messages)
            }),
        }
    }

    /// Returns output/return parameter values captured on this request.
    pub fn get_return_values(&self) -> Vec<ReturnValue> {
        match &self.inner {
            Some(client) => client.get_return_values(),
            None => self
                .outputs
                .as_ref()
                .map_or_else(Vec::new, |outputs| outputs.return_values.clone()),
        }
    }

    /// Returns the database active for this request (batch-local while open, or connection default).
    pub fn database(&self) -> String {
        if let Some(ref c) = self.inner {
            c.database().to_string()
        } else {
            self.mars.with_env(|env| env.database.clone())
        }
    }

    /// Returns the language active for this request (batch-local while open, or connection default).
    pub fn language(&self) -> String {
        if let Some(ref c) = self.inner {
            c.language().to_string()
        } else {
            self.mars.with_env(|env| env.language.clone())
        }
    }

    /// Returns the character set active for this request, if reported by the server.
    pub fn char_set(&self) -> Option<String> {
        if let Some(ref c) = self.inner {
            c.char_set().map(str::to_string)
        } else {
            self.mars.with_env(|env| env.char_set.clone())
        }
    }

    /// Returns the database collation active for this request (batch-local while open, or connection default).
    pub fn get_collation(&self) -> SqlCollation {
        if let Some(ref c) = self.inner {
            c.get_collation()
        } else {
            self.mars.with_env(|env| env.database_collation)
        }
    }

    /// Returns `true` if this request currently has unconsumed result sets.
    pub fn has_open_batch(&self) -> bool {
        self.inner.as_ref().is_some_and(|c| c.has_open_batch())
    }

    /// Whether the server closed the `[MC-SMP]` session this request holds.
    #[cfg(feature = "test-util")]
    pub fn session_closed_by_server(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|c| c.mars_session_closed_by_server())
    }

    /// Returns `true` if the shared MARS connection currently has an active transaction.
    pub fn has_active_transaction(&self) -> bool {
        self.mars.current_transaction_descriptor() != 0
    }

    /// Returns `true` if the underlying physical MARS connection is known dead.
    pub fn is_connection_dead(&self) -> bool {
        self.mars.is_dead()
    }

    /// Number of requests admitted on this request's active session, or `0` while idle.
    pub fn requests_admitted(&self) -> u64 {
        self.inner.as_ref().map_or(0, |c| c.requests_admitted())
    }

    /// Begins a shared connection-scoped transaction on the underlying MARS connection.
    /// It begins one even when a transaction is active; a begin that should
    /// happen only without one (an implicit begin before a statement, say)
    /// belongs in [`begin_transaction_if_none`](Self::begin_transaction_if_none).
    ///
    /// Informational messages the server sends with the response are added to
    /// [`info_messages`](Self::info_messages), whether or not the request fails.
    pub async fn begin_transaction_with_options<'a>(
        &mut self,
        isolation_level: crate::message::transaction_management::TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<()> {
        self.send_begin(isolation_level, name, options.into(), false)
            .await
            .map(|_| ())
    }

    /// Begins a shared transaction unless one is active, and reports whether it
    /// began one. The check is made under the lock that serializes transaction
    /// requests, so requests doing this at once begin one transaction between
    /// them, where checking [`has_active_transaction`](Self::has_active_transaction)
    /// first could begin one each (`@@TRANCOUNT` 2, so one COMMIT would leave
    /// the work uncommitted).
    pub async fn begin_transaction_if_none<'a>(
        &mut self,
        isolation_level: crate::message::transaction_management::TransactionIsolationLevel,
        name: Option<String>,
        options: impl Into<ExecuteOptions<'a>>,
    ) -> TdsResult<bool> {
        self.send_begin(isolation_level, name, options.into(), true)
            .await
    }

    async fn send_begin(
        &mut self,
        isolation_level: crate::message::transaction_management::TransactionIsolationLevel,
        name: Option<String>,
        options: ExecuteOptions<'_>,
        unless_active: bool,
    ) -> TdsResult<bool> {
        self.verify_generation()?;
        self.discard_interrupted();
        if self.inner.as_ref().is_some_and(|client| {
            client.has_active_streamed_write() && !client.transport.connection_known_dead()
        }) {
            return Err(Error::UsageError(
                "Cannot begin transaction while a streamed parameter write is active on this request"
                    .to_string(),
            ));
        }
        self.settle_reset_guard();
        self.release_session_if_clean();
        let outcome = Box::pin(self.mars.send_shared_transaction_request(
            TransactionManagementType::Begin(
                crate::message::transaction_management::CreateTxnParams {
                    level: isolation_level,
                    name,
                },
            ),
            options,
            &Weak::new(),
            Some(self.checkout_generation),
            unless_active,
            None,
        ))
        .await;
        // A BEGIN that recovered the connection rebinds this request, as a
        // command's admission does; requests created before it stay revoked.
        if let Some(generation) = outcome.generation {
            self.checkout_generation = generation;
        }
        if self.inner.is_none() && !matches!(outcome.result, Ok(false)) {
            self.current_result_completed = false;
        }
        self.record_info_messages(outcome.info_messages);
        outcome.result
    }

    fn record_info_messages(&mut self, messages: Vec<SqlInfoMessage>) {
        if messages.is_empty() {
            return;
        }
        match self.inner.as_deref_mut() {
            Some(client) => client.extend_info_messages(messages),
            None => self
                .outputs
                .get_or_insert_with(|| Box::new(RequestOutputs::empty()))
                .info_messages
                .extend(messages),
        }
    }

    /// Drains the code-page conversion-loss flag for this request.
    pub fn take_code_page_conversion_loss(&mut self) -> bool {
        match &mut self.inner {
            Some(client) => client.take_code_page_conversion_loss(),
            None => self
                .outputs
                .as_mut()
                .is_some_and(|outputs| std::mem::take(&mut outputs.code_page_conversion_loss)),
        }
    }
}

impl ResultSet for TdsRequest {
    fn get_metadata(&self) -> &Vec<ColumnMetadata> {
        match self.inner.as_deref() {
            Some(client) => client.get_metadata(),
            None => self
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.description.as_ref())
                .map_or(&self.empty_metadata, ResultSetDescription::columns),
        }
    }

    fn data_classification(&self) -> Option<&DataClassificationMetadata> {
        match self.inner.as_deref() {
            Some(client) => client.data_classification(),
            None => self
                .outputs
                .as_ref()?
                .description
                .as_ref()?
                .data_classification(),
        }
    }

    async fn next_row(&mut self) -> TdsResult<Option<Vec<ColumnValues>>> {
        let mut this = self.call();
        let Some(client) = this.client_for_read()? else {
            return Ok(None);
        };
        client.begin_mars_operation();
        let res = client.next_row().await;
        client.end_mars_operation();
        res
    }

    async fn next_row_into(&mut self, writer: &mut (dyn RowWriter + Send)) -> TdsResult<bool> {
        TdsRequest::next_row_into(self, writer).await
    }

    fn maybe_has_unread_rows(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|c| c.maybe_has_unread_rows())
    }

    fn close(&mut self) -> impl Future<Output = TdsResult<()>> + Send {
        self.close_query()
    }
}

impl Drop for TdsRequest {
    fn drop(&mut self) {
        if let Some(client) = self.inner.take() {
            self.mars.settle_dropped_session(
                client,
                self.active_token.take(),
                self.reset_guard.take(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::transport::network_transport::SmpTransportTemplate;
    use crate::connection::transport::smp::SmpMultiplexer;
    use crate::core::EncryptionSetting;
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use tokio::io::duplex;

    fn test_template() -> SmpTransportTemplate {
        SmpTransportTemplate {
            encryption: None,
            packet_size: 4096,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        }
    }

    #[test]
    fn recv_window_targets_bytes_only_on_verified_servers() {
        let v = |major| Some(Version::new(major, 0, 0, 0));
        let window = |base, max| SmpRecvWindow { base, max };
        // Unverified or unknown servers keep the MC-SMP 3.1.3.1 default and never grow.
        assert_eq!(mars_recv_window(8000, None), window(4, 4));
        assert_eq!(mars_recv_window(8000, v(13)), window(4, 4));
        // SQL Server 2017+: about 512 KiB of credit, growing to about 8 MiB, clamped
        // to 4..=64 and 1024 packets.
        assert_eq!(mars_recv_window(8000, v(14)), window(64, 1024));
        assert_eq!(mars_recv_window(16_384, v(17)), window(32, 512));
        assert_eq!(mars_recv_window(32_767, v(16)), window(16, 256));
        assert_eq!(
            mars_recv_window(512, v(16)),
            window(MAX_SMP_RECV_WINDOW, MAX_GROWN_SMP_RECV_WINDOW)
        );
        assert_eq!(
            mars_recv_window(0, v(16)),
            window(MAX_SMP_RECV_WINDOW, MAX_GROWN_SMP_RECV_WINDOW)
        );
    }

    #[test]
    fn transaction_state_cas_and_ambiguous_batch_begin() {
        let mut st = TransactionState::default();
        assert_eq!(st.descriptor, 0);

        // Begin from TM sets descriptor.
        st.apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xAA, true)
            .unwrap();
        assert_eq!(st.descriptor, 0xAA);
        let e1 = st.epoch;

        // Stale Commit/Rollback/TransactionEnded with mismatched old descriptor is ignored.
        st.apply_envchange(EnvChangeTokenSubType::CommitTransaction, 0xBB, 0, false)
            .unwrap();
        assert_eq!(st.descriptor, 0xAA);
        assert_eq!(st.epoch, e1);

        st.apply_envchange(EnvChangeTokenSubType::TransactionEnded, 0xBB, 0, false)
            .unwrap();
        assert_eq!(st.descriptor, 0xAA);

        // Ambiguous asynchronous batch Begin while another descriptor is active fails closed.
        let err = st
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCC, false)
            .unwrap_err();
        assert!(matches!(err, Error::ProtocolError(_)));

        // Explicit TM Begin (e.g. commit+begin chain) succeeds.
        st.apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0xAA, 0xCC, true)
            .unwrap();
        assert_eq!(st.descriptor, 0xCC);

        // Matching TransactionEnded clears descriptor and bumps epoch.
        st.apply_envchange(EnvChangeTokenSubType::TransactionEnded, 0xCC, 0, false)
            .unwrap();
        assert_eq!(st.descriptor, 0);
        assert!(st.epoch > e1);
    }

    #[test]
    fn shared_env_state_publishes_only_the_fields_a_batch_changed() {
        let mut ns = create_test_negotiated_settings_internal();
        ns.database = "master".to_string();
        ns.language = "us_english".to_string();
        ns.char_set = Some("iso_1".to_string());
        let mut env = SharedEnvState::from_negotiated(&ns);
        let only = |field: fn(&mut EnvFields)| {
            let mut fields = EnvFields::default();
            field(&mut fields);
            fields
        };

        // The rest of a batch's copy may be stale: only what it changed is published.
        let mut batch = create_test_negotiated_settings_internal();
        batch.database = "tempdb".to_string();
        batch.language = "stale".to_string();
        env.begin_batch_mutation();
        assert!(!env.commit_batch_mutation(only(|f| f.database = true), &batch, false));
        assert_eq!(
            (env.database.as_str(), env.language.as_str()),
            ("tempdb", "us_english")
        );
        assert!(!env.env_state_uncertain);

        // A raced change is published too, and leaves the environment uncertain.
        batch.database = "stale".to_string();
        batch.language = "Deutsch".to_string();
        env.begin_batch_mutation();
        assert!(env.commit_batch_mutation(only(|f| f.language = true), &batch, true));
        assert_eq!(
            (env.database.as_str(), env.language.as_str()),
            ("tempdb", "Deutsch")
        );
        assert!(env.env_state_uncertain);
        assert_eq!(env.active_env_mutators, 0);

        // Reset restores login defaults and clears uncertainty.
        env.char_set = Some("cp850".to_string());
        let prev_count = env.database_change_count;
        env.restore_login_defaults();
        assert!(!env.env_state_uncertain);
        assert_eq!(
            (env.database.as_str(), env.language.as_str()),
            ("master", "us_english")
        );
        assert_eq!(env.char_set.as_deref(), Some("iso_1"));
        assert_eq!(env.database_change_count, prev_count.wrapping_add(1));

        // Aborted batch mutation marks env_state_uncertain.
        env.begin_batch_mutation();
        env.abort_batch_mutation();
        assert!(env.env_state_uncertain);
    }

    /// A change races exactly the requests whose intervals overlap its own
    /// request's: one running when it was admitted, or one admitted after it,
    /// even if that one has ended since.
    #[tokio::test]
    async fn environment_changes_race_requests_whose_intervals_overlap() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let raced = |interval: Option<RequestInterval>| {
            let _lc = mars.lifecycle.lock();
            mars.lifecycle.overlapped(interval)
        };

        let first = mars.admit_request(None, true, None, None).await.unwrap();
        let first_interval = first.token.interval();
        assert!(first_interval.admitted_alone());
        assert!(!raced(Some(first_interval)));

        let second = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(!second.token.interval().admitted_alone());
        assert!(raced(Some(second.token.interval())));
        assert!(raced(Some(first_interval)));
        drop(second);
        assert!(raced(Some(first_interval)));
        drop(first);

        let next = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(next.token.interval().admitted_alone());
        assert!(!raced(Some(next.token.interval())));
        assert!(raced(None));
    }

    /// A lease has run alone while no other request was running at its checkout
    /// and none has been admitted since. One checked out beside another has not,
    /// nor has the one it overlapped, even once the other has ended. A client
    /// without MARS always has.
    #[tokio::test]
    async fn a_lease_has_run_alone_until_another_request_overlaps_it() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let handle = MarsHandle {
            mars: Arc::clone(&mars),
        };

        let first = handle.try_acquire_session_now().unwrap().expect("admitted");
        assert!(first.has_run_alone());
        let second = handle.try_acquire_session_now().unwrap().expect("admitted");
        assert!(
            !second.has_run_alone(),
            "the first was running at its checkout"
        );
        assert!(!first.has_run_alone(), "the second was admitted after it");
        drop(second);
        assert!(!first.has_run_alone());
        drop(first);

        let next = handle.try_acquire_session_now().unwrap().expect("admitted");
        assert!(next.has_run_alone());
        assert!(crate::test_client_support::tds_client_from_tokens(Vec::new()).has_run_alone());
    }

    /// Only a lease admitted alone has to resync an uncertain environment, so
    /// only that one is refused the synchronous path, and not in a transaction.
    #[tokio::test]
    async fn only_a_lease_admitted_alone_waits_for_the_environment_resync() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let handle = MarsHandle {
            mars: Arc::clone(&mars),
        };
        mars.shared_env.lock().unwrap().env_state_uncertain = true;

        assert!(handle.try_acquire_session_now().unwrap().is_none());
        let running = mars.admit_request(None, true, None, None).await.unwrap();
        let lease = handle.try_acquire_session_now().unwrap();
        assert!(lease.is_some());
        drop((lease, running));

        mars.txn_state.lock().unwrap().descriptor = 7;
        assert!(handle.try_acquire_session_now().unwrap().is_some());
    }

    /// The synchronous checkout admits no idle lease while what arrived since the
    /// last streamed response may be unread: the asynchronous one reads it first,
    /// so an end of stream among it leaves the connection recoverable.
    #[tokio::test]
    async fn an_idle_lease_waits_for_the_catch_up_after_a_streamed_response() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let handle = MarsHandle {
            mars: Arc::clone(&mars),
        };
        let streaming = mux.open_session().unwrap();
        streaming.set_streaming(true);
        // Dropped mid-stream: the catch-up is left to the driver task.
        drop(streaming);

        assert!(handle.try_acquire_session_now().unwrap().is_none());
        drop(handle.acquire_session(true, None, None).await.unwrap());
        assert!(handle.try_acquire_session_now().unwrap().is_some());
    }

    /// The synchronous checkout admits like the asynchronous one: its lease
    /// carries an armed reset, which a lease dropped before sending arms again,
    /// and while the reset is in flight it defers instead of admitting beneath it.
    #[tokio::test]
    async fn a_synchronous_lease_carries_an_armed_reset_and_defers_while_it_is_in_flight() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let handle = MarsHandle {
            mars: Arc::clone(&mars),
        };
        mars.try_prepare_reset(true).unwrap();

        for _ in 0..2 {
            let carrier = handle.try_acquire_session_now().unwrap().expect("admitted");
            assert_eq!(
                carrier.mars_lease_reset_mode(),
                Some(ResetConnectionMode::ResetSkipTran)
            );
            assert!(handle.try_acquire_session_now().unwrap().is_none());
            assert!(matches!(
                *mars.lifecycle.lock(),
                ConnectionLifecycleState::Live {
                    active_requests: 1,
                    reset: ResetPhase::InFlight(ResetConnectionMode::ResetSkipTran),
                    ..
                }
            ));
        }
    }

    /// A transaction request that passed the ownership check before a bulk copy
    /// claimed the connection, and was still waiting for admission, must not run
    /// once the claim exists: the claim only counted requests already admitted.
    #[tokio::test]
    async fn a_transaction_request_parked_in_admission_is_refused_by_a_later_claim() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let handle = MarsHandle {
            mars: Arc::clone(&mars),
        };
        mars.try_prepare_reset(true).unwrap();
        // The carrier of an in-flight reset keeps admission closed behind it.
        let carrier = handle.try_acquire_session_now().unwrap().expect("admitted");

        let sibling = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                let commit = TransactionManagementType::Commit {
                    name: None,
                    create_txn_params: None,
                };
                mars.execute_shared_transaction_request(
                    commit,
                    ExecuteOptions::default(),
                    &Weak::new(),
                )
                .await
            }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling.is_finished(), "the sibling should be waiting");
        assert_eq!(
            mars.active_request_count(),
            1,
            "only the carrier is admitted"
        );

        let claim = mars.claim_internal_transaction(1).unwrap();
        drop(carrier);

        let error = tokio::time::timeout(Duration::from_secs(5), sibling)
            .await
            .expect("the sibling settled")
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, Error::UsageError(message)
                if message.contains("internal transaction is open")),
            "{error:?}"
        );
        drop(claim);
    }

    /// A describe is shared only while the connection is known to be in the
    /// database it was made for: not with a client that sees another database,
    /// not while the environment is uncertain, not once the environment changed
    /// while it was made, even back to the same database, and not when its
    /// request overlapped another, which may have changed the database on the
    /// server without the client knowing yet.
    #[tokio::test]
    async fn describes_are_shared_only_while_the_connection_stays_in_their_database() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let here = ns.database.clone();
        let key = |sql: &str| QueryMetadataCache::key(&here, sql);
        let describe = Arc::new(DescribeParameterEncryptionResult::default());
        let alone = mars.admit_request(None, true, None, None).await.unwrap();
        let request = Some(alone.token.interval());
        let miss = |req: Option<RequestInterval>, sql: &str| match mars.cached_describe(
            req,
            &here,
            &key(sql),
        ) {
            CachedDescribe::Miss(epoch) => epoch,
            other => panic!("{sql} is not a cacheable miss: {other:?}"),
        };
        let is_miss = |req: Option<RequestInterval>, sql: &str| {
            matches!(
                mars.cached_describe(req, &here, &key(sql)),
                CachedDescribe::Miss(_)
            )
        };

        mars.cache_describe(request, miss(request, "a"), key("a"), Arc::clone(&describe));
        assert!(matches!(
            mars.cached_describe(request, &here, &key("a")),
            CachedDescribe::Hit(hit) if Arc::ptr_eq(&hit, &describe)
        ));
        assert!(matches!(
            mars.cached_describe(request, "elsewhere", &key("a")),
            CachedDescribe::Bypass
        ));
        mars.shared_env.lock().unwrap().env_state_uncertain = true;
        assert!(matches!(
            mars.cached_describe(request, &here, &key("a")),
            CachedDescribe::Bypass
        ));
        mars.shared_env.lock().unwrap().env_state_uncertain = false;

        let epoch = miss(request, "b");
        mars.mark_env_uncertain();
        // A resync finds the connection back in the same database.
        {
            let mut env = mars.shared_env.lock().unwrap();
            env.env_state_uncertain = false;
            env.database_change_count = env.database_change_count.wrapping_add(1);
        }
        mars.cache_describe(request, epoch, key("b"), Arc::clone(&describe));
        assert!(
            is_miss(request, "b"),
            "cached a describe made across a change"
        );
        assert!(
            is_miss(request, "a"),
            "kept a describe across an uncertain environment"
        );

        // Warm "a" while still alone, then admit a sibling: BOTH the overlapped
        // original request and the sibling must bypass the warmed cache hit,
        // and neither can cache a new entry while overlapped.
        let epoch_a = miss(request, "a");
        mars.cache_describe(request, epoch_a, key("a"), Arc::clone(&describe));
        assert!(matches!(
            mars.cached_describe(request, &here, &key("a")),
            CachedDescribe::Hit(_)
        ));
        let epoch_c = miss(request, "c");
        let beside = mars.admit_request(None, true, None, None).await.unwrap();
        let beside_req = Some(beside.token.interval());
        assert!(
            matches!(
                mars.cached_describe(request, &here, &key("a")),
                CachedDescribe::Bypass
            ),
            "warmed entry must be bypassed once a sibling was admitted"
        );
        assert!(
            matches!(
                mars.cached_describe(beside_req, &here, &key("a")),
                CachedDescribe::Bypass
            ),
            "sibling admitted beside another request must bypass warmed entry"
        );
        mars.cache_describe(request, epoch_c, key("c"), Arc::clone(&describe));
        drop((alone, beside));
        let fresh = mars.admit_request(None, true, None, None).await.unwrap();
        let fresh_req = Some(fresh.token.interval());
        assert!(
            is_miss(fresh_req, "c"),
            "cached a describe whose request overlapped another"
        );
        assert!(
            matches!(
                mars.cached_describe(fresh_req, &here, &key("a")),
                CachedDescribe::Hit(hit) if Arc::ptr_eq(&hit, &describe)
            ),
            "alone request after siblings finish still hits intact DB-A entry"
        );
        drop(fresh);
    }
    #[tokio::test]
    async fn lifecycle_active_failure_never_enters_broken_idle() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        let ctx = ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        };
        rec.client_context = Some(Box::new(ctx));

        let mars = MarsConnection::new(mux, test_template(), &ns, rec);
        let op = mars.admit_request(None, true, None, None).await.unwrap();

        // Physical failure while active_requests == 1 MUST go straight to BrokenUnrecoverable.
        mars.on_physical_transport_failure(&|| false);
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        ));
        // Even after dropping the active token, connection stays BrokenUnrecoverable.
        drop(op);
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        ));
        assert!(mars.is_dead());
    }

    #[tokio::test]
    async fn finished_cleanup_tasks_do_not_accumulate() {
        let mut set = JoinSet::new();
        let runtime = tokio::runtime::Handle::current();
        for _ in 0..100 {
            spawn_reaping_finished(&mut set, async {}, &runtime);
            tokio::task::yield_now().await;
        }
        assert!(set.len() <= 1, "{} finished tasks retained", set.len());
    }

    /// Lock-free generation and liveness reads follow every lifecycle transition.
    #[tokio::test]
    async fn published_generation_tracks_lifecycle_transitions() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        let published = |mars: &MarsConnection| (mars.current_generation(), mars.is_dead());

        assert_eq!(published(&mars), (1, false));
        assert_eq!(mars.try_revoke_if_idle().unwrap(), 2);
        assert_eq!(published(&mars), (2, false));

        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(op.generation, 2);
        drop(op);

        mars.on_physical_transport_failure(&|| false);
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle { generation: 2 }
        ));
        assert_eq!(published(&mars), (2, false));
        assert_eq!(mars.try_revoke_if_idle().unwrap(), 3);
        assert_eq!(published(&mars), (3, false));

        mars.mark_unrecoverable();
        assert_eq!(published(&mars), (0, true));
    }

    /// Physical transport failure must evaluate transaction and session-recovery
    /// eligibility atomically under the lifecycle lock: if a buffered `BEGIN`
    /// applies its `ENVCHANGE` (or a `SESSIONSTATE` disables recovery) and
    /// releases the last admission token after `on_physical_transport_failure`
    /// begins, the connection must enter `BrokenUnrecoverable`, never
    /// `BrokenIdle`.
    #[tokio::test]
    async fn physical_failure_evaluates_txn_and_recovery_eligibility_under_lifecycle_lock() {
        let make_recoverable_mars = || {
            let (client_stream, _server_stream) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            MarsConnection::new(
                mux,
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            )
        };

        // 1. Concurrent BEGIN completion + last admission release racing failure.
        {
            let mars = make_recoverable_mars();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let lc = mars.lifecycle.lock();
            let entered = Arc::new(AtomicBool::new(false));
            let entered_t = Arc::clone(&entered);
            let mars_t = Arc::clone(&mars);
            let fail_thread = std::thread::spawn(move || {
                entered_t.store(true, Ordering::Release);
                mars_t.on_physical_transport_failure(&|| false);
            });
            while !entered.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            // Give the pre-fix code time to sample stale `txn_state == 0` and
            // block on `lifecycle.lock()`.
            std::thread::sleep(Duration::from_millis(50));

            // Simulate buffered BEGIN applying ENVCHANGE + releasing last admission
            // while holding `lifecycle` (same `lifecycle -> txn_state` order).
            mars.apply_transaction_envchange(
                EnvChangeTokenSubType::BeginTransaction,
                0,
                0xABCD,
                true,
            )
            .unwrap();
            let mut lc = lc;
            if let ConnectionLifecycleState::Live {
                active_requests, ..
            } = &mut *lc
            {
                *active_requests = 0;
            }
            drop(lc);
            fail_thread.join().unwrap();
            std::mem::forget(op);

            assert!(
                matches!(
                    *mars.lifecycle.lock(),
                    ConnectionLifecycleState::BrokenUnrecoverable
                ),
                "concurrent BEGIN completion must prevent BrokenIdle recovery, got {:?}",
                *mars.lifecycle.lock()
            );
            assert!(mars.is_dead());
        }

        // 2. Concurrent SESSIONSTATE recovery-disable + last admission release.
        {
            let mars = make_recoverable_mars();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let lc = mars.lifecycle.lock();
            let entered = Arc::new(AtomicBool::new(false));
            let entered_t = Arc::clone(&entered);
            let mars_t = Arc::clone(&mars);
            let fail_thread = std::thread::spawn(move || {
                entered_t.store(true, Ordering::Release);
                mars_t.on_physical_transport_failure(&|| false);
            });
            while !entered.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(50));

            mars.shared_recovery
                .lock()
                .unwrap()
                .session_state_table
                .master_recovery_disabled = true;
            let mut lc = lc;
            if let ConnectionLifecycleState::Live {
                active_requests, ..
            } = &mut *lc
            {
                *active_requests = 0;
            }
            drop(lc);
            fail_thread.join().unwrap();
            std::mem::forget(op);

            assert!(
                matches!(
                    *mars.lifecycle.lock(),
                    ConnectionLifecycleState::BrokenUnrecoverable
                ),
                "concurrent recovery disable must prevent BrokenIdle, got {:?}",
                *mars.lifecycle.lock()
            );
            assert!(mars.is_dead());
        }

        // 3. Positive control: genuinely idle connection with no active
        // transaction and recoverable session state still enters BrokenIdle.
        {
            let mars = make_recoverable_mars();
            mars.on_physical_transport_failure(&|| false);
            assert!(matches!(
                *mars.lifecycle.lock(),
                ConnectionLifecycleState::BrokenIdle { generation: 1 }
            ));
            assert!(!mars.is_dead());
        }
    }

    /// A live MARS connection eligible for idle recovery, and the peer end of its
    /// transport, which must stay open for the connection to stay live.
    fn recoverable_mars() -> (Arc<MarsConnection>, tokio::io::DuplexStream) {
        let (client_stream, server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        (mars, server_stream)
    }

    /// An admission that waited behind another caller's recovery re-evaluates the
    /// connection it finds rather than being rebound to it, so a handle revoked
    /// meanwhile (here by a reset of the broken connection, then possibly by
    /// another caller's recovery) fails as revoked.
    #[tokio::test]
    async fn admission_waiting_for_recovery_is_not_rebound_by_another_caller() {
        for recovered_elsewhere in [false, true] {
            let (mars, _server) = recoverable_mars();
            mars.on_physical_transport_failure(&|| false);
            let stale = mars.current_generation();
            let recovering = mars.reconnect_mutex.lock().await;
            let waiting = tokio::spawn({
                let mars = Arc::clone(&mars);
                async move {
                    mars.admit_request(Some(stale), true, None, None)
                        .await
                        .map(|op| op.generation)
                }
            });
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(!waiting.is_finished(), "parked behind the recovery");

            mars.try_prepare_reset(false).unwrap();
            if recovered_elsewhere {
                *mars.lifecycle.lock() = ConnectionLifecycleState::Live {
                    active_requests: 0,
                    reset: ResetPhase::Idle,
                    generation: stale + 2,
                };
            }
            drop(recovering);
            let admitted = waiting.await.unwrap();
            assert!(
                matches!(&admitted, Err(Error::UsageError(message)) if message.contains("revoked")),
                "recovered elsewhere: {recovered_elsewhere}: {admitted:?}"
            );
        }
    }

    /// The idle wait wakes for every way a connection becomes idle, not only for
    /// the last request token: a reset in flight settling after it, a recovery
    /// ending, and the connection closing.
    #[tokio::test]
    async fn idle_wait_wakes_on_reset_settlement_recovery_end_and_close() {
        async fn assert_parked(waiter: &tokio::task::JoinHandle<TdsResult<()>>) {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(
                !waiter.is_finished(),
                "returned before the connection was idle"
            );
        }
        fn wait(mars: &Arc<MarsConnection>) -> tokio::task::JoinHandle<TdsResult<()>> {
            let mars = Arc::clone(mars);
            tokio::spawn(async move { mars.wait_until_idle(None, None).await })
        }
        let finished = |waiter| tokio::time::timeout(Duration::from_secs(5), waiter);

        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let AdmittedMarsOp {
            token, reset_guard, ..
        } = mars.admit_request(None, true, None, None).await.unwrap();
        let mut carrier = reset_guard.expect("carries the armed reset");
        drop(token);
        let waiter = wait(&mars);
        assert_parked(&waiter).await;
        carrier.mark_acknowledged();
        finished(waiter).await.unwrap().unwrap().unwrap();

        mars.on_physical_transport_failure(&|| false);
        let generation = mars.current_generation();
        *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation };
        let recovering = RecoveringGuard {
            mars: &mars,
            generation,
            settled: false,
        };
        let waiter = wait(&mars);
        assert_parked(&waiter).await;
        drop(recovering);
        finished(waiter).await.unwrap().unwrap().unwrap();

        let (mars, _server) = recoverable_mars();
        let active = mars.admit_request(None, true, None, None).await.unwrap();
        let waiter = wait(&mars);
        assert_parked(&waiter).await;
        mars.mark_unrecoverable();
        let closed = finished(waiter).await.unwrap().unwrap();
        assert!(
            matches!(closed, Err(Error::ConnectionClosed(_))),
            "{closed:?}"
        );
        drop(active);
    }

    /// A reset publishes its generation only after invalidating the session state,
    /// so no admission or recovery snapshot pairs the new generation with the
    /// state the reset discards.
    #[tokio::test]
    async fn reset_publishes_its_generation_after_its_invalidations() {
        for broken in [false, true] {
            let (mars, _server) = recoverable_mars();
            if broken {
                mars.on_physical_transport_failure(&|| false);
            }
            let before = mars.current_generation();
            let env = mars.shared_env.lock().unwrap();
            let resetting = std::thread::spawn({
                let mars = Arc::clone(&mars);
                move || mars.try_prepare_reset(false)
            });
            // The reset holds the lifecycle lock until it can invalidate the
            // environment the test holds. Waiting for it to take the lock, rather
            // than a fixed time, keeps the thread's start out of the window.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while mars.lifecycle.state.try_lock().is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the reset never began"
                );
                std::thread::yield_now();
            }
            // Nothing between the lock and the environment waits.
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(mars.current_generation(), before, "broken: {broken}");
            drop(env);
            assert_eq!(resetting.join().unwrap().unwrap(), before + 1);
            assert_eq!(mars.current_generation(), before + 1);
        }
    }

    /// A dropped session client's settings serve the next client of the same
    /// login with the environment re-synced; another login's settings never do.
    #[tokio::test]
    async fn session_settings_are_recycled_only_within_their_login() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let marker = || Some("set on the first client".to_string());

        let mut first = mars.build_session_client(None).unwrap();
        first.negotiated_settings.server_reported_name = marker();
        drop(first);
        let mut batch = create_test_negotiated_settings_internal();
        batch.database = "db2".to_string();
        mars.begin_batch_env_mutation();
        mars.commit_batch_env(
            None,
            EnvFields {
                database: true,
                ..EnvFields::default()
            },
            &batch,
        );

        let second = mars.build_session_client(None).unwrap();
        assert_eq!(second.negotiated_settings.server_reported_name, marker());
        assert_eq!(second.negotiated_settings.database, "db2");
        drop(second);

        let new_login = uuid::Uuid::new_v4();
        mars.negotiated_template
            .lock()
            .unwrap()
            .client_connection_id = new_login;
        let third = mars.build_session_client(None).unwrap();
        assert_eq!(third.negotiated_settings.client_connection_id, new_login);
        assert_eq!(third.negotiated_settings.server_reported_name, None);
        assert_eq!(third.negotiated_settings.database, "db2");
    }

    /// A MARS connection over a duplex peer whose sessions advertise 64 packets
    /// of receive credit and grow up to `max`.
    fn growing_mars(
        max: u32,
    ) -> (
        Arc<SmpMultiplexer>,
        Arc<MarsConnection>,
        tokio::io::DuplexStream,
    ) {
        let (client_stream, server) = duplex(8 * 1024 * 1024);
        let window = SmpRecvWindow { base: 64, max };
        let mux = SmpMultiplexer::start(Box::new(client_stream), window);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        (mux, mars, server)
    }

    /// The peer sends `count` packets of 8,000 bytes on `session` from `first_seq`,
    /// and the session's reader retrieves them at one instant: a fast reader.
    async fn retrieve_fast(
        server: &mut tokio::io::DuplexStream,
        session: &crate::connection::transport::smp::SmpSession,
        first_seq: u32,
        count: u32,
    ) {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        use tokio::io::AsyncWriteExt;

        let payload = [0u8; 8000];
        for seq in first_seq..first_seq + count {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(session.sid(), payload.len(), seq, 4)
                .unwrap()
                .encode(&mut raw);
            server.write_all(&raw).await.unwrap();
            server.write_all(&payload).await.unwrap();
        }
        for _ in 0..count {
            session.recv_data().await.unwrap().unwrap();
        }
    }

    /// The next frame from the client that is not a `SYN` or an `ACK`.
    async fn next_fin_or_data(
        server: &mut tokio::io::DuplexStream,
    ) -> crate::connection::transport::smp::SmpHeader {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::AsyncReadExt;

        loop {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
                .await
                .expect("a frame in time")
                .unwrap();
            let hdr = SmpHeader::decode(&raw).unwrap();
            let mut payload = vec![0; hdr.payload_len()];
            server.read_exact(&mut payload).await.unwrap();
            if matches!(hdr.flags, SmpFlags::Fin | SmpFlags::Data) {
                return hdr;
            }
        }
    }

    fn cached_sid(net: &NetworkTransport) -> (u16, u32) {
        let session = net.smp_session_for_test();
        (session.sid(), session.granted_growth())
    }

    /// A session whose receive window grew keeps its growth in the cache, and is
    /// handed out before a session cached after it, so the next request on it
    /// advertises the grown window at once: no `FIN`, no new `SYN`.
    #[tokio::test(start_paused = true)]
    async fn grown_sessions_are_cached_with_their_growth_and_handed_out_first() {
        use crate::connection::transport::smp::SmpFlags;

        let (mux, mars, mut server) = growing_mars(1024);
        let grown = mux.open_session().unwrap();
        let ungrown = mux.open_session().unwrap();
        let grown_sid = grown.sid();
        // 64 packets retrieved at one instant grow the session to 256 packets.
        retrieve_fast(&mut server, &grown, 1, 64).await;
        assert_eq!(
            (grown.granted_growth(), mux.growth_pool_available()),
            (192, 768)
        );

        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));
        mars.checkin_session(NetworkTransport::from_smp_session(
            ungrown,
            &test_template(),
        ));
        assert_eq!(mars.cached_session_count(), 2);

        let reused = mars.checkout_session().unwrap();
        assert_eq!(cached_sid(&reused), (grown_sid, 192));
        reused
            .smp_session_for_test()
            .send_data(b"next request", None, None)
            .await
            .unwrap();
        let request = next_fin_or_data(&mut server).await;
        assert_eq!(
            (request.flags, request.sid, request.seqnum, request.wndw),
            (SmpFlags::Data, grown_sid, 1, 64 + 256),
            "retrieved packets plus the grown window"
        );
        assert_eq!(mux.growth_pool_available(), 768);
    }

    /// The cache keeps one grown session, the one holding the most growth: on a
    /// tie the cached one stays and the newcomer is closed, and a newcomer holding
    /// more replaces it. A closed session returns its growth once its `FIN` is
    /// stamped.
    #[tokio::test(start_paused = true)]
    async fn the_cache_keeps_the_grown_session_holding_the_most_growth() {
        use crate::connection::transport::smp::SmpFlags;

        // Pool of 512 - 64 = 448 packets.
        let (mux, mars, mut server) = growing_mars(512);
        let a = mux.open_session().unwrap();
        let b = mux.open_session().unwrap();
        let d = mux.open_session().unwrap();
        let (a_sid, b_sid, d_sid) = (a.sid(), b.sid(), d.sid());
        retrieve_fast(&mut server, &a, 1, 64).await;
        retrieve_fast(&mut server, &b, 1, 64).await;
        assert_eq!(
            (
                a.granted_growth(),
                b.granted_growth(),
                mux.growth_pool_available()
            ),
            (192, 192, 64)
        );

        mars.checkin_session(NetworkTransport::from_smp_session(a, &test_template()));
        mars.checkin_session(NetworkTransport::from_smp_session(b, &test_template()));
        let fin = next_fin_or_data(&mut server).await;
        assert_eq!(
            (fin.flags, fin.sid),
            (SmpFlags::Fin, b_sid),
            "a tie keeps the cached one"
        );
        assert_eq!(
            (mars.cached_session_count(), mux.growth_pool_available()),
            (1, 256)
        );

        let a = mars.checkout_session().unwrap();
        assert_eq!(cached_sid(&a), (a_sid, 192));
        // d grows to 256, then takes the 64 packets the pool has left.
        retrieve_fast(&mut server, &d, 1, 64).await;
        retrieve_fast(&mut server, &d, 65, 256).await;
        assert_eq!((d.granted_growth(), mux.growth_pool_available()), (256, 0));

        mars.checkin_session(a);
        mars.checkin_session(NetworkTransport::from_smp_session(d, &test_template()));
        let fin = next_fin_or_data(&mut server).await;
        assert_eq!(
            (fin.flags, fin.sid),
            (SmpFlags::Fin, a_sid),
            "more growth replaces it"
        );
        assert_eq!(
            (mars.cached_session_count(), mux.growth_pool_available()),
            (1, 192)
        );
        assert_eq!(cached_sid(&mars.checkout_session().unwrap()), (d_sid, 256));
    }

    /// A grown session checked in to a full cache displaces the least recently
    /// cached session instead of being closed.
    #[tokio::test(start_paused = true)]
    async fn a_grown_session_displaces_the_oldest_entry_of_a_full_cache() {
        use crate::connection::transport::smp::SmpFlags;

        let (mux, mars, mut server) = growing_mars(1024);
        let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
            .map(|_| mux.open_session().unwrap())
            .collect();
        let oldest = ungrown[0].sid();
        let grown = mux.open_session().unwrap();
        let grown_sid = grown.sid();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        for session in ungrown {
            mars.checkin_session(NetworkTransport::from_smp_session(
                session,
                &test_template(),
            ));
        }
        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

        let fin = next_fin_or_data(&mut server).await;
        assert_eq!((fin.flags, fin.sid), (SmpFlags::Fin, oldest));
        assert_eq!(
            (mars.cached_session_count(), mux.growth_pool_available()),
            (DEFAULT_MARS_SESSION_CACHE_CAPACITY, 768)
        );
        assert_eq!(
            cached_sid(&mars.checkout_session().unwrap()),
            (grown_sid, 192)
        );
    }

    /// A cached grown session the server closes returns its growth as its `FIN`
    /// is read, and checkout passes over it for a new session.
    #[tokio::test(start_paused = true)]
    async fn a_cached_grown_session_the_server_closes_returns_its_growth() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        use tokio::io::AsyncWriteExt;

        let (mux, mars, mut server) = growing_mars(1024);
        let grown = mux.open_session().unwrap();
        let grown_sid = grown.sid();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));
        assert_eq!(mux.growth_pool_available(), 768);

        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(grown_sid, 64, 4).encode(&mut raw);
        server.write_all(&raw).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mux.growth_pool_available() != 960 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the FIN returns the growth");

        let fresh = mars.checkout_session().unwrap();
        let (sid, growth) = cached_sid(&fresh);
        assert_ne!(sid, grown_sid);
        assert_eq!((growth, mars.cached_session_count()), (0, 0));
    }

    /// A session cached inside a reset child client keeps its growth too.
    #[tokio::test(start_paused = true)]
    async fn session_clients_cache_their_grown_sessions() {
        let (mux, mars, mut server) = growing_mars(1024);
        let grown = mux.open_session().unwrap();
        let grown_sid = grown.sid();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

        let client = mars.build_session_client(None).unwrap();
        assert_eq!(mars.cached_session_count(), 0);
        mars.checkin_client(client);
        assert_eq!(
            (mars.cached_session_count(), mux.growth_pool_available()),
            (1, 768)
        );
        assert_eq!(
            cached_sid(&mars.checkout_session().unwrap()),
            (grown_sid, 192)
        );
    }

    /// A session idles in the cache without the arena its payloads were copied into.
    #[tokio::test]
    async fn cached_sessions_hold_no_receive_arena() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpHeader};
        use tokio::io::AsyncWriteExt;

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let session = mux.open_session().unwrap();
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(session.sid(), 2000, 1, 4)
            .unwrap()
            .encode(&mut raw);
        server.write_all(&raw).await.unwrap();
        server.write_all(&[5; 2000]).await.unwrap();
        assert_eq!(session.recv_data().await.unwrap().unwrap().len(), 2000);
        assert!(session.recv_arena_capacity() > 0);

        mars.checkin_session(NetworkTransport::from_smp_session(
            session,
            &test_template(),
        ));
        assert_eq!(mars.cached_session_count(), 1);
        let cached = mars.checkout_session().unwrap();
        assert_eq!(cached.smp_recv_arena_capacity(), Some(0));
    }

    /// While a response streams nobody may have read a FIN the server sent for a
    /// cached session: checkout reads what arrived first, so the closed session
    /// is dropped and a fresh one carries the next request.
    #[tokio::test]
    async fn checkout_sees_a_fin_that_arrived_while_a_response_streams() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let streaming = mux.open_session().unwrap();
        let cached = mux.open_session().unwrap();
        let cached_sid = cached.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();
        mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
        assert_eq!(mars.cached_session_count(), 1);
        streaming.set_streaming(true);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let _fresh = mars.checkout_session().unwrap();
        assert_eq!(mars.cached_session_count(), 0);
        let mut frames = Vec::new();
        for _ in 0..2 {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
                .await
                .expect("frame in time")
                .unwrap();
            let hdr = SmpHeader::decode(&raw).unwrap();
            frames.push((hdr.flags, hdr.sid));
        }
        assert_eq!(
            frames,
            [(SmpFlags::Fin, cached_sid), (SmpFlags::Syn, 2)],
            "the closed session is closed, and a fresh one opened"
        );
    }

    /// A checkout that cannot read everything that arrived while a response
    /// streams cannot trust its cached sessions, and opens a fresh one.
    #[tokio::test]
    async fn checkout_bypasses_the_cache_when_it_cannot_read_what_arrived() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, mut server) = duplex(64 * 1024);
        let window = SmpRecvWindow { base: 16, max: 16 };
        let mux = SmpMultiplexer::start(Box::new(client_stream), window);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let streaming = mux.open_session().unwrap();
        let cached = mux.open_session().unwrap();
        let cached_sid = cached.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();
        mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
        streaming.set_streaming(true);
        // More frames than one inline read dispatches, then the cached session's FIN.
        let mut arrived = Vec::new();
        for seq in 1..=9 {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(streaming.sid(), 1, seq, 4)
                .unwrap()
                .encode(&mut raw);
            arrived.extend_from_slice(&raw);
            arrived.push(0);
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
        arrived.extend_from_slice(&fin);
        server.write_all(&arrived).await.unwrap();

        let _fresh = mars.checkout_session().unwrap();
        assert_eq!(mars.cached_session_count(), 1, "the cache is not used");
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("SYN in time")
            .unwrap();
        let syn = SmpHeader::decode(&raw).unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, 2));
    }

    /// The last streamed response just ended and the driver task has not caught
    /// up: a FIN that arrived while it streamed is still unread, so checkout reads
    /// it before reusing the session it closes.
    #[tokio::test]
    async fn checkout_sees_a_fin_that_arrived_before_the_last_stream_ended() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let streaming = mux.open_session().unwrap();
        let cached = mux.open_session().unwrap();
        let cached_sid = cached.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();
        mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
        streaming.set_streaming(true);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        streaming.set_streaming(false);
        let _fresh = mars.checkout_session().unwrap();
        assert_eq!(mars.cached_session_count(), 0);
        let mut frames = Vec::new();
        for _ in 0..2 {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
                .await
                .expect("frame in time")
                .unwrap();
            let hdr = SmpHeader::decode(&raw).unwrap();
            frames.push((hdr.flags, hdr.sid));
        }
        assert_eq!(frames, [(SmpFlags::Fin, cached_sid), (SmpFlags::Syn, 2)]);
    }

    /// Out of cooperative budget tokio answers a read `Pending` without polling
    /// the stream, which proves nothing about what arrived: checkout then opens a
    /// fresh session rather than trust a cached one whose FIN may be unread.
    #[tokio::test]
    async fn checkout_trusts_no_cached_session_out_of_cooperative_budget() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use std::task::Poll;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let streaming = mux.open_session().unwrap();
        let cached = mux.open_session().unwrap();
        let cached_sid = cached.sid();
        let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
        server.read_exact(&mut syns).await.unwrap();
        mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
        streaming.set_streaming(true);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        (0..1000).for_each(|n| tx.send(n).unwrap());
        std::future::poll_fn(|cx| {
            while rx.poll_recv(cx).is_ready() {}
            assert!(!tokio::task::coop::has_budget_remaining());
            drop(mars.checkout_session().unwrap());
            Poll::Ready(())
        })
        .await;

        assert_eq!(mars.cached_session_count(), 1, "the cache is not used");
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("SYN in time")
            .unwrap();
        let syn = SmpHeader::decode(&raw).unwrap();
        assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, 2));
    }

    /// Until a read pass catches up after the last streamed response, an end of
    /// stream that arrived while it streamed is unread. Admission reads it first,
    /// so the idle connection is broken while idle, and recoverable, rather than
    /// admitting a request onto a closed stream.
    #[tokio::test]
    async fn admission_sees_an_end_of_stream_that_arrived_while_a_response_streamed() {
        use crate::connection::transport::smp::SMP_HEADER_SIZE;
        use tokio::io::AsyncReadExt;

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        let streaming = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        streaming.set_streaming(true);
        drop(server);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!mux.is_dead(), "nobody reads while the response streams");

        streaming.set_streaming(false);
        let admitted = mars.admit_request_until(None, false, None, None).await;
        assert!(
            matches!(&admitted, Err(Error::ConnectionClosed(msg)) if msg.contains("does not permit recovery")),
            "{:?}",
            admitted.map(|_| ())
        );
    }

    #[tokio::test]
    async fn cached_sessions_drop_a_reset_armed_on_them() {
        use crate::io::reader_writer::NetworkWriter;

        let (client_stream, _server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        // A carrier whose message never left hands its reset back to the session.
        let mut transport =
            NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
        transport.set_reset_mode(ResetConnectionMode::Reset);
        transport.note_reset_dispatched();
        mars.checkin_session(transport);

        let mut reused = mars.checkout_session().unwrap();
        assert_eq!(reused.take_reset_mode(), ResetConnectionMode::None);
        assert!(!reused.take_reset_dispatched());
    }

    /// A session holding part of a message is not cached: its request may still
    /// run, so dropping it retires the connection, which no recovery may follow,
    /// even idle and recovery-eligible, and no `FIN` reaches the server. The drop
    /// takes no lock the retirement needs.
    #[tokio::test]
    async fn sessions_holding_part_of_a_message_are_not_cached() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use crate::io::reader_writer::NetworkWriter;
        use tokio::io::AsyncReadExt;

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(Arc::clone(&mux), test_template(), &ns, rec);
        let mut transport =
            NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
        // An SQL batch packet without EOM (MS-TDS 2.2.3.1.2): the server now
        // holds the start of a message.
        transport
            .send(&[0x01, 0x00, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00])
            .await
            .unwrap();
        assert!(!transport.is_smp_clean());
        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *mars.lifecycle.lock(),
                ConnectionLifecycleState::BrokenUnrecoverable
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the retirement reaches the connection");
        let mut flags = Vec::new();
        loop {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            let read = tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
                .await
                .expect("the retired connection ends its stream");
            if read.is_err() {
                break;
            }
            let header = SmpHeader::decode(&raw).unwrap();
            let mut payload = vec![0u8; header.length as usize - SMP_HEADER_SIZE];
            server.read_exact(&mut payload).await.unwrap();
            flags.push(header.flags);
        }
        assert!(!flags.contains(&SmpFlags::Fin), "{flags:?}");
    }

    /// A dirty drop's cleanup that leaves its request possibly running retires
    /// the connection rather than closing the session, whose `FIN` would leave
    /// the server session in the kill state (spec-ambiguities.md, MC-SMP
    /// 3.1.4.4). It does so before it ends, so its admission is never released
    /// while the connection is still live: the transport's own retirement when
    /// it is dropped reaches the connection only once its driver runs.
    #[tokio::test]
    async fn a_cleanup_leaving_a_request_running_retires_the_connection_before_it_ends() {
        use crate::io::reader_writer::NetworkWriter;

        let (client_stream, _server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut transport =
            NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
        // An SQL batch packet without EOM (MS-TDS 2.2.3.1.2): the server holds
        // the start of a message, which only a withdrawal settles.
        transport
            .send(&[0x01, 0x00, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00])
            .await
            .unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);

        mars.end_dirty_drop_cleanup(transport, false);
        assert!(mars.is_dead());
    }

    /// A session the server ended (MC-SMP 3.1.5.1.3) is closed when it is
    /// settled, never cached for a later request.
    #[tokio::test]
    async fn a_session_the_server_ended_is_closed_not_cached() {
        use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let session = mux.open_session().unwrap();
        let sid = session.sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 0, 4).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        let transport = NetworkTransport::from_smp_session(session, &test_template());
        tokio::time::timeout(Duration::from_secs(5), async {
            while transport.smp_settlement() != SmpSettlement::Ended {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the client reads the server's FIN");

        mars.settle_session(transport, None, None);
        assert_eq!(mars.cached_session_count(), 0);
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("the client closes its side")
            .unwrap();
        let header = SmpHeader::decode(&raw).unwrap();
        assert_eq!((header.flags, header.sid), (SmpFlags::Fin, sid));
        assert!(!mars.is_dead());
    }

    /// `create_request` checks the connection, then reads its generation: one
    /// closing in between hands out generation 0, the closed connection's, which
    /// is never current. A request checked out before the close is not either.
    #[tokio::test]
    async fn a_request_checked_out_as_its_connection_closes_is_not_current() {
        let (client_stream, _server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let live = TdsRequest::new(Arc::clone(&mars), mars.current_generation());
        assert!(live.is_generation_current());

        mars.mark_unrecoverable();
        let raced = TdsRequest::new(Arc::clone(&mars), mars.current_generation());
        assert_eq!(raced.checkout_generation(), 0);
        assert!(!raced.is_generation_current());
        assert!(!live.is_generation_current());
    }

    #[tokio::test]
    async fn lifecycle_idle_failure_with_recovery_enters_broken_idle() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        let ctx = ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        };
        rec.client_context = Some(Box::new(ctx));

        let mars = MarsConnection::new(mux, test_template(), &ns, rec);
        mars.on_physical_transport_failure(&|| false);
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle { generation: 1 }
        ));
        // BrokenIdle is not yet reported permanently dead so idle recovery can run.
        assert!(!mars.is_dead());
    }

    /// A connection a session retired is never recovered, and the failure asks
    /// whether it was with the lifecycle lock held, where requests release their
    /// admissions: a retiring session's request releases its admission only
    /// after the session retired the connection, so a failure published before
    /// the retirement still sees one or the other.
    #[tokio::test]
    async fn a_failure_asks_whether_the_connection_was_retired_under_the_lifecycle_lock() {
        let (client_stream, _server_stream) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        let asked_under_the_lock = std::cell::Cell::new(None);
        mars.on_physical_transport_failure(&|| {
            asked_under_the_lock.set(Some(mars.lifecycle.state.try_lock().is_err()));
            true
        });
        assert_eq!(asked_under_the_lock.get(), Some(true));
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        ));
    }

    /// Waits for a multiplexer's driver task to end, having published its failure.
    async fn driver_ended(mux: &SmpMultiplexer) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while mux.read_cell().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the driver task ends");
        assert!(mux.is_dead());
    }

    /// The driver can publish an end of stream before `MarsConnection::new`
    /// installs its failure hook. The failure still reaches the lifecycle: an
    /// idle connection with recovery negotiated is `BrokenIdle`, so its next
    /// request recovers it, rather than `Live` on a dead transport.
    #[tokio::test]
    async fn a_failure_published_before_activation_leaves_the_connection_broken_idle() {
        let (client_stream, server_stream) = duplex(1024);
        drop(server_stream);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        driver_ended(&mux).await;
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle { generation: 1 }
        ));
        assert!(mars.awaits_recovery());
    }

    /// Recovery makes the recovered connection `Live` before it installs the new
    /// multiplexer's failure hook, so a failure that multiplexer published first
    /// is taken from `Live`, not lost to `Recovering`, which ignores failures:
    /// the connection is `BrokenIdle` at the new generation. A connection closed
    /// while the login ran is not made `Live`.
    #[tokio::test]
    async fn a_recovered_multiplexer_that_already_failed_does_not_stay_live() {
        let (mars, _server) = recoverable_mars();
        mars.on_physical_transport_failure(&|| false);
        *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 1 };
        let (client_stream, server_stream) = duplex(1024);
        drop(server_stream);
        let failed = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        driver_ended(&failed).await;

        assert_eq!(mars.publish_recovered(1, &failed, test_template()), Some(2));
        let state = *mars.lifecycle.lock();
        assert!(
            matches!(
                state,
                ConnectionLifecycleState::BrokenIdle { generation: 2 }
            ),
            "{state:?}"
        );
        assert!(mars.awaits_recovery());

        mars.mark_unrecoverable();
        let (client_stream, _peer) = duplex(1024);
        let live = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        assert_eq!(mars.publish_recovered(2, &live, test_template()), None);
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        ));
        live.abort();
    }

    #[tokio::test]
    async fn reset_carrier_guard_rearms_if_not_dispatched_and_fails_closed_if_dispatched() {
        // Case 1: dropped BEFORE dispatch -> re-arms ResetPhase::Armed.
        let (s1, _p1) = duplex(1024);
        let mars1 = MarsConnection::new(
            SmpMultiplexer::start(Box::new(s1), INITIAL_SMP_WINDOW),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars1.try_prepare_reset(false).unwrap();
        {
            let op = mars1.admit_request(None, true, None, None).await.unwrap();
            assert_eq!(
                op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::Reset)
            );
            // Drop without marking dispatched or acknowledged.
        }
        assert!(matches!(
            *mars1.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                reset: ResetPhase::Armed(ResetConnectionMode::Reset),
                ..
            }
        ));
        assert!(!mars1.is_dead());

        // Case 2: dropped AFTER dispatch without ack -> fails closed (BrokenUnrecoverable).
        let (s2, _p2) = duplex(1024);
        let mars2 = MarsConnection::new(
            SmpMultiplexer::start(Box::new(s2), INITIAL_SMP_WINDOW),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars2.try_prepare_reset(false).unwrap();
        {
            let op = mars2.admit_request(None, true, None, None).await.unwrap();
            let guard = op.reset_guard.as_ref().unwrap();
            (guard.dispatched_hook())();
            // Drop without mark_acknowledged().
        }
        assert!(mars2.is_dead());
    }

    /// Accepts `limit` bytes, then holds every further write pending without
    /// waking (a peer that stopped reading), recording a physical abort.
    struct WedgedStream {
        accepted: usize,
        limit: usize,
        aborted: Arc<AtomicBool>,
    }

    impl tokio::io::AsyncRead for WedgedStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl tokio::io::AsyncWrite for WedgedStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let take = (self.limit - self.accepted).min(buf.len());
            if take == 0 {
                return std::task::Poll::Pending;
            }
            self.accepted += take;
            std::task::Poll::Ready(Ok(take))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl crate::connection::transport::network_transport::Stream for WedgedStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn abort(&mut self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// A peer that stops reading mid-frame cannot hold `close_graceful` open: the
    /// queued shutdown is abandoned at its bound and the physical stream aborted.
    #[tokio::test(start_paused = true)]
    async fn close_graceful_aborts_a_transport_wedged_mid_frame() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgedStream {
                accepted: 0,
                limit: 8,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // Its 16-byte SYN stalls after 8 bytes.
        let session = mux.open_session().unwrap();

        let started = tokio::time::Instant::now();
        let closed = mars.close_graceful().await;
        assert!(matches!(closed, Err(Error::TimeoutError(_))), "{closed:?}");
        assert_eq!(started.elapsed(), GRACEFUL_SHUTDOWN_TIMEOUT);
        assert!(matches!(
            session.recv_data().await,
            Err(Error::ConnectionClosed(_))
        ));
        tokio::task::yield_now().await;
        assert!(aborted.load(Ordering::SeqCst), "physical stream aborted");
    }

    /// A connection dropped rather than closed, while a peer that stopped reading
    /// holds its write, still lets go of the stream once its last handle is gone.
    #[tokio::test(start_paused = true)]
    async fn dropping_a_transport_wedged_mid_frame_aborts_it() {
        let aborted = Arc::new(AtomicBool::new(false));
        let mux = SmpMultiplexer::start(
            Box::new(WedgedStream {
                accepted: 0,
                limit: 8,
                aborted: Arc::clone(&aborted),
            }),
            INITIAL_SMP_WINDOW,
        );
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // Its 16-byte SYN stalls after 8 bytes.
        let session = mux.open_session().unwrap();
        tokio::task::yield_now().await;
        assert!(!aborted.load(Ordering::SeqCst));

        drop(session);
        drop(mars);
        drop(mux);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !aborted.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the physical stream is aborted");
    }

    /// An outer timeout cancelling `TdsClient::close_connection()` while the
    /// driver is wedged mid-frame (or while `close_graceful` is joining cleanup
    /// tasks) drops the inner shutdown timer; the close drop guard must still
    /// abort the multiplexer and mark the primary transport dead even when the
    /// caller retains the client. A non-cancelled graceful close on a healthy
    /// stream must complete cleanly without aborting the stream.
    #[tokio::test(start_paused = true)]
    async fn cancelling_close_connection_aborts_wedged_transport_while_client_retained() {
        use crate::connection::transport::any_transport::AnyTransport;
        use crate::connection::transport::network_transport::NetworkTransport;

        // 1. Cancelled during `mux.shutdown(true)` while driver is wedged mid-frame,
        // with `client` and `mars` both retained.
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let mux = SmpMultiplexer::start(
                Box::new(WedgedStream {
                    accepted: 0,
                    limit: 8,
                    aborted: Arc::clone(&aborted),
                }),
                INITIAL_SMP_WINDOW,
            );
            let template = test_template();
            let ns = create_test_negotiated_settings_internal();
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                template.clone(),
                &ns,
                RecoveryContext::new(),
            );
            let mut client = TdsClient::new_mars_primary_for_test(
                AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
                ns,
                Arc::clone(&mars),
            );
            // 16-byte SYN stalls after 8 bytes so `mux.shutdown(true)` blocks.
            let session = mux.open_session().unwrap();
            tokio::task::yield_now().await;
            assert!(!aborted.load(Ordering::SeqCst));

            let cancelled =
                tokio::time::timeout(Duration::from_millis(100), client.close_connection()).await;
            assert!(
                cancelled.is_err(),
                "outer timeout must cancel wedged close_connection before GRACEFUL_SHUTDOWN_TIMEOUT"
            );

            // Client and MarsConnection are intentionally still retained here.
            assert!(mars.is_dead());
            assert!(client.is_connection_dead());
            assert!(
                client.transport.connection_known_dead(),
                "cancelled primary close_connection must still mark transport known-dead"
            );
            assert!(matches!(
                session.recv_data().await,
                Err(Error::ConnectionClosed(_))
            ));
            tokio::time::timeout(Duration::from_secs(1), async {
                while !aborted.load(Ordering::SeqCst) || mux.read_cell().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(
                "cancelled close_connection must abort the wedged physical stream even while client is retained",
            );
            drop(session);
            drop(client);
            drop(mars);
            drop(mux);
        }

        // 2. Cancelled during the `cleanup_tasks` join phase before reaching `mux.shutdown(true)`.
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let mux = SmpMultiplexer::start(
                Box::new(WedgedStream {
                    accepted: 0,
                    limit: 8,
                    aborted: Arc::clone(&aborted),
                }),
                INITIAL_SMP_WINDOW,
            );
            let template = test_template();
            let ns = create_test_negotiated_settings_internal();
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                template.clone(),
                &ns,
                RecoveryContext::new(),
            );
            let mut client = TdsClient::new_mars_primary_for_test(
                AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
                ns,
                Arc::clone(&mars),
            );
            // Seed a non-retiring pending cleanup task so Phase A blocks until cancelled.
            mars.cleanup_tasks
                .lock()
                .unwrap()
                .spawn(std::future::pending::<()>());
            let session = mux.open_session().unwrap();
            tokio::task::yield_now().await;

            let cancelled =
                tokio::time::timeout(Duration::from_millis(100), client.close_connection()).await;
            assert!(cancelled.is_err());

            // Client and MarsConnection are still retained.
            assert!(mars.is_dead());
            assert!(client.transport.connection_known_dead());
            tokio::time::timeout(Duration::from_secs(1), async {
                while !aborted.load(Ordering::SeqCst) || mux.read_cell().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("cancelling close_connection during cleanup_tasks join must still abort mux");
            drop(session);
            drop(client);
            drop(mars);
            drop(mux);
        }

        // 3. Control: non-cancelled graceful close on a healthy stream completes
        // without calling `stream.abort()`.
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let mux = SmpMultiplexer::start(
                Box::new(WedgedStream {
                    accepted: 0,
                    limit: 4096,
                    aborted: Arc::clone(&aborted),
                }),
                INITIAL_SMP_WINDOW,
            );
            let template = test_template();
            let ns = create_test_negotiated_settings_internal();
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                template.clone(),
                &ns,
                RecoveryContext::new(),
            );
            let mut client = TdsClient::new_mars_primary_for_test(
                AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
                ns,
                Arc::clone(&mars),
            );
            let _session = mux.open_session().unwrap();
            tokio::task::yield_now().await;

            client.close_connection().await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), async {
                while mux.read_cell().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("driver exits cleanly after graceful close");
            assert!(mars.is_dead());
            assert!(client.transport.connection_known_dead());
            assert!(
                !aborted.load(Ordering::SeqCst),
                "clean graceful close must not invoke stream.abort()"
            );
        }
    }

    /// Clean `MarsSessionLease` checkouts reuse the cached `Box<TdsClient>`
    /// allocation, reset per-command state, re-sync environment and transaction
    /// state on change, and hold no `Arc<MarsConnection>` cycle while cached.
    #[tokio::test]
    async fn clean_mars_lease_reuses_client_resets_state_and_avoids_arc_cycle() {
        assert_eq!(size_of::<MarsSessionLease>(), size_of::<usize>());

        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
        let weak_mars = Arc::downgrade(&mars);
        let handle = MarsHandle::new(Arc::clone(&mars));

        let first_ptr = {
            let mut lease = handle.try_acquire_session_now().unwrap().unwrap();
            let ptr = std::ptr::from_ref::<TdsClient>(&lease);
            assert!(lease.mars_synced_env_version().is_some());
            lease.execution_context.set_transaction_descriptor(99);
            // Keep `synced_env_version` intact (`Some(n)`): while
            // `database_change_count` has not moved, `sync_env_into_client`
            // skips copying, so this sentinel survives a clean reuse.
            lease.negotiated_settings.language = "unchanged_sentinel".to_string();
            lease.last_return_status = crate::connection::tds_client::ReturnStatus::Received(7);
            lease.current_result_set_has_been_read_till_end = true;
            lease.release();
            ptr
        };

        assert_eq!(mars.cached_session_count(), 1);
        // Only `mars` and `handle` hold strong refs; the cached client does not.
        assert_eq!(Arc::strong_count(&mars), 2);

        // Unchanged `database_change_count` exercises the fast-path skip (falsifies always-miss).
        {
            let lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            assert_eq!(
                lease.last_return_status,
                crate::connection::tds_client::ReturnStatus::NotReceived
            );
            assert!(!lease.current_result_set_has_been_read_till_end);
            assert_eq!(lease.negotiated_settings.language, "unchanged_sentinel");
            assert_eq!(lease.last_rows_affected(), -1);
            lease.release();
        }

        // Advancing `database_change_count` while cached client holds `Some(n)`
        // must re-sync all five fields (falsifies always-hit `synced.is_some()`).
        let mut batch = create_test_negotiated_settings_internal();
        batch.database = "db_after_reuse".to_string();
        mars.begin_batch_env_mutation();
        mars.commit_batch_env(
            None,
            EnvFields {
                database: true,
                ..EnvFields::default()
            },
            &batch,
        );
        mars.txn_state.lock().unwrap().descriptor = 42;

        {
            let lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            assert_eq!(lease.execution_context.get_transaction_descriptor(), 42);
            assert_eq!(lease.negotiated_settings.database, "db_after_reuse");
            assert_eq!(lease.negotiated_settings.language, ns.language);
            lease.release();
        }

        // Changing login settings while `synced_env_version == Some(n)` matches
        // `database_change_count`: `build_session_client` clones
        // `negotiated_template` (which still has `ns.database`) and must clear
        // `synced_env_version` so `sync_env_into_client` re-applies `db_after_reuse`.
        let new_login = uuid::Uuid::new_v4();
        mars.negotiated_template
            .lock()
            .unwrap()
            .client_connection_id = new_login;
        {
            let lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            assert_eq!(lease.negotiated_settings.client_connection_id, new_login);
            assert_eq!(lease.negotiated_settings.database, "db_after_reuse");
            lease.release();
        }

        // Local ENVCHANGE invalidation isolated from `commit_batch_env`:
        // `apply_env_change_token` clears `synced_env_version` before
        // `SharedEnvState::database_change_count` advances, so an immediate
        // `sync_env_into_client` restores the shared language even at the same count.
        {
            let mut lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            let lang_change = crate::token::tokens::EnvChangeToken {
                sub_type: EnvChangeTokenSubType::Language,
                change_type: crate::token::tokens::EnvChangeContainer::from((
                    ns.language.clone(),
                    "Deutsch".to_string(),
                )),
            };
            lease.apply_env_change_token(&lang_change).unwrap();
            assert_eq!(lease.negotiated_settings.language, "Deutsch");
            mars.sync_env_into_client(&mut lease);
            assert_eq!(lease.negotiated_settings.language, ns.language);
            lease.abort_mars_batch_env_if_dirty();
            lease.release();
        }
        // Clear the uncertainty left by `abort_mars_batch_env_if_dirty` so
        // synchronous `try_acquire_session_now` can run the next check.
        mars.shared_env.lock().unwrap().env_state_uncertain = false;

        // `on_reset_connection_ack` syncs to login defaults and records the new
        // `database_change_count`, so the next checkout skips re-syncing until
        // another env change occurs.
        {
            let mut lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            lease.trigger_reset_ack_for_test();
            assert_eq!(lease.negotiated_settings.database, ns.database);
            assert_eq!(lease.negotiated_settings.language, ns.language);
            lease.negotiated_settings.language = "post_reset_sentinel".to_string();
            lease.release();
        }
        {
            let lease = handle.try_acquire_session_now().unwrap().unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), first_ptr);
            assert_eq!(lease.negotiated_settings.language, "post_reset_sentinel");
            lease.release();
        }

        drop(handle);
        drop(mars);
        assert!(
            weak_mars.upgrade().is_none(),
            "cached TdsClient must not keep MarsConnection alive via an Arc cycle"
        );
    }

    /// The uncontended fast path on `read_txn_barrier`, `lock_txn_barrier`, and
    /// `wait_for_settlements` still honors pre-cancelled handles, expired
    /// deadlines, active settlements, and opposing guards.
    #[tokio::test(start_paused = true)]
    async fn txn_barrier_fast_path_respects_cancel_and_contention() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );

        let cancelled = CancelHandle::new();
        cancelled.cancel();
        assert!(matches!(
            mars.read_txn_barrier(None, Some(&cancelled)).await,
            Err(Error::OperationCancelledError(_))
        ));
        assert!(matches!(
            mars.lock_txn_barrier(None, Some(&cancelled)).await,
            Err(Error::OperationCancelledError(_))
        ));

        // Expired deadline on an uncontended barrier must fall through to
        // `bounded_wait` and report `TimeoutError` rather than taking the lock.
        let past = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(
            mars.read_txn_barrier(Some(past), None).await,
            Err(Error::TimeoutError(_))
        ));
        assert!(matches!(
            mars.lock_txn_barrier(Some(past), None).await,
            Err(Error::TimeoutError(_))
        ));

        // `wait_for_settlements` fast-path only bypasses when `settlements == 0`.
        mars.settlements.fetch_add(1, Ordering::AcqRel);
        let mars_settle = Arc::clone(&mars);
        let settler =
            tokio::spawn(async move { mars_settle.wait_for_settlements(None, None).await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !settler.is_finished(),
            "wait_for_settlements must block while a settlement is in flight"
        );
        mars.settlements.fetch_sub(1, Ordering::AcqRel);
        mars.settled_notify.notify_waiters();
        tokio::time::timeout(Duration::from_secs(5), settler)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let future = tokio::time::Instant::now() + Duration::from_secs(30);
        let write = mars.lock_txn_barrier(Some(future), None).await.unwrap();
        let mars_reader = Arc::clone(&mars);
        let reader = tokio::spawn(async move { mars_reader.read_txn_barrier(None, None).await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!reader.is_finished(), "reader must wait behind write guard");
        drop(write);
        let read = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let mars_writer = Arc::clone(&mars);
        let writer = tokio::spawn(async move { mars_writer.lock_txn_barrier(None, None).await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!writer.is_finished(), "writer must wait behind read guard");
        drop(read);
        let _write = tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// Cold-outlined `MarsSessionLease::sync_post_token_state` settles both
    /// acknowledged resets (unblocking siblings) and withdrawn resets (re-arming
    /// without retiring the connection).
    #[tokio::test]
    async fn mars_lease_sync_post_token_state_settles_ack_and_withdrawal() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let handle = MarsHandle::new(Arc::clone(&mars));

        // 1. Acknowledged reset transitions InFlight -> Idle so siblings can check out.
        mars.try_prepare_reset(false).unwrap();
        let mut carrier = handle.try_acquire_session_now().unwrap().expect("carrier");
        assert!(handle.try_acquire_session_now().unwrap().is_none());
        carrier.set_mars_reset_acked_for_test();
        carrier.sync_post_token_state();
        let sibling = handle
            .try_acquire_session_now()
            .unwrap()
            .expect("acknowledged reset must unblock sibling checkout");
        sibling.release();
        carrier.release();

        // 2. Withdrawn reset re-arms ResetPhase::Armed instead of retiring on drop.
        mars.try_prepare_reset(true).unwrap();
        let mut carrier = handle.try_acquire_session_now().unwrap().expect("carrier");
        carrier.set_mars_reset_withdrawn_for_test();
        carrier.sync_post_token_state();
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                reset: ResetPhase::Armed(ResetConnectionMode::ResetSkipTran),
                ..
            }
        ));
        carrier.release();
        assert!(!mars.is_dead());
    }

    #[tokio::test]
    async fn request_prepared_tvp_stream_sends_cells_and_reuses_statement() {
        use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTypeName};
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::StatusFlags;

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let captured = Arc::clone(&packets);
        let (mut client, mars, peer) = start_mars_duplex_raw(move |_, kind, sql, payload| {
            if kind == 0x03 {
                let mut packets = captured.lock().unwrap();
                packets.push(payload.to_vec());
                if packets.len() == 1 {
                    let mut tokens = vec![0xAC, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x38];
                    tokens.extend_from_slice(&77i32.to_le_bytes());
                    tokens.extend_from_slice(&tds_done_token(0, 0));
                    return DuplexReply::Tokens(tokens);
                }
                return DuplexReply::Tokens(tds_done_token(0, 0).to_vec());
            }
            assert_eq!(sql, "SELECT 1");
            DuplexReply::Tokens(tds_int_row_tokens(1))
        });
        let table = || {
            RpcParameter::data_at_exec_table(
                Some("@t".to_string()),
                StatusFlags::NONE,
                TvpTypeName::new(Some("dbo".to_string()), "Items".to_string()),
                vec![
                    TvpColumnDef::new(SqlType::Int(None)),
                    TvpColumnDef::new(SqlType::VarBinaryMax(None)),
                ],
            )
        };
        let mut req = client.create_request().unwrap();
        let mut stmt = PreparedStatement::new("SELECT COUNT(*) FROM @t");
        let orphan_id = mars.alloc_statement_id();
        mars.insert_prepared_handle(orphan_id, 42);
        let mut orphan = Some(orphan_id);
        let mut released_orphan = None;
        for value in [7, 8] {
            if value == 8 {
                let id = mars.alloc_statement_id();
                mars.insert_prepared_handle(id, 88);
                orphan = Some(id);
                released_orphan = Some(id);
            }
            let status = req
                .begin_execute_prepared(&mut stmt, vec![table()], &mut orphan, ())
                .await
                .unwrap();
            assert!(
                matches!(status, StreamedParamStatus::NeedData { ref param_name } if param_name == "@t")
            );
            assert!(matches!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    req.execute("SELECT 1".to_string(), ())
                )
                .await
                .expect("reentry must fail promptly"),
                Err(Error::UsageError(_))
            ));
            assert!(matches!(
                req.begin_streamed_tvp_cell().await,
                Err(Error::UsageError(_))
            ));
            assert!(matches!(
                req.end_streamed_tvp_cell().await,
                Err(Error::UsageError(_))
            ));
            assert!(matches!(
                req.write_streamed_chunk(b"invalid").await,
                Err(Error::UsageError(_))
            ));
            req.write_streamed_tvp_cells(&[SqlType::Int(Some(value))])
                .await
                .unwrap();
            req.begin_streamed_tvp_cell().await.unwrap();
            assert!(matches!(
                req.write_streamed_tvp_cells(&[SqlType::Int(Some(0))]).await,
                Err(Error::UsageError(_))
            ));
            req.write_streamed_chunk(&[0xAA, 0xBB]).await.unwrap();
            req.end_streamed_tvp_cell().await.unwrap();
            assert!(matches!(
                req.end_execute_prepared_param(&mut stmt, &mut orphan)
                    .await
                    .unwrap(),
                StreamedParamStatus::Complete(_)
            ));
            assert!(orphan.is_none());
            assert_eq!(mars.get_prepared_handle(stmt.id().unwrap()), Some(77));
        }
        assert_eq!(mars.get_prepared_handle(released_orphan.unwrap()), None);
        {
            let packets = packets.lock().unwrap();
            assert_eq!(packets.len(), 3);
            assert!(packets[0].windows(4).any(|w| w == [0xff, 0xff, 13, 0]));
            assert!(packets[1].windows(4).any(|w| w == [0xff, 0xff, 15, 0]));
            assert!(packets[2].windows(4).any(|w| w == [0xff, 0xff, 12, 0]));
            for (payload, value) in [(&packets[0], 7i32), (&packets[2], 8)] {
                assert!(payload.windows(4).any(|w| w == value.to_le_bytes()));
                assert!(payload.windows(2).any(|w| w == [0xAA, 0xBB]));
            }
        }
        req.execute("SELECT 1".to_string(), ()).await.unwrap();
        req.close_query().await.unwrap();
        client.close_connection().await.unwrap();
        peer.abort();
    }

    #[tokio::test]
    async fn parked_prepared_tvp_cancel_or_drop_settles_before_reuse() {
        use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTypeName};
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::StatusFlags;
        use crate::message::transaction_management::TransactionIsolationLevel;

        for cancel in [false, true] {
            for flush in [false, true] {
                let frames = Arc::new(Mutex::new(Vec::new()));
                let observed = Arc::clone(&frames);
                let frame_arrived = Arc::new(tokio::sync::Notify::new());
                let notify = Arc::clone(&frame_arrived);
                let (mut client, mars, peer) = start_mars_duplex_observed(
                    test_template(),
                    create_test_negotiated_settings_internal(),
                    |_, _, sql, _| {
                        assert_eq!(sql, "SELECT 1");
                        DuplexReply::Tokens(tds_int_row_tokens(1))
                    },
                    move |sid, kind, status| {
                        if kind == 0x03 {
                            observed.lock().unwrap().push((sid, status));
                            notify.notify_one();
                        }
                    },
                );
                let mut req = client.create_request().unwrap();
                let mut sibling = client.create_request().unwrap();
                let mut stmt = PreparedStatement::new("SELECT COUNT(*) FROM @t");
                let orphan_id = mars.alloc_statement_id();
                mars.insert_prepared_handle(orphan_id, 42);
                let mut orphan = Some(orphan_id);
                let table = RpcParameter::data_at_exec_table(
                    Some("@t".to_string()),
                    StatusFlags::NONE,
                    TvpTypeName::new(Some("dbo".to_string()), "Items".to_string()),
                    vec![TvpColumnDef::new(SqlType::VarBinaryMax(None))],
                );
                assert!(matches!(
                    req.begin_execute_prepared(&mut stmt, vec![table], &mut orphan, ())
                        .await
                        .unwrap(),
                    StreamedParamStatus::NeedData { .. }
                ));
                req.begin_streamed_tvp_cell().await.unwrap();
                if flush {
                    req.write_streamed_chunk(&vec![0xAB; 8192]).await.unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let notified = frame_arrived.notified();
                            if !frames.lock().unwrap().is_empty() {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await
                    .expect("streamed packet reached the peer");
                }
                assert!(matches!(
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        req.begin_transaction_with_options(
                            TransactionIsolationLevel::ReadCommitted,
                            None,
                            ()
                        )
                    )
                    .await
                    .expect("reentrant transaction must fail promptly"),
                    Err(Error::UsageError(_))
                ));
                sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
                sibling.close_query().await.unwrap();
                let retained = if cancel {
                    req.cancel_streamed_write().await.unwrap();
                    Some(req)
                } else {
                    drop(req);
                    None
                };
                tokio::time::timeout(
                    Duration::from_secs(5),
                    client.wait_for_mars_idle(None, None),
                )
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "parked stream settlement stalled: cancel={cancel} flush={flush} active={}",
                        mars.active_request_count()
                    )
                })
                .unwrap();
                assert!(!mars.is_dead());
                assert_eq!(client.active_mars_request_count(), 0);
                assert!(mars.txn_barrier.try_write().is_ok());
                assert!(stmt.id().is_none());
                assert_eq!(orphan, Some(orphan_id));
                assert_eq!(mars.get_prepared_handle(orphan_id), Some(42));
                if flush {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let notified = frame_arrived.notified();
                            if frames
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|(_, status)| status & 3 == 3)
                            {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await
                    .expect("withdrawal must reach the peer with EOM | IGNORE");
                } else {
                    assert!(frames.lock().unwrap().is_empty());
                }
                sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
                sibling.close_query().await.unwrap();
                drop(retained);
                drop(sibling);
                client.close_connection().await.unwrap();
                peer.abort();
            }
        }
    }

    #[tokio::test]
    async fn request_prepared_stream_validates_narrow_values_after_resync() {
        use crate::datatypes::sql_string::SqlString;
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{StatusFlags, StreamedSqlType};

        const LATIN1: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        let payloads = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let captured = Arc::clone(&payloads);
        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let (mut client, mars, peer) = start_mars_duplex_raw(move |_, kind, sql, payload| {
            if kind == 0x03 {
                captured.lock().unwrap().push(payload.to_vec());
                return DuplexReply::Tokens(tds_int_row_tokens(1));
            }
            assert_eq!(sql, ENV_RESYNC_QUERY);
            probe_count.fetch_add(1, Ordering::SeqCst);
            DuplexReply::Tokens(tds_env_probe_tokens("master", "us_english", LATIN1))
        });
        let stale = SqlCollation::try_from(&JAPANESE[..]).unwrap();
        {
            let mut env = mars.shared_env.lock().unwrap();
            env.database_collation = stale;
            env.login_database_collation = stale;
            env.env_state_uncertain = true;
        }
        mars.negotiated_template.lock().unwrap().database_collation = stale;
        let mut req = client.create_request().unwrap();
        let mut stmt = PreparedStatement::new("SELECT @s, @p");
        let mut orphan = None;
        let params = vec![
            RpcParameter::data_at_exec(
                Some("@s".to_string()),
                StatusFlags::NONE,
                StreamedSqlType::VarBinaryMax,
            ),
            RpcParameter::new(
                Some("@p".to_string()),
                StatusFlags::NONE,
                SqlType::Varchar(Some(SqlString::from_utf8_string("§§§".to_string())), 64),
            )
            .with_narrow_string_byte_limit(4),
        ];
        assert!(matches!(
            req.begin_execute_prepared(&mut stmt, params, &mut orphan, ())
                .await
                .unwrap(),
            StreamedParamStatus::NeedData { .. }
        ));
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        req.write_streamed_chunk(b"ok").await.unwrap();
        assert!(matches!(
            req.end_execute_prepared_param(&mut stmt, &mut orphan)
                .await
                .unwrap(),
            StreamedParamStatus::Complete(StatementResult::Rows)
        ));
        req.close_query().await.unwrap();
        {
            let packets = payloads.lock().unwrap();
            assert_eq!(packets.len(), 1);
            assert!(packets[0].windows(3).any(|w| w == [0xA7, 0xA7, 0xA7]));
            assert!(packets[0].windows(5).any(|w| w == LATIN1));
        }
        client.close_connection().await.unwrap();
        peer.abort();
    }

    #[tokio::test]
    async fn dropped_inflight_request_tvp_write_releases_admission() {
        use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTypeName};
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::StatusFlags;

        let packets = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&packets);
        let arrived = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&arrived);
        let (mut client, mars, peer) = start_mars_duplex_observed(
            test_template(),
            create_test_negotiated_settings_internal(),
            |_, _, sql, _| {
                assert_eq!(sql, "SELECT 1");
                DuplexReply::Tokens(tds_int_row_tokens(1))
            },
            move |_, kind, _| {
                if kind == 0x03 {
                    seen.fetch_add(1, Ordering::SeqCst);
                    notify.notify_one();
                }
            },
        );
        let mut req = client.create_request().unwrap();
        let mut stmt = PreparedStatement::new("SELECT COUNT(*) FROM @t");
        let mut orphan = None;
        let table = RpcParameter::data_at_exec_table(
            Some("@t".to_string()),
            StatusFlags::NONE,
            TvpTypeName::new(Some("dbo".to_string()), "Items".to_string()),
            vec![TvpColumnDef::new(SqlType::VarBinaryMax(None))],
        );
        req.begin_execute_prepared(&mut stmt, vec![table], &mut orphan, ())
            .await
            .unwrap();
        req.begin_streamed_tvp_cell().await.unwrap();
        {
            let bytes = vec![0xA5; 256 * 1024];
            let mut write = std::pin::pin!(req.write_streamed_chunk(&bytes));
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let notified = arrived.notified();
                    if packets.load(Ordering::SeqCst) >= 16 {
                        break;
                    }
                    tokio::select! {
                        result = &mut write => panic!("write finished before credit was exhausted: {result:?}"),
                        _ = notified => {}
                    }
                }
            })
            .await
            .expect("peer must observe a blocked multi-packet write");
        }
        let idle = tokio::time::timeout(
            Duration::from_secs(8),
            client.wait_for_mars_idle(None, None),
        )
        .await
        .expect("interrupted write must release admission");
        assert!(idle.is_ok() || matches!(idle, Err(Error::ConnectionClosed(_))));
        assert_eq!(mars.active_request_count(), 0);
        assert!(stmt.id().is_none());
        if !mars.is_dead() {
            let mut sibling = client.create_request().unwrap();
            sibling.execute("SELECT 1".to_string(), ()).await.unwrap();
            sibling.close_query().await.unwrap();
            client.close_connection().await.unwrap();
        }
        peer.abort();
    }

    #[tokio::test]
    async fn failed_request_tvp_write_releases_retained_request() {
        use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTypeName};
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::StatusFlags;

        let packets = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&packets);
        let arrived = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&arrived);
        let (mut client, mars, peer) = start_mars_duplex_observed(
            test_template(),
            create_test_negotiated_settings_internal(),
            |_, _, _, _| panic!("the streamed RPC must not finish"),
            move |_, kind, _| {
                if kind == 0x03 {
                    seen.fetch_add(1, Ordering::SeqCst);
                    notify.notify_one();
                }
            },
        );
        let mut req = client.create_request().unwrap();
        let mut stmt = PreparedStatement::new("SELECT COUNT(*) FROM @t");
        let mut orphan = None;
        let table = RpcParameter::data_at_exec_table(
            Some("@t".to_string()),
            StatusFlags::NONE,
            TvpTypeName::new(Some("dbo".to_string()), "Items".to_string()),
            vec![TvpColumnDef::new(SqlType::VarBinaryMax(None))],
        );
        req.begin_execute_prepared(&mut stmt, vec![table], &mut orphan, ())
            .await
            .unwrap();
        req.begin_streamed_tvp_cell().await.unwrap();
        let bytes = vec![0xA5; 256 * 1024];
        let mut write = Box::pin(req.write_streamed_chunk(&bytes));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = arrived.notified();
                if packets.load(Ordering::SeqCst) >= 16 {
                    break;
                }
                tokio::select! {
                    result = &mut write => panic!("write finished before disconnect: {result:?}"),
                    _ = notified => {}
                }
            }
        })
        .await
        .expect("peer must observe a blocked multi-packet write");
        peer.abort();
        let result = tokio::time::timeout(Duration::from_secs(5), &mut write)
            .await
            .expect("disconnect must end the write");
        assert!(result.is_err(), "disconnected write succeeded");
        drop(write);
        assert!(mars.is_dead());
        assert!(req.inner.is_none());
        assert_eq!(mars.active_request_count(), 0);
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_secs(5),
                client.wait_for_mars_idle(None, None)
            )
            .await
            .expect("failed write must release admission"),
            Err(Error::ConnectionClosed(_))
        ));
    }

    #[tokio::test]
    async fn request_streamed_rpc_accepts_deferred_value() {
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{StatusFlags, StreamedSqlType};

        for prepared in [false, true] {
            let payloads = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let captured = Arc::clone(&payloads);
            let (mut client, _mars, peer) = start_mars_duplex_raw(move |_, kind, _, payload| {
                assert_eq!(kind, 0x03);
                captured.lock().unwrap().push(payload.to_vec());
                DuplexReply::Tokens(tds_done_token(0, 0).to_vec())
            });
            let mut req = client.create_request().unwrap();
            let mut stmt = PreparedStatement::new("SELECT @a, @b");
            let mut orphan = None;
            let params = vec![
                RpcParameter::data_at_exec(
                    Some("@a".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::VarBinaryMax,
                ),
                RpcParameter::new(
                    Some("@b".to_string()),
                    StatusFlags::NONE,
                    SqlType::Int(None),
                )
                .into_deferred_data_at_exec()
                .unwrap(),
            ];
            let status = if prepared {
                req.begin_execute_prepared(&mut stmt, params, &mut orphan, ())
                    .await
            } else {
                req.begin_sp_executesql("SELECT @a, @b".to_string(), params, ())
                    .await
            }
            .unwrap();
            assert!(
                matches!(status, StreamedParamStatus::NeedData { ref param_name } if param_name == "@a")
            );
            req.write_streamed_chunk(&[0xAA, 0xBB]).await.unwrap();
            let status = if prepared {
                req.end_execute_prepared_param(&mut stmt, &mut orphan).await
            } else {
                req.end_streamed_param().await
            }
            .unwrap();
            assert!(
                matches!(status, StreamedParamStatus::NeedData { ref param_name } if param_name == "@b")
            );
            let value = RpcParameter::new(
                Some("@b".to_string()),
                StatusFlags::NONE,
                SqlType::Int(Some(123)),
            );
            let status = if prepared {
                req.end_execute_prepared_param_with_deferred_value(&mut stmt, &mut orphan, value)
                    .await
            } else {
                req.end_streamed_param_with_deferred_value(value).await
            }
            .unwrap();
            assert!(matches!(status, StreamedParamStatus::Complete(_)));
            {
                let packets = payloads.lock().unwrap();
                assert_eq!(packets.len(), 1);
                assert!(packets[0].windows(4).any(|w| w == [123, 0, 0, 0]));
                assert!(packets[0].windows(2).any(|w| w == [0xAA, 0xBB]));
            }
            assert!(matches!(req.advance().await.unwrap(), StatementResult::End));
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    enum DuplexReply {
        Tokens(Vec<u8>),
        HoldForAttention(Arc<tokio::sync::Notify>),
        DeferredTokens {
            arrived: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            tokens: Vec<u8>,
        },
    }

    fn tds_tabular_packet(tokens: &[u8]) -> Vec<u8> {
        let len = (8 + tokens.len()) as u16;
        let mut pkt = Vec::with_capacity(len as usize);
        pkt.push(0x04); // TabularResult
        pkt.push(0x01); // EOM
        pkt.extend_from_slice(&len.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes()); // SPID
        pkt.push(1); // PacketID
        pkt.push(0); // Window
        pkt.extend_from_slice(tokens);
        pkt
    }

    fn tds_done_token(status: u16, row_count: u64) -> [u8; 13] {
        let mut out = [0u8; 13];
        out[0] = 0xFD;
        out[1..3].copy_from_slice(&status.to_le_bytes());
        out[5..13].copy_from_slice(&row_count.to_le_bytes());
        out
    }

    fn tds_envchange_txn(sub_type: u8, new_desc: Option<u64>, old_desc: Option<u64>) -> Vec<u8> {
        let mut body = vec![sub_type];
        match new_desc {
            Some(v) => {
                body.push(8);
                body.extend_from_slice(&v.to_le_bytes());
            }
            None => body.push(0),
        }
        match old_desc {
            Some(v) => {
                body.push(8);
                body.extend_from_slice(&v.to_le_bytes());
            }
            None => body.push(0),
        }
        let mut token = vec![0xE3];
        token.extend_from_slice(&(body.len() as u16).to_le_bytes());
        token.extend_from_slice(&body);
        token
    }

    fn tds_envchange_str(sub_type: u8, new_val: &str, old_val: &str) -> Vec<u8> {
        let mut body = vec![sub_type];
        for s in [new_val, old_val] {
            let units: Vec<u16> = s.encode_utf16().collect();
            body.push(units.len() as u8);
            for u in units {
                body.extend_from_slice(&u.to_le_bytes());
            }
        }
        let mut token = vec![0xE3];
        token.extend_from_slice(&(body.len() as u16).to_le_bytes());
        token.extend_from_slice(&body);
        token
    }

    fn tds_envchange_collation(new_coll: [u8; 5], old_coll: [u8; 5]) -> Vec<u8> {
        let mut token = Vec::with_capacity(16);
        token.push(0xE3);
        token.extend_from_slice(&13u16.to_le_bytes());
        token.push(7); // SqlCollation
        token.push(5);
        token.extend_from_slice(&new_coll);
        token.push(5);
        token.extend_from_slice(&old_coll);
        token
    }

    fn tds_env_probe_tokens(database: &str, language: &str, collation: [u8; 5]) -> Vec<u8> {
        let mut tokens = Vec::new();
        // COLMETADATA: 3 NVarchar columns (0xE7, max_len=256, collation).
        tokens.push(0x81);
        tokens.extend_from_slice(&3u16.to_le_bytes());
        for _ in 0..3 {
            tokens.extend_from_slice(&0u32.to_le_bytes()); // UserType
            tokens.extend_from_slice(&0u16.to_le_bytes()); // Flags
            tokens.push(0xE7); // NVarChar
            tokens.extend_from_slice(&256u16.to_le_bytes()); // MaxLen
            tokens.extend_from_slice(&collation);
            tokens.push(0); // empty column name
        }
        // ROW: database, language, NULL
        tokens.push(0xD1);
        for s in [database, language] {
            let units: Vec<u16> = s.encode_utf16().collect();
            tokens.extend_from_slice(&((units.len() * 2) as u16).to_le_bytes());
            for u in units {
                tokens.extend_from_slice(&u.to_le_bytes());
            }
        }
        tokens.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NULL
        tokens.extend_from_slice(&tds_done_token(0x0000, 1));
        tokens
    }

    fn tds_int_row_tokens(value: i32) -> Vec<u8> {
        let mut tokens = Vec::new();
        // COLMETADATA: 1 column, INT4TYPE (0x38), name "v".
        tokens.push(0x81);
        tokens.extend_from_slice(&1u16.to_le_bytes());
        tokens.extend_from_slice(&0u32.to_le_bytes()); // UserType
        tokens.extend_from_slice(&0u16.to_le_bytes()); // Flags
        tokens.push(0x38); // Int4
        tokens.push(1); // colname len = 1 char
        tokens.extend_from_slice(&(b'v' as u16).to_le_bytes());
        // ROW: 4-byte LE i32.
        tokens.push(0xD1);
        tokens.extend_from_slice(&value.to_le_bytes());
        // DONE(FINAL)
        tokens.extend_from_slice(&tds_done_token(0x0000, 1));
        tokens
    }

    fn tds_error_done_tokens(number: i32, message: &str) -> Vec<u8> {
        let msg: Vec<u16> = message.encode_utf16().collect();
        let mut body = Vec::new();
        body.extend_from_slice(&number.to_le_bytes());
        body.push(1); // state
        body.push(16); // class (non-fatal)
        body.extend_from_slice(&(msg.len() as u16).to_le_bytes());
        for u in msg {
            body.extend_from_slice(&u.to_le_bytes());
        }
        body.push(0); // server name len
        body.push(0); // proc name len
        body.extend_from_slice(&1u32.to_le_bytes()); // line number
        let mut tokens = vec![0xAA];
        tokens.extend_from_slice(&(body.len() as u16).to_le_bytes());
        tokens.extend_from_slice(&body);
        tokens.extend_from_slice(&tds_done_token(0x0002, 0)); // DONE_ERROR
        tokens
    }

    /// Starts a real MARS primary `TdsClient` over an in-memory `duplex` SMP
    /// peer that answers SQL batches and RPCs with raw TDS token bytes from
    /// `respond`, and answers `ATTENTION` packets with `DONE_ATTN`.
    fn start_mars_duplex<F>(
        respond: F,
    ) -> (TdsClient, Arc<MarsConnection>, tokio::task::JoinHandle<()>)
    where
        F: Fn(u16, u8, &str) -> DuplexReply + Send + Sync + 'static,
    {
        start_mars_duplex_raw(move |sid, pkt_type, sql, _payload| respond(sid, pkt_type, sql))
    }

    fn start_mars_duplex_raw<F>(
        respond: F,
    ) -> (TdsClient, Arc<MarsConnection>, tokio::task::JoinHandle<()>)
    where
        F: Fn(u16, u8, &str, &[u8]) -> DuplexReply + Send + Sync + 'static,
    {
        start_mars_duplex_raw_with_settings(
            test_template(),
            create_test_negotiated_settings_internal(),
            respond,
        )
    }

    fn start_mars_duplex_raw_with_settings<F>(
        template: SmpTransportTemplate,
        ns: NegotiatedSettings,
        respond: F,
    ) -> (TdsClient, Arc<MarsConnection>, tokio::task::JoinHandle<()>)
    where
        F: Fn(u16, u8, &str, &[u8]) -> DuplexReply + Send + Sync + 'static,
    {
        start_mars_duplex_observed(template, ns, respond, |_, _, _| {})
    }

    fn start_mars_duplex_observed<F, O>(
        template: SmpTransportTemplate,
        ns: NegotiatedSettings,
        respond: F,
        observe: O,
    ) -> (TdsClient, Arc<MarsConnection>, tokio::task::JoinHandle<()>)
    where
        F: Fn(u16, u8, &str, &[u8]) -> DuplexReply + Send + Sync + 'static,
        O: Fn(u16, u8, u8) + Send + Sync + 'static,
    {
        use crate::connection::transport::any_transport::AnyTransport;
        use crate::connection::transport::network_transport::NetworkTransport;
        use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_stream, server) = duplex(256 * 1024);
        let (mut server_read, server_write) = tokio::io::split(server);
        let server_write = Arc::new(tokio::sync::Mutex::new(server_write));
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(mux, template.clone(), &ns, RecoveryContext::new());
        let client = TdsClient::new_mars_primary_for_test(
            AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
            ns,
            Arc::clone(&mars),
        );

        let peer = tokio::spawn(async move {
            let mut server_seq: HashMap<u16, u32> = HashMap::new();
            let mut client_seq: HashMap<u16, u32> = HashMap::new();
            let mut message_bufs: HashMap<u16, Vec<u8>> = HashMap::new();
            let mut hdr_buf = [0u8; SMP_HEADER_SIZE];
            while server_read.read_exact(&mut hdr_buf).await.is_ok() {
                let hdr = SmpHeader::decode(&hdr_buf).unwrap();
                let payload_len = (hdr.length as usize).saturating_sub(SMP_HEADER_SIZE);
                let mut payload = vec![0u8; payload_len];
                if payload_len > 0 && server_read.read_exact(&mut payload).await.is_err() {
                    break;
                }
                match hdr.flags {
                    SmpFlags::Syn => {
                        server_seq.insert(hdr.sid, 0);
                        client_seq.insert(hdr.sid, 0);
                        let mut ack = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::ack(hdr.sid, 0, 16).encode(&mut ack);
                        if server_write.lock().await.write_all(&ack).await.is_err() {
                            break;
                        }
                    }
                    SmpFlags::Fin => {
                        let sseq = server_seq.remove(&hdr.sid).unwrap_or(0);
                        let cseq = client_seq.remove(&hdr.sid).unwrap_or(0);
                        message_bufs.remove(&hdr.sid);
                        let mut fin = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::fin(hdr.sid, sseq, cseq + 16).encode(&mut fin);
                        if server_write.lock().await.write_all(&fin).await.is_err() {
                            break;
                        }
                    }
                    SmpFlags::Ack => {}
                    SmpFlags::Data => {
                        client_seq.insert(hdr.sid, hdr.seqnum);
                        if payload.len() < 8 {
                            continue;
                        }
                        let pkt_type = payload[0];
                        let status = payload[1];
                        observe(hdr.sid, pkt_type, status);
                        let mut send_data = |tokens: &[u8]| {
                            let sseq = server_seq.entry(hdr.sid).or_insert(0);
                            *sseq = sseq.wrapping_add(1);
                            let tds = tds_tabular_packet(tokens);
                            let mut shdr = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::data(hdr.sid, tds.len(), *sseq, hdr.seqnum + 16)
                                .unwrap()
                                .encode(&mut shdr);
                            let mut frame = Vec::with_capacity(SMP_HEADER_SIZE + tds.len());
                            frame.extend_from_slice(&shdr);
                            frame.extend_from_slice(&tds);
                            frame
                        };
                        if pkt_type == 0x06 {
                            // ATTENTION -> DONE_ATTN
                            message_bufs.remove(&hdr.sid);
                            let frame = send_data(&tds_done_token(0x0020, 0));
                            if server_write.lock().await.write_all(&frame).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if status & 0x02 != 0 {
                            message_bufs.remove(&hdr.sid);
                            let frame = send_data(&tds_done_token(0, 0));
                            if server_write.lock().await.write_all(&frame).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        let full = message_bufs.entry(hdr.sid).or_default();
                        if full.is_empty() {
                            full.extend_from_slice(&payload);
                        } else {
                            full.extend_from_slice(&payload[8..]);
                        }
                        if status & 0x01 == 0 {
                            continue;
                        }
                        let full_payload = message_bufs.remove(&hdr.sid).unwrap_or_default();
                        let sql = if pkt_type == 0x01 && full_payload.len() >= 12 {
                            let hdr_total =
                                u32::from_le_bytes(full_payload[8..12].try_into().unwrap())
                                    as usize;
                            let text_bytes = full_payload.get(8 + hdr_total..).unwrap_or(&[]);
                            let units: Vec<u16> = text_bytes
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|c| u16::from_le_bytes(*c))
                                .collect();
                            String::from_utf16_lossy(&units)
                        } else {
                            String::new()
                        };
                        match respond(hdr.sid, pkt_type, &sql, &full_payload) {
                            DuplexReply::Tokens(tokens) => {
                                let frame = send_data(&tokens);
                                if server_write.lock().await.write_all(&frame).await.is_err() {
                                    break;
                                }
                            }
                            DuplexReply::HoldForAttention(notify) => {
                                notify.notify_one();
                            }
                            DuplexReply::DeferredTokens {
                                arrived,
                                release,
                                tokens,
                            } => {
                                let frame = send_data(&tokens);
                                let writer = Arc::clone(&server_write);
                                arrived.notify_one();
                                tokio::spawn(async move {
                                    release.notified().await;
                                    let _ = writer.lock().await.write_all(&frame).await;
                                });
                            }
                        }
                    }
                }
            }
        });
        (client, mars, peer)
    }

    /// A completed T-SQL `BEGIN TRAN; COMMIT TRAN` batch sets
    /// `txn_envchange_applied` while it runs, and that per-request flag must be
    /// cleared at the next command boundary on both the primary client and a
    /// retained `MarsSessionLease` (including a cursor RPC boundary). Dropping
    /// a later unrelated autocommit command then settles with ATTENTION and
    /// keeps the MARS connection alive instead of retiring it.
    #[tokio::test]
    async fn completed_tsql_transaction_does_not_taint_later_dropped_autocommit_command() {
        use crate::connection::cursor_ops::CursorClient;
        use crate::cursor::{CursorConcurrency, CursorScrollOption};

        for case in ["primary", "lease_batch", "lease_cursor"] {
            let held = Arc::new(tokio::sync::Notify::new());
            let held_server = Arc::clone(&held);
            let (mut client, mars, peer) = start_mars_duplex(move |_sid, pkt_type, sql| {
                if pkt_type == 0x03 {
                    // Cursor RPC held until dropped.
                    return DuplexReply::HoldForAttention(Arc::clone(&held_server));
                }
                match sql {
                    "BEGIN TRAN; COMMIT TRAN" => {
                        let mut tokens = tds_envchange_txn(8, Some(0x42), None);
                        tokens.extend_from_slice(&tds_envchange_txn(9, None, Some(0x42)));
                        tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                        DuplexReply::Tokens(tokens)
                    }
                    "SELECT SLOW" => DuplexReply::HoldForAttention(Arc::clone(&held_server)),
                    "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                    "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))" => {
                        DuplexReply::Tokens(tds_env_probe_tokens(
                            "master",
                            "us_english",
                            [0x09, 0x04, 0xD0, 0x00, 0x34],
                        ))
                    }
                    other => panic!("{case}: unexpected SQL {other:?}"),
                }
            });

            match case {
                "primary" => {
                    client
                        .execute("BEGIN TRAN; COMMIT TRAN".to_string(), ())
                        .await
                        .unwrap();
                    client.close_query().await.unwrap();
                    assert!(!client.has_active_transaction());

                    tokio::select! {
                        res = client.execute("SELECT SLOW".to_string(), ()) => {
                            panic!("{case}: SELECT SLOW is held: {res:?}");
                        }
                        () = held.notified() => {}
                    }
                    client.wait_for_mars_idle(Some(5), None).await.unwrap();
                }
                "lease_batch" => {
                    let handle = client.mars_handle().unwrap();
                    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
                    lease
                        .execute("BEGIN TRAN; COMMIT TRAN".to_string(), ())
                        .await
                        .unwrap();
                    lease.close_query().await.unwrap();
                    assert!(!client.has_active_transaction());

                    tokio::select! {
                        res = lease.execute("SELECT SLOW".to_string(), ()) => {
                            panic!("{case}: SELECT SLOW is held: {res:?}");
                        }
                        () = held.notified() => {}
                    }
                    lease.release();
                    client.wait_for_mars_idle(Some(5), None).await.unwrap();
                }
                "lease_cursor" => {
                    let handle = client.mars_handle().unwrap();
                    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
                    lease
                        .execute("BEGIN TRAN; COMMIT TRAN".to_string(), ())
                        .await
                        .unwrap();
                    lease.close_query().await.unwrap();
                    assert!(!client.has_active_transaction());

                    tokio::select! {
                        res = lease.cursor_open(
                            "SELECT 1",
                            CursorScrollOption::FORWARD_ONLY,
                            CursorConcurrency::READONLY,
                            1,
                            None,
                            None,
                        ) => {
                            panic!("{case}: cursor_open is held: {res:?}");
                        }
                        () = held.notified() => {}
                    }
                    lease.release();
                    client.wait_for_mars_idle(Some(5), None).await.unwrap();
                }
                _ => unreachable!(),
            }

            assert!(
                !mars.is_dead() && !client.is_connection_dead(),
                "{case}: dropping an unrelated autocommit command must not retire the connection"
            );
            assert_eq!(
                client.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows,
                "{case}: connection must stay usable afterwards"
            );
            client.close_query().await.unwrap();
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// On a retained `MarsSessionLease`, a `NoRows` final statement that changed
    /// the database commits its `batch_env` immediately, and an errored RPC that
    /// left `batch_env` dirty aborts it at the next command boundary instead of
    /// leaking `active_env_mutators` — re-syncing the uncertain environment when
    /// alone and staying uncertain while a sibling runs.
    #[tokio::test]
    async fn retained_lease_settles_batch_env_on_norows_and_aborted_command() {
        let probe_count = Arc::new(AtomicUsize::new(0));
        let probe_capture = Arc::clone(&probe_count);
        let default_coll = [0x09, 0x04, 0xD0, 0x00, 0x34];
        let (mut client, mars, peer) = start_mars_duplex(move |_sid, pkt_type, sql| {
            if pkt_type == 0x03 {
                // sp_executesql fails after changing database.
                let mut tokens = tds_envchange_str(1, "db3", "db2");
                tokens.extend_from_slice(&tds_error_done_tokens(50000, "failed"));
                return DuplexReply::Tokens(tokens);
            }
            match sql {
                "USE db2" => {
                    let mut tokens = tds_envchange_str(1, "db2", "master");
                    // DONE with DONE_COUNT (0x0010) and no DONE_MORE -> StatementResult::NoRows.
                    tokens.extend_from_slice(&tds_done_token(0x0010, 1));
                    DuplexReply::Tokens(tokens)
                }
                "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                q if q == ENV_RESYNC_QUERY => {
                    probe_capture.fetch_add(1, Ordering::SeqCst);
                    DuplexReply::Tokens(tds_env_probe_tokens("db3", "us_english", default_coll))
                }
                other => panic!("unexpected SQL {other:?}"),
            }
        });

        let handle = client.mars_handle().unwrap();
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();

        let res = lease.execute("USE db2".to_string(), ()).await.unwrap();
        assert!(matches!(res, StatementResult::NoRows { .. }), "{res:?}");
        assert!(!lease.has_open_batch());
        assert_eq!(
            mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
            ("db2".to_string(), 0),
            "final NoRows on a retained lease must commit batch_env immediately"
        );

        let err = lease
            .execute_sp_executesql("USE db3; RAISERROR".to_string(), vec![], ())
            .await
            .expect_err("RPC must return SqlServerError");
        assert!(matches!(err, Error::SqlServerError { .. }), "{err:?}");
        assert!(!lease.has_open_batch());

        // Start a fresh command on the same retained lease without calling
        // close_query first: dirty batch_env aborts (clearing active_env_mutators
        // and marking env uncertain), and since the lease is alone it resyncs.
        assert_eq!(
            lease.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        lease.close_query().await.unwrap();
        assert_eq!(probe_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            mars.with_env(|e| (
                e.database.clone(),
                e.active_env_mutators,
                e.env_state_uncertain
            )),
            ("db3".to_string(), 0, false),
            "aborted dirty batch_env must clear active_env_mutators and resync when alone"
        );
        assert_eq!(lease.database(), "db3");

        lease.release();
        client.close_connection().await.unwrap();
        peer.abort();
    }

    /// After idle MARS recovery replaces `negotiated_template` and `template`,
    /// an idle primary client immediately reports the new physical connection's
    /// identity, packet size, version, encryption, and negotiated feature
    /// versions, and `sync_negotiated_and_env` updates its local
    /// `negotiated_settings` (including `server_reported_name`).
    #[tokio::test]
    async fn primary_client_sees_all_recovered_negotiated_settings_and_encryption() {
        use crate::core::NegotiatedEncryptionSetting;
        use crate::message::features::data_classification::DataClassificationFeature;
        use crate::message::features::jsonfeature::JsonFeature;
        use crate::message::features::vectorfeature::VectorFeature;
        use crate::message::login::Feature;
        use crate::token::data_classification::DataClassificationVersion;

        let (mut client, mars, peer) =
            start_mars_duplex(|_sid, _pkt_type, _sql| DuplexReply::Tokens(tds_int_row_tokens(1)));

        let old_id = client.client_connection_id();
        assert!(!client.is_encrypted());
        assert_eq!(client.negotiated_json_version(), None);
        assert_eq!(client.negotiated_vector_version(), 0);
        assert_eq!(client.negotiated_data_classification_version(), None);
        assert_eq!(client.server_reported_name(), None);

        // Simulate idle MARS recovery installing new physical login settings & template.
        let new_id = uuid::Uuid::new_v4();
        let new_version = Version::new(17, 0, 1000, 1);
        let mut recovered = create_test_negotiated_settings_internal();
        recovered.client_connection_id = new_id;
        recovered.session_settings.packet_size = 8000;
        recovered.login_ack_server_version = Some(new_version);
        recovered.server_reported_name = Some("REPLICA_B".to_string());
        let mut json = JsonFeature::default();
        json.deserialize(&[1]).unwrap();
        json.set_acknowledged(true);
        let mut vector = VectorFeature::default();
        vector.deserialize(&[2]).unwrap();
        vector.set_acknowledged(true);
        let mut dc = DataClassificationFeature::new(DataClassificationVersion::Version2);
        dc.deserialize(&[0x02, 0x01]).unwrap();
        dc.set_acknowledged(true);
        recovered.session_settings.supported_features =
            vec![Box::new(json), Box::new(vector), Box::new(dc)];
        *mars.negotiated_template.lock().unwrap() = recovered;
        mars.template.lock().unwrap().encryption = Some(NegotiatedEncryptionSetting::Mandatory);

        // Idle primary getters immediately reflect the replacement physical connection.
        assert_ne!(client.client_connection_id(), old_id);
        assert_eq!(client.client_connection_id(), new_id);
        assert_eq!(client.packet_size(), 8000);
        assert_eq!(client.server_version(), Some(new_version));
        assert!(client.is_encrypted());
        assert_eq!(client.negotiated_json_version(), Some(1));
        assert_eq!(client.negotiated_vector_version(), 2);
        assert_eq!(
            client.negotiated_data_classification_version(),
            Some(DataClassificationVersion::Version2)
        );

        // Primary admission refreshes `negotiated_settings` including `server_reported_name`.
        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        assert_eq!(client.server_reported_name(), Some("REPLICA_B"));
        assert_eq!(client.negotiated_settings.client_connection_id, new_id);
        client.close_query().await.unwrap();

        client.close_connection().await.unwrap();
        peer.abort();
    }

    /// While a `TdsRequest`, `MarsSessionLease`, or admitted primary client has
    /// rows open, `get_collation()` and `collation_code_page()` return that
    /// session's batch-local collation (matching `database()`, `language()`, and
    /// `char_set()`), isolated from a sibling's completed `USE` and reflecting
    /// this session's own uncommitted `USE`. Once idle, `TdsRequest` and the
    /// primary client return the connection's published collation.
    #[tokio::test]
    async fn batch_local_collation_is_isolated_from_sibling_use_across_request_lease_and_primary() {
        // SQL_Latin1_General_CP1_CI_AS (CP 1252) vs Japanese_CI_AS (CP 932).
        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE_BYTES: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        let latin1 = SqlCollation::try_from(&LATIN1_BYTES[..]).unwrap();
        let japanese = SqlCollation::try_from(&JAPANESE_BYTES[..]).unwrap();
        assert_eq!(latin1.code_page(), Some(1252));
        assert_eq!(japanese.code_page(), Some(932));
        assert_ne!(latin1, japanese);

        let start_with_latin1 = || {
            let (mut client, mars, peer) =
                start_mars_duplex(move |_sid, _pkt_type, sql| match sql {
                    "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                    "USE DB2" => {
                        let mut tokens = tds_envchange_str(1, "DB2", "master");
                        tokens.extend_from_slice(&tds_envchange_collation(
                            JAPANESE_BYTES,
                            LATIN1_BYTES,
                        ));
                        tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                        DuplexReply::Tokens(tokens)
                    }
                    "USE DB2; SELECT 1" => {
                        let mut tokens = tds_envchange_str(1, "DB2", "master");
                        tokens.extend_from_slice(&tds_envchange_collation(
                            JAPANESE_BYTES,
                            LATIN1_BYTES,
                        ));
                        tokens.extend_from_slice(&tds_int_row_tokens(1));
                        DuplexReply::Tokens(tokens)
                    }
                    other => panic!("unexpected SQL {other:?}"),
                });
            // Seed both shared_env and primary negotiated_settings with explicit LATIN1.
            mars.shared_env.lock().unwrap().database_collation = latin1;
            mars.shared_env.lock().unwrap().login_database_collation = latin1;
            mars.negotiated_template.lock().unwrap().database_collation = latin1;
            client.negotiated_settings.database_collation = latin1;
            (client, mars, peer)
        };

        // 1. TdsRequest with open rows isolated from sibling USE, then idle reads published.
        {
            let (mut client, _mars, peer) = start_with_latin1();
            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            let mut sib = client.create_request().unwrap();
            sib.execute("USE DB2".to_string(), ()).await.unwrap();
            sib.close_query().await.unwrap();

            assert_eq!(req.database(), "master");
            assert_eq!(
                req.get_collation(),
                latin1,
                "open TdsRequest must keep its batch-local collation"
            );
            assert_eq!(
                client.get_collation(),
                japanese,
                "idle primary must reflect published collation"
            );
            assert_eq!(client.collation_code_page(), Some(932));

            req.close_query().await.unwrap();
            assert_eq!(req.database(), "DB2");
            assert_eq!(
                req.get_collation(),
                japanese,
                "idle TdsRequest falls back to published collation"
            );
            drop(req);
            drop(sib);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2. MarsSessionLease with open rows isolated from sibling USE.
        {
            let (mut client, _mars, peer) = start_with_latin1();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            let mut sib = client.create_request().unwrap();
            sib.execute("USE DB2".to_string(), ()).await.unwrap();
            sib.close_query().await.unwrap();

            assert_eq!(lease.database(), "master");
            assert_eq!(
                lease.get_collation(),
                latin1,
                "open MarsSessionLease must keep its batch-local collation"
            );
            assert_eq!(lease.collation_code_page(), Some(1252));

            lease.close_query().await.unwrap();
            lease.release();
            drop(sib);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Admitted primary with open rows isolated from sibling USE; idle returns published.
        {
            let (mut client, _mars, peer) = start_with_latin1();
            assert_eq!(
                client.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            let mut sib = client.create_request().unwrap();
            sib.execute("USE DB2".to_string(), ()).await.unwrap();
            sib.close_query().await.unwrap();

            assert_eq!(client.database(), "master");
            assert_eq!(client.current_database(), "DB2");
            assert_eq!(
                client.get_collation(),
                latin1,
                "admitted primary must keep its batch-local collation while rows are open"
            );
            assert_eq!(client.collation_code_page(), Some(1252));

            client.close_query().await.unwrap();
            assert_eq!(
                client.get_collation(),
                japanese,
                "idle primary returns published collation after close_query"
            );
            assert_eq!(client.collation_code_page(), Some(932));
            drop(sib);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. Uncommitted own USE DB2; SELECT 1 visible immediately on request, lease, and primary.
        for carrier in ["request", "lease", "primary"] {
            let (mut client, mars, peer) = start_with_latin1();
            match carrier {
                "request" => {
                    let mut req = client.create_request().unwrap();
                    assert_eq!(
                        req.execute("USE DB2; SELECT 1".to_string(), ())
                            .await
                            .unwrap(),
                        StatementResult::Rows
                    );
                    assert_eq!(mars.with_env(|e| e.database_collation), latin1);
                    assert_eq!(req.database(), "DB2", "{carrier}");
                    assert_eq!(
                        req.get_collation(),
                        japanese,
                        "{carrier}: own uncommitted USE must update local collation"
                    );
                    req.close_query().await.unwrap();
                }
                "lease" => {
                    let handle = client.mars_handle().unwrap();
                    let mut lease = handle.acquire_session(false, None, None).await.unwrap();
                    assert_eq!(
                        lease
                            .execute("USE DB2; SELECT 1".to_string(), ())
                            .await
                            .unwrap(),
                        StatementResult::Rows
                    );
                    assert_eq!(mars.with_env(|e| e.database_collation), latin1);
                    assert_eq!(lease.database(), "DB2", "{carrier}");
                    assert_eq!(lease.get_collation(), japanese, "{carrier}");
                    assert_eq!(lease.collation_code_page(), Some(932), "{carrier}");
                    lease.close_query().await.unwrap();
                    lease.release();
                }
                "primary" => {
                    assert_eq!(
                        client
                            .execute("USE DB2; SELECT 1".to_string(), ())
                            .await
                            .unwrap(),
                        StatementResult::Rows
                    );
                    assert_eq!(mars.with_env(|e| e.database_collation), latin1);
                    assert_eq!(client.database(), "DB2", "{carrier}");
                    assert_eq!(client.get_collation(), japanese, "{carrier}");
                    assert_eq!(client.collation_code_page(), Some(932), "{carrier}");
                    client.close_query().await.unwrap();
                }
                _ => unreachable!(),
            }
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// A retained `MarsSessionLease` or `acquire_session_mut` client refreshes
    /// its environment and `database_collation` at new command boundaries after
    /// a sibling's `USE` (syncing published state when another sibling is open
    /// or inside a transaction, and re-syncing via `ENV_RESYNC_QUERY` when
    /// alone), validates streamed-RPC narrow parameters against the current
    /// collation, avoids `ENV_RESYNC_QUERY` under `txn_barrier` in leased
    /// `BEGIN`, and preserves batch-local settings while a response or streamed
    /// write stays open.
    #[tokio::test]
    async fn retained_child_session_refreshes_env_at_command_boundary_and_preserves_open_work() {
        use crate::datatypes::sql_string::SqlString;
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };
        use crate::message::transaction_management::TransactionIsolationLevel;

        // SQL_Latin1_General_CP1_CI_AS (CP 1252) vs Japanese_CI_AS (CP 932).
        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE_BYTES: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        // "日本語" in Shift-JIS (CP 932): 6 bytes; in CP 1252 it degrades to b"???".
        const NIHONGO_CP932: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];
        // "café" in CP 1252: 4 bytes (0xE9); in CP 932 it degrades to b"caf?".
        const CAFE_CP1252: &[u8] = &[0x63, 0x61, 0x66, 0xE9];
        let latin1 = SqlCollation::try_from(&LATIN1_BYTES[..]).unwrap();
        let japanese = SqlCollation::try_from(&JAPANESE_BYTES[..]).unwrap();

        let contains_subslice =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

        let make_server =
            |probe_db: &'static str, probe_lang: &'static str, probe_coll: [u8; 5]| {
                let rpc_payloads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
                let probe_count = Arc::new(AtomicUsize::new(0));
                let rpc_capture = Arc::clone(&rpc_payloads);
                let probe_capture = Arc::clone(&probe_count);
                let (mut client, mars, peer) =
                    start_mars_duplex_raw(move |_sid, pkt_type, sql, payload| {
                        if pkt_type == 0x03 {
                            rpc_capture.lock().unwrap().push(payload.to_vec());
                            return DuplexReply::Tokens(tds_int_row_tokens(1));
                        }
                        if pkt_type == 0x0E {
                            // Transaction Manager BEGIN -> BeginTransaction ENVCHANGE + DONE.
                            let mut tokens = tds_envchange_txn(8, Some(0x1234), None);
                            tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                            return DuplexReply::Tokens(tokens);
                        }
                        match sql {
                            "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                            "USE DB2" => {
                                let mut tokens = tds_envchange_str(1, "DB2", "master");
                                tokens.extend_from_slice(&tds_envchange_str(
                                    2,
                                    "Japanese",
                                    "us_english",
                                ));
                                tokens.extend_from_slice(&tds_envchange_collation(
                                    JAPANESE_BYTES,
                                    LATIN1_BYTES,
                                ));
                                tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(tokens)
                            }
                            "USE DB3" => {
                                let mut tokens = tds_envchange_str(1, "DB3", "DB2");
                                tokens.extend_from_slice(&tds_envchange_str(
                                    2,
                                    "us_english",
                                    "Japanese",
                                ));
                                tokens.extend_from_slice(&tds_envchange_collation(
                                    LATIN1_BYTES,
                                    JAPANESE_BYTES,
                                ));
                                tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(tokens)
                            }
                            q if q == ENV_RESYNC_QUERY => {
                                probe_capture.fetch_add(1, Ordering::SeqCst);
                                DuplexReply::Tokens(tds_env_probe_tokens(
                                    probe_db, probe_lang, probe_coll,
                                ))
                            }
                            other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                        }
                    });
                mars.shared_env.lock().unwrap().database_collation = latin1;
                mars.shared_env.lock().unwrap().login_database_collation = latin1;
                mars.negotiated_template.lock().unwrap().database_collation = latin1;
                client.negotiated_settings.database_collation = latin1;
                (client, mars, peer, rpc_payloads, probe_count)
            };

        let varchar_param = |name: &str, text: &str| {
            RpcParameter::new(
                Some(name.to_string()),
                StatusFlags::NONE,
                SqlType::Varchar(Some(SqlString::from_utf8_string(text.to_string())), 64),
            )
        };

        // 1. Retained MarsSessionLease and acquire_session_mut while another
        // sibling is open (no ENV_PROBE): sync_env_into_client updates the
        // retained session before encoding varchar RPC parameters.
        for carrier in ["lease", "acquire_session_mut"] {
            let (mut client, _mars, peer, rpc_payloads, probe_count) =
                make_server("WRONG", "WRONG", LATIN1_BYTES);
            let handle = client.mars_handle().unwrap();
            let mut holder = client.create_request().unwrap();
            assert_eq!(
                holder.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            let mut switch = client.create_request().unwrap();

            if carrier == "lease" {
                let mut lease = handle.acquire_session(false, None, None).await.unwrap();
                lease.execute("SELECT 1".to_string(), ()).await.unwrap();
                lease.close_query().await.unwrap();

                switch.execute("USE DB2".to_string(), ()).await.unwrap();
                switch.close_query().await.unwrap();

                assert_eq!(
                    lease
                        .execute_sp_executesql(
                            "SELECT @p".to_string(),
                            vec![varchar_param("@p", "日本語")],
                            (),
                        )
                        .await
                        .unwrap(),
                    StatementResult::Rows
                );
                assert_eq!(lease.database(), "DB2", "{carrier}");
                assert_eq!(lease.language(), "Japanese", "{carrier}");
                assert_eq!(lease.get_collation(), japanese, "{carrier}");
                assert!(
                    !lease.take_code_page_conversion_loss(),
                    "{carrier}: CP 932 must encode 日本語 without conversion loss"
                );
                lease.close_query().await.unwrap();
                lease.release();
            } else {
                let mut req = client.create_request().unwrap();
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 1".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();

                switch.execute("USE DB2".to_string(), ()).await.unwrap();
                switch.close_query().await.unwrap();

                assert_eq!(
                    session
                        .execute_sp_executesql(
                            "SELECT @p".to_string(),
                            vec![varchar_param("@p", "日本語")],
                            (),
                        )
                        .await
                        .unwrap(),
                    StatementResult::Rows
                );
                assert_eq!(session.database(), "DB2", "{carrier}");
                assert_eq!(session.language(), "Japanese", "{carrier}");
                assert_eq!(session.get_collation(), japanese, "{carrier}");
                assert!(!session.take_code_page_conversion_loss(), "{carrier}");
                session.close_query().await.unwrap();
                drop(req);
            }

            assert_eq!(
                probe_count.load(Ordering::SeqCst),
                0,
                "{carrier}: sibling holder is still open so ENV_PROBE must not run"
            );
            {
                let payloads = rpc_payloads.lock().unwrap();
                assert_eq!(payloads.len(), 1, "{carrier}");
                assert!(
                    contains_subslice(&payloads[0], NIHONGO_CP932),
                    "{carrier}: RPC wire payload must carry Shift-JIS CP932 bytes, not ???"
                );
                assert!(
                    contains_subslice(&payloads[0], &JAPANESE_BYTES),
                    "{carrier}: RPC TYPE_INFO must carry Japanese collation"
                );
                assert!(
                    !contains_subslice(&payloads[0], b"???"),
                    "{carrier}: RPC wire payload fell back to Latin1 question marks"
                );
            }

            holder.close_query().await.unwrap();
            drop((holder, switch));
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2a. Retained acquire_session_mut when alone after sibling USE:
        // resyncs via ENV_RESYNC_QUERY, clears uncertainty, and encodes CP932.
        {
            let (mut client, _mars, peer, rpc_payloads, probe_count) =
                make_server("DB2", "Japanese", JAPANESE_BYTES);
            let mut req = client.create_request().unwrap();
            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 1".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();
            }
            {
                let mut switch = client.create_request().unwrap();
                switch.execute("USE DB2".to_string(), ()).await.unwrap();
                switch.close_query().await.unwrap();
            }
            assert!(!client.is_environment_known());

            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                assert_eq!(
                    session
                        .execute_sp_executesql(
                            "SELECT @p".to_string(),
                            vec![varchar_param("@p", "日本語")],
                            (),
                        )
                        .await
                        .unwrap(),
                    StatementResult::Rows
                );
                assert_eq!(session.database(), "DB2");
                assert_eq!(session.get_collation(), japanese);
                assert!(!session.take_code_page_conversion_loss());
                session.close_query().await.unwrap();
            }
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(client.is_environment_known());
            assert!(contains_subslice(
                &rpc_payloads.lock().unwrap()[0],
                NIHONGO_CP932
            ));

            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2b. Copy-back on retained MarsSessionLease when alone: lease overlapped
        // sibling's USE DB2 and closed after it so SQL Server copied master/Latin1
        // back. Next command on retained lease resyncs and encodes CP1252 "café".
        {
            let (mut client, _mars, peer, rpc_payloads, probe_count) =
                make_server("master", "us_english", LATIN1_BYTES);
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            {
                let mut switch = client.create_request().unwrap();
                switch.execute("USE DB2".to_string(), ()).await.unwrap();
                switch.close_query().await.unwrap();
            }
            assert_eq!(client.current_database(), "DB2");
            assert!(!client.is_environment_known());

            // Open response preserved until closed:
            assert_eq!(lease.database(), "master");
            assert_eq!(lease.get_collation(), latin1);
            assert!(matches!(
                lease.execute("SELECT 1".to_string(), ()).await,
                Err(Error::UsageError(_))
            ));
            assert_eq!(lease.database(), "master");
            assert_eq!(lease.get_collation(), latin1);

            lease.close_query().await.unwrap();

            // Alone now: resync discovers server copied master/Latin1 back.
            assert_eq!(
                lease
                    .execute_sp_executesql(
                        "SELECT @p".to_string(),
                        vec![varchar_param("@p", "café")],
                        (),
                    )
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(client.is_environment_known());
            assert_eq!(client.current_database(), "master");
            assert_eq!(lease.database(), "master");
            assert_eq!(lease.get_collation(), latin1);
            assert!(!lease.take_code_page_conversion_loss());
            assert!(contains_subslice(
                &rpc_payloads.lock().unwrap()[0],
                CAFE_CP1252
            ));

            lease.close_query().await.unwrap();
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Streamed RPC pre-send narrow-string byte-limit validation on both
        // begin_sp_executesql and begin_execute_prepared uses the updated
        // collation, and an active streamed write preserves its batch-local env
        // against a later sibling USE.
        {
            let (mut client, _mars, peer, rpc_payloads, probe_count) =
                make_server("WRONG", "WRONG", LATIN1_BYTES);
            let handle = client.mars_handle().unwrap();
            let mut holder = client.create_request().unwrap();
            holder.execute("SELECT 1".to_string(), ()).await.unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            lease.execute("SELECT 1".to_string(), ()).await.unwrap();
            lease.close_query().await.unwrap();

            let mut switch = client.create_request().unwrap();
            switch.execute("USE DB2".to_string(), ()).await.unwrap();
            switch.close_query().await.unwrap();

            let make_narrow_and_stream = |limit: usize| {
                vec![
                    RpcParameter::data_at_exec(
                        Some("@s".to_string()),
                        StatusFlags::NONE,
                        StreamedSqlType::VarBinaryMax,
                    ),
                    varchar_param("@p", "日本語").with_narrow_string_byte_limit(limit),
                ]
            };

            // Under Japanese CP 932, "日本語" is 6 bytes > 4 (under stale Latin1
            // it would be 3 bytes "???" <= 4 and pass validation!).
            let err = lease
                .begin_sp_executesql("SELECT @p, @s".to_string(), make_narrow_and_stream(4), ())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::EncodedValueTooLong {
                        actual: 6,
                        maximum: 4
                    }
                ),
                "got {err:?}"
            );

            let mut stmt = PreparedStatement::new("SELECT @p, @s");
            let mut orphan = None;
            let err = lease
                .begin_execute_prepared(&mut stmt, make_narrow_and_stream(4), &mut orphan, ())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::EncodedValueTooLong {
                        actual: 6,
                        maximum: 4
                    }
                ),
                "got {err:?}"
            );
            assert!(
                rpc_payloads.lock().unwrap().is_empty(),
                "rejected streamed calls must not send RPC bytes"
            );

            // Positive control: 6-byte limit passes and opens streamed write in
            // DB2/Japanese; sibling USE DB3 while parked must not mutate lease env.
            let status = lease
                .begin_sp_executesql("SELECT @p, @s".to_string(), make_narrow_and_stream(6), ())
                .await
                .unwrap();
            assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
            assert_eq!(lease.database(), "DB2");
            assert_eq!(lease.get_collation(), japanese);

            switch.execute("USE DB3".to_string(), ()).await.unwrap();
            switch.close_query().await.unwrap();
            assert_eq!(client.current_database(), "DB3");
            assert_eq!(
                lease.database(),
                "DB2",
                "active streamed write must keep batch-local database"
            );
            assert_eq!(
                lease.get_collation(),
                japanese,
                "active streamed write must keep batch-local collation"
            );
            assert!(matches!(
                lease.execute("SELECT 1".to_string(), ()).await,
                Err(Error::UsageError(_))
            ));
            assert_eq!(lease.database(), "DB2");
            assert_eq!(lease.get_collation(), japanese);

            lease.write_streamed_chunk(b"ok").await.unwrap();
            let done = lease.end_streamed_param().await.unwrap();
            assert!(matches!(
                done,
                StreamedParamStatus::Complete(StatementResult::Rows)
            ));
            lease.close_query().await.unwrap();
            assert_eq!(probe_count.load(Ordering::SeqCst), 0);
            assert!(contains_subslice(
                &rpc_payloads.lock().unwrap()[0],
                NIHONGO_CP932
            ));

            lease.release();
            holder.close_query().await.unwrap();
            drop((holder, switch));
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3b. Post-resync re-validation on begin_sp_executesql and
        // begin_execute_prepared: when shared_env is still Latin1 but uncertain
        // and the server's ENV_PROBE reports Japanese CP 932, post-resync
        // re-validation catches the 6-byte limit violation before sending an RPC.
        for prepared in [false, true] {
            let (mut client, mars, peer, rpc_payloads, probe_count) =
                make_server("DB2", "Japanese", JAPANESE_BYTES);
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            lease.execute("SELECT 1".to_string(), ()).await.unwrap();
            lease.close_query().await.unwrap();
            {
                let mut env = mars.shared_env.lock().unwrap();
                env.database = "master".to_string();
                env.database_collation = latin1;
                env.env_state_uncertain = true;
            }
            let params = vec![
                RpcParameter::data_at_exec(
                    Some("@s".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::VarBinaryMax,
                ),
                varchar_param("@p", "日本語").with_narrow_string_byte_limit(4),
            ];
            let err = if prepared {
                let mut stmt = PreparedStatement::new("SELECT @p, @s");
                let mut orphan = None;
                lease
                    .begin_execute_prepared(&mut stmt, params, &mut orphan, ())
                    .await
                    .unwrap_err()
            } else {
                lease
                    .begin_sp_executesql("SELECT @p, @s".to_string(), params, ())
                    .await
                    .unwrap_err()
            };
            assert!(
                matches!(
                    err,
                    Error::EncodedValueTooLong {
                        actual: 6,
                        maximum: 4
                    }
                ),
                "prepared={prepared}: got {err:?}"
            );
            assert_eq!(probe_count.load(Ordering::SeqCst), 1, "prepared={prepared}");
            assert!(
                rpc_payloads.lock().unwrap().is_empty(),
                "prepared={prepared}: post-resync rejection must send no RPC"
            );

            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. MarsSessionLease::begin_transaction under txn_barrier write lock
        // while alone and env_state_uncertain == true must NOT invoke ENV_PROBE
        // (which would deadlock on txn_barrier), and still refreshes shared_env.
        {
            let (mut client, _mars, peer, _rpc_payloads, probe_count) =
                make_server("DB2", "Japanese", JAPANESE_BYTES);
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            lease.execute("SELECT 1".to_string(), ()).await.unwrap();
            lease.close_query().await.unwrap();
            {
                let mut switch = client.create_request().unwrap();
                switch.execute("USE DB2".to_string(), ()).await.unwrap();
                switch.close_query().await.unwrap();
            }
            assert!(!client.is_environment_known());

            tokio::time::timeout(
                Duration::from_secs(5),
                lease.begin_transaction(TransactionIsolationLevel::ReadCommitted, None),
            )
            .await
            .expect("leased BEGIN must not deadlock on txn_barrier")
            .unwrap();
            assert_eq!(probe_count.load(Ordering::SeqCst), 0);
            assert_eq!(lease.database(), "DB2");
            assert_eq!(lease.get_collation(), japanese);

            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// When admission's `ENV_RESYNC_QUERY` is invalidated by a concurrent `USE`
    /// that finishes before the probe returns, the command that already ran
    /// that admission (`TdsRequest` command methods, `acquire_session_mut`, and
    /// `MarsHandle::acquire_session`) must NOT fire a spurious second
    /// `ENV_RESYNC_QUERY`: the concurrent `USE` stays published and
    /// `is_environment_known()` stays `false` until the next command. Meanwhile,
    /// subsequent commands on retained `MarsSessionLease` / `acquire_session_mut`
    /// sessions (including after an early error or open-rows handoff from
    /// `TdsRequest`, or after an overlapping sibling closes) still resync.
    #[tokio::test]
    async fn request_command_does_not_double_resync_when_probe_invalidated_while_retained_sessions_still_resync()
     {
        use crate::datatypes::sql_string::SqlString;
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };

        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE_BYTES: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        let latin1 = SqlCollation::try_from(&LATIN1_BYTES[..]).unwrap();

        let make_gated_server = |probe_db_first: &'static str, probe_db_second: &'static str| {
            let probe_count = Arc::new(AtomicUsize::new(0));
            let probe_arrived = Arc::new(tokio::sync::Notify::new());
            let probe_release = Arc::new(tokio::sync::Notify::new());
            let gate_first = Arc::new(AtomicBool::new(true));

            let pc = Arc::clone(&probe_count);
            let pa = Arc::clone(&probe_arrived);
            let pr = Arc::clone(&probe_release);
            let gf = Arc::clone(&gate_first);

            let (mut client, mars, peer) =
                start_mars_duplex_raw(move |_sid, pkt_type, sql, _payload| {
                    if pkt_type == 0x03 {
                        return DuplexReply::Tokens(tds_int_row_tokens(1));
                    }
                    match sql {
                        "SELECT 1" | "SELECT 2" | "SELECT 3" => {
                            DuplexReply::Tokens(tds_int_row_tokens(1))
                        }
                        "USE C_DB" => {
                            let mut tokens = tds_envchange_str(1, "C_DB", "B_DB");
                            tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                            DuplexReply::Tokens(tokens)
                        }
                        "USE DB2" => {
                            let mut tokens = tds_envchange_str(1, "DB2", "master");
                            tokens.extend_from_slice(&tds_envchange_collation(
                                JAPANESE_BYTES,
                                LATIN1_BYTES,
                            ));
                            tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                            DuplexReply::Tokens(tokens)
                        }
                        q if q == ENV_RESYNC_QUERY => {
                            let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 1 && gf.load(Ordering::SeqCst) {
                                DuplexReply::DeferredTokens {
                                    arrived: Arc::clone(&pa),
                                    release: Arc::clone(&pr),
                                    tokens: tds_env_probe_tokens(
                                        probe_db_first,
                                        "us_english",
                                        LATIN1_BYTES,
                                    ),
                                }
                            } else {
                                DuplexReply::Tokens(tds_env_probe_tokens(
                                    if n == 1 {
                                        probe_db_first
                                    } else {
                                        probe_db_second
                                    },
                                    "us_english",
                                    LATIN1_BYTES,
                                ))
                            }
                        }
                        other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                    }
                });
            mars.shared_env.lock().unwrap().database_collation = latin1;
            mars.shared_env.lock().unwrap().login_database_collation = latin1;
            mars.negotiated_template.lock().unwrap().database_collation = latin1;
            client.negotiated_settings.database_collation = latin1;
            (
                client,
                mars,
                peer,
                probe_count,
                probe_arrived,
                probe_release,
                gate_first,
            )
        };

        // 1. TdsRequest command entry points: when prepare_for_command's ENV_PROBE #1
        // is invalidated by a concurrent USE C_DB that finishes before probe #1
        // returns, the same command must NOT fire a second ENV_PROBE.
        for path in [
            "execute",
            "execute_sp_executesql",
            "execute_stored_procedure",
            "execute_prepared",
            "begin_sp_executesql",
            "begin_execute_prepared",
        ] {
            let (mut client, mars, peer, probe_count, probe_arrived, probe_release, _gate) =
                make_gated_server("A_DB", "D_DB");
            {
                let mut env = mars.shared_env.lock().unwrap();
                env.database = "B_DB".to_string();
                env.env_state_uncertain = true;
            }
            let mut probing = client.create_request().unwrap();
            let mut changing = client.create_request().unwrap();

            let ((), ()) = tokio::join!(
                async {
                    match path {
                        "execute" => {
                            assert_eq!(
                                probing.execute("SELECT 2".to_string(), ()).await.unwrap(),
                                StatementResult::Rows
                            );
                        }
                        "execute_sp_executesql" => {
                            assert_eq!(
                                probing
                                    .execute_sp_executesql("SELECT 2".to_string(), vec![], ())
                                    .await
                                    .unwrap(),
                                StatementResult::Rows
                            );
                        }
                        "execute_stored_procedure" => {
                            assert_eq!(
                                probing
                                    .execute_stored_procedure(
                                        "dbo.sp_probe_test".to_string(),
                                        None,
                                        None,
                                        (),
                                    )
                                    .await
                                    .unwrap(),
                                StatementResult::Rows
                            );
                        }
                        "execute_prepared" => {
                            let mut stmt = PreparedStatement::new("SELECT 2");
                            let mut orphan = None;
                            assert_eq!(
                                probing
                                    .execute_prepared(&mut stmt, vec![], &mut orphan, ())
                                    .await
                                    .unwrap(),
                                StatementResult::Rows
                            );
                        }
                        "begin_sp_executesql" => {
                            let status = probing
                                .begin_sp_executesql(
                                    "SELECT @s".to_string(),
                                    vec![RpcParameter::data_at_exec(
                                        Some("@s".to_string()),
                                        StatusFlags::NONE,
                                        StreamedSqlType::VarBinaryMax,
                                    )],
                                    (),
                                )
                                .await
                                .unwrap();
                            assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                            probing.write_streamed_chunk(b"x").await.unwrap();
                            let done = probing.end_streamed_param().await.unwrap();
                            assert!(matches!(
                                done,
                                StreamedParamStatus::Complete(StatementResult::Rows)
                            ));
                        }
                        "begin_execute_prepared" => {
                            let mut stmt = PreparedStatement::new("SELECT @s");
                            let mut orphan = None;
                            let status = probing
                                .begin_execute_prepared(
                                    &mut stmt,
                                    vec![RpcParameter::data_at_exec(
                                        Some("@s".to_string()),
                                        StatusFlags::NONE,
                                        StreamedSqlType::VarBinaryMax,
                                    )],
                                    &mut orphan,
                                    (),
                                )
                                .await
                                .unwrap();
                            assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                            probing.write_streamed_chunk(b"x").await.unwrap();
                            assert!(matches!(
                                probing
                                    .end_execute_prepared_param(&mut stmt, &mut orphan)
                                    .await
                                    .unwrap(),
                                StreamedParamStatus::Complete(StatementResult::Rows)
                            ));
                        }
                        _ => unreachable!(),
                    }
                    probing.close_query().await.unwrap();
                },
                async {
                    probe_arrived.notified().await;
                    changing.execute("USE C_DB".to_string(), ()).await.unwrap();
                    changing.close_query().await.unwrap();
                    probe_release.notify_one();
                }
            );

            assert_eq!(
                probe_count.load(Ordering::SeqCst),
                1,
                "{path}: same command fired a spurious second ENV_PROBE"
            );
            assert_eq!(
                client.current_database(),
                "C_DB",
                "{path}: stale probe answer overwrote C_DB"
            );
            assert!(
                !client.is_environment_known(),
                "{path}: invalidated probe must leave environment uncertain for next command"
            );

            // Next command runs ENV_PROBE #2 and adopts D_DB.
            probing.execute("SELECT 3".to_string(), ()).await.unwrap();
            probing.close_query().await.unwrap();
            assert_eq!(probe_count.load(Ordering::SeqCst), 2, "{path}");
            assert_eq!(client.current_database(), "D_DB", "{path}");
            assert!(client.is_environment_known(), "{path}");

            drop((probing, changing));
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2. acquire_session_mut and MarsHandle::acquire_session: when checkout's
        // ENV_PROBE #1 is invalidated by concurrent USE C_DB, immediate command #1
        // does not fire a duplicate probe; subsequent command #2 does resync.
        for carrier in ["acquire_session_mut", "acquire_session"] {
            let (mut client, mars, peer, probe_count, probe_arrived, probe_release, _gate) =
                make_gated_server("A_DB", "D_DB");
            {
                let mut env = mars.shared_env.lock().unwrap();
                env.database = "B_DB".to_string();
                env.env_state_uncertain = true;
            }
            let mut changing = client.create_request().unwrap();

            if carrier == "acquire_session_mut" {
                let mut req = client.create_request().unwrap();
                let ((), ()) = tokio::join!(
                    async {
                        let session = req.acquire_session_mut(true, None, None).await.unwrap();
                        assert_eq!(
                            session.execute("SELECT 2".to_string(), ()).await.unwrap(),
                            StatementResult::Rows
                        );
                        session.close_query().await.unwrap();
                    },
                    async {
                        probe_arrived.notified().await;
                        changing.execute("USE C_DB".to_string(), ()).await.unwrap();
                        changing.close_query().await.unwrap();
                        probe_release.notify_one();
                    }
                );
                assert_eq!(probe_count.load(Ordering::SeqCst), 1, "{carrier}");
                assert_eq!(client.current_database(), "C_DB", "{carrier}");
                assert!(!client.is_environment_known(), "{carrier}");

                // Second command on the retained acquire_session_mut resyncs.
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 3".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();
                assert_eq!(probe_count.load(Ordering::SeqCst), 2, "{carrier}");
                assert_eq!(client.current_database(), "D_DB", "{carrier}");
                assert!(client.is_environment_known(), "{carrier}");
                drop(req);
            } else {
                let handle = client.mars_handle().unwrap();
                let (lease, ()) = tokio::join!(
                    async {
                        let mut lease = handle.acquire_session(true, None, None).await.unwrap();
                        assert_eq!(
                            lease.execute("SELECT 2".to_string(), ()).await.unwrap(),
                            StatementResult::Rows
                        );
                        lease.close_query().await.unwrap();
                        lease
                    },
                    async {
                        probe_arrived.notified().await;
                        changing.execute("USE C_DB".to_string(), ()).await.unwrap();
                        changing.close_query().await.unwrap();
                        probe_release.notify_one();
                    }
                );
                assert_eq!(probe_count.load(Ordering::SeqCst), 1, "{carrier}");
                assert_eq!(client.current_database(), "C_DB", "{carrier}");
                assert!(!client.is_environment_known(), "{carrier}");

                let mut lease = lease;
                lease.execute("SELECT 3".to_string(), ()).await.unwrap();
                lease.close_query().await.unwrap();
                assert_eq!(probe_count.load(Ordering::SeqCst), 2, "{carrier}");
                assert_eq!(client.current_database(), "D_DB", "{carrier}");
                assert!(client.is_environment_known(), "{carrier}");
                lease.release();
            }

            drop(changing);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2b. If a NEW sibling USE completes AFTER checkout returned with a
        // discarded ENV_PROBE #1 (advancing database_change_count), command #1
        // on the checked-out lease must NOT skip resync.
        {
            let (mut client, mars, peer, probe_count, probe_arrived, probe_release, _gate) =
                make_gated_server("A_DB", "D_DB");
            {
                let mut env = mars.shared_env.lock().unwrap();
                env.database = "B_DB".to_string();
                env.env_state_uncertain = true;
            }
            let handle = client.mars_handle().unwrap();
            let mut changing = client.create_request().unwrap();
            let (mut lease, ()) = tokio::join!(
                async { handle.acquire_session(true, None, None).await.unwrap() },
                async {
                    probe_arrived.notified().await;
                    changing.execute("USE C_DB".to_string(), ()).await.unwrap();
                    changing.close_query().await.unwrap();
                    probe_release.notify_one();
                }
            );
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);

            // Another USE completes AFTER acquire_session returned:
            changing.execute("USE DB2".to_string(), ()).await.unwrap();
            changing.close_query().await.unwrap();
            assert!(!client.is_environment_known());

            lease.execute("SELECT 2".to_string(), ()).await.unwrap();
            lease.close_query().await.unwrap();
            assert_eq!(
                probe_count.load(Ordering::SeqCst),
                2,
                "post-checkout sibling USE must invalidate one-shot skip"
            );
            assert_eq!(client.current_database(), "D_DB");
            assert!(client.is_environment_known());

            lease.release();
            drop(changing);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3a. Early error from TdsRequest::begin_sp_executesql (before
        // check_connection) must not leak suppression onto a later
        // acquire_session_mut command.
        {
            let (mut client, _mars, peer, probe_count, _pa, _pr, gate_first) =
                make_gated_server("DB2", "DB2");
            gate_first.store(false, Ordering::SeqCst);

            let mut req = client.create_request().unwrap();
            let bad = vec![
                RpcParameter::data_at_exec(
                    Some("@s".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::VarBinaryMax,
                ),
                RpcParameter::new(
                    Some("@p".to_string()),
                    StatusFlags::NONE,
                    SqlType::Varchar(Some(SqlString::from_utf8_string("abcdef".to_string())), 64),
                )
                .with_narrow_string_byte_limit(2),
            ];
            let err = req
                .begin_sp_executesql("SELECT @s, @p".to_string(), bad, ())
                .await
                .unwrap_err();
            assert!(matches!(err, Error::EncodedValueTooLong { .. }), "{err:?}");

            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 1".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();
            }
            {
                let mut sib = client.create_request().unwrap();
                sib.execute("USE DB2".to_string(), ()).await.unwrap();
                sib.close_query().await.unwrap();
            }
            assert!(!client.is_environment_known());

            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 2".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();
            }
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(client.is_environment_known());

            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3b. TdsRequest::execute leaving rows open (self.inner stays attached)
        // clears in_request_command on exit so a later command on the same
        // session via acquire_session_mut still resyncs after a sibling USE.
        {
            let (mut client, _mars, peer, probe_count, _pa, _pr, gate_first) =
                make_gated_server("DB2", "DB2");
            gate_first.store(false, Ordering::SeqCst);

            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.close_query().await.unwrap();
            }
            {
                let mut sib = client.create_request().unwrap();
                sib.execute("USE DB2".to_string(), ()).await.unwrap();
                sib.close_query().await.unwrap();
            }
            assert!(!client.is_environment_known());

            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                session.execute("SELECT 2".to_string(), ()).await.unwrap();
                session.close_query().await.unwrap();
            }
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(client.is_environment_known());

            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3c. MarsSessionLease acquired beside an active sibling while
        // env_state_uncertain is true did not probe at checkout; once the
        // sibling closes, the lease's first command resyncs.
        {
            let (mut client, mars, peer, probe_count, _pa, _pr, gate_first) =
                make_gated_server("DB2", "DB2");
            gate_first.store(false, Ordering::SeqCst);

            let mut sibling = client.create_request().unwrap();
            assert_eq!(
                sibling.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            mars.shared_env.lock().unwrap().env_state_uncertain = true;

            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(probe_count.load(Ordering::SeqCst), 0);

            sibling.close_query().await.unwrap();
            drop(sibling);
            assert!(!client.is_environment_known());

            lease.execute("SELECT 2".to_string(), ()).await.unwrap();
            lease.close_query().await.unwrap();
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(client.is_environment_known());
            assert_eq!(lease.database(), "DB2");

            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// `TdsRequest::complete_current_result` must preserve `TdsClient` parity
    /// after automatic session release clears `inner`: `false` before any
    /// command or mid-result/between result sets, and `true` after a single-
    /// result query, final multi-result set, DML `NoRows`, `close_query`, or
    /// settled RPC `DONEINPROC` finishes and releases its session.
    #[tokio::test]
    async fn request_complete_current_result_matches_client_after_automatic_session_release() {
        use crate::message::transaction_management::TransactionIsolationLevel;

        let (mut client, _mars, peer) = start_mars_duplex(|_sid, pkt_type, sql| {
            if pkt_type == 0x0E {
                let mut tokens = tds_envchange_txn(8, Some(0x5555), None);
                tokens.extend_from_slice(&tds_done_token(0x0000, 0));
                return DuplexReply::Tokens(tokens);
            }
            if pkt_type == 0x03 {
                // RPC returning 1 row + DONEINPROC (0xFF, status 0x0010) + DONEPROC (0xFE, status 0x0000).
                let mut tokens = Vec::new();
                tokens.push(0x81);
                tokens.extend_from_slice(&1u16.to_le_bytes());
                tokens.extend_from_slice(&0u32.to_le_bytes());
                tokens.extend_from_slice(&0u16.to_le_bytes());
                tokens.push(0x38);
                tokens.push(1);
                tokens.extend_from_slice(&(b'v' as u16).to_le_bytes());
                tokens.push(0xD1);
                tokens.extend_from_slice(&9i32.to_le_bytes());
                // DONEINPROC (0xFF) with DONE_MORE | DONE_COUNT (0x0011), as SQL Server sends before DONEPROC
                let mut done_in_proc = [0u8; 13];
                done_in_proc[0] = 0xFF;
                done_in_proc[1..3].copy_from_slice(&0x0011u16.to_le_bytes());
                done_in_proc[5..13].copy_from_slice(&1u64.to_le_bytes());
                tokens.extend_from_slice(&done_in_proc);
                // DONEPROC (0xFE) final
                let mut done_proc = [0u8; 13];
                done_proc[0] = 0xFE;
                tokens.extend_from_slice(&done_proc);
                return DuplexReply::Tokens(tokens);
            }
            match sql {
                "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                "SELECT 1; SELECT 2" => {
                    let mut tokens = Vec::new();
                    // Result set 1 with DONE_MORE (0x0001).
                    tokens.push(0x81);
                    tokens.extend_from_slice(&1u16.to_le_bytes());
                    tokens.extend_from_slice(&0u32.to_le_bytes());
                    tokens.extend_from_slice(&0u16.to_le_bytes());
                    tokens.push(0x38);
                    tokens.push(1);
                    tokens.extend_from_slice(&(b'a' as u16).to_le_bytes());
                    tokens.push(0xD1);
                    tokens.extend_from_slice(&1i32.to_le_bytes());
                    tokens.extend_from_slice(&tds_done_token(0x0001, 1));
                    // Result set 2 with final DONE.
                    tokens.extend_from_slice(&tds_int_row_tokens(2));
                    DuplexReply::Tokens(tokens)
                }
                "UPDATE t SET v = 1" => DuplexReply::Tokens(tds_done_token(0x0010, 3).to_vec()),
                other => panic!("unexpected SQL {other:?}"),
            }
        });

        let mut req = client.create_request().unwrap();

        // 1. Fresh request and fresh primary client both return Ok(false).
        assert!(!client.complete_current_result().await.unwrap());
        assert!(!req.complete_current_result().await.unwrap());

        // 2. Single-result query exhausted through None releases inner and returns Ok(true).
        assert_eq!(
            client.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert!(!client.complete_current_result().await.unwrap());
        assert!(client.next_row().await.unwrap().is_some());
        assert!(client.next_row().await.unwrap().is_none());
        assert!(client.complete_current_result().await.unwrap());
        assert!(client.complete_current_result().await.unwrap());
        assert!(!client.complete_failed_statement().await.unwrap());

        assert_eq!(
            req.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert!(!req.complete_current_result().await.unwrap());
        assert!(req.next_row().await.unwrap().is_some());
        assert!(req.next_row().await.unwrap().is_none());
        assert!(
            req.inner.is_none(),
            "single-result query must release its session once exhausted"
        );
        assert!(
            req.complete_current_result().await.unwrap(),
            "TdsRequest::complete_current_result must return true after automatic session release"
        );
        assert!(req.complete_current_result().await.unwrap());
        assert!(!req.complete_failed_statement().await.unwrap());

        // 3. Multi-result query: false after RS1, true after RS2 releases inner.
        assert_eq!(
            req.execute("SELECT 1; SELECT 2".to_string(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert!(req.next_row().await.unwrap().is_some());
        assert!(req.next_row().await.unwrap().is_none());
        assert!(req.inner.is_some());
        assert!(!req.complete_current_result().await.unwrap());
        assert!(req.advance_to_rows().await.unwrap());
        assert!(req.next_row().await.unwrap().is_some());
        assert!(req.next_row().await.unwrap().is_none());
        assert!(req.inner.is_none());
        assert!(req.complete_current_result().await.unwrap());

        // 4. RPC with DONEINPROC + DONEPROC: complete_current_result settles
        // DONEPROC, releases inner, and stays true on repeat call.
        assert_eq!(
            req.execute_sp_executesql("SELECT 9".to_string(), vec![], ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert!(req.next_row().await.unwrap().is_some());
        assert!(req.next_row().await.unwrap().is_none());
        assert!(req.inner.is_some());
        assert!(req.complete_current_result().await.unwrap());
        assert!(req.inner.is_none());
        assert!(req.complete_current_result().await.unwrap());

        // 5. DML NoRows consumed inside execute releases inner and returns true.
        assert_eq!(
            req.execute("UPDATE t SET v = 1".to_string(), ())
                .await
                .unwrap(),
            StatementResult::NoRows {
                rows_affected: Some(3)
            }
        );
        assert!(req.inner.is_none());
        assert!(req.complete_current_result().await.unwrap());

        // 6. close_query releases inner and leaves complete_current_result true.
        assert_eq!(
            req.execute("SELECT 1".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        req.close_query().await.unwrap();
        assert!(req.inner.is_none());
        assert!(req.complete_current_result().await.unwrap());

        // 7. send_begin (sent) resets completion state like TdsClient::begin_command;
        // begin_transaction_if_none returning Ok(false) preserves it.
        req.begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .unwrap();
        assert!(!req.complete_current_result().await.unwrap());

        assert_eq!(
            req.execute("UPDATE t SET v = 1".to_string(), ())
                .await
                .unwrap(),
            StatementResult::NoRows {
                rows_affected: Some(3)
            }
        );
        assert!(req.complete_current_result().await.unwrap());
        assert!(
            !req.begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap()
        );
        assert!(req.complete_current_result().await.unwrap());

        drop(req);
        client.close_connection().await.unwrap();
        peer.abort();
    }

    /// A warmed Always Encrypted `query_metadata_cache` entry for database A
    /// must be bypassed whenever the requesting MARS session overlapped another
    /// request — including when a sibling ran `USE B; SELECT ...` whose final
    /// DONE is still unread (so `shared_env` still says A and
    /// `is_environment_known()` is still true). Both overlap orders (admitted
    /// while the sibling is open, or sibling admitted after this request) must
    /// bypass the cache and receive B's encryption metadata instead of A's,
    /// without overwriting A's cache entry; an alone request in A still hits.
    #[tokio::test]
    async fn describe_cache_bypasses_warmed_entry_beside_unread_sibling_database_switch() {
        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

        fn tds_describe_tokens(database_id: i32) -> Vec<u8> {
            let mut t = Vec::new();
            // Result set 1: 9 columns (4 INT4, 2 VARBINARY, 3 NVARCHAR).
            t.push(0x81);
            t.extend_from_slice(&9u16.to_le_bytes());
            for col in 0..9 {
                t.extend_from_slice(&0u32.to_le_bytes());
                t.extend_from_slice(&0u16.to_le_bytes());
                match col {
                    0..=3 => t.push(0x38), // Int4
                    4 | 5 => {
                        t.push(0xA5); // BigVarBinary
                        t.extend_from_slice(&64u16.to_le_bytes());
                    }
                    _ => {
                        t.push(0xE7); // NVarChar
                        t.extend_from_slice(&64u16.to_le_bytes());
                        t.extend_from_slice(&LATIN1_BYTES);
                    }
                }
                t.push(0); // empty column name
            }
            // One CEK row carrying `database_id` (ordinal 0, db_id, cek_id=10, ver=1, md_ver=8B, enc=4B, provider/path/alg).
            t.push(0xD1);
            for v in [0i32, database_id, 10, 1] {
                t.extend_from_slice(&v.to_le_bytes());
            }
            // md_version (8 bytes)
            t.extend_from_slice(&8u16.to_le_bytes());
            t.extend_from_slice(&[0x01; 8]);
            // encrypted_key (4 bytes)
            t.extend_from_slice(&4u16.to_le_bytes());
            t.extend_from_slice(&[0xAA; 4]);
            for s in ["PROV", "PATH", "RSA_OAEP"] {
                let units: Vec<u16> = s.encode_utf16().collect();
                t.extend_from_slice(&((units.len() * 2) as u16).to_le_bytes());
                for u in units {
                    t.extend_from_slice(&u.to_le_bytes());
                }
            }
            // DONE(DONE_MORE)
            t.extend_from_slice(&tds_done_token(0x0001, 1));
            // Result set 2: 0 parameter rows (empty metadata + DONE final).
            t.push(0x81);
            t.extend_from_slice(&1u16.to_le_bytes());
            t.extend_from_slice(&0u32.to_le_bytes());
            t.extend_from_slice(&0u16.to_le_bytes());
            t.push(0x38);
            t.push(0);
            t.extend_from_slice(&tds_done_token(0x0000, 0));
            t
        }

        let server_db_id = Arc::new(std::sync::atomic::AtomicI32::new(1));
        let server_db_id_peer = Arc::clone(&server_db_id);
        let (mut client, mars, peer) = start_mars_duplex(move |_sid, pkt_type, sql| {
            if pkt_type == 0x03 {
                return DuplexReply::Tokens(tds_describe_tokens(
                    server_db_id_peer.load(Ordering::SeqCst),
                ));
            }
            match sql {
                "USE DB_B; SELECT 1" => {
                    // Server switches connection default to DB_B (id=2), sends
                    // ENVCHANGE + 1 row; client leaves row/DONE unread so
                    // shared_env still publishes "master" (known!).
                    server_db_id_peer.store(2, Ordering::SeqCst);
                    let mut tokens = tds_envchange_str(1, "DB_B", "master");
                    tokens.extend_from_slice(&tds_int_row_tokens(1));
                    DuplexReply::Tokens(tokens)
                }
                other => panic!("unexpected SQL {other:?}"),
            }
        });

        let sql = "SELECT @p";
        let decl = "@p int";

        // 1. Alone request warms cache in DB A (database_id == 1).
        let mut req1 = client.create_request().unwrap();
        let warmed = {
            let s = req1.acquire_session_mut(true, None, None).await.unwrap();
            s.describe_parameters_cached(sql, decl, false, None, None)
                .await
                .unwrap()
        };
        assert_eq!(warmed.cek_entries.get(&0).unwrap().database_id, 1);
        assert_eq!(mars.describe_round_trips(), 1);
        req1.close_query().await.unwrap();

        // 2. Positive control: second alone request in DB A hits the cache.
        let hit = {
            let s = req1.acquire_session_mut(true, None, None).await.unwrap();
            s.describe_parameters_cached(sql, decl, false, None, None)
                .await
                .unwrap()
        };
        assert!(Arc::ptr_eq(&hit, &warmed));
        assert_eq!(mars.describe_round_trips(), 1);
        req1.close_query().await.unwrap();

        // 3a. Overlap order 1 (others_running): sibling runs `USE DB_B; SELECT 1`
        // leaving its final DONE unread. Published env STILL reports "master"
        // and known, yet a concurrent request must bypass the warmed cache and
        // get DB_B's metadata (database_id == 2).
        let mut sibling = client.create_request().unwrap();
        assert_eq!(
            sibling
                .execute("USE DB_B; SELECT 1".to_string(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert_eq!(client.current_database(), "master");
        assert!(client.is_environment_known());

        let mut concurrent = client.create_request().unwrap();
        let described_b = {
            let s = concurrent
                .acquire_session_mut(true, None, None)
                .await
                .unwrap();
            s.describe_parameters_cached(sql, decl, false, None, None)
                .await
                .unwrap()
        };
        assert_eq!(
            mars.describe_round_trips(),
            2,
            "warmed cache must be bypassed while sibling's USE DB_B is unread"
        );
        assert_eq!(
            described_b.cek_entries.get(&0).unwrap().database_id,
            2,
            "concurrent request must receive DB_B metadata, not DB_A's cached entry"
        );
        concurrent.close_query().await.unwrap();
        sibling.close_query().await.unwrap();

        // 3b. Overlap order 2 (admissions != interval.admission): retained lease
        // was admitted alone in DB_A (id=1), then sibling runs `USE DB_B; SELECT 1`
        // (unread). Lease's cached lookup must bypass and get DB_B's metadata.
        {
            let mut env = mars.shared_env.lock().unwrap();
            env.database = "master".to_string();
            env.env_state_uncertain = false;
            env.database_change_count = env.database_change_count.wrapping_add(1);
        }
        server_db_id.store(1, Ordering::SeqCst);
        let handle = client.mars_handle().unwrap();
        let mut lease = handle.acquire_session(false, None, None).await.unwrap();
        let warmed_again = lease
            .describe_parameters_cached(sql, decl, false, None, None)
            .await
            .unwrap();
        assert_eq!(warmed_again.cek_entries.get(&0).unwrap().database_id, 1);
        assert_eq!(mars.describe_round_trips(), 3);

        assert_eq!(
            sibling
                .execute("USE DB_B; SELECT 1".to_string(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert_eq!(client.current_database(), "master");
        assert!(client.is_environment_known());

        let lease_b = lease
            .describe_parameters_cached(sql, decl, false, None, None)
            .await
            .unwrap();
        assert_eq!(
            mars.describe_round_trips(),
            4,
            "retained lease overlapped by later sibling must bypass warmed cache"
        );
        assert_eq!(lease_b.cek_entries.get(&0).unwrap().database_id, 2);

        lease.release();
        sibling.close_query().await.unwrap();
        drop((req1, sibling, concurrent));
        client.close_connection().await.unwrap();
        peer.abort();
    }

    /// Both streamed RPC entry points (`begin_sp_executesql` and
    /// `begin_execute_prepared`) must run only collation-independent structural
    /// checks before `prepare_rpc_command` and defer narrow-string encoding
    /// validation until after environment refresh/resynchronization — on both
    /// the primary client and a retained `MarsSessionLease`.
    ///
    /// Reverse-width case: published stale CP 932 rejects trailing `§`
    /// (`varchar(1)`, 2 bytes `0x81 0x98` in CP 932) and `§§§` (4-byte limit,
    /// 6 bytes in CP 932), whereas restored CP 1252 encodes them in 1 byte
    /// (`0xA7`) and 3 bytes (`0xA7 0xA7 0xA7`).
    #[tokio::test]
    async fn streamed_rpcs_defer_collation_validation_until_after_env_resync() {
        use crate::datatypes::sql_string::SqlString;
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{
            RpcParameter, StatusFlags, StreamedSqlType,
        };

        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE_BYTES: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        const SECTION_CP1252: &[u8] = &[0xA7];
        const THREE_SECTIONS_CP1252: &[u8] = &[0xA7, 0xA7, 0xA7];
        const SECTION_CP932: &[u8] = &[0x81, 0x98];
        let latin1 = SqlCollation::try_from(&LATIN1_BYTES[..]).unwrap();
        let japanese = SqlCollation::try_from(&JAPANESE_BYTES[..]).unwrap();
        let contains_subslice =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

        let make_server = |initial_coll: SqlCollation,
                           initial_db: &'static str,
                           probe_db: &'static str,
                           probe_coll: [u8; 5]| {
            let rpc_payloads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
            let probe_count = Arc::new(AtomicUsize::new(0));
            let rpc_capture = Arc::clone(&rpc_payloads);
            let probe_capture = Arc::clone(&probe_count);
            let (mut client, mars, peer) =
                start_mars_duplex_raw(move |_sid, pkt_type, sql, payload| {
                    if pkt_type == 0x03 {
                        rpc_capture.lock().unwrap().push(payload.to_vec());
                        return DuplexReply::Tokens(tds_int_row_tokens(1));
                    }
                    match sql {
                        "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                        q if q == ENV_RESYNC_QUERY => {
                            probe_capture.fetch_add(1, Ordering::SeqCst);
                            DuplexReply::Tokens(tds_env_probe_tokens(
                                probe_db,
                                "us_english",
                                probe_coll,
                            ))
                        }
                        other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                    }
                });
            {
                let mut env = mars.shared_env.lock().unwrap();
                env.database = initial_db.to_string();
                env.database_collation = initial_coll;
                env.login_database_collation = initial_coll;
                env.env_state_uncertain = true;
            }
            mars.negotiated_template.lock().unwrap().database_collation = initial_coll;
            client.negotiated_settings.database = initial_db.to_string();
            client.negotiated_settings.database_collation = initial_coll;
            (client, mars, peer, rpc_payloads, probe_count)
        };

        // 1. Reverse-width (stale CP 932 -> restored CP 1252): succeeds on BOTH
        // primary and retained MarsSessionLease, on BOTH begin_sp_executesql
        // (trailing varchar(1) "£") and begin_execute_prepared (trailing
        // varchar "£££" with 4-byte limit).
        for carrier in ["primary", "retained_lease"] {
            for prepared in [false, true] {
                let (mut client, mars, peer, rpc_payloads, probe_count) =
                    make_server(japanese, "DB2", "master", LATIN1_BYTES);

                let mut lease = if carrier == "retained_lease" {
                    // Acquire beside a sibling so checkout does NOT run ENV_PROBE
                    // yet; once sibling closes, lease is retained alone with
                    // stale CP 932 and env_state_uncertain == true.
                    mars.shared_env.lock().unwrap().env_state_uncertain = false;
                    let mut hold = client.create_request().unwrap();
                    hold.execute("SELECT 1".to_string(), ()).await.unwrap();
                    mars.shared_env.lock().unwrap().env_state_uncertain = true;
                    let handle = client.mars_handle().unwrap();
                    let lease = handle.acquire_session(false, None, None).await.unwrap();
                    hold.close_query().await.unwrap();
                    drop(hold);
                    assert_eq!(probe_count.load(Ordering::SeqCst), 0);
                    assert_eq!(lease.get_collation(), japanese);
                    Some(lease)
                } else {
                    None
                };

                let trailing_varchar = if prepared {
                    RpcParameter::new(
                        Some("@p".to_string()),
                        StatusFlags::NONE,
                        SqlType::Varchar(Some(SqlString::from_utf8_string("§§§".to_string())), 64),
                    )
                    .with_narrow_string_byte_limit(4)
                } else {
                    RpcParameter::new(
                        Some("@p".to_string()),
                        StatusFlags::NONE,
                        SqlType::Varchar(Some(SqlString::from_utf8_string("§".to_string())), 1),
                    )
                };
                let params = vec![
                    RpcParameter::data_at_exec(
                        Some("@s".to_string()),
                        StatusFlags::NONE,
                        StreamedSqlType::VarBinaryMax,
                    ),
                    trailing_varchar,
                ];

                let target: &mut TdsClient = match lease.as_deref_mut() {
                    Some(l) => l,
                    None => &mut client,
                };
                let mut stmt = PreparedStatement::new("SELECT @s, @p");
                let mut orphan = None;
                let status = if prepared {
                    target
                        .begin_execute_prepared(&mut stmt, params, &mut orphan, ())
                        .await
                        .unwrap_or_else(|e| {
                            panic!("{carrier} prepared={prepared}: reverse-width failed: {e:?}")
                        })
                } else {
                    target
                        .begin_sp_executesql("SELECT @s, @p".to_string(), params, ())
                        .await
                        .unwrap_or_else(|e| {
                            panic!("{carrier} prepared={prepared}: reverse-width failed: {e:?}")
                        })
                };
                assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
                assert_eq!(
                    probe_count.load(Ordering::SeqCst),
                    1,
                    "{carrier} prepared={prepared}: ENV_PROBE must run"
                );
                assert_eq!(target.get_collation(), latin1);
                target.write_streamed_chunk(b"ok").await.unwrap();
                let done = if prepared {
                    target
                        .end_execute_prepared_param(&mut stmt, &mut orphan)
                        .await
                        .unwrap()
                } else {
                    target.end_streamed_param().await.unwrap()
                };
                assert!(matches!(
                    done,
                    StreamedParamStatus::Complete(StatementResult::Rows)
                ));
                target.close_query().await.unwrap();

                {
                    let payloads = rpc_payloads.lock().unwrap();
                    assert_eq!(payloads.len(), 1, "{carrier} prepared={prepared}");
                    let expected = if prepared {
                        THREE_SECTIONS_CP1252
                    } else {
                        SECTION_CP1252
                    };
                    assert!(
                        contains_subslice(&payloads[0], expected),
                        "{carrier} prepared={prepared}: expected CP1252 bytes on wire"
                    );
                    assert!(
                        contains_subslice(&payloads[0], &LATIN1_BYTES),
                        "{carrier} prepared={prepared}: expected Latin1 collation on wire"
                    );
                    assert!(
                        !contains_subslice(&payloads[0], SECTION_CP932),
                        "{carrier} prepared={prepared}: must not encode in stale CP932"
                    );
                }

                if let Some(l) = lease {
                    l.release();
                }
                assert!(!mars.is_env_state_uncertain());
                client.close_connection().await.unwrap();
                peer.abort();
            }
        }

        // 2. Forward-width rejection (stale Latin1 -> restored CP 932) on
        // primary client: rejects after resync with zero RPCs sent, keeps
        // orphan intact, and releases the primary session cleanly.
        for prepared in [false, true] {
            let (mut client, mars, peer, rpc_payloads, probe_count) =
                make_server(latin1, "master", "DB2", JAPANESE_BYTES);
            let params = vec![
                RpcParameter::data_at_exec(
                    Some("@s".to_string()),
                    StatusFlags::NONE,
                    StreamedSqlType::VarBinaryMax,
                ),
                RpcParameter::new(
                    Some("@p".to_string()),
                    StatusFlags::NONE,
                    SqlType::Varchar(Some(SqlString::from_utf8_string("日本語".to_string())), 64),
                )
                .with_narrow_string_byte_limit(4),
            ];
            let mut stmt = PreparedStatement::new("SELECT @s, @p");
            let orphan_id = mars.alloc_statement_id();
            mars.insert_prepared_handle(orphan_id, 99);
            let mut orphan = Some(orphan_id);
            let err = if prepared {
                client
                    .begin_execute_prepared(&mut stmt, params, &mut orphan, ())
                    .await
                    .unwrap_err()
            } else {
                client
                    .begin_sp_executesql("SELECT @s, @p".to_string(), params, ())
                    .await
                    .unwrap_err()
            };
            assert!(
                matches!(
                    err,
                    Error::EncodedValueTooLong {
                        actual: 6,
                        maximum: 4
                    }
                ),
                "prepared={prepared}: got {err:?}"
            );
            assert_eq!(probe_count.load(Ordering::SeqCst), 1);
            assert!(rpc_payloads.lock().unwrap().is_empty());
            assert_eq!(orphan, Some(orphan_id));
            assert_eq!(client.active_mars_request_count(), 0);

            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Structural error (unnamed streamed param) is still rejected BEFORE
        // admission / ENV_PROBE with zero probes and zero RPCs.
        for prepared in [false, true] {
            let (mut client, _mars, peer, rpc_payloads, probe_count) =
                make_server(japanese, "DB2", "master", LATIN1_BYTES);
            let bad = vec![RpcParameter::data_at_exec(
                None,
                StatusFlags::NONE,
                StreamedSqlType::VarBinaryMax,
            )];
            let mut stmt = PreparedStatement::new("SELECT @s");
            let mut orphan = None;
            let err = if prepared {
                client
                    .begin_execute_prepared(&mut stmt, bad, &mut orphan, ())
                    .await
                    .unwrap_err()
            } else {
                client
                    .begin_sp_executesql("SELECT @s".to_string(), bad, ())
                    .await
                    .unwrap_err()
            };
            assert!(matches!(err, Error::UsageError(_)), "got {err:?}");
            assert_eq!(
                probe_count.load(Ordering::SeqCst),
                0,
                "structural check must reject before admission/resync"
            );
            assert!(rpc_payloads.lock().unwrap().is_empty());
            assert_eq!(client.active_mars_request_count(), 0);

            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// After a session-local parse failure retires a retained child transport
    /// (`connection_known_dead() == true`) while `mars.is_dead()` remains
    /// `false`, `check_connection` and `NetworkTransport::send` must reject
    /// subsequent commands on that retired child session with
    /// `ConnectionClosed` without running `ENV_RESYNC_QUERY`, resetting its
    /// reader, or sending any bytes on the wire — while the physical MARS
    /// connection remains usable for fresh sessions.
    #[tokio::test]
    async fn retired_child_transport_is_rejected_without_sending_or_resetting_reader() {
        use crate::connection::cursor_ops::CursorClient;
        use crate::cursor::{CursorConcurrency, CursorScrollOption};
        use crate::message::transaction_management::TransactionIsolationLevel;

        let sent_count = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::new(AtomicUsize::new(0));
        let sent_capture = Arc::clone(&sent_count);
        let probe_capture = Arc::clone(&probe_count);

        let (mut client, mars, peer) =
            start_mars_duplex_raw(move |_sid, pkt_type, sql, _payload| {
                sent_capture.fetch_add(1, Ordering::SeqCst);
                if pkt_type == 0x03 {
                    return DuplexReply::Tokens(tds_int_row_tokens(1));
                }
                match sql {
                    "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                    "SELECT BAD" => {
                        // Valid COLMETADATA + ROW followed by an unknown token
                        // byte (0x00) and trailing payload so reading past the
                        // row hits a session-local parse error leaving unread
                        // bytes in the transport reader buffer.
                        let mut tokens = Vec::new();
                        tokens.push(0x81);
                        tokens.extend_from_slice(&1u16.to_le_bytes());
                        tokens.extend_from_slice(&0u32.to_le_bytes());
                        tokens.extend_from_slice(&0u16.to_le_bytes());
                        tokens.push(0x38);
                        tokens.push(1);
                        tokens.extend_from_slice(&(b'v' as u16).to_le_bytes());
                        tokens.push(0xD1);
                        tokens.extend_from_slice(&1i32.to_le_bytes());
                        // Malformed token + trailing bytes kept in reader buffer.
                        tokens.extend_from_slice(&[0x00, 0xDE, 0xAD, 0xBE, 0xEF]);
                        DuplexReply::Tokens(tokens)
                    }
                    q if q == ENV_RESYNC_QUERY => {
                        probe_capture.fetch_add(1, Ordering::SeqCst);
                        DuplexReply::Tokens(tds_env_probe_tokens(
                            "master",
                            "us_english",
                            [0x09, 0x04, 0xD0, 0x00, 0x34],
                        ))
                    }
                    other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                }
            });

        // 1. Retained MarsSessionLease retired by a session-local parse failure.
        {
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease.execute("SELECT BAD".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert!(lease.next_row().await.unwrap().is_some());
            let err = lease.next_row().await.unwrap_err();
            assert!(
                matches!(err, Error::ProtocolError(_)),
                "expected parse failure, got {err:?}"
            );
            assert!(lease.transport.connection_known_dead());
            assert!(lease.is_connection_dead());
            assert!(
                !mars.is_dead(),
                "session-local parse error must not kill the physical MARS connection"
            );

            // Even if env_state_uncertain is set, a retired child must fail
            // before resyncing, resetting its reader, or writing on the wire.
            mars.shared_env.lock().unwrap().env_state_uncertain = true;
            let before_sent = sent_count.load(Ordering::SeqCst);
            let before_probes = probe_count.load(Ordering::SeqCst);

            let res_exec = lease.execute("SELECT 1".to_string(), ()).await;
            assert!(
                matches!(res_exec, Err(Error::ConnectionClosed(_))),
                "execute on retired lease: {res_exec:?}"
            );
            let res_rpc = lease
                .execute_sp_executesql("SELECT 1".to_string(), vec![], ())
                .await;
            assert!(
                matches!(res_rpc, Err(Error::ConnectionClosed(_))),
                "sp_executesql on retired lease: {res_rpc:?}"
            );
            let res_begin = lease
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await;
            assert!(
                matches!(res_begin, Err(Error::ConnectionClosed(_))),
                "begin_transaction on retired lease: {res_begin:?}"
            );
            let res_commit = lease.commit_transaction(None, None).await;
            assert!(
                matches!(res_commit, Err(Error::ConnectionClosed(_))),
                "commit_transaction on retired lease: {res_commit:?}"
            );
            let res_cursor = lease
                .cursor_open(
                    "SELECT 1",
                    CursorScrollOption::FORWARD_ONLY,
                    CursorConcurrency::READONLY,
                    0,
                    None,
                    None,
                )
                .await;
            assert!(
                matches!(res_cursor, Err(Error::ConnectionClosed(_))),
                "cursor_open on retired lease: {res_cursor:?}"
            );
            // Direct NetworkTransport::send backstop (e.g. paths bypassing check_connection).
            let raw_pkt = [0x01u8, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];
            let res_send = lease.transport.as_writer().send(&raw_pkt).await;
            assert!(
                matches!(res_send, Err(Error::ConnectionClosed(_))),
                "direct NetworkTransport::send on retired transport: {res_send:?}"
            );

            assert_eq!(
                sent_count.load(Ordering::SeqCst),
                before_sent,
                "retired child transport must never send bytes on the wire"
            );
            assert_eq!(
                probe_count.load(Ordering::SeqCst),
                before_probes,
                "retired child transport must not trigger ENV_RESYNC_QUERY"
            );
            assert!(
                lease
                    .transport
                    .as_network()
                    .unwrap()
                    .tds_read_buffer_remaining_for_test()
                    > 0,
                "rejected command must not reset the retired transport's reader"
            );

            lease.release();
            mars.shared_env.lock().unwrap().env_state_uncertain = false;
            assert!(!client.is_connection_dead());
        }

        // 2. Retained acquire_session_mut child retired by a session-local parse
        // failure rejects direct commands, while outer TdsRequest settles it
        // and runs the next command on a fresh session.
        {
            let mut req = client.create_request().unwrap();
            {
                let session = req.acquire_session_mut(true, None, None).await.unwrap();
                assert_eq!(
                    session.execute("SELECT BAD".to_string(), ()).await.unwrap(),
                    StatementResult::Rows
                );
                assert!(session.next_row().await.unwrap().is_some());
                assert!(matches!(
                    session.next_row().await,
                    Err(Error::ProtocolError(_))
                ));
                assert!(session.transport.connection_known_dead());
                let before_sent = sent_count.load(Ordering::SeqCst);
                assert!(matches!(
                    session.execute("SELECT 1".to_string(), ()).await,
                    Err(Error::ConnectionClosed(_))
                ));
                assert_eq!(sent_count.load(Ordering::SeqCst), before_sent);
            }

            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert!(req.next_row().await.unwrap().is_some());
            req.close_query().await.unwrap();
            drop(req);
        }

        client.close_connection().await.unwrap();
        peer.abort();
    }

    /// Differential parity matrix comparing every public status, metadata,
    /// classification, completion, output, and environment method on
    /// `TdsRequest` against `TdsClient` across all six lifecycle states
    /// (fresh, mid-result, detached post-auto-release including detached
    /// `advance`/`advance_to_rows`/`close_query`/`abandon_query`/
    /// `send_attention_with_timeout`, multi-result mid-batch, exhausted DML &
    /// mid-result close, and new-command replacement).
    #[tokio::test]
    async fn request_public_state_matches_client_across_lifecycle_states() {
        use crate::connection::tds_client::ResultSet;
        use crate::message::features::data_classification::DataClassificationFeature;
        use crate::message::login::Feature;
        use crate::token::data_classification::DataClassificationVersion;

        #[derive(Debug, PartialEq)]
        struct Snapshot {
            on_rows: bool,
            metadata_len: usize,
            has_classification: bool,
            has_open_batch: bool,
            command_is_busy: bool,
            last_rows_affected: i64,
            return_status: Option<i32>,
            return_values_len: usize,
            info_messages: Vec<String>,
            database: String,
            language: String,
            char_set: Option<String>,
            collation: SqlCollation,
        }

        fn snap_client(c: &TdsClient) -> Snapshot {
            Snapshot {
                on_rows: c.on_rows(),
                metadata_len: c.get_metadata().len(),
                has_classification: c.data_classification().is_some(),
                has_open_batch: c.has_open_batch(),
                command_is_busy: c.command_is_busy(),
                last_rows_affected: c.last_rows_affected(),
                return_status: c.get_return_status(),
                return_values_len: c.get_return_values().len(),
                info_messages: c
                    .info_messages()
                    .iter()
                    .map(|m| m.message.clone())
                    .collect(),
                database: c.database().to_string(),
                language: c.language().to_string(),
                char_set: c.char_set().map(str::to_string),
                collation: c.get_collation(),
            }
        }

        fn snap_req(r: &TdsRequest) -> Snapshot {
            Snapshot {
                on_rows: r.on_rows(),
                metadata_len: r.get_metadata().len(),
                has_classification: r.data_classification().is_some(),
                has_open_batch: r.has_open_batch(),
                command_is_busy: r.command_is_busy(),
                last_rows_affected: r.last_rows_affected(),
                return_status: r.get_return_status(),
                return_values_len: r.get_return_values().len(),
                info_messages: r
                    .info_messages()
                    .iter()
                    .map(|m| m.message.clone())
                    .collect(),
                database: r.database(),
                language: r.language(),
                char_set: r.char_set(),
                collation: r.get_collation(),
            }
        }

        fn push_b_varchar(buf: &mut Vec<u8>, s: &str) {
            let units: Vec<u16> = s.encode_utf16().collect();
            buf.push(units.len() as u8);
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }

        fn push_us_varchar(buf: &mut Vec<u8>, s: &str) {
            let units: Vec<u16> = s.encode_utf16().collect();
            buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }

        fn push_info_token(buf: &mut Vec<u8>, msg: &str) {
            let mut body = Vec::new();
            body.extend_from_slice(&50000i32.to_le_bytes()); // number
            body.push(1); // state
            body.push(0); // class (INFO)
            push_us_varchar(&mut body, msg);
            push_b_varchar(&mut body, "srv");
            push_b_varchar(&mut body, "");
            body.extend_from_slice(&1i32.to_le_bytes()); // line
            buf.push(0xAB);
            buf.extend_from_slice(&(body.len() as u16).to_le_bytes());
            buf.extend_from_slice(&body);
        }

        fn push_v1_classification_token(buf: &mut Vec<u8>) {
            buf.push(0xA3);
            buf.extend_from_slice(&1u16.to_le_bytes()); // label_count
            push_b_varchar(buf, "Confidential");
            push_b_varchar(buf, "L1");
            buf.extend_from_slice(&1u16.to_le_bytes()); // info_type_count
            push_b_varchar(buf, "Financial");
            push_b_varchar(buf, "I1");
            buf.extend_from_slice(&1u16.to_le_bytes()); // column_count
            buf.extend_from_slice(&1u16.to_le_bytes()); // property_count[0]
            buf.extend_from_slice(&0u16.to_le_bytes()); // label_index
            buf.extend_from_slice(&0u16.to_le_bytes()); // info_type_index
        }

        fn push_int_colmetadata(buf: &mut Vec<u8>, col_name: &str) {
            buf.push(0x81);
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.push(0x38); // INT4TYPE
            push_b_varchar(buf, col_name);
        }

        fn push_int_row(buf: &mut Vec<u8>, v: i32) {
            buf.push(0xD1);
            buf.extend_from_slice(&v.to_le_bytes());
        }

        fn push_done(buf: &mut Vec<u8>, token: u8, status: u16, curcmd: u16, rows: u64) {
            buf.push(token);
            buf.extend_from_slice(&status.to_le_bytes());
            buf.extend_from_slice(&curcmd.to_le_bytes());
            buf.extend_from_slice(&rows.to_le_bytes());
        }

        fn push_int_return_value(buf: &mut Vec<u8>, name: &str, value: i32) {
            buf.push(0xAC); // RETURNVALUE
            buf.extend_from_slice(&0u16.to_le_bytes()); // param_ordinal
            push_b_varchar(buf, name);
            buf.push(0x01); // status = OUTPUT
            buf.extend_from_slice(&0u32.to_le_bytes()); // user_type
            buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            buf.push(0x38); // INT4TYPE
            buf.extend_from_slice(&value.to_le_bytes());
        }

        fn build_classified_single_row(msg: &str) -> Vec<u8> {
            let mut t = Vec::new();
            push_int_colmetadata(&mut t, "c");
            push_v1_classification_token(&mut t);
            push_int_row(&mut t, 42);
            push_info_token(&mut t, msg);
            push_done(&mut t, 0xFD, 0x0010, 0x00C1, 1); // DONE_COUNT, final
            t
        }

        fn build_rich_classified_response() -> Vec<u8> {
            let mut t = Vec::new();
            push_int_colmetadata(&mut t, "c");
            push_v1_classification_token(&mut t);
            push_int_row(&mut t, 7);
            push_info_token(&mut t, "rich info");
            // DONEINPROC (MORE | COUNT) + RETURNSTATUS + RETURNVALUE + final DONEPROC
            push_done(&mut t, 0xFF, 0x0011, 0x00C1, 4);
            t.push(0x79); // RETURNSTATUS
            t.extend_from_slice(&77i32.to_le_bytes());
            push_int_return_value(&mut t, "@out", 99);
            push_done(&mut t, 0xFE, 0x0000, 0x00E0, 0);
            t
        }

        fn build_two_result_sets() -> Vec<u8> {
            let mut t = Vec::new();
            push_int_colmetadata(&mut t, "a");
            push_v1_classification_token(&mut t);
            push_int_row(&mut t, 1);
            push_done(&mut t, 0xFD, 0x0011, 0x00C1, 1); // MORE | COUNT
            push_int_colmetadata(&mut t, "b");
            push_int_row(&mut t, 2);
            push_done(&mut t, 0xFD, 0x0010, 0x00C1, 1); // final
            t
        }

        fn build_dml_update() -> Vec<u8> {
            let mut t = Vec::new();
            push_done(&mut t, 0xFD, 0x0010, 0x00C4, 5); // UPDATE, 5 rows, final
            t
        }

        let mut template = test_template();
        template.data_classification_version = Some(DataClassificationVersion::Version1);
        let mut ns = create_test_negotiated_settings_internal();
        let mut dc_feature = DataClassificationFeature::new(DataClassificationVersion::Version1);
        dc_feature.set_acknowledged(true);
        dc_feature.deserialize(&[0x01, 0x01]).unwrap();
        ns.session_settings
            .supported_features
            .push(Box::new(dc_feature));

        let (mut primary, _mars, peer) =
            start_mars_duplex_raw_with_settings(template, ns, |_sid, _pkt_type, sql, _payload| {
                match sql {
                    "SELECT CLASSIFIED" => {
                        DuplexReply::Tokens(build_classified_single_row("classified info"))
                    }
                    "SELECT RICH" => DuplexReply::Tokens(build_rich_classified_response()),
                    "SELECT TWO" => DuplexReply::Tokens(build_two_result_sets()),
                    "UPDATE T" => DuplexReply::Tokens(build_dml_update()),
                    other => panic!("unexpected SQL {other:?}"),
                }
            });
        let mut req = primary.create_request().unwrap();

        macro_rules! assert_parity {
            ($label:expr) => {
                assert_eq!(
                    snap_req(&req),
                    snap_client(&primary),
                    "snapshot mismatch at {}",
                    $label
                );
            };
        }

        // State 1: Fresh (before any command).
        assert_parity!("state 1: fresh");
        assert!(!req.on_rows());
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );
        assert_eq!(
            req.complete_failed_statement().await.unwrap(),
            primary.complete_failed_statement().await.unwrap()
        );
        assert_eq!(
            req.advance().await.unwrap(),
            primary.advance().await.unwrap()
        );
        assert_eq!(
            req.advance_to_rows().await.unwrap(),
            primary.advance_to_rows().await.unwrap()
        );

        // State 1b: detached send_attention_with_timeout from fresh state flips
        // complete_current_result from false -> true on both client and request.
        assert!(!req.complete_current_result().await.unwrap());
        assert!(!primary.complete_current_result().await.unwrap());
        assert_eq!(
            req.send_attention_with_timeout(Duration::from_secs(1))
                .await
                .unwrap(),
            primary
                .send_attention_with_timeout(Duration::from_secs(1))
                .await
                .unwrap()
        );
        assert_parity!("state 1b: fresh after send_attention_with_timeout()");
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );
        assert!(req.complete_current_result().await.unwrap());

        // State 2: Mid-result (classified single-result SELECT).
        assert_eq!(
            primary
                .execute("SELECT CLASSIFIED".to_string(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert_eq!(
            req.execute("SELECT CLASSIFIED".to_string(), ())
                .await
                .unwrap(),
            StatementResult::Rows
        );
        assert!(req.inner.is_some());
        assert_parity!("state 2: mid-result open");
        assert!(req.on_rows());
        assert!(req.data_classification().is_some());
        assert_eq!(req.maybe_has_unread_rows(), primary.maybe_has_unread_rows());

        assert!(primary.next_row().await.unwrap().is_some());
        assert!(req.next_row().await.unwrap().is_some());
        assert_parity!("state 2b: after row 1");

        // State 3: After next_row() == None on single-result (auto-release clears req.inner).
        assert!(primary.next_row().await.unwrap().is_none());
        assert!(req.next_row().await.unwrap().is_none());
        assert!(
            req.inner.is_none(),
            "single-result exhaustion must auto-release the request session"
        );
        assert_parity!("state 3: detached post-auto-release");
        assert!(req.on_rows(), "detached single-result must stay on_rows");
        assert!(req.data_classification().is_some());
        assert_eq!(req.maybe_has_unread_rows(), primary.maybe_has_unread_rows());
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );
        assert_eq!(
            req.complete_failed_statement().await.unwrap(),
            primary.complete_failed_statement().await.unwrap()
        );

        // State 3a: detached advance() clears classification while keeping metadata & on_rows.
        assert_eq!(
            req.advance().await.unwrap(),
            primary.advance().await.unwrap()
        );
        assert_parity!("state 3a: detached after advance()");
        assert!(req.on_rows());
        assert!(req.data_classification().is_none());

        // State 3b: detached advance_to_rows() clears classification while keeping metadata & on_rows.
        primary
            .execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_none());
        assert_eq!(
            req.advance_to_rows().await.unwrap(),
            primary.advance_to_rows().await.unwrap()
        );
        assert_parity!("state 3b: detached after advance_to_rows()");
        assert!(req.data_classification().is_none());

        // State 3c: detached close_query() clears classification while keeping metadata & on_rows.
        primary
            .execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_none());
        primary.close_query().await.unwrap();
        req.close_query().await.unwrap();
        assert_parity!("state 3c: detached after close_query()");
        assert!(req.data_classification().is_none());

        // State 3d: detached abandon_query() clears classification while keeping metadata & info_messages.
        primary
            .execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_none());
        primary.abandon_query(5).await.unwrap();
        req.abandon_query(5).await.unwrap();
        assert_parity!("state 3d: detached after abandon_query()");
        assert!(req.data_classification().is_none());
        assert_eq!(req.info_messages().len(), 1);

        // State 3e: detached send_attention_with_timeout() normalizes outputs like TdsClient
        // (clears metadata, classification, row counts, return status/values; preserves info_messages;
        // marks current result completed).
        primary
            .execute("SELECT RICH".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT RICH".to_string(), ()).await.unwrap();
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(primary.complete_current_result().await.unwrap());
        assert!(req.complete_current_result().await.unwrap());
        assert!(req.inner.is_none());
        assert_parity!("state 3e-before: detached rich outputs");
        assert!(req.on_rows());
        assert!(req.data_classification().is_some());
        assert_eq!(req.get_return_status(), Some(77));
        assert_eq!(req.get_return_values().len(), 1);

        let att_primary = primary
            .send_attention_with_timeout(Duration::from_secs(1))
            .await
            .unwrap();
        let att_req = req
            .send_attention_with_timeout(Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(att_req, att_primary);
        assert!(att_req);
        assert_parity!("state 3e-after: detached after send_attention_with_timeout()");
        assert!(!req.on_rows());
        assert!(req.get_metadata().is_empty());
        assert!(req.data_classification().is_none());
        assert_eq!(req.last_rows_affected(), -1);
        assert_eq!(
            req.take_dml_result_counts(),
            primary.take_dml_result_counts()
        );
        assert_eq!(req.get_return_status(), None);
        assert!(req.get_return_values().is_empty());
        assert_eq!(req.info_messages().len(), 1);
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );

        // State 4: Multi-result mid-batch.
        assert_eq!(
            primary.execute("SELECT TWO".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(
            req.execute("SELECT TWO".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_parity!("state 4a: multi-result set 1 open");
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_some());
        assert_parity!("state 4b: multi-result between sets");
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );
        assert_eq!(
            req.advance().await.unwrap(),
            primary.advance().await.unwrap()
        );
        assert_parity!("state 4c: multi-result set 2 open");
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_none());
        assert_parity!("state 4d: multi-result exhausted detached");
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );

        // State 5: Exhausted DML & mid-result close_query().
        assert_eq!(
            primary.execute("UPDATE T".to_string(), ()).await.unwrap(),
            StatementResult::NoRows {
                rows_affected: Some(5)
            }
        );
        assert_eq!(
            req.execute("UPDATE T".to_string(), ()).await.unwrap(),
            StatementResult::NoRows {
                rows_affected: Some(5)
            }
        );
        assert!(req.inner.is_none());
        assert_parity!("state 5a: exhausted DML detached");
        assert_eq!(
            req.take_dml_result_counts(),
            primary.take_dml_result_counts()
        );
        assert_eq!(
            req.complete_current_result().await.unwrap(),
            primary.complete_current_result().await.unwrap()
        );

        primary
            .execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        primary.close_query().await.unwrap();
        req.close_query().await.unwrap();
        assert!(req.inner.is_none());
        assert_parity!("state 5b: mid-result close_query() detached");
        assert!(!req.on_rows());

        // State 6: New command replaces previous detached outputs.
        primary
            .execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        req.execute("SELECT CLASSIFIED".to_string(), ())
            .await
            .unwrap();
        while primary.next_row().await.unwrap().is_some() {}
        while req.next_row().await.unwrap().is_some() {}
        assert!(req.inner.is_none());
        assert!(req.on_rows());
        primary.execute("UPDATE T".to_string(), ()).await.unwrap();
        req.execute("UPDATE T".to_string(), ()).await.unwrap();
        assert!(req.inner.is_none());
        assert_parity!("state 6: new command replaces detached outputs");
        assert!(!req.on_rows());
        assert!(req.info_messages().is_empty());

        drop(req);
        primary.close_connection().await.unwrap();
        peer.abort();
    }

    /// Retained MARS child sessions (`MarsSessionLease` and `acquire_session_mut`)
    /// must publish dirty `batch_env` immediately when a batch closes cleanly
    /// without a subsequent `close_query()` — via final row DONE, RPC-tail
    /// `complete_current_result()`, cursor RPCs, or `drain_prepared_batch` — so
    /// concurrent/subsequent siblings encode `varchar` parameters with the new
    /// database collation; must NOT publish prematurely mid-batch (multi-result
    /// batches/RPCs or before `DONEPROC`); and must immediately abort dirty
    /// `batch_env` when a batch closes via SQL error or `ATTENTION`.
    #[tokio::test]
    async fn retained_child_session_publishes_batch_env_on_row_and_rpc_tail_completion() {
        use crate::connection::cursor_ops::CursorClient;
        use crate::datatypes::sql_string::SqlString;
        use crate::datatypes::sqltypes::SqlType;
        use crate::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

        const LATIN1_BYTES: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];
        const JAPANESE_BYTES: [u8; 5] = [0x11, 0x04, 0xD0, 0x00, 0x00];
        // "日本語" in Shift-JIS (CP 932): 6 bytes; in CP 1252 it degrades to b"???".
        const NIHONGO_CP932: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];
        let latin1 = SqlCollation::try_from(&LATIN1_BYTES[..]).unwrap();
        let japanese = SqlCollation::try_from(&JAPANESE_BYTES[..]).unwrap();

        let contains_subslice =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

        fn push_int_colmetadata(tokens: &mut Vec<u8>) {
            tokens.push(0x81);
            tokens.extend_from_slice(&1u16.to_le_bytes());
            tokens.extend_from_slice(&0u32.to_le_bytes());
            tokens.extend_from_slice(&0u16.to_le_bytes());
            tokens.push(0x38); // INT4TYPE
            tokens.push(1);
            tokens.extend_from_slice(&(b'v' as u16).to_le_bytes());
        }

        fn push_int_row(tokens: &mut Vec<u8>, value: i32) {
            tokens.push(0xD1);
            tokens.extend_from_slice(&value.to_le_bytes());
        }

        fn push_done(tokens: &mut Vec<u8>, kind: u8, status: u16, curcmd: u16, rows: u64) {
            tokens.push(kind);
            tokens.extend_from_slice(&status.to_le_bytes());
            tokens.extend_from_slice(&curcmd.to_le_bytes());
            tokens.extend_from_slice(&rows.to_le_bytes());
        }

        fn env_switch_tokens(new_db: &str, new_coll: [u8; 5], old_coll: [u8; 5]) -> Vec<u8> {
            let mut t = tds_envchange_str(1, new_db, "master");
            t.extend_from_slice(&tds_envchange_collation(new_coll, old_coll));
            t
        }

        #[derive(Clone, Copy)]
        enum RpcReplyKind {
            SingleRowSetSwitch,
            TwoRowSetSwitch,
            CursorCloseSwitch,
            PreparedBatchSwitch,
            SiblingEcho,
        }

        let make_env_server = || {
            let rpc_payloads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
            let next_rpc_reply: Arc<Mutex<RpcReplyKind>> =
                Arc::new(Mutex::new(RpcReplyKind::SiblingEcho));
            let rpc_capture = Arc::clone(&rpc_payloads);
            let reply_mode = Arc::clone(&next_rpc_reply);
            let (mut client, mars, peer) =
                start_mars_duplex_raw(move |_sid, pkt_type, sql, payload| {
                    if pkt_type == 0x03 {
                        rpc_capture.lock().unwrap().push(payload.to_vec());
                        let mode = *reply_mode.lock().unwrap();
                        return match mode {
                            RpcReplyKind::SingleRowSetSwitch => {
                                let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                                push_int_colmetadata(&mut t);
                                push_int_row(&mut t, 10);
                                // DONEINPROC(DONE_MORE | DONE_COUNT) + RETURNSTATUS + final DONEPROC
                                push_done(&mut t, 0xFF, 0x0011, 0x00C1, 1);
                                t.push(0x79);
                                t.extend_from_slice(&0i32.to_le_bytes());
                                push_done(&mut t, 0xFE, 0x0000, 0x00E0, 0);
                                DuplexReply::Tokens(t)
                            }
                            RpcReplyKind::TwoRowSetSwitch => {
                                let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                                push_int_colmetadata(&mut t);
                                push_int_row(&mut t, 1);
                                push_done(&mut t, 0xFF, 0x0011, 0x00C1, 1);
                                push_int_colmetadata(&mut t);
                                push_int_row(&mut t, 2);
                                push_done(&mut t, 0xFF, 0x0011, 0x00C1, 1);
                                t.push(0x79);
                                t.extend_from_slice(&0i32.to_le_bytes());
                                push_done(&mut t, 0xFE, 0x0000, 0x00E0, 0);
                                DuplexReply::Tokens(t)
                            }
                            RpcReplyKind::CursorCloseSwitch => {
                                let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                                push_done(&mut t, 0xFE, 0x0000, 0x00E0, 0);
                                DuplexReply::Tokens(t)
                            }
                            RpcReplyKind::PreparedBatchSwitch => {
                                let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                                push_done(&mut t, 0xFE, 0x0010, 0x00C4, 1);
                                DuplexReply::Tokens(t)
                            }
                            RpcReplyKind::SiblingEcho => DuplexReply::Tokens(tds_int_row_tokens(1)),
                        };
                    }
                    match sql {
                        "USE DB2; SELECT 1" => {
                            let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                            push_int_colmetadata(&mut t);
                            push_int_row(&mut t, 1);
                            push_done(&mut t, 0xFD, 0x0010, 0x00C1, 1); // final DONE
                            DuplexReply::Tokens(t)
                        }
                        "USE DB2; SELECT 1; SELECT 2" => {
                            let mut t = env_switch_tokens("DB2", JAPANESE_BYTES, LATIN1_BYTES);
                            push_int_colmetadata(&mut t);
                            push_int_row(&mut t, 1);
                            push_done(&mut t, 0xFD, 0x0011, 0x00C1, 1); // DONE_MORE | DONE_COUNT
                            push_int_colmetadata(&mut t);
                            push_int_row(&mut t, 2);
                            push_done(&mut t, 0xFD, 0x0010, 0x00C1, 1); // final DONE
                            DuplexReply::Tokens(t)
                        }
                        "USE DB_ERR; SELECT BAD_ROW" => {
                            let mut t = env_switch_tokens("DB_ERR", JAPANESE_BYTES, LATIN1_BYTES);
                            push_int_colmetadata(&mut t);
                            push_int_row(&mut t, 1);
                            t.extend_from_slice(&tds_error_done_tokens(50000, "row fail"));
                            DuplexReply::Tokens(t)
                        }
                        "USE DB_ATTN; SELECT OPEN" => {
                            let mut t = env_switch_tokens("DB_ATTN", JAPANESE_BYTES, LATIN1_BYTES);
                            push_int_colmetadata(&mut t);
                            push_int_row(&mut t, 1);
                            // Omit final DONE so ATTENTION cancels mid-response.
                            DuplexReply::Tokens(t)
                        }
                        "USE DB_CONT; RAISERROR" => {
                            let mut t = env_switch_tokens("DB_CONT", JAPANESE_BYTES, LATIN1_BYTES);
                            t.extend_from_slice(&tds_error_done_tokens(50000, "continue fail"));
                            DuplexReply::Tokens(t)
                        }
                        other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                    }
                });
            mars.shared_env.lock().unwrap().database_collation = latin1;
            mars.shared_env.lock().unwrap().login_database_collation = latin1;
            mars.negotiated_template.lock().unwrap().database_collation = latin1;
            client.negotiated_settings.database_collation = latin1;
            (client, mars, peer, rpc_payloads, next_rpc_reply)
        };

        let varchar_param = |text: &str| {
            RpcParameter::new(
                Some("@p".to_string()),
                StatusFlags::NONE,
                SqlType::Varchar(Some(SqlString::from_utf8_string(text.to_string())), 64),
            )
        };

        // 1. Final row DONE without close_query() on both MarsSessionLease and acquire_session_mut.
        for carrier in ["lease", "acquire_session_mut"] {
            let (mut client, mars, peer, rpc_payloads, next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();

            let mut lease_holder = if carrier == "lease" {
                Some(handle.acquire_session(false, None, None).await.unwrap())
            } else {
                None
            };
            let mut req_holder = if carrier == "acquire_session_mut" {
                Some(client.create_request().unwrap())
            } else {
                None
            };

            {
                let session: &mut TdsClient = if let Some(lease) = lease_holder.as_deref_mut() {
                    lease
                } else {
                    req_holder
                        .as_mut()
                        .unwrap()
                        .acquire_session_mut(true, None, None)
                        .await
                        .unwrap()
                };

                assert_eq!(
                    session
                        .execute("USE DB2; SELECT 1".to_string(), ())
                        .await
                        .unwrap(),
                    StatementResult::Rows
                );
                // While rows remain open, batch_env is still batch-local.
                assert_eq!(
                    mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                    ("master".to_string(), 1),
                    "{carrier}: batch_env must not publish while rows are open"
                );
                assert!(session.next_row().await.unwrap().is_some());
                assert!(session.next_row().await.unwrap().is_none());
                // Deliberately NO close_query() and session stays retained!
                assert!(!session.has_open_batch());
                assert_eq!(
                    mars.with_env(|e| (
                        e.database.clone(),
                        e.database_collation,
                        e.active_env_mutators,
                        e.env_state_uncertain,
                    )),
                    ("DB2".to_string(), japanese, 0, false),
                    "{carrier}: exhausting final row DONE must publish batch_env immediately without close_query()"
                );
            }

            // A sibling running while the session is STILL retained must encode
            // varchar parameters using DB2's Shift-JIS collation, not stale Latin1.
            *next_rpc_reply.lock().unwrap() = RpcReplyKind::SiblingEcho;
            let mut sibling = client.create_request().unwrap();
            sibling
                .execute_sp_executesql("SELECT @p".to_string(), vec![varchar_param("日本語")], ())
                .await
                .unwrap();
            sibling.close_query().await.unwrap();
            let last_rpc = rpc_payloads.lock().unwrap().last().unwrap().clone();
            assert!(
                contains_subslice(&last_rpc, NIHONGO_CP932),
                "{carrier}: sibling varchar RPC must use published CP 932 collation bytes"
            );

            drop(sibling);
            drop(lease_holder);
            drop(req_holder);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2. RPC-tail completion via complete_current_result() without close_query()
        // on both MarsSessionLease and acquire_session_mut.
        for carrier in ["lease", "acquire_session_mut"] {
            let (mut client, mars, peer, rpc_payloads, next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();

            let mut lease_holder = if carrier == "lease" {
                Some(handle.acquire_session(false, None, None).await.unwrap())
            } else {
                None
            };
            let mut req_holder = if carrier == "acquire_session_mut" {
                Some(client.create_request().unwrap())
            } else {
                None
            };

            {
                let session: &mut TdsClient = if let Some(lease) = lease_holder.as_deref_mut() {
                    lease
                } else {
                    req_holder
                        .as_mut()
                        .unwrap()
                        .acquire_session_mut(true, None, None)
                        .await
                        .unwrap()
                };

                *next_rpc_reply.lock().unwrap() = RpcReplyKind::SingleRowSetSwitch;
                assert_eq!(
                    session
                        .execute_sp_executesql("USE DB2; SELECT 1".to_string(), vec![], ())
                        .await
                        .unwrap(),
                    StatementResult::Rows
                );
                assert!(session.next_row().await.unwrap().is_some());
                assert!(session.next_row().await.unwrap().is_none());
                // DONEINPROC had DONE_MORE: batch is still open before DONEPROC,
                // so batch_env must NOT publish yet.
                assert!(session.has_open_batch());
                assert_eq!(
                    mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                    ("master".to_string(), 1),
                    "{carrier}: RPC DONEINPROC(MORE) must not publish before DONEPROC"
                );

                // Settling the RPC tail closes the batch -> publishes immediately,
                // with NO subsequent close_query().
                assert!(session.complete_current_result().await.unwrap());
                assert!(!session.has_open_batch());
                assert_eq!(
                    mars.with_env(|e| (
                        e.database.clone(),
                        e.database_collation,
                        e.active_env_mutators,
                        e.env_state_uncertain,
                    )),
                    ("DB2".to_string(), japanese, 0, false),
                    "{carrier}: complete_current_result() closing RPC batch must publish batch_env immediately"
                );
            }

            *next_rpc_reply.lock().unwrap() = RpcReplyKind::SiblingEcho;
            let mut sibling = client.create_request().unwrap();
            sibling
                .execute_sp_executesql("SELECT @p".to_string(), vec![varchar_param("日本語")], ())
                .await
                .unwrap();
            sibling.close_query().await.unwrap();
            let last_rpc = rpc_payloads.lock().unwrap().last().unwrap().clone();
            assert!(
                contains_subslice(&last_rpc, NIHONGO_CP932),
                "{carrier}: sibling varchar RPC after RPC-tail completion must use CP 932"
            );

            drop(sibling);
            drop(lease_holder);
            drop(req_holder);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Multi-result batch & multi-result RPC on a retained lease MUST NOT
        // publish prematurely after exhausting result set 1.
        {
            let (mut client, mars, peer, _rpc_payloads, next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();

            // 3a. Multi-result batch: USE DB2; SELECT 1; SELECT 2
            assert_eq!(
                lease
                    .execute("USE DB2; SELECT 1; SELECT 2".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            while lease.next_row().await.unwrap().is_some() {}
            assert!(lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                ("master".to_string(), 1),
                "multi-result batch must not publish after set 1"
            );
            assert_eq!(lease.advance().await.unwrap(), StatementResult::Rows);
            while lease.next_row().await.unwrap().is_some() {}
            assert!(!lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                ("DB2".to_string(), 0),
                "multi-result batch must publish on set 2 final DONE"
            );

            // Reset shared env back to master/latin1 for 3b.
            mars.shared_env.lock().unwrap().database = "master".to_string();
            mars.shared_env.lock().unwrap().database_collation = latin1;
            lease.negotiated_settings.database = "master".to_string();
            lease.negotiated_settings.database_collation = latin1;

            // 3b. Multi-result RPC: complete_current_result() after set 1 returns Ok(false)
            // and MUST NOT publish yet; after set 2 it returns Ok(true) and publishes.
            *next_rpc_reply.lock().unwrap() = RpcReplyKind::TwoRowSetSwitch;
            assert_eq!(
                lease
                    .execute_sp_executesql("USE DB2; SELECT 1; SELECT 2".to_string(), vec![], ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            while lease.next_row().await.unwrap().is_some() {}
            assert!(!lease.complete_current_result().await.unwrap());
            assert!(lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                ("master".to_string(), 1),
                "multi-result RPC must not publish when complete_current_result returns false"
            );
            assert_eq!(lease.advance().await.unwrap(), StatementResult::Rows);
            while lease.next_row().await.unwrap().is_some() {}
            assert!(lease.complete_current_result().await.unwrap());
            assert!(!lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.database_collation,
                    e.active_env_mutators
                )),
                ("DB2".to_string(), japanese, 0),
                "multi-result RPC must publish once set 2 DONEPROC closes batch"
            );

            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. Variant completions on a retained lease without close_query():
        // cursor RPC, non-row-preserving prepared batch, row-read SQL error, and ATTENTION.
        {
            // 4a. Cursor RPC clean completion publishes immediately.
            let (mut client, mars, peer, _rpc_payloads, next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            *next_rpc_reply.lock().unwrap() = RpcReplyKind::CursorCloseSwitch;
            lease.cursor_close(1, None, None).await.unwrap();
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.database_collation,
                    e.active_env_mutators
                )),
                ("DB2".to_string(), japanese, 0),
                "cursor RPC completing cleanly on retained lease must publish batch_env"
            );
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        {
            // 4b. drain_prepared_batch clean completion publishes immediately.
            let (mut client, mars, peer, _rpc_payloads, next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            let stmt_id = lease.register_prepared_handle_for_test(42);
            let mut stmt = PreparedStatement::materialized_for_test("USE DB2", stmt_id);
            let mut orphan = None;
            *next_rpc_reply.lock().unwrap() = RpcReplyKind::PreparedBatchSwitch;
            let res = lease
                .execute_prepared_batch(&mut stmt, vec![Ok((0, vec![]))], &mut orphan, ())
                .await
                .unwrap();
            assert!(res.complete);
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.database_collation,
                    e.active_env_mutators
                )),
                ("DB2".to_string(), japanese, 0),
                "drain_prepared_batch completing cleanly on retained lease must publish batch_env"
            );
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        {
            // 4c. Row-read SQL error immediately aborts batch_env (does not publish or leak mutator count).
            let (mut client, mars, peer, _rpc_payloads, _next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease
                    .execute("USE DB_ERR; SELECT BAD_ROW".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert!(lease.next_row().await.unwrap().is_some());
            let err = lease.next_row().await.unwrap_err();
            assert!(matches!(err, Error::SqlServerError { .. }), "{err:?}");
            assert!(!lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.active_env_mutators,
                    e.env_state_uncertain,
                )),
                ("master".to_string(), 0, true),
                "row-read SQL error on retained lease must abort batch_env immediately"
            );
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        {
            // 4d. Mid-response ATTENTION immediately aborts batch_env (does not publish or leak mutator count).
            let (mut client, mars, peer, _rpc_payloads, _next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease
                    .execute("USE DB_ATTN; SELECT OPEN".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert!(lease.next_row().await.unwrap().is_some());
            assert_eq!(
                mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                ("master".to_string(), 1)
            );
            assert!(
                lease
                    .send_attention_with_timeout(Duration::from_secs(2))
                    .await
                    .unwrap()
            );
            assert!(!lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.active_env_mutators,
                    e.env_state_uncertain,
                )),
                ("master".to_string(), 0, true),
                "send_attention_with_timeout on retained lease must abort batch_env immediately"
            );
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        {
            // 4e. BatchErrorMode::Continue statement error whose final DONE is read by
            // complete_failed_statement() immediately aborts batch_env.
            let (mut client, mars, peer, _rpc_payloads, _next_rpc_reply) = make_env_server();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            let err = lease
                .execute(
                    "USE DB_CONT; RAISERROR".to_string(),
                    ExecuteOptions {
                        on_error: crate::connection::tds_client::BatchErrorMode::Continue,
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, Error::SqlServerError { .. }), "{err:?}");
            assert!(lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (e.database.clone(), e.active_env_mutators)),
                ("master".to_string(), 1)
            );
            assert!(!lease.complete_failed_statement().await.unwrap());
            assert!(!lease.has_open_batch());
            assert_eq!(
                mars.with_env(|e| (
                    e.database.clone(),
                    e.active_env_mutators,
                    e.env_state_uncertain,
                )),
                ("master".to_string(), 0, true),
                "complete_failed_statement closing batch on retained lease must abort batch_env"
            );
            lease.release();
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// When a malformed response retires a `TdsRequest` session locally
    /// (`SmpSettlement::Close` or `Discard`, or a dead transport left with
    /// `has_open_batch() == true` after a truncated row in `Abort` mode),
    /// `RequestCall::drop` / `release_session_if_clean` must preserve
    /// diagnostics (`info_messages`), detach `inner` and `active_token`, and
    /// route the session through `settle_dropped_session` so retaining the
    /// failed `TdsRequest` neither blocks unbounded `wait_for_mars_idle()` nor
    /// rejects sibling internal-transaction `BulkCopy` operations — while a
    /// live `FinReceived` session with valid unread rows stays attached until
    /// exhausted, and a MARS primary client releases its token on a dead
    /// truncated-row session too.
    #[tokio::test]
    async fn malformed_response_releases_request_and_primary_session_while_preserving_diagnostics()
    {
        use crate::connection::bulk_copy::BulkLoadRow;
        use crate::connection::tds_client::ResultSet;
        use crate::connection::transport::any_transport::AnyTransport;
        use crate::connection::transport::network_transport::NetworkTransport;
        use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
        use crate::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType};
        use crate::datatypes::column_values::ColumnValues;
        use crate::message::bulk_load::StreamingBulkLoadWriter;
        use crate::message::transaction_management::TransactionIsolationLevel;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct SingleIntRow(i32);
        #[async_trait::async_trait]
        impl BulkLoadRow for SingleIntRow {
            async fn write_to_packet(
                &self,
                writer: &mut StreamingBulkLoadWriter<'_>,
                column_index: &mut usize,
            ) -> TdsResult<()> {
                writer
                    .write_column_value(*column_index, &ColumnValues::Int(self.0))
                    .await?;
                *column_index += 1;
                Ok(())
            }
        }

        fn push_b_varchar(buf: &mut Vec<u8>, s: &str) {
            let units: Vec<u16> = s.encode_utf16().collect();
            buf.push(units.len() as u8);
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }

        fn push_us_varchar(buf: &mut Vec<u8>, s: &str) {
            let units: Vec<u16> = s.encode_utf16().collect();
            buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                buf.extend_from_slice(&u.to_le_bytes());
            }
        }

        fn push_info(buf: &mut Vec<u8>, msg: &str) {
            let mut body = Vec::new();
            body.extend_from_slice(&50000i32.to_le_bytes());
            body.push(1);
            body.push(0); // INFO
            push_us_varchar(&mut body, msg);
            push_b_varchar(&mut body, "srv");
            push_b_varchar(&mut body, "");
            body.extend_from_slice(&1i32.to_le_bytes());
            buf.push(0xAB);
            buf.extend_from_slice(&(body.len() as u16).to_le_bytes());
            buf.extend_from_slice(&body);
        }

        fn push_int_colmetadata(buf: &mut Vec<u8>) {
            buf.push(0x81);
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.push(0x38); // INT4TYPE
            push_b_varchar(buf, "v");
        }

        fn push_int_row(buf: &mut Vec<u8>, v: i32) {
            buf.push(0xD1);
            buf.extend_from_slice(&v.to_le_bytes());
        }

        fn int_destination_meta() -> Vec<BulkCopyColumnMetadata> {
            vec![BulkCopyColumnMetadata::new(
                "v",
                SqlDbType::Int,
                SqlDbType::Int.to_tds_type(),
            )]
        }

        fn start_malformed_peer() -> (TdsClient, Arc<MarsConnection>, tokio::task::JoinHandle<()>) {
            let (client_stream, server) = duplex(256 * 1024);
            let (mut server_read, mut server_write) = tokio::io::split(server);
            let template = test_template();
            let ns = create_test_negotiated_settings_internal();
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(mux, template.clone(), &ns, RecoveryContext::new());
            let client = TdsClient::new_mars_primary_for_test(
                AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
                ns,
                Arc::clone(&mars),
            );
            let peer = tokio::spawn(async move {
                let mut server_seq: HashMap<u16, u32> = HashMap::new();
                let mut client_seq: HashMap<u16, u32> = HashMap::new();
                let mut server_fin_sent: std::collections::HashSet<u16> =
                    std::collections::HashSet::new();
                let mut message_bufs: HashMap<u16, (u8, Vec<u8>)> = HashMap::new();
                let mut hdr_buf = [0u8; SMP_HEADER_SIZE];
                while server_read.read_exact(&mut hdr_buf).await.is_ok() {
                    let hdr = SmpHeader::decode(&hdr_buf).unwrap();
                    let payload_len = (hdr.length as usize).saturating_sub(SMP_HEADER_SIZE);
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 && server_read.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    if hdr.flags == SmpFlags::Syn {
                        client_seq.insert(hdr.sid, 0);
                        server_seq.insert(hdr.sid, 0);
                        server_fin_sent.remove(&hdr.sid);
                        let mut ack = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::ack(hdr.sid, 0, INITIAL_SMP_WINDOW).encode(&mut ack);
                        if server_write.write_all(&ack).await.is_err() {
                            break;
                        }
                    } else if hdr.flags == SmpFlags::Fin {
                        if !server_fin_sent.remove(&hdr.sid) {
                            let cseq = client_seq.get(&hdr.sid).copied().unwrap_or(0);
                            let sseq = server_seq.get(&hdr.sid).copied().unwrap_or(0);
                            let mut fin = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::fin(hdr.sid, sseq, cseq + INITIAL_SMP_WINDOW)
                                .encode(&mut fin);
                            let _ = server_write.write_all(&fin).await;
                        }
                    } else if hdr.flags == SmpFlags::Data {
                        client_seq.insert(hdr.sid, hdr.seqnum);
                        if payload.len() < 8 {
                            continue;
                        }
                        let pkt_type = payload[0];
                        let status = payload[1];
                        let entry = message_bufs
                            .entry(hdr.sid)
                            .or_insert_with(|| (pkt_type, Vec::new()));
                        entry.1.extend_from_slice(&payload[8..]);
                        if status & 0x01 == 0 {
                            continue;
                        }
                        let (req_type, msg) = message_bufs.remove(&hdr.sid).unwrap();
                        let mut send_fin_after = false;
                        let tokens = if req_type == 0x0E {
                            // Transaction Manager request: detect Begin (5) vs Commit (7).
                            // ALL_HEADERS length is LE u32 at msg[0..4].
                            let hdr_len =
                                u32::from_le_bytes(msg[0..4].try_into().unwrap()) as usize;
                            let tm_req =
                                u16::from_le_bytes(msg[hdr_len..hdr_len + 2].try_into().unwrap());
                            if tm_req == 5 {
                                let mut t = tds_envchange_txn(8, Some(0xBEEF), None);
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                t
                            } else {
                                let mut t = tds_envchange_txn(9, None, Some(0xBEEF));
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                t
                            }
                        } else if req_type == 0x07 {
                            // BulkLoad data packet.
                            tds_done_token(0x0010, 1).to_vec()
                        } else {
                            // SQLBatch (0x01): skip ALL_HEADERS.
                            let hdr_len =
                                u32::from_le_bytes(msg[0..4].try_into().unwrap()) as usize;
                            let units: Vec<u16> = msg[hdr_len..]
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|&p| u16::from_le_bytes(p))
                                .collect();
                            let sql = String::from_utf16_lossy(&units);
                            match sql.as_str() {
                                s if s.starts_with("INSERT BULK") => {
                                    tds_done_token(0x0000, 0).to_vec()
                                }
                                "SELECT 1" => tds_int_row_tokens(1),
                                "SELECT BAD_AFTER_ROW" => {
                                    let mut t = Vec::new();
                                    push_info(&mut t, "diag before bad");
                                    push_int_colmetadata(&mut t);
                                    push_int_row(&mut t, 1);
                                    t.extend_from_slice(&[0x00, 0xDE, 0xAD, 0xBE, 0xEF]);
                                    t
                                }
                                "SELECT BAD_EARLY" => {
                                    let mut t = Vec::new();
                                    push_info(&mut t, "diag before early bad");
                                    t.extend_from_slice(&[0x00, 0xCA, 0xFE]);
                                    t
                                }
                                "SELECT UNEXPECTED_DISCARD" => {
                                    // INFO + unexpected ORDER token before COLMETADATA followed by
                                    // trailing unread DONE -> UsageError with SmpSettlement::Discard.
                                    let mut t = Vec::new();
                                    push_info(&mut t, "diag before discard");
                                    t.push(0xA9); // ORDER token (unexpected in advance_to_result_boundary)
                                    t.extend_from_slice(&0u16.to_le_bytes());
                                    t.extend_from_slice(&tds_done_token(0x0000, 0));
                                    t
                                }
                                "SELECT TRUNCATED_ROW" => {
                                    let mut t = Vec::new();
                                    push_info(&mut t, "diag before trunc");
                                    push_int_colmetadata(&mut t);
                                    t.push(0xD1);
                                    t.extend_from_slice(&[0x01, 0x02]); // truncated 4-byte INT
                                    t
                                }
                                "SELECT MID_ROW_FIN" => {
                                    // Non-EOM packet carrying a partial ROW followed by SMP FIN:
                                    // `closed_mid_packet` marks `known_dead = true` while
                                    // `FinReceived` keeps the physical MARS connection alive and
                                    // `Abort` mode leaves `has_open_batch = true`.
                                    let mut t = Vec::new();
                                    push_info(&mut t, "diag before mid-fin");
                                    push_int_colmetadata(&mut t);
                                    t.push(0xD1);
                                    t.extend_from_slice(&[0x01, 0x02]);
                                    let len = (8 + t.len()) as u16;
                                    let mut pkt = Vec::with_capacity(len as usize);
                                    pkt.push(0x04); // TabularResult
                                    pkt.push(0x00); // non-EOM
                                    pkt.extend_from_slice(&len.to_be_bytes());
                                    pkt.extend_from_slice(&0u16.to_be_bytes());
                                    pkt.push(1);
                                    pkt.push(0);
                                    pkt.extend_from_slice(&t);
                                    let sseq = {
                                        let e = server_seq.entry(hdr.sid).or_insert(0);
                                        *e += 1;
                                        *e
                                    };
                                    let cseq = client_seq.get(&hdr.sid).copied().unwrap_or(0);
                                    let mut smp = [0u8; SMP_HEADER_SIZE];
                                    SmpHeader::data(
                                        hdr.sid,
                                        pkt.len(),
                                        sseq,
                                        cseq + INITIAL_SMP_WINDOW,
                                    )
                                    .unwrap()
                                    .encode(&mut smp);
                                    let mut frame = Vec::with_capacity(smp.len() + pkt.len());
                                    frame.extend_from_slice(&smp);
                                    frame.extend_from_slice(&pkt);
                                    if server_write.write_all(&frame).await.is_err() {
                                        break;
                                    }
                                    let mut fin = [0u8; SMP_HEADER_SIZE];
                                    SmpHeader::fin(hdr.sid, sseq, cseq + INITIAL_SMP_WINDOW)
                                        .encode(&mut fin);
                                    if server_write.write_all(&fin).await.is_err() {
                                        break;
                                    }
                                    server_fin_sent.insert(hdr.sid);
                                    continue;
                                }
                                "SELECT FIN_ROWS" => {
                                    send_fin_after = true;
                                    let mut t = Vec::new();
                                    push_int_colmetadata(&mut t);
                                    push_int_row(&mut t, 10);
                                    push_int_row(&mut t, 20);
                                    t.extend_from_slice(&tds_done_token(0x0010, 2));
                                    t
                                }
                                q if q == ENV_RESYNC_QUERY => tds_env_probe_tokens(
                                    "master",
                                    "us_english",
                                    [0x09, 0x04, 0xD0, 0x00, 0x34],
                                ),
                                other => panic!("unexpected SQL {other:?}"),
                            }
                        };
                        let tds = tds_tabular_packet(&tokens);
                        let sseq = {
                            let e = server_seq.entry(hdr.sid).or_insert(0);
                            *e += 1;
                            *e
                        };
                        let cseq = client_seq.get(&hdr.sid).copied().unwrap_or(0);
                        let mut smp = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(hdr.sid, tds.len(), sseq, cseq + INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut smp);
                        let mut frame = Vec::with_capacity(smp.len() + tds.len());
                        frame.extend_from_slice(&smp);
                        frame.extend_from_slice(&tds);
                        if server_write.write_all(&frame).await.is_err() {
                            break;
                        }
                        if send_fin_after {
                            let mut fin = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::fin(hdr.sid, sseq, cseq + INITIAL_SMP_WINDOW)
                                .encode(&mut fin);
                            if server_write.write_all(&fin).await.is_err() {
                                break;
                            }
                            server_fin_sent.insert(hdr.sid);
                        }
                    }
                }
            });
            (client, mars, peer)
        }

        async fn run_sibling_internal_bulk_copy(client: &TdsClient) {
            let mut bulk_req = client.create_request().unwrap();
            let copied = bulk_req
                .bulk_copy("dbo.t")
                .await
                .unwrap()
                .use_internal_transaction(true)
                .with_destination_metadata_for_test(int_destination_meta())
                .write_to_server_zerocopy([SingleIntRow(1)])
                .await;
            assert!(
                copied.is_ok(),
                "sibling internal-transaction BulkCopy must succeed while failed handle is retained: {copied:?}"
            );
            drop(bulk_req);
        }

        // 1. TdsRequest hitting unknown token (SmpSettlement::Close) after a row,
        // retaining the failed TdsRequest across wait_for_mars_idle and sibling BulkCopy.
        {
            let (mut client, mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT BAD_AFTER_ROW".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert!(req.next_row().await.unwrap().is_some());
            let err = req.next_row().await.unwrap_err();
            assert!(matches!(err, Error::ProtocolError(_)), "{err:?}");

            // Failed `req` is intentionally RETAINED here!
            assert!(
                !mars.is_dead(),
                "session-local parse error keeps MARS alive"
            );
            assert!(
                req.inner.is_none(),
                "Close session must be detached on return"
            );
            assert_eq!(client.active_mars_request_count(), 0);
            assert!(!client.is_environment_known());
            assert!(!req.on_rows());
            assert!(!req.has_open_batch());
            assert!(req.complete_current_result().await.unwrap());
            let msgs: Vec<_> = req
                .info_messages()
                .iter()
                .map(|m| m.message.as_str())
                .collect();
            assert_eq!(msgs, ["diag before bad"], "diagnostics must be preserved");

            tokio::time::timeout(
                Duration::from_secs(1),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("wait_for_mars_idle must not block on retained failed TdsRequest")
            .unwrap();

            run_sibling_internal_bulk_copy(&client).await;

            // Retained failed request can still run a subsequent command cleanly.
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            assert!(req.next_row().await.unwrap().is_some());
            assert!(req.next_row().await.unwrap().is_none());
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 2. TdsRequest hitting early unknown token (Close) AND unexpected token (Discard)
        // inside execute() itself while retaining the failed TdsRequest.
        for (sql, expected_msg) in [
            ("SELECT BAD_EARLY", "diag before early bad"),
            ("SELECT UNEXPECTED_DISCARD", "diag before discard"),
        ] {
            let (mut client, mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            let err = req.execute(sql.to_string(), ()).await.unwrap_err();
            assert!(
                matches!(err, Error::ProtocolError(_) | Error::UsageError(_)),
                "{sql}: {err:?}"
            );
            assert!(!mars.is_dead(), "{sql}");
            assert!(
                req.inner.is_none(),
                "{sql}: failed session must detach on return"
            );
            assert_eq!(client.active_mars_request_count(), 0, "{sql}");
            let msgs: Vec<_> = req
                .info_messages()
                .iter()
                .map(|m| m.message.as_str())
                .collect();
            assert_eq!(msgs, [expected_msg], "{sql}: diagnostics must survive");
            tokio::time::timeout(
                Duration::from_secs(1),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("wait_for_mars_idle must not block")
            .unwrap();
            run_sibling_internal_bulk_copy(&client).await;
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3a. TdsRequest hitting a truncated row:
        //  - under Continue mode, next_row() closes the batch and marks known_dead -> releases immediately;
        //  - under Abort mode, close_query() fails draining -> marks known_dead -> releases on return.
        for continue_mode in [true, false] {
            let (mut client, mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            let opts = if continue_mode {
                ExecuteOptions {
                    on_error: crate::connection::tds_client::BatchErrorMode::Continue,
                    ..Default::default()
                }
            } else {
                ExecuteOptions::default()
            };
            assert_eq!(
                req.execute("SELECT TRUNCATED_ROW".to_string(), opts)
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            let err = req.next_row().await.unwrap_err();
            assert!(matches!(err, Error::ProtocolError(_)), "{err:?}");
            if !continue_mode {
                let close_err = req.close_query().await.unwrap_err();
                assert!(
                    matches!(close_err, Error::ProtocolError(_)),
                    "{close_err:?}"
                );
            }
            assert!(!mars.is_dead(), "continue_mode={continue_mode}");
            assert!(req.inner.is_none(), "continue_mode={continue_mode}");
            assert_eq!(client.active_mars_request_count(), 0);
            assert!(!req.on_rows());
            assert!(!req.has_open_batch());
            let msgs: Vec<_> = req
                .info_messages()
                .iter()
                .map(|m| m.message.as_str())
                .collect();
            assert_eq!(msgs, ["diag before trunc"]);
            tokio::time::timeout(
                Duration::from_secs(1),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("wait_for_mars_idle must not block after truncated row")
            .unwrap();
            run_sibling_internal_bulk_copy(&client).await;
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            req.close_query().await.unwrap();
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3b. TdsRequest hitting peer FIN mid-row in Abort mode (`known_dead == true`
        // while `has_open_batch == true` inside the child): detaches synchronously on
        // next_row() return without close_query(), preserves diagnostics, unblocks
        // wait_for_mars_idle and BulkCopy, and allows execute() without ALREADY_EXECUTING_ERROR.
        {
            let (mut client, mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT MID_ROW_FIN".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            let err = req.next_row().await.unwrap_err();
            assert!(matches!(err, Error::ConnectionClosed(_)), "{err:?}");
            assert!(!mars.is_dead());
            assert!(req.inner.is_none());
            assert_eq!(client.active_mars_request_count(), 0);
            assert!(!req.on_rows());
            assert!(!req.has_open_batch());
            let msgs: Vec<_> = req
                .info_messages()
                .iter()
                .map(|m| m.message.as_str())
                .collect();
            assert_eq!(msgs, ["diag before mid-fin"]);
            tokio::time::timeout(
                Duration::from_secs(1),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("wait_for_mars_idle must not block after mid-row FIN")
            .unwrap();
            run_sibling_internal_bulk_copy(&client).await;
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            req.close_query().await.unwrap();
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. Control: a live FinReceived session with unread rows (`open && !known_dead`,
        // where `smp_settlement() == Close` while rows remain buffered) MUST stay attached
        // until all rows are read.
        {
            let (mut client, _mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT FIN_ROWS".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            // Yield so the peer's immediate FIN arrives before the first next_row.
            tokio::task::yield_now().await;
            assert!(req.inner.is_some());
            assert_eq!(
                req.next_row().await.unwrap(),
                Some(vec![ColumnValues::Int(10)])
            );
            assert_eq!(
                req.next_row().await.unwrap(),
                Some(vec![ColumnValues::Int(20)])
            );
            assert!(req.next_row().await.unwrap().is_none());
            assert!(req.inner.is_none());
            assert_eq!(client.active_mars_request_count(), 0);
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 5. MARS primary client hitting peer FIN mid-row in Abort mode releases its
        // primary_token, clears open batch, preserves info_messages, unblocks
        // wait_for_mars_idle + sibling BulkCopy, and runs its next command cleanly.
        {
            let (mut client, mars, peer) = start_malformed_peer();
            assert_eq!(
                client
                    .execute("SELECT MID_ROW_FIN".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            let err = client.next_row().await.unwrap_err();
            assert!(matches!(err, Error::ConnectionClosed(_)), "{err:?}");
            assert!(!mars.is_dead());
            assert_eq!(client.active_mars_request_count(), 0);
            assert!(!client.has_open_batch());
            let msgs: Vec<_> = client
                .info_messages()
                .iter()
                .map(|m| m.message.as_str())
                .collect();
            assert_eq!(msgs, ["diag before mid-fin"]);
            tokio::time::timeout(
                Duration::from_secs(1),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("wait_for_mars_idle must not block after primary mid-row FIN")
            .unwrap();
            run_sibling_internal_bulk_copy(&client).await;
            assert_eq!(
                client.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            client.close_query().await.unwrap();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 6. acquire_session_mut hitting SELECT BAD_AFTER_ROW:
        //    (a) req.close_query() detaches inner + active_token and preserves diagnostics;
        //    (b) req.begin_transaction_with_options() settles it before TM_BEGIN;
        //    (c) req.acquire_session_mut() replaces a dead inner with a fresh session.
        {
            let (mut client, _mars, peer) = start_malformed_peer();
            let mut req = client.create_request().unwrap();
            {
                let s = req.acquire_session_mut(true, None, None).await.unwrap();
                s.execute("SELECT BAD_AFTER_ROW".to_string(), ())
                    .await
                    .unwrap();
                assert!(s.next_row().await.unwrap().is_some());
                assert!(matches!(s.next_row().await, Err(Error::ProtocolError(_))));
            }
            req.close_query().await.unwrap();
            assert!(req.inner.is_none());
            assert_eq!(client.active_mars_request_count(), 0);
            assert_eq!(
                req.info_messages()
                    .iter()
                    .map(|m| m.message.as_str())
                    .collect::<Vec<_>>(),
                ["diag before bad"]
            );

            // (b) acquire_session_mut -> SELECT BAD_AFTER_ROW -> req.begin_transaction_with_options
            {
                let s = req.acquire_session_mut(true, None, None).await.unwrap();
                s.execute("SELECT BAD_AFTER_ROW".to_string(), ())
                    .await
                    .unwrap();
                assert!(s.next_row().await.unwrap().is_some());
                assert!(matches!(s.next_row().await, Err(Error::ProtocolError(_))));
            }
            req.begin_transaction_with_options(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
            assert!(req.inner.is_none());
            assert!(client.has_active_transaction());
            client.commit_transaction_shared(None, ()).await.unwrap();

            // (c) acquire_session_mut -> SELECT BAD_AFTER_ROW -> second acquire_session_mut gets fresh session
            {
                let s = req.acquire_session_mut(true, None, None).await.unwrap();
                s.execute("SELECT BAD_AFTER_ROW".to_string(), ())
                    .await
                    .unwrap();
                assert!(s.next_row().await.unwrap().is_some());
                assert!(matches!(s.next_row().await, Err(Error::ProtocolError(_))));
            }
            {
                let s = req.acquire_session_mut(true, None, None).await.unwrap();
                assert!(!s.transport.connection_known_dead());
                assert_eq!(
                    s.execute("SELECT 1".to_string(), ()).await.unwrap(),
                    StatementResult::Rows
                );
                s.close_query().await.unwrap();
            }
            drop(req);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 7. MarsSessionLease dropped after SELECT MID_ROW_FIN (`open_batch == true`,
        // `SmpSettlement::Close`): settles synchronously inside `settle_dropped_session`
        // without spawning a background cleanup task, immediately freeing active_requests.
        {
            let (mut client, mars, peer) = start_malformed_peer();
            let handle = client.mars_handle().unwrap();
            let mut lease = handle.acquire_session(false, None, None).await.unwrap();
            assert_eq!(
                lease
                    .execute("SELECT MID_ROW_FIN".to_string(), ())
                    .await
                    .unwrap(),
                StatementResult::Rows
            );
            assert!(matches!(
                lease.next_row().await,
                Err(Error::ConnectionClosed(_))
            ));
            assert!(lease.has_open_batch());
            assert!(lease.transport.connection_known_dead());
            lease.release();
            // Immediately 0 before any yield (synchronous Close settlement, no background task).
            assert_eq!(client.active_mars_request_count(), 0);
            assert!(!mars.is_dead());
            assert!(!client.is_environment_known());
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// A malformed complete-EOM Transaction Manager response (`BEGIN`, `COMMIT`,
    /// `ROLLBACK`, `SAVE`) can fail before applying its transaction `ENVCHANGE`
    /// while `smp_response_owed` is already `false`; `TmRequestInFlight` must
    /// stay armed and retire the physical MARS connection on both the shared
    /// path (`send_shared_transaction_request`) and a leased child session
    /// (`send_transaction_request`), and `consume_transaction_response` must not
    /// break early on `DONE(DONE_MORE)`. Proven-unsent pre-dispatch errors,
    /// confirmed SQL `ERROR` responses (through final `DONE`), and
    /// `DONE_ATTN`-settled timeouts keep the connection alive.
    #[tokio::test]
    async fn tm_request_guard_retires_on_malformed_complete_response_and_disarms_only_when_confirmed_or_unsent()
     {
        use crate::core::CancelHandle;
        use crate::message::transaction_management::TransactionIsolationLevel;

        #[derive(Clone, Copy, Debug)]
        enum TmReply {
            /// Normal Begin/Commit/Rollback/Save acknowledgement.
            Ok,
            /// Single EOM packet: unknown token 0x00 before BeginTransaction ENVCHANGE + DONE.
            UnknownTokenBeforeEnvChange,
            /// Single EOM packet: unexpected ORDER token (0xA9) before BeginTransaction ENVCHANGE + DONE.
            UnexpectedOrderToken,
            /// Single EOM packet: DONE with DONE_ERROR (0x0002) and no preceding ERROR token.
            UnpairedDoneError,
            /// Single EOM packet: DONE(DONE_MORE) followed by unknown token 0x00 + ENVCHANGE + DONE.
            DoneMoreThenMalformed,
            /// Complete non-fatal SQL ERROR (e.g. 3988 / 3902 / 3903) + DONE(FINAL).
            SqlError(i32),
            /// Complete non-fatal SQL ERROR 3981 + TransactionEnded ENVCHANGE + DONE(DONE_MORE) + DONE(FINAL).
            SqlError3981DoneMoreThenFinal,
            /// Hold for ATTENTION (tests settled DONE_ATTN keeping MARS alive).
            HoldForAttention,
        }

        let make_tm_server = |initial_reply: TmReply| {
            let reply = Arc::new(Mutex::new(initial_reply));
            let tm_count = Arc::new(AtomicUsize::new(0));
            let attn_arrived = Arc::new(tokio::sync::Notify::new());
            let reply_cap = Arc::clone(&reply);
            let tm_cap = Arc::clone(&tm_count);
            let attn_cap = Arc::clone(&attn_arrived);
            let (client, mars, peer) =
                start_mars_duplex_raw(move |_sid, pkt_type, sql, payload| {
                    if pkt_type == 0x0E {
                        tm_cap.fetch_add(1, Ordering::SeqCst);
                        let body = &payload[8..];
                        let hdr_len = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
                        let tm_req =
                            u16::from_le_bytes(body[hdr_len..hdr_len + 2].try_into().unwrap());
                        let mode = *reply_cap.lock().unwrap();
                        return match mode {
                            TmReply::Ok => {
                                let mut t = match tm_req {
                                    5 => tds_envchange_txn(8, Some(0xCAFE), None),
                                    7 => tds_envchange_txn(9, None, Some(0xCAFE)),
                                    8 => tds_envchange_txn(10, None, Some(0xCAFE)),
                                    _ => Vec::new(),
                                };
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            TmReply::UnknownTokenBeforeEnvChange => {
                                let mut t = vec![0x00];
                                t.extend_from_slice(&tds_envchange_txn(8, Some(0xCAFE), None));
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            TmReply::UnexpectedOrderToken => {
                                let mut t = vec![0xA9, 0x00, 0x00];
                                t.extend_from_slice(&tds_envchange_txn(8, Some(0xCAFE), None));
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            TmReply::UnpairedDoneError => {
                                DuplexReply::Tokens(tds_done_token(0x0002, 0).to_vec())
                            }
                            TmReply::DoneMoreThenMalformed => {
                                let mut t = tds_done_token(0x0001, 0).to_vec(); // DONE_MORE
                                t.push(0x00); // unknown token
                                t.extend_from_slice(&tds_envchange_txn(8, Some(0xCAFE), None));
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            TmReply::SqlError(num) => {
                                DuplexReply::Tokens(tds_error_done_tokens(num, "tm refused"))
                            }
                            TmReply::SqlError3981DoneMoreThenFinal => {
                                let mut t = tds_envchange_txn(17, None, Some(0xCAFE));
                                // ERROR + DONE(DONE_MORE | DONE_ERROR) + final DONE(DONE_ERROR)
                                let err_and_done = tds_error_done_tokens(3981, "error 3981");
                                // Replace the trailing DONE status (0x0002) with DONE_MORE | DONE_ERROR (0x0003).
                                let split = err_and_done.len() - 13;
                                t.extend_from_slice(&err_and_done[..split]);
                                t.extend_from_slice(&tds_done_token(0x0003, 0));
                                t.extend_from_slice(&tds_done_token(0x0002, 0));
                                DuplexReply::Tokens(t)
                            }
                            TmReply::HoldForAttention => {
                                DuplexReply::HoldForAttention(Arc::clone(&attn_cap))
                            }
                        };
                    }
                    match sql {
                        "SELECT 1" => DuplexReply::Tokens(tds_int_row_tokens(1)),
                        other => panic!("unexpected SQL {other:?} (pkt_type={pkt_type:#x})"),
                    }
                });
            (client, mars, peer, reply, tm_count)
        };

        // 1. Malformed complete-EOM TM responses MUST retire the physical MARS
        // connection on BOTH shared and leased paths, across all 4 malformed
        // shapes and all 4 TM operations (BEGIN, COMMIT, ROLLBACK, SAVE).
        #[derive(Clone, Copy, Debug)]
        enum TmOp {
            PrimaryBegin,
            PrimaryBeginIfNone,
            RequestBegin,
            SharedCommit,
            SharedRollback,
            SharedSave,
            LeaseBegin,
            LeaseCommit,
            LeaseRollback,
            LeaseSave,
        }

        let cases = [
            (TmOp::PrimaryBegin, TmReply::UnknownTokenBeforeEnvChange),
            (TmOp::PrimaryBeginIfNone, TmReply::UnexpectedOrderToken),
            (TmOp::RequestBegin, TmReply::UnpairedDoneError),
            (TmOp::PrimaryBegin, TmReply::DoneMoreThenMalformed),
            (TmOp::SharedCommit, TmReply::UnexpectedOrderToken),
            (TmOp::SharedRollback, TmReply::UnknownTokenBeforeEnvChange),
            (TmOp::SharedSave, TmReply::UnpairedDoneError),
            (TmOp::LeaseBegin, TmReply::UnknownTokenBeforeEnvChange),
            (TmOp::LeaseBegin, TmReply::UnexpectedOrderToken),
            (TmOp::LeaseBegin, TmReply::UnpairedDoneError),
            (TmOp::LeaseBegin, TmReply::DoneMoreThenMalformed),
            (TmOp::LeaseCommit, TmReply::UnexpectedOrderToken),
            (TmOp::LeaseRollback, TmReply::UnknownTokenBeforeEnvChange),
            (TmOp::LeaseSave, TmReply::UnpairedDoneError),
        ];

        for (op, bad_reply) in cases {
            let (mut client, mars, peer, reply, _tm_count) = make_tm_server(TmReply::Ok);
            if matches!(
                op,
                TmOp::SharedCommit
                    | TmOp::SharedRollback
                    | TmOp::SharedSave
                    | TmOp::LeaseCommit
                    | TmOp::LeaseRollback
                    | TmOp::LeaseSave
            ) {
                client
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await
                    .unwrap();
                assert!(client.has_active_transaction());
            }

            *reply.lock().unwrap() = bad_reply;
            let mut lease_opt = if matches!(
                op,
                TmOp::LeaseBegin | TmOp::LeaseCommit | TmOp::LeaseRollback | TmOp::LeaseSave
            ) {
                let handle = client.mars_handle().unwrap();
                Some(handle.acquire_session(false, None, None).await.unwrap())
            } else {
                None
            };

            let err = match op {
                TmOp::PrimaryBegin => client
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await
                    .unwrap_err(),
                TmOp::PrimaryBeginIfNone => client
                    .begin_transaction_if_none(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .unwrap_err(),
                TmOp::RequestBegin => {
                    let mut req = client.create_request().unwrap();
                    req.begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        (),
                    )
                    .await
                    .unwrap_err()
                }
                TmOp::SharedCommit => client
                    .commit_transaction_shared(None, ())
                    .await
                    .unwrap_err(),
                TmOp::SharedRollback => client
                    .rollback_transaction_shared(None, ())
                    .await
                    .unwrap_err(),
                TmOp::SharedSave => client
                    .save_transaction_shared("sp1".to_string())
                    .await
                    .unwrap_err(),
                TmOp::LeaseBegin => lease_opt
                    .as_mut()
                    .unwrap()
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await
                    .unwrap_err(),
                TmOp::LeaseCommit => lease_opt
                    .as_mut()
                    .unwrap()
                    .commit_transaction(None, None)
                    .await
                    .unwrap_err(),
                TmOp::LeaseRollback => lease_opt
                    .as_mut()
                    .unwrap()
                    .rollback_transaction(None, None)
                    .await
                    .unwrap_err(),
                TmOp::LeaseSave => lease_opt
                    .as_mut()
                    .unwrap()
                    .save_transaction("sp1".to_string())
                    .await
                    .unwrap_err(),
            };
            assert!(
                matches!(err, Error::ProtocolError(_)),
                "{op:?} + {bad_reply:?}: expected ProtocolError, got {err:?}"
            );
            assert!(
                mars.is_dead(),
                "{op:?} + {bad_reply:?}: malformed complete-EOM TM response must retire physical MARS connection"
            );
            assert!(
                client.is_connection_dead(),
                "{op:?} + {bad_reply:?}: primary client must observe dead connection"
            );
            if let Some(lease) = lease_opt.as_ref() {
                assert!(
                    lease.transport.connection_known_dead(),
                    "{op:?} + {bad_reply:?}: leased transport must be marked known-dead"
                );
            }
            assert!(
                matches!(client.create_request(), Err(Error::ConnectionClosed(_))),
                "{op:?} + {bad_reply:?}: sibling request creation must fail with ConnectionClosed"
            );

            drop(lease_opt);
            peer.abort();
        }

        // 2. Proven-unsent pre-dispatch errors (pre-cancelled CancelHandle on BEGIN
        // and invalid empty savepoint name on SAVE) MUST disarm and keep MARS alive,
        // on BOTH shared and leased paths.
        for leased in [false, true] {
            let (mut client, mars, peer, _reply, tm_count) = make_tm_server(TmReply::Ok);
            let mut lease_opt = if leased {
                Some(
                    client
                        .mars_handle()
                        .unwrap()
                        .acquire_session(false, None, None)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };

            let pre_cancelled = CancelHandle::new();
            pre_cancelled.cancel();
            let opts = ExecuteOptions {
                cancel: Some(&pre_cancelled),
                ..Default::default()
            };
            let cancel_res = if let Some(lease) = lease_opt.as_mut() {
                lease
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        opts,
                    )
                    .await
            } else {
                client
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        opts,
                    )
                    .await
            };
            assert!(
                matches!(cancel_res, Err(Error::OperationCancelledError(_))),
                "leased={leased}: {cancel_res:?}"
            );
            assert_eq!(
                tm_count.load(Ordering::SeqCst),
                0,
                "must not send TM packet"
            );
            assert!(
                !mars.is_dead() && !client.is_connection_dead(),
                "leased={leased}: proven-unsent pre-cancelled BEGIN must keep MARS alive"
            );

            // Empty savepoint name fails inside serialize() before finalize() -> proven unsent.
            let empty_save_res = if let Some(lease) = lease_opt.as_mut() {
                lease.save_transaction(String::new()).await
            } else {
                client.save_transaction(String::new()).await
            };
            assert!(
                empty_save_res.is_err(),
                "leased={leased}: empty savepoint must fail"
            );
            assert_eq!(
                tm_count.load(Ordering::SeqCst),
                0,
                "must not send TM packet"
            );
            assert!(
                !mars.is_dead() && !client.is_connection_dead(),
                "leased={leased}: proven-unsent empty SAVE must keep MARS alive"
            );

            // Connection and lease still work for normal commands and transactions.
            if let Some(lease) = lease_opt.as_mut() {
                lease.execute("SELECT 1".to_string(), ()).await.unwrap();
                lease.close_query().await.unwrap();
            } else {
                client.execute("SELECT 1".to_string(), ()).await.unwrap();
                client.close_query().await.unwrap();
            }
            drop(lease_opt);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Confirmed SQL ERROR responses (including ERROR + DONE(MORE) + DONE(FINAL)
        // for error 3981) MUST disarm and keep MARS alive on BOTH shared and leased paths.
        for leased in [false, true] {
            let (mut client, mars, peer, reply, _tm_count) = make_tm_server(TmReply::Ok);
            let mut lease_opt = if leased {
                Some(
                    client
                        .mars_handle()
                        .unwrap()
                        .acquire_session(false, None, None)
                        .await
                        .unwrap(),
                )
            } else {
                None
            };

            // 3a. Refused BEGIN (error 3988).
            *reply.lock().unwrap() = TmReply::SqlError(3988);
            let err = if let Some(lease) = lease_opt.as_mut() {
                lease
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await
                    .unwrap_err()
            } else {
                client
                    .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                    .await
                    .unwrap_err()
            };
            assert!(matches!(err, Error::SqlServerError { .. }), "{err:?}");
            assert!(!mars.is_dead() && !client.is_connection_dead());
            assert!(!client.has_active_transaction());

            // 3b. Open txn then hit COMMIT error 3981 with DONE(MORE) + final DONE:
            // must NOT break early on DONE(MORE), must return SqlServerError,
            // clear active transaction via TransactionEnded, and keep MARS alive.
            *reply.lock().unwrap() = TmReply::Ok;
            client
                .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .unwrap();
            assert!(client.has_active_transaction());

            *reply.lock().unwrap() = TmReply::SqlError3981DoneMoreThenFinal;
            let err = if let Some(lease) = lease_opt.as_mut() {
                lease.commit_transaction(None, None).await.unwrap_err()
            } else {
                client.commit_transaction(None, None).await.unwrap_err()
            };
            assert!(
                matches!(err, Error::SqlServerError { .. }),
                "leased={leased}: DONE(MORE)+DONE(FINAL) SQL error must surface SqlServerError, got {err:?}"
            );
            assert!(!mars.is_dead() && !client.is_connection_dead());
            assert!(!client.has_active_transaction());

            // Subsequent query succeeds on the live connection.
            let mut req = client.create_request().unwrap();
            assert_eq!(
                req.execute("SELECT 1".to_string(), ()).await.unwrap(),
                StatementResult::Rows
            );
            req.close_query().await.unwrap();
            drop(req);
            drop(lease_opt);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. Settled ATTENTION timeout (DONE_ATTN acknowledged cleanly) disarms
        // and keeps MARS alive on BOTH shared and leased paths (matching
        // mock_mars_begin_failing_after_it_began_a_transaction_reports_it).
        for leased in [false, true] {
            let (mut client, mars, peer, _reply, _tm_count) =
                make_tm_server(TmReply::HoldForAttention);
            let opts = ExecuteOptions {
                timeout: Some(1),
                ..Default::default()
            };
            let res = if leased {
                let mut lease = client
                    .mars_handle()
                    .unwrap()
                    .acquire_session(false, None, None)
                    .await
                    .unwrap();
                let r = lease
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        opts,
                    )
                    .await;
                lease.release();
                r
            } else {
                client
                    .begin_transaction_with_options(
                        TransactionIsolationLevel::ReadCommitted,
                        None,
                        opts,
                    )
                    .await
            };
            assert!(
                matches!(res, Err(Error::TimeoutError(_))),
                "leased={leased}: {res:?}"
            );
            assert!(
                !mars.is_dead() && !client.is_connection_dead(),
                "leased={leased}: DONE_ATTN-settled TM timeout must keep MARS alive"
            );
            client.close_connection().await.unwrap();
            peer.abort();
        }
    }

    /// An `INSERT BULK` preamble whose complete-EOM response fails parsing
    /// (unexpected token + `DONE`, unknown token + `DONE`, or unpaired
    /// `DONE_ERROR`) leaves the server potentially waiting for `BulkLoad` data
    /// even though `smp_response_owed` is already `false`. Both primary and
    /// child (`MarsSessionLease` / `TdsRequest::acquire_session_mut`) clients
    /// must fail closed and retire the connection rather than discarding unread
    /// tokens, sending `FIN`, or reusing the session. Proven-unsent errors,
    /// confirmed SQL `ERROR` rejections, and `DONE_ATTN`-settled timeouts keep
    /// MARS alive, and a STEP 5 post-data `consume_done_token` parse failure
    /// retires the desynchronized session/connection.
    #[tokio::test]
    async fn insert_bulk_preamble_malformed_complete_response_retires_primary_and_child_and_preserves_controls()
     {
        use crate::connection::bulk_copy::BulkLoadRow;
        use crate::core::CancelHandle;
        use crate::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType, TypeLength};
        use crate::datatypes::column_values::ColumnValues;
        use crate::datatypes::sqldatatypes::TdsDataType;
        use crate::message::bulk_load::StreamingBulkLoadWriter;

        struct OneIntRow(i32);

        #[async_trait::async_trait]
        impl BulkLoadRow for OneIntRow {
            async fn write_to_packet(
                &self,
                writer: &mut StreamingBulkLoadWriter<'_>,
                column_index: &mut usize,
            ) -> TdsResult<()> {
                writer
                    .write_column_value(*column_index, &ColumnValues::Int(self.0))
                    .await?;
                *column_index += 1;
                Ok(())
            }
        }

        fn int_meta() -> Vec<BulkCopyColumnMetadata> {
            vec![
                BulkCopyColumnMetadata::new("id", SqlDbType::Int, TdsDataType::Int4 as u8)
                    .with_length(4, TypeLength::Fixed(4)),
            ]
        }

        #[derive(Clone, Copy, Debug)]
        enum BulkReply {
            Ok,
            /// Single buffered EOM packet: ORDER (0xA9) + DONE(0x0000).
            UnexpectedOrderThenDone,
            /// Single buffered EOM packet: unknown token 0x00 + DONE(0x0000).
            UnknownTokenThenDone,
            /// Single buffered EOM packet: DONE(DONE_ERROR) with no ERROR token.
            UnpairedDoneError,
            /// Confirmed server rejection: non-fatal SQL ERROR 208 + DONE(DONE_ERROR).
            ConfirmedSqlError,
            /// Hold INSERT BULK until ATTENTION arrives (settled DONE_ATTN control).
            HoldForAttention,
            /// Preamble Ok, then STEP 5 BulkLoad response returns ORDER + DONE.
            Step5UnexpectedOrderThenDone,
        }

        #[derive(Clone, Copy, Debug)]
        enum BulkCaller {
            Primary,
            Lease,
            RequestSession,
            RequestBulkCopy,
        }

        let make_bulk_server = |initial_reply: BulkReply| {
            let reply = Arc::new(Mutex::new(initial_reply));
            let preamble_count = Arc::new(AtomicUsize::new(0));
            let bulk_data_count = Arc::new(AtomicUsize::new(0));
            let select_count = Arc::new(AtomicUsize::new(0));
            let attn_notify = Arc::new(tokio::sync::Notify::new());
            let reply_cap = Arc::clone(&reply);
            let preamble_cap = Arc::clone(&preamble_count);
            let data_cap = Arc::clone(&bulk_data_count);
            let select_cap = Arc::clone(&select_count);
            let attn_cap = Arc::clone(&attn_notify);

            let (client, mars, peer) =
                start_mars_duplex_raw(move |_sid, pkt_type, sql, _payload| {
                    if pkt_type == 0x01 && sql.starts_with("INSERT BULK") {
                        preamble_cap.fetch_add(1, Ordering::SeqCst);
                        return match *reply_cap.lock().unwrap() {
                            BulkReply::Ok | BulkReply::Step5UnexpectedOrderThenDone => {
                                DuplexReply::Tokens(tds_done_token(0x0000, 0).to_vec())
                            }
                            BulkReply::UnexpectedOrderThenDone => {
                                let mut t = vec![0xA9, 0x00, 0x00];
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            BulkReply::UnknownTokenThenDone => {
                                let mut t = vec![0x00];
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            BulkReply::UnpairedDoneError => {
                                DuplexReply::Tokens(tds_done_token(0x0002, 0).to_vec())
                            }
                            BulkReply::ConfirmedSqlError => {
                                DuplexReply::Tokens(tds_error_done_tokens(208, "invalid object"))
                            }
                            BulkReply::HoldForAttention => {
                                DuplexReply::HoldForAttention(Arc::clone(&attn_cap))
                            }
                        };
                    }
                    if pkt_type == 0x07 {
                        data_cap.fetch_add(1, Ordering::SeqCst);
                        return match *reply_cap.lock().unwrap() {
                            BulkReply::Step5UnexpectedOrderThenDone => {
                                let mut t = vec![0xA9, 0x00, 0x00];
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                DuplexReply::Tokens(t)
                            }
                            _ => DuplexReply::Tokens(tds_done_token(0x0010, 1).to_vec()),
                        };
                    }
                    if pkt_type == 0x01 {
                        select_cap.fetch_add(1, Ordering::SeqCst);
                        return DuplexReply::Tokens(tds_int_row_tokens(1));
                    }
                    DuplexReply::Tokens(tds_done_token(0x0000, 0).to_vec())
                });
            (
                client,
                mars,
                peer,
                reply,
                preamble_count,
                bulk_data_count,
                select_count,
            )
        };

        // 1. Malformed single-EOM INSERT BULK preamble response MUST retire the
        // physical MARS connection across Primary, MarsSessionLease, and
        // TdsRequest::acquire_session_mut — and never allow follow-up SQL on
        // the retained handle or block wait_for_mars_idle().
        for caller in [
            BulkCaller::Primary,
            BulkCaller::Lease,
            BulkCaller::RequestSession,
            BulkCaller::RequestBulkCopy,
        ] {
            for bad_reply in [
                BulkReply::UnexpectedOrderThenDone,
                BulkReply::UnknownTokenThenDone,
                BulkReply::UnpairedDoneError,
            ] {
                let (mut client, mars, peer, _reply, preamble_count, data_count, select_count) =
                    make_bulk_server(bad_reply);

                let mut lease_opt = if matches!(caller, BulkCaller::Lease) {
                    Some(
                        client
                            .mars_handle()
                            .unwrap()
                            .acquire_session(false, None, None)
                            .await
                            .unwrap(),
                    )
                } else {
                    None
                };
                let mut req_opt = if matches!(
                    caller,
                    BulkCaller::RequestSession | BulkCaller::RequestBulkCopy
                ) {
                    Some(client.create_request().unwrap())
                } else {
                    None
                };

                let err = match caller {
                    BulkCaller::Primary => BulkCopy::new(&mut client, "dbo.t")
                        .with_destination_metadata_for_test(int_meta())
                        .write_to_server_zerocopy([OneIntRow(1)])
                        .await
                        .unwrap_err(),
                    BulkCaller::Lease => BulkCopy::new(lease_opt.as_mut().unwrap(), "dbo.t")
                        .with_destination_metadata_for_test(int_meta())
                        .write_to_server_zerocopy([OneIntRow(1)])
                        .await
                        .unwrap_err(),
                    BulkCaller::RequestSession => {
                        let child = req_opt
                            .as_mut()
                            .unwrap()
                            .acquire_session_mut(false, None, None)
                            .await
                            .unwrap();
                        BulkCopy::new(child, "dbo.t")
                            .with_destination_metadata_for_test(int_meta())
                            .write_to_server_zerocopy([OneIntRow(1)])
                            .await
                            .unwrap_err()
                    }
                    BulkCaller::RequestBulkCopy => req_opt
                        .as_mut()
                        .unwrap()
                        .bulk_copy("dbo.t")
                        .await
                        .unwrap()
                        .with_destination_metadata_for_test(int_meta())
                        .write_to_server_zerocopy([OneIntRow(1)])
                        .await
                        .unwrap_err(),
                };

                assert!(
                    matches!(err, Error::UsageError(_) | Error::ProtocolError(_)),
                    "{caller:?} + {bad_reply:?}: unexpected error {err:?}"
                );
                assert_eq!(preamble_count.load(Ordering::SeqCst), 1);
                assert_eq!(
                    data_count.load(Ordering::SeqCst),
                    0,
                    "{caller:?} + {bad_reply:?}: must not send BulkLoad data after failed preamble"
                );
                assert!(
                    mars.is_dead(),
                    "{caller:?} + {bad_reply:?}: ambiguous INSERT BULK preamble failure must retire MARS"
                );
                assert!(
                    client.is_connection_dead(),
                    "{caller:?} + {bad_reply:?}: primary client must observe dead connection"
                );
                assert!(
                    matches!(client.create_request(), Err(Error::ConnectionClosed(_))),
                    "{caller:?} + {bad_reply:?}: sibling request creation must reject"
                );

                // Retained child handle must reject follow-up SQL without writing to wire.
                if let Some(lease) = lease_opt.as_mut() {
                    assert!(
                        lease.is_connection_dead(),
                        "{bad_reply:?}: retained lease must be marked dead"
                    );
                    let follow_up = lease.execute("SELECT 1".to_string(), ()).await;
                    assert!(
                        matches!(follow_up, Err(Error::ConnectionClosed(_))),
                        "{bad_reply:?}: follow-up on retained lease must fail with ConnectionClosed, got {follow_up:?}"
                    );
                }
                if let Some(req) = req_opt.as_mut() {
                    let follow_up = req.execute("SELECT 1".to_string(), ()).await;
                    assert!(
                        matches!(follow_up, Err(Error::ConnectionClosed(_))),
                        "{bad_reply:?}: follow-up on retained request must fail with ConnectionClosed, got {follow_up:?}"
                    );
                }
                assert_eq!(
                    select_count.load(Ordering::SeqCst),
                    0,
                    "{caller:?} + {bad_reply:?}: follow-up SQL must never reach the wire"
                );

                drop(lease_opt);
                drop(req_opt);
                let idle_res = tokio::time::timeout(
                    Duration::from_secs(2),
                    client.wait_for_mars_idle(None, None),
                )
                .await
                .expect("wait_for_mars_idle must not hang after retiring failed bulk copy");
                assert!(
                    matches!(idle_res, Err(Error::ConnectionClosed(_))),
                    "{caller:?} + {bad_reply:?}: wait_for_mars_idle must return ConnectionClosed on retired MARS, got {idle_res:?}"
                );
                assert_eq!(
                    mars.active_request_count(),
                    0,
                    "{caller:?} + {bad_reply:?}: no active request token may leak"
                );
                peer.abort();
            }
        }

        // 2. Proven-unsent pre-cancelled bulk copy keeps MARS alive with zero
        // wire packets and zero spurious ATTENTION, on both primary and lease.
        for leased in [false, true] {
            let (mut client, mars, peer, _reply, preamble_count, data_count, _select_count) =
                make_bulk_server(BulkReply::Ok);
            let cancel = CancelHandle::new();
            cancel.cancel();

            let err = if leased {
                let mut lease = client
                    .mars_handle()
                    .unwrap()
                    .acquire_session(false, None, None)
                    .await
                    .unwrap();
                let r = lease
                    .execute_bulk_load_streaming_zerocopy(
                        "dbo.t".to_string(),
                        int_meta(),
                        crate::connection::bulk_copy::BulkCopyOptions::default(),
                        None,
                        None,
                        Some(&cancel),
                        [OneIntRow(1)].into_iter(),
                        &[],
                    )
                    .await
                    .unwrap_err();
                lease.release();
                r
            } else {
                client
                    .execute_bulk_load_streaming_zerocopy(
                        "dbo.t".to_string(),
                        int_meta(),
                        crate::connection::bulk_copy::BulkCopyOptions::default(),
                        None,
                        None,
                        Some(&cancel),
                        [OneIntRow(1)].into_iter(),
                        &[],
                    )
                    .await
                    .unwrap_err()
            };
            assert!(
                matches!(err, Error::OperationCancelledError(_)),
                "leased={leased}: {err:?}"
            );
            assert_eq!(preamble_count.load(Ordering::SeqCst), 0);
            assert_eq!(data_count.load(Ordering::SeqCst), 0);
            assert!(!mars.is_dead() && !client.is_connection_dead());

            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            client.close_query().await.unwrap();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 3. Confirmed SqlServerError rejection of INSERT BULK clears
        // awaiting_bulk_load and keeps MARS alive on both primary and lease.
        for leased in [false, true] {
            let (mut client, mars, peer, reply, preamble_count, data_count, _select_count) =
                make_bulk_server(BulkReply::ConfirmedSqlError);

            let err = if leased {
                let mut lease = client
                    .mars_handle()
                    .unwrap()
                    .acquire_session(false, None, None)
                    .await
                    .unwrap();
                let r = BulkCopy::new(&mut lease, "dbo.t")
                    .with_destination_metadata_for_test(int_meta())
                    .write_to_server_zerocopy([OneIntRow(1)])
                    .await
                    .unwrap_err();
                assert!(!lease.is_connection_dead());
                assert!(
                    !lease.transport.as_network().unwrap().awaiting_bulk_load(),
                    "confirmed SQL rejection must clear awaiting_bulk_load"
                );
                assert_eq!(
                    lease.transport.as_network().unwrap().smp_settlement(),
                    SmpSettlement::Clean,
                    "confirmed SQL rejection must leave session settlement Clean without ATTENTION"
                );
                // Lease remains cleanly reusable after confirmed SQL rejection.
                lease.execute("SELECT 1".to_string(), ()).await.unwrap();
                lease.close_query().await.unwrap();
                lease.release();
                r
            } else {
                BulkCopy::new(&mut client, "dbo.t")
                    .with_destination_metadata_for_test(int_meta())
                    .write_to_server_zerocopy([OneIntRow(1)])
                    .await
                    .unwrap_err()
            };
            assert!(
                matches!(err, Error::SqlServerError { .. }),
                "leased={leased}: expected SqlServerError, got {err:?}"
            );
            assert_eq!(preamble_count.load(Ordering::SeqCst), 1);
            assert_eq!(data_count.load(Ordering::SeqCst), 0);
            assert!(!mars.is_dead() && !client.is_connection_dead());

            // Subsequent bulk copy succeeds cleanly on the same connection.
            *reply.lock().unwrap() = BulkReply::Ok;
            let res = BulkCopy::new(&mut client, "dbo.t")
                .with_destination_metadata_for_test(int_meta())
                .write_to_server_zerocopy([OneIntRow(42)])
                .await
                .unwrap();
            assert_eq!(res.rows_affected, 1);
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 4. DONE_ATTN-settled timeout on INSERT BULK preamble keeps MARS alive.
        {
            let (mut client, mars, peer, _reply, preamble_count, data_count, _select_count) =
                make_bulk_server(BulkReply::HoldForAttention);
            let err = BulkCopy::new(&mut client, "dbo.t")
                .timeout(Duration::from_secs(1))
                .with_destination_metadata_for_test(int_meta())
                .write_to_server_zerocopy([OneIntRow(1)])
                .await
                .unwrap_err();
            assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");
            assert_eq!(preamble_count.load(Ordering::SeqCst), 1);
            assert_eq!(data_count.load(Ordering::SeqCst), 0);
            assert!(
                !mars.is_dead() && !client.is_connection_dead(),
                "DONE_ATTN-settled INSERT BULK preamble timeout must keep MARS alive"
            );
            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            client.close_query().await.unwrap();
            client.close_connection().await.unwrap();
            peer.abort();
        }

        // 5. STEP 5 consume_done_token ambiguous parse failure (ORDER + DONE
        // after BulkLoad data) retires the desynchronized primary / leased
        // transport instead of leaving unread tokens on a live session.
        for leased in [false, true] {
            let (mut client, mars, peer, _reply, preamble_count, data_count, select_count) =
                make_bulk_server(BulkReply::Step5UnexpectedOrderThenDone);
            if leased {
                let mut lease = client
                    .mars_handle()
                    .unwrap()
                    .acquire_session(false, None, None)
                    .await
                    .unwrap();
                let err = BulkCopy::new(&mut lease, "dbo.t")
                    .with_destination_metadata_for_test(int_meta())
                    .write_to_server_zerocopy([OneIntRow(1)])
                    .await
                    .unwrap_err();
                assert!(matches!(err, Error::UsageError(_)), "{err:?}");
                assert_eq!(preamble_count.load(Ordering::SeqCst), 1);
                assert_eq!(data_count.load(Ordering::SeqCst), 1);
                assert!(
                    lease.is_connection_dead(),
                    "STEP 5 ambiguous parse failure must mark leased child transport dead"
                );
                let follow_up = lease.execute("SELECT 1".to_string(), ()).await;
                assert!(
                    matches!(follow_up, Err(Error::ConnectionClosed(_))),
                    "follow-up on desynced lease must fail with ConnectionClosed, got {follow_up:?}"
                );
                assert_eq!(select_count.load(Ordering::SeqCst), 0);
                drop(lease);
            } else {
                let err = BulkCopy::new(&mut client, "dbo.t")
                    .with_destination_metadata_for_test(int_meta())
                    .write_to_server_zerocopy([OneIntRow(1)])
                    .await
                    .unwrap_err();
                assert!(matches!(err, Error::UsageError(_)), "{err:?}");
                assert_eq!(preamble_count.load(Ordering::SeqCst), 1);
                assert_eq!(data_count.load(Ordering::SeqCst), 1);
                assert!(
                    mars.is_dead() && client.is_connection_dead(),
                    "STEP 5 ambiguous parse failure on primary must retire MARS"
                );
            }
            peer.abort();
        }

        // 6a. Dropping BulkCopy after INSERT BULK EOM commits and its DONE
        // reply is read (smp_response_owed == false) but before any BulkLoad
        // packet is flushed MUST still settle with ATTENTION (proving
        // `set_pending_bulk_load_preamble(true)` armed `awaiting_bulk_load` at
        // wire commit rather than leaving the session Clean).
        {
            use crate::connection::transport::any_transport::AnyTransport;
            use crate::connection::transport::network_transport::NetworkTransport;
            use crate::connection::transport::smp::header::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            struct HangingRow(Arc<tokio::sync::Notify>);
            #[async_trait::async_trait]
            impl BulkLoadRow for HangingRow {
                async fn write_to_packet(
                    &self,
                    _writer: &mut StreamingBulkLoadWriter<'_>,
                    _column_index: &mut usize,
                ) -> TdsResult<()> {
                    self.0.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            }

            let (client_stream, server) = duplex(256 * 1024);
            let (mut server_read, mut server_write) = tokio::io::split(server);
            let template = test_template();
            let ns = create_test_negotiated_settings_internal();
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(mux, template.clone(), &ns, RecoveryContext::new());
            let mut client = TdsClient::new_mars_primary_for_test(
                AnyTransport::network(NetworkTransport::from_smp_template_parked(&template)),
                ns,
                Arc::clone(&mars),
            );
            let attn_count = Arc::new(AtomicUsize::new(0));
            let attn_cap = Arc::clone(&attn_count);
            let send_fin_on_malformed = Arc::new(AtomicBool::new(false));
            let fin_cap = Arc::clone(&send_fin_on_malformed);
            let peer = tokio::spawn(async move {
                let mut server_seq: HashMap<u16, u32> = HashMap::new();
                let mut hdr_buf = [0u8; SMP_HEADER_SIZE];
                while server_read.read_exact(&mut hdr_buf).await.is_ok() {
                    let hdr = SmpHeader::decode(&hdr_buf).unwrap();
                    let payload_len = (hdr.length as usize).saturating_sub(SMP_HEADER_SIZE);
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 && server_read.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    match hdr.flags {
                        SmpFlags::Syn => {
                            server_seq.insert(hdr.sid, 0);
                            let mut ack = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::ack(hdr.sid, 0, 16).encode(&mut ack);
                            if server_write.write_all(&ack).await.is_err() {
                                break;
                            }
                        }
                        SmpFlags::Fin => {
                            let sseq = server_seq.remove(&hdr.sid).unwrap_or(0);
                            let mut fin = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::fin(hdr.sid, sseq, hdr.seqnum + 16).encode(&mut fin);
                            if server_write.write_all(&fin).await.is_err() {
                                break;
                            }
                        }
                        SmpFlags::Ack => {}
                        SmpFlags::Data => {
                            if payload.len() < 8 {
                                continue;
                            }
                            let pkt_type = payload[0];
                            let sseq = server_seq.entry(hdr.sid).or_insert(0);
                            *sseq = sseq.wrapping_add(1);
                            let (tokens, send_fin) = if pkt_type == 0x06 {
                                attn_cap.fetch_add(1, Ordering::SeqCst);
                                (tds_done_token(0x0020, 0).to_vec(), false)
                            } else if fin_cap.load(Ordering::SeqCst) {
                                let mut t = vec![0xA9, 0x00, 0x00];
                                t.extend_from_slice(&tds_done_token(0x0000, 0));
                                (t, true)
                            } else {
                                (tds_done_token(0x0000, 0).to_vec(), false)
                            };
                            let tds = tds_tabular_packet(&tokens);
                            let mut shdr = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::data(hdr.sid, tds.len(), *sseq, hdr.seqnum + 16)
                                .unwrap()
                                .encode(&mut shdr);
                            if server_write.write_all(&shdr).await.is_err()
                                || server_write.write_all(&tds).await.is_err()
                            {
                                break;
                            }
                            if send_fin {
                                let mut fin = [0u8; SMP_HEADER_SIZE];
                                SmpHeader::fin(hdr.sid, *sseq, hdr.seqnum + 16).encode(&mut fin);
                                if server_write.write_all(&fin).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            let entered_step3 = Arc::new(tokio::sync::Notify::new());
            let entered_cap = Arc::clone(&entered_step3);
            {
                let mut bulk = BulkCopy::new(&mut client, "dbo.t")
                    .with_destination_metadata_for_test(int_meta());
                let fut = bulk.write_to_server_zerocopy([HangingRow(entered_cap)]);
                tokio::pin!(fut);
                tokio::select! {
                    _ = &mut fut => panic!("HangingRow must not complete"),
                    _ = entered_step3.notified() => {}
                }
                // Drop `fut` after INSERT BULK DONE was read (smp_response_owed == false)
                // and before any BulkLoad packet was flushed.
            }
            tokio::time::timeout(
                Duration::from_secs(2),
                client.wait_for_mars_idle(None, None),
            )
            .await
            .expect("settlement must complete")
            .unwrap();
            assert_eq!(
                attn_count.load(Ordering::SeqCst),
                1,
                "dropping BulkCopy after preamble DONE must settle with ATTENTION, not Clean"
            );
            assert!(!mars.is_dead() && !client.is_connection_dead());

            // 6b. Malformed INSERT BULK preamble followed immediately by server
            // FIN (SmpSessionState::FinReceived) STILL retires MARS synchronously
            // via `mars.mark_unrecoverable()` even though `retire_if_request_may_be_active`
            // only runs for `SmpSessionState::Established`.
            send_fin_on_malformed.store(true, Ordering::SeqCst);
            let err = BulkCopy::new(&mut client, "dbo.t")
                .with_destination_metadata_for_test(int_meta())
                .write_to_server_zerocopy([OneIntRow(1)])
                .await
                .unwrap_err();
            assert!(matches!(err, Error::UsageError(_)), "{err:?}");
            assert!(
                mars.is_dead() && client.is_connection_dead(),
                "malformed INSERT BULK preamble followed by server FIN must still retire MARS"
            );
            peer.abort();
        }
    }

    /// `prepare_for_mars_cache` drops the prior query's column metadata while
    /// preserving the `Box<RowPauseState>` allocation, shrinks oversized buffers
    /// (> 16), and keeps small `count_map` capacity (<= 16).
    #[tokio::test]
    async fn prepare_for_mars_cache_releases_row_pause_metadata_and_caps_buffers() {
        let (client_stream, _server_stream) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let handle = MarsHandle::new(Arc::clone(&mars));

        let meta = Arc::new(crate::token::tokens::ColMetadataToken::default());
        let weak_meta = Arc::downgrade(&meta);
        let box_ptr = {
            let mut lease = handle.try_acquire_session_now().unwrap().unwrap();
            let ptr = lease.install_spare_row_pause_for_test(meta);
            lease.push_dml_counts_for_test(32);
            lease.insert_prepared_handles_for_test(32);
            lease.insert_count_map_for_test();
            assert!(lease.dml_counts_capacity_for_test() >= 32);
            assert!(lease.prepared_handles_capacity_for_test() >= 32);
            let (len, cap) = lease.count_map_stats_for_test();
            assert_eq!(len, 1);
            assert!(cap > 0 && cap <= 16);
            lease.release();
            ptr
        };

        assert!(
            weak_meta.upgrade().is_none(),
            "cached client must release prior query's ColMetadataToken"
        );

        let lease = handle.try_acquire_session_now().unwrap().unwrap();
        assert_eq!(lease.spare_row_pause_ptr_for_test(), Some(box_ptr));
        assert_eq!(lease.dml_counts_capacity_for_test(), 0);
        assert_eq!(lease.prepared_handles_capacity_for_test(), 0);
        let (len, cap) = lease.count_map_stats_for_test();
        assert_eq!(len, 0);
        assert!(cap > 0, "small count_map allocation should be retained");
        lease.release();
    }
}
