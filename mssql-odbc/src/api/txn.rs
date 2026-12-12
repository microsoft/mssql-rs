// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Connection-scoped transaction plumbing shared by `SQLEndTran`,
//! `SQLSetConnectAttr`, `SQLDisconnect`, and the execution path.
//!
//! The driver follows msodbcsql's Yukon+ (SQL Server 2005 and later) model: all
//! transaction control travels as TDS transaction-manager requests rather than
//! `SET IMPLICIT_TRANSACTIONS` batches (`sqlcconn.cpp:3692`). Isolation level is
//! the exception — msodbcsql sends it as a `SET TRANSACTION ISOLATION LEVEL`
//! batch (`sqlcmisc.cpp:1760`), so the transaction-manager request carries
//! `NoChange` and inherits the session setting.

use std::time::{Duration, Instant};

use mssql_tds::connection::tds_client::{ExecuteOptions, TdsClient};
use mssql_tds::core::CancelHandle;
use mssql_tds::error::{Error as TdsError, TimeoutErrorType};
use mssql_tds::message::transaction_management::{CreateTxnParams, TransactionIsolationLevel};
use tracing::{debug, error};

use super::close_cursor::{Sweep, close_cursor_for_connection_op};
use super::exec_common::deduct_query_timeout;
use super::odbc_types::{
    SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_ERROR, SQL_RESET_CONNECTION_YES, SQL_SUCCESS,
    SQL_SUCCESS_WITH_INFO, SQL_TXN_READ_COMMITTED, SQL_TXN_READ_UNCOMMITTED,
    SQL_TXN_REPEATABLE_READ, SQL_TXN_SERIALIZABLE, SQL_TXN_SS_SNAPSHOT, SqlReturn,
};
use super::sqlstate::{
    ERR_ATTRIBUTE_CANNOT_BE_SET_NOW, ERR_CONNECTION_DOES_NOT_EXIST, ERR_INVALID_ATTRIBUTE_VALUE,
    ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED, SQLSTATE_08S01, SQLSTATE_01000, SQLSTATE_08001,
    SQLSTATE_08007, SQLSTATE_HY000, WARN_TRANSACTION_COMMITTED, claim_error_diag, post_diag,
    post_tds_error,
};
use crate::error::{HasDiagnostics, free_errors, post_sql_error};
use crate::handles::DbcHandle;
use crate::handles::dbc::{ConnectionState, DbcState};
use crate::handles::wire::{ClaimError, ClaimPolicy, LeaseReturn, WireLease, WireOwner};
use crate::handles::{StmtHandle, handle_from_raw, process_is_shutting_down};

/// Maps an ODBC `SQL_TXN_*` bit to the T-SQL clause msodbcsql emits for it
/// (`sqlcstr.cpp:56-60`). `None` for any value outside the accepted set, which
/// the caller reports as `HYC00`.
pub(super) fn txn_isolation_to_tsql(level: u32) -> Option<&'static str> {
    match level {
        SQL_TXN_READ_UNCOMMITTED => Some("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED"),
        SQL_TXN_READ_COMMITTED => Some("SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        SQL_TXN_REPEATABLE_READ => Some("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"),
        SQL_TXN_SERIALIZABLE => Some("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
        SQL_TXN_SS_SNAPSHOT => Some("SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        _ => None,
    }
}

/// Reports a cursor that could not be closed ahead of a connection-scoped
/// transaction operation. The per-statement diagnostic already went to its own
/// STMT handle, which the application is not looking at here, so restate it on
/// the DBC.
fn fail_cursor_close(dbc: &DbcHandle, op: &str) -> SqlReturn {
    error!("{op}: could not close open cursors");
    let Ok(mut state) = dbc.inner.lock() else {
        return SQL_ERROR;
    };
    post_sql_error(
        &mut state,
        SQLSTATE_HY000,
        0,
        "An open cursor on this connection could not be closed, so the \
         transaction request could not be sent.",
    );
    SQL_ERROR
}

/// Whether a connection-scoped operation under MARS may share the connection
/// with concurrent statements or needs an exclusive admission fence.
#[derive(Clone, Copy)]
enum ConnectionLeaseAccess {
    /// Shares the MARS connection with concurrent statements and metadata
    /// lookups (catalog changes, metadata queries, autocommit isolation sets).
    Shared,
    /// Excludes all statement and other connection leases until restored.
    /// Used by transaction-mode and transaction-ending operations whose
    /// work-state decisions and `DbcState` publications must not race with
    /// statement execution.
    Exclusive,
}

enum PreClaimOutcome<T> {
    Continue(T),
    Return(SqlReturn),
}

/// Claims the connection's TDS client for a shared connection-scoped operation
/// that no statement owns (catalog change, metadata query, autocommit isolation
/// change).
///
/// Requires an idle wire on non-MARS; under MARS shares the connection with
/// concurrent statements. Returns `Err` with the diagnostic already posted to
/// the DBC.
///
/// Waiting for a MARS session counts against `SQL_ATTR_CONNECTION_TIMEOUT`
/// together with the request it precedes, as a statement's wait counts against
/// its query timeout in [`claim_connection`](super::exec_common::claim_connection):
/// the returned [`ConnectionClaim`] charges it to the operation's first request.
pub(super) fn claim_dbc_client(
    dbc: &DbcHandle,
    op: &str,
) -> Result<(WireLease, ConnectionClaim), SqlReturn> {
    claim_dbc_client_inner(
        dbc,
        op,
        ConnectionLeaseAccess::Shared,
        ConnectionClaim::start(),
        |_| PreClaimOutcome::Continue(()),
    )
    .map(|(lease, claim, ())| (lease, claim))
}

/// Claims the connection's TDS client exclusively (even under MARS) and runs
/// `check_and_snapshot` under the exact same DBC lock that installs the fence,
/// so the caller's work-state snapshot is atomic with excluding statements.
fn claim_dbc_client_exclusive<T>(
    dbc: &DbcHandle,
    op: &str,
    check_and_snapshot: impl FnMut(&mut DbcState) -> PreClaimOutcome<T>,
) -> Result<(WireLease, ConnectionClaim, T), SqlReturn> {
    claim_dbc_client_exclusive_with_claim(dbc, op, ConnectionClaim::start(), check_and_snapshot)
}

fn claim_dbc_client_exclusive_with_claim<T>(
    dbc: &DbcHandle,
    op: &str,
    claim: ConnectionClaim,
    check_and_snapshot: impl FnMut(&mut DbcState) -> PreClaimOutcome<T>,
) -> Result<(WireLease, ConnectionClaim, T), SqlReturn> {
    claim_dbc_client_inner(
        dbc,
        op,
        ConnectionLeaseAccess::Exclusive,
        claim,
        check_and_snapshot,
    )
}

fn claim_dbc_client_inner<T>(
    dbc: &DbcHandle,
    op: &str,
    access: ConnectionLeaseAccess,
    claim: ConnectionClaim,
    mut check_and_snapshot: impl FnMut(&mut DbcState) -> PreClaimOutcome<T>,
) -> Result<(WireLease, ConnectionClaim, T), SqlReturn> {
    let Ok(mut state) = dbc.inner.lock() else {
        error!("{op}: dbc mutex poisoned");
        return Err(SQL_ERROR);
    };
    if state.connection_state != ConnectionState::Connected {
        error!("{op}: DBC is not connected");
        post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
        return Err(SQL_ERROR);
    }
    let snapshot = match check_and_snapshot(&mut state) {
        PreClaimOutcome::Continue(snapshot) => snapshot,
        PreClaimOutcome::Return(rc) => return Err(rc),
    };
    let attempt = match access {
        ConnectionLeaseAccess::Shared => state
            .wire
            .claim(WireOwner::Connection, ClaimPolicy::IdleOnly),
        ConnectionLeaseAccess::Exclusive => state.wire.claim_exclusive_connection(),
    };
    match attempt {
        Ok(lease) => Ok((lease, claim, snapshot)),
        Err(ClaimError::NeedsAsyncMars) => {
            let Some(mars_handle) = state.wire.mars_handle() else {
                post_diag(&mut state, claim_error_diag(ClaimError::NoClient));
                return Err(SQL_ERROR);
            };
            drop(state);
            let admitted = match claim.remaining(dbc) {
                Ok(budget) => {
                    dbc.runtime
                        .block_on(mars_handle.acquire_session(true, Some(budget), None))
                }
                Err(expired) => Err(expired),
            };
            let session = match admitted {
                Ok(session) => session,
                Err(error) => {
                    error!(%error, "{op}: async MARS session acquisition failed");
                    if let Ok(mut state) = dbc.inner.lock() {
                        post_tds_error(&mut state, &error, SQLSTATE_08S01);
                    }
                    return Err(SQL_ERROR);
                }
            };
            let Ok(mut state) = dbc.inner.lock() else {
                error!("{op}: dbc mutex poisoned after MARS acquire");
                return Err(SQL_ERROR);
            };
            let registered = match access {
                ConnectionLeaseAccess::Shared => state
                    .wire
                    .register_async_mars_lease(WireOwner::Connection, session),
                ConnectionLeaseAccess::Exclusive => {
                    state.wire.register_async_mars_lease_exclusive(session)
                }
            };
            match registered {
                Ok(lease) => match check_and_snapshot(&mut state) {
                    PreClaimOutcome::Continue(snapshot) => Ok((lease, claim, snapshot)),
                    PreClaimOutcome::Return(rc) => {
                        let _ = dbc.restore_lease(&mut state, lease, LeaseReturn::Release);
                        Err(rc)
                    }
                },
                Err(claim_error) => {
                    error!(?claim_error, "{op}: MARS lease registration failed");
                    post_diag(&mut state, claim_error_diag(claim_error));
                    Err(SQL_ERROR)
                }
            }
        }
        Err(claim_error) => {
            error!(?claim_error, "{op}: connection is not available");
            post_diag(&mut state, claim_error_diag(claim_error));
            Err(SQL_ERROR)
        }
    }
}

pub(super) fn claim_dbc_client_for_reset(
    dbc: &DbcHandle,
    op: &str,
) -> Result<WireLease, SqlReturn> {
    let Ok(mut state) = dbc.inner.lock() else {
        error!("{op}: dbc mutex poisoned");
        return Err(SQL_ERROR);
    };
    if state.connection_state != ConnectionState::Connected {
        error!("{op}: DBC is not connected");
        post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
        return Err(SQL_ERROR);
    }
    // `claim_for_reset` takes the primary client out of the DBC, so
    // `SQL_COLLATION_SEQ` answers from these fields until the reset returns it.
    let cache = state
        .wire
        .client()
        .map(super::get_info::collation_cache_inputs);
    match state.wire.claim_for_reset() {
        Ok(lease) => {
            if let Some((code_page, char_set)) = cache {
                state.last_collation_code_page = code_page;
                state.last_char_set = char_set;
            }
            Ok(lease)
        }
        Err(claim_error) => {
            error!(?claim_error, "{op}: connection is not available for reset");
            post_diag(&mut state, claim_error_diag(claim_error));
            Err(SQL_ERROR)
        }
    }
}

/// Claims the connection's TDS client for an **internal** connection-scoped
/// query, without posting any diagnostic.
///
/// Unlike [`claim_dbc_client`], a refusal here is not an application-visible
/// error: the caller must fall back to whatever it already knows. That mirrors
/// msodbcsql's `RefreshShilohUDTCache` (`sqlccmd.cpp:10337`), which returns
/// `void` — when the connection is busy it spawns a second connection, and if
/// even that fails it simply leaves the cached value alone rather than failing
/// the `SQLGetInfo` that triggered it.
///
/// Returns `None` — with no side effects and no diagnostic — when the DBC is
/// not connected or the wire is reserved or checked out. On success the cached
/// `USER_NAME()` entry is returned **with** the lease, read under the same
/// lock: the caller uses it as the value to report if the lookup yields
/// nothing, and reading it separately would let a session change land in
/// between and attach one session's principal to another.
///
/// Under MARS a session that needs asynchronous admission (an environment
/// resync after an abandoned response, idle-session recovery, a reset in
/// flight) is waited for with the DBC lock released. That wait counts against
/// `budget`, the lookup's connection timeout (`0` is unlimited), and the budget
/// left for the lookup itself is the last element returned.
pub(super) fn try_claim_idle_dbc_client(
    dbc: &DbcHandle,
    budget: u32,
) -> Option<(WireLease, u64, String, u32)> {
    claim_idle_dbc_client(dbc, budget).ok()
}

/// Why [`claim_idle_dbc_client`] returned no lease.
pub(super) enum IdleClaimFailure {
    /// Not connected, or the wire is reserved or checked out: contention, not
    /// an error.
    Unavailable,
    /// Asynchronous MARS admission failed or exhausted `budget`. Callers that
    /// report a failure surface this instead of calling it contention.
    Admission(TdsError),
}

/// [`try_claim_idle_dbc_client`] that keeps the cause of a refusal.
pub(super) fn claim_idle_dbc_client(
    dbc: &DbcHandle,
    budget: u32,
) -> Result<(WireLease, u64, String, u32), IdleClaimFailure> {
    use IdleClaimFailure::{Admission, Unavailable};

    let started = Instant::now();
    let mut state = dbc.inner.lock().map_err(|_| Unavailable)?;
    if state.connection_state != ConnectionState::Connected {
        return Err(Unavailable);
    }
    let generation = state.session_generation;
    // Snapshot the collation before the client leaves the DBC, exactly as
    // `claim_connection` does: `SQL_COLLATION_SEQ` reads the live client when it
    // is present and these fields when it is not, so a concurrent read during
    // the lookup would otherwise report the empty string for a connection that
    // answers normally on either side of it.
    let cache = state
        .wire
        .client()
        .map(super::get_info::collation_cache_inputs);
    let lease = match state
        .wire
        .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
    {
        Ok(lease) => lease,
        Err(ClaimError::NeedsAsyncMars) => {
            let mars_handle = state.wire.mars_handle().ok_or(Unavailable)?;
            drop(state);
            let remaining = deduct_query_timeout(budget, started.elapsed())
                .map_err(|()| Admission(lookup_timeout_expired()))?;
            let session = dbc
                .runtime
                .block_on(mars_handle.acquire_session(true, Some(remaining), None))
                .inspect_err(|error| debug!(%error, "internal lookup: MARS admission failed"))
                .map_err(Admission)?;
            state = dbc.inner.lock().map_err(|_| Unavailable)?;
            // A disconnect and reconnect can land while the lock is released;
            // the session then belongs to a connection nobody is asking about.
            if state.session_generation != generation
                || state.connection_state != ConnectionState::Connected
            {
                return Err(Unavailable);
            }
            state
                .wire
                .register_async_mars_lease(WireOwner::Connection, session)
                .map_err(|_| Unavailable)?
        }
        Err(_) => return Err(Unavailable),
    };
    let Ok(remaining) = deduct_query_timeout(budget, started.elapsed()) else {
        let _ = dbc.restore_lease(&mut state, lease, LeaseReturn::Release);
        return Err(Admission(lookup_timeout_expired()));
    };
    if let Some((code_page, char_set)) = cache {
        state.last_collation_code_page = code_page;
        state.last_char_set = char_set;
    }
    let cached = state
        .database_user_name
        .as_ref()
        .map(|entry| entry.value.clone())
        .unwrap_or_default();
    Ok((lease, generation, cached, remaining))
}

fn lookup_timeout_expired() -> TdsError {
    TdsError::TimeoutError(TimeoutErrorType::String(
        "SQL_ATTR_CONNECTION_TIMEOUT expired before the lookup could be sent".to_string(),
    ))
}

/// Returns a lease claimed by [`claim_dbc_client`] or
/// [`try_claim_idle_dbc_client`]. `false` means the operation's session is gone
/// (see [`fail_lost_session`]).
#[must_use]
pub(super) fn release_dbc_client(dbc: &DbcHandle, client: WireLease) -> bool {
    dbc.return_lease(client, LeaseReturn::Release)
}

pub(super) fn release_dbc_client_and_publish<R>(
    dbc: &DbcHandle,
    client: WireLease,
    op: &str,
    publish: impl FnOnce(&mut DbcState) -> R,
) -> Result<R, SqlReturn> {
    let published = dbc
        .return_lease_and_publish(client, LeaseReturn::Release, publish)
        .ok_or_else(|| fail_lost_session(dbc, op));
    #[cfg(test)]
    test_hooks::after_connection_release();
    published
}

/// Fails a connection-scoped operation whose lease could not be returned. Its
/// outcome belonged to a session `SQLDisconnect` has since torn down, so none of
/// it is recorded: the attributes it would set outlive that session.
pub(super) fn fail_lost_session(dbc: &DbcHandle, op: &str) -> SqlReturn {
    error!("{op}: the session ended during the operation; its outcome is not recorded");
    if let Ok(mut state) = dbc.inner.lock() {
        post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
    }
    SQL_ERROR
}

struct ConnectionTimeout {
    seconds: u32,
    cancel: CancelHandle,
}

impl ConnectionTimeout {
    fn new(dbc: &DbcHandle) -> Result<Self, mssql_tds::error::Error> {
        Self::charged(dbc, Duration::ZERO)
    }

    /// [`Self::new`] less `waited`, in the whole seconds `deduct_query_timeout`
    /// counts; a timeout `waited` used up fails before anything is sent.
    fn charged(dbc: &DbcHandle, waited: Duration) -> Result<Self, mssql_tds::error::Error> {
        let Ok(_state) = dbc.inner.lock() else {
            error!("dbc mutex poisoned reading the connection timeout");
            return Err(mssql_tds::error::Error::ImplementationError(
                "connection state is poisoned".to_string(),
            ));
        };
        let seconds = deduct_query_timeout(dbc.connection_timeout(), waited)
            .map_err(|()| connection_timeout_expired())?;
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(dbc.cancel_timeout_secs());
        Ok(Self { seconds, cancel })
    }

    fn options(&self) -> ExecuteOptions<'_> {
        ExecuteOptions {
            timeout: Some(self.seconds),
            cancel: Some(&self.cancel),
            ..ExecuteOptions::default()
        }
    }
}

/// The clock of a connection-scoped operation's claim; see [`claim_dbc_client`].
pub(super) struct ConnectionClaim {
    started: Instant,
    charged: bool,
}

impl ConnectionClaim {
    fn start() -> Self {
        Self {
            started: Instant::now(),
            charged: false,
        }
    }

    /// What is left of `SQL_ATTR_CONNECTION_TIMEOUT` since the claim started,
    /// for a wait that is not a request of its own.
    fn remaining(&self, dbc: &DbcHandle) -> Result<u32, TdsError> {
        deduct_query_timeout(dbc.connection_timeout(), self.started.elapsed())
            .map_err(|()| connection_timeout_expired())
    }

    /// The timeout of the operation's next request. The first is charged the
    /// claim's wait for a MARS session; each later one gets the whole
    /// `SQL_ATTR_CONNECTION_TIMEOUT`, which msodbcsql applies per request.
    fn timeout(&mut self, dbc: &DbcHandle) -> Result<ConnectionTimeout, TdsError> {
        let waited = if std::mem::replace(&mut self.charged, true) {
            Duration::ZERO
        } else {
            self.started.elapsed()
        };
        ConnectionTimeout::charged(dbc, waited)
    }
}

fn connection_timeout_expired() -> TdsError {
    TdsError::TimeoutError(TimeoutErrorType::String(
        "SQL_ATTR_CONNECTION_TIMEOUT expired".to_string(),
    ))
}

/// Runs `sql` as a language batch on an already-claimed client, as the next
/// request of `claim`, and drains the response. Draining matters: the TDS layer
/// refuses a transaction-manager request while a batch is still open.
pub(super) fn exec_batch(
    dbc: &DbcHandle,
    client: &mut TdsClient,
    sql: &str,
    claim: &mut ConnectionClaim,
) -> Result<(), mssql_tds::error::Error> {
    let timeout = claim.timeout(dbc)?;
    dbc.runtime.block_on(async {
        client.execute(sql.to_string(), timeout.options()).await?;
        client.close_query().await
    })
}

/// Closes every open cursor on the connection, mirroring msodbcsql's
/// `SQLFreeStmt(SQL_CLOSE)` sweep in `CommitAbortTran` (`sqlctran.cpp:302-323`)
/// and honoring the `SQL_CB_CLOSE` this driver advertises.
///
/// Routes through [`close_cursor_for_connection_op`] rather than the public
/// `SQLFreeStmt(SQL_CLOSE)` purely to keep the sweep cheap — statements with no
/// open cursor cost a single lock. The observable effect is the same as
/// msodbcsql's, statement diagnostics included.
///
/// Returns `SQL_ERROR` if any cursor could not be closed. Callers must not
/// proceed in that case: a statement whose result stream did not drain leaves
/// the connection mid-batch, and the transaction-manager request that follows
/// would fail with a usage error.
#[must_use]
pub(super) fn close_all_cursors(dbc: &DbcHandle) -> SqlReturn {
    sweep_cursors(dbc, Sweep::Close, None)
}

/// Closes every statement's cursor under `sweep`; `spared` is passed to each
/// [`close_cursor_for_connection_op`].
fn sweep_cursors(dbc: &DbcHandle, sweep: Sweep, mut spared: Option<&mut Vec<u64>>) -> SqlReturn {
    let statements = match dbc.inner.lock() {
        Ok(state) => state.statements.clone(),
        Err(_) => {
            error!("close_all_cursors: dbc mutex poisoned");
            return SQL_ERROR;
        }
    };
    let mut worst = SQL_SUCCESS;
    for stmt_ptr in statements {
        // SAFETY: every pointer in `statements` came from
        // `handle_to_raw::<StmtHandle>` and is owned by this DBC.
        // A concurrent `SQLFreeHandle(SQL_HANDLE_STMT)` could still free it
        // between the clone above and this call — the same handle-lifetime gap
        // `SQLDisconnect` documents (see the TODO in `disconnect.rs`), which
        // refcounted handles will close for the whole driver at once.
        let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_ptr) };
        if close_cursor_for_connection_op(stmt, stmt_ptr, sweep, spared.as_deref_mut()) == SQL_ERROR
        {
            error!(?stmt_ptr, "close_all_cursors: could not close cursor");
            worst = SQL_ERROR;
        }
    }
    worst
}

/// Commits or rolls back the connection's transaction — the shared core of
/// `SQLEndTran` and the autocommit OFF→ON transition.
///
/// Reproduces `CommitAbortTran` (`sqlctran.cpp:276-375`): with no user
/// transaction started there is no transaction-manager request and the result is
/// a **silent success**, never a warning or error.
pub(super) fn end_transaction(dbc: &DbcHandle, commit: bool, op: &str) -> SqlReturn {
    let started = {
        let Ok(mut state) = dbc.inner.lock() else {
            error!("{op}: dbc mutex poisoned");
            return SQL_ERROR;
        };
        if state.connection_state != ConnectionState::Connected {
            error!("{op}: DBC is not connected");
            post_diag(&mut state, ERR_CONNECTION_DOES_NOT_EXIST);
            return SQL_ERROR;
        }
        state.local_tran_started
    };

    // The sweep runs on every successful `SQLEndTran`, including the
    // no-transaction no-op, because this driver advertises `SQL_CB_CLOSE`
    // unconditionally and the Driver Manager marks every statement on the
    // connection cursor-closed on the strength of that. The combination is
    // reachable in plain autocommit mode: nothing there ever sets
    // `local_tran_started`, and no other path sweeps, so a cursor left open
    // across `SQLEndTran` would keep the wire reserved behind the DM's back
    // and lock out every other statement on the connection.
    //
    // msodbcsql returns before its own sweep here (`sqlctran.cpp:293` precedes
    // `302-323`) and is wedged by the same sequence, but it advertises
    // `SQL_CB_PRESERVE`, so the DM never closes cursors on its behalf. Both
    // drivers are internally consistent; they just report different truths about
    // themselves.
    let sweep = if started {
        Sweep::EndTransaction
    } else {
        Sweep::Close
    };
    let mut spared = Vec::new();
    if sweep_cursors(dbc, sweep, Some(&mut spared)) == SQL_ERROR {
        return fail_cursor_close(dbc, op);
    }

    // msodbcsql `sqlctran.cpp:293`: nothing started, so no TM request.
    if !started {
        debug!("{op}: no transaction started — no server request needed");
        return SQL_SUCCESS;
    }

    #[cfg(test)]
    test_hooks::after_ending_sweep();
    let (mut client, mut claim, begin_next) = match claim_dbc_client_exclusive(dbc, op, |state| {
        if !state.local_tran_started {
            return PreClaimOutcome::Return(SQL_SUCCESS);
        }
        PreClaimOutcome::Continue(state.auto_begin_txn)
    }) {
        Ok(claimed) => claimed,
        Err(ret) => return ret,
    };

    // The server transaction can already be gone (XACT_ABORT, deadlock victim,
    // or a raw T-SQL ROLLBACK), in which case the flag is stale and the TM
    // request would fail. msodbcsql guards the same way via FIsLocalTranActive.
    //
    // With `SQL_COPT_SS_AUTOBEGINTXN` on, the same request begins the next
    // transaction (`sqlctran.cpp:345-351`). `local_tran_started` is still
    // cleared below: the new transaction holds no user work yet.
    let result = if client.has_active_transaction() {
        let begin = begin_next.then_some(CreateTxnParams {
            level: TransactionIsolationLevel::NoChange,
            name: None,
        });
        match claim.timeout(dbc) {
            Ok(timeout) => dbc.runtime.block_on(async {
                if commit {
                    client
                        .commit_transaction_with_options(None, begin, timeout.options())
                        .await
                } else {
                    client
                        .rollback_transaction_with_options(None, begin, timeout.options())
                        .await
                }
            }),
            Err(error) => Err(error),
        }
    } else {
        debug!("{op}: no server-side transaction active — clearing stale flag");
        Ok(())
    };
    #[cfg(test)]
    test_hooks::after_end_transaction_tm();
    end_transaction_for_work_since_sweep(dbc, op, &mut spared);

    release_dbc_client_and_publish(dbc, client, op, |state| {
        // Cleared unconditionally, matching msodbcsql's `Return:` label, so a failed
        // commit cannot strand the connection permanently un-disconnectable.
        state.local_tran_started = false;

        if let Err(e) = result {
            error!(%e, "{op}: transaction-manager request failed");
            // 08007 is ODBC's specific state for "connection failure during
            // transaction": the commit or rollback did not reach the server, so its
            // outcome is unknown to the application. Neither 08007 nor HY000 puts
            // the connection into the suspended state, so this is a strictly more
            // precise diagnostic, not a behavioural change.
            post_tds_error(state, &e, SQLSTATE_08007);
            return SQL_ERROR;
        }

        debug!(
            "{op}: transaction {} complete",
            if commit { "commit" } else { "rollback" }
        );
        SQL_SUCCESS
    })
    .unwrap_or_else(|ret| ret)
}

/// Synchronizes the statement's TEXTSIZE and manual transaction on the leased
/// connection, matching `CheckOptions` (msodbcsql `sqlccmd.cpp:10512-10656`).
/// Begins a transaction on an already-claimed client when the connection is in
/// manual-commit mode and the server has none active, then marks the connection
/// as holding user work. Called immediately before every statement execution;
/// on failure the caller unwinds through `fail_with_tds`.
///
/// Mirrors msodbcsql's `CheckOptions` (`sqlccmd.cpp:10572-10585`), including
/// its use of the statement's query timeout: `CheckOptions` passes
/// `GetQueryTimeOut(lpstmt)` to `ExecTMRImmediate` so this implicit begin
/// cannot outlast `SQL_ATTR_QUERY_TIMEOUT` any more than the statement it
/// precedes. `budget` is the original, undeducted `SQL_ATTR_QUERY_TIMEOUT`
/// (`0` means unlimited); `started` is the call's fixed start, taken before any
/// deferred unprepare. Each internal request is charged cumulatively from
/// `started`, so callers must not pre-deduct elapsed time. Running it
/// per statement — rather than only at the autocommit switch — is what
/// recovers from a transaction the server aborted or the application rolled
/// back with raw T-SQL.
///
/// The transaction-manager request carries `NoChange` so it inherits the
/// session isolation level already applied by `SET TRANSACTION ISOLATION LEVEL`.
///
/// The owning statement's cancellation handle also bounds startup and settlement;
/// standalone connection-scoped transaction operations do not use this helper.
///
/// With an unchanged TEXTSIZE, both steady states
/// (autocommit on, and manual-commit with a transaction already open and
/// recorded) cost exactly one lock and no network round trip. Under MARS a
/// TEXTSIZE whose SET overlapped another request is sent again by the next
/// statement (see below). The DBC lock is
/// never held across the `begin_transaction` await.
pub(super) fn apply_statement_options(
    dbc: &DbcHandle,
    stmt: &StmtHandle,
    client: &mut TdsClient,
    op: &str,
    budget: u32,
    started: std::time::Instant,
    cancel: &CancelHandle,
) -> Result<(), mssql_tds::error::Error> {
    enum TextsizePlan {
        CheckAfterBegin,
        Send {
            remaining: u32,
            textsize_generation: u64,
        },
    }

    let requested = stmt.max_length.load(std::sync::atomic::Ordering::Relaxed);
    // Charge each request from the start of the statement, including any deferred unprepare.
    let remaining = || {
        super::exec_common::deduct_query_timeout(budget, started.elapsed())
            .map_err(|()| super::exec_common::query_timeout_expired_error())
    };
    let (generation, textsize_plan) = {
        let Ok(mut state) = dbc.inner.lock() else {
            error!("{op}: dbc mutex poisoned reading autocommit");
            return Err(mssql_tds::error::Error::ImplementationError(
                "connection state is poisoned".to_string(),
            ));
        };
        let needs_begin =
            !(state.autocommit || state.local_tran_started && client.has_active_transaction());
        let plan = if needs_begin {
            TextsizePlan::CheckAfterBegin
        } else if state.applied_max_length == Some(requested) {
            return Ok(());
        } else {
            let rem = remaining()?;
            // Invalidate before sending so a concurrent MARS statement cannot
            // take the same-value shortcut while this SET is in flight or has
            // just copied the new TEXTSIZE back to the connection environment.
            state.applied_max_length = None;
            state.textsize_generation = state.textsize_generation.wrapping_add(1);
            TextsizePlan::Send {
                remaining: rem,
                textsize_generation: state.textsize_generation,
            }
        };
        (state.session_generation, plan)
    };
    let (remaining, textsize_generation) = match textsize_plan {
        TextsizePlan::CheckAfterBegin => {
            let Some(prepared) = begin_manual_transaction(
                dbc,
                client,
                op,
                remaining()?,
                cancel,
                generation,
                requested,
                remaining,
            )?
            else {
                return Ok(());
            };
            prepared
        }
        TextsizePlan::Send {
            remaining,
            textsize_generation,
        } => (remaining, textsize_generation),
    };

    // CheckOptions sends one language batch for all changed SET options, after
    // any separate transaction-manager BEGIN. TEXTSIZE is currently our only
    // wire SET here (MAX_ROWS is enforced at fetch). Append future SET options
    // to this batch rather than issuing more requests.
    let sql = if requested == 0 {
        String::from("SET TEXTSIZE -1")
    } else {
        format!("SET TEXTSIZE {requested}")
    };
    let result = dbc.runtime.block_on(async {
        client
            .execute(
                sql,
                ExecuteOptions::new().timeout_secs(remaining).cancel(cancel),
            )
            .await?;
        client.close_query().await
    });
    #[cfg(test)]
    test_hooks::before_textsize_publish();
    let mut state = dbc.inner.lock().map_err(|_| {
        mssql_tds::error::Error::ImplementationError("connection state is poisoned".to_owned())
    })?;
    if state.session_generation != generation
        || state.connection_state != ConnectionState::Connected
    {
        return Err(mssql_tds::error::Error::ConnectionClosed(
            "the session ended while setting TEXTSIZE".to_owned(),
        ));
    }
    // Under MARS a request that overlapped this SET copies its older TEXTSIZE
    // back when it ends, with no ENVCHANGE (spec-ambiguities.md, MS-TDS 2.2.7.9
    // under MARS). Sample `has_run_alone()` under this same DBC lock and
    // require `textsize_generation` unchanged so no statement that ran before
    // publication can have its invalidation clobbered (parity-deviations.md, 50).
    // A cancelled SET may already have been applied on the server.
    state.applied_max_length = (result.is_ok()
        && state.textsize_generation == textsize_generation
        && client.has_run_alone())
    .then_some(requested);
    result
}

#[allow(clippy::too_many_arguments)]
fn begin_manual_transaction(
    dbc: &DbcHandle,
    client: &mut TdsClient,
    op: &str,
    timeout_secs: u32,
    cancel: &CancelHandle,
    generation: u64,
    requested: usize,
    remaining: impl FnOnce() -> Result<u32, mssql_tds::error::Error>,
) -> Result<Option<(u32, u64)>, mssql_tds::error::Error> {
    let result = if client.has_active_transaction() {
        Ok(())
    } else {
        debug!("{op}: manual-commit mode with no active transaction — beginning one");
        // Re-checked under the transaction lock: under MARS another statement
        // may begin it first.
        dbc.runtime
            .block_on(
                client.begin_transaction_if_none(
                    TransactionIsolationLevel::NoChange,
                    None,
                    ExecuteOptions::new()
                        .timeout_secs(timeout_secs)
                        .cancel(cancel),
                ),
            )
            .map(|_| ())
    };

    // ATTENTION may arrive after BEGIN succeeded. Preserve the transaction
    // state observed during settlement even when the owning statement is cancelled.
    #[cfg(test)]
    test_hooks::after_begin_manual_transaction();
    let Ok(mut state) = dbc.inner.lock() else {
        error!("{op}: dbc mutex poisoned recording transaction state");
        return Err(mssql_tds::error::Error::ImplementationError(
            "connection state is poisoned".to_string(),
        ));
    };
    if state.connection_state != ConnectionState::Connected
        || state.session_generation != generation
    {
        return Err(mssql_tds::error::Error::ConnectionClosed(
            "the session ended while beginning a transaction".to_string(),
        ));
    }
    state.local_tran_started = client.has_active_transaction();
    result?;
    if state.applied_max_length == Some(requested) {
        return Ok(None);
    }
    let rem = remaining()?;
    state.applied_max_length = None;
    state.textsize_generation = state.textsize_generation.wrapping_add(1);
    Ok(Some((rem, state.textsize_generation)))
}

/// Applies `SQL_ATTR_AUTOCOMMIT`.
///
/// Mirrors msodbcsql's `SetCommitModeOption` (`sqlcconn.cpp:3596-3779`) on its
/// Yukon+ branch: the mode change is carried by transaction-manager requests,
/// never by `SET IMPLICIT_TRANSACTIONS`.
pub(super) fn set_autocommit(dbc: &DbcHandle, value: u64) -> SqlReturn {
    const OP: &str = "SQLSetConnectAttrW(SQL_ATTR_AUTOCOMMIT)";

    let enable = if value == u64::from(SQL_AUTOCOMMIT_ON) {
        true
    } else if value == u64::from(SQL_AUTOCOMMIT_OFF) {
        false
    } else {
        if let Ok(mut state) = dbc.inner.lock() {
            free_errors(&mut state);
            error!(value, "{OP}: invalid value");
            post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
        }
        return SQL_ERROR;
    };

    let connected = {
        let Ok(mut state) = dbc.inner.lock() else {
            error!("{OP}: dbc mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut state);
        // msodbcsql `sqlcmisc.cpp:1720`: re-setting the current mode is free.
        if state.autocommit == enable {
            debug!(enable, "{OP}: already in this mode");
            return SQL_SUCCESS;
        }
        // Before connect there is no session to change; the value is applied by
        // `apply_post_connect_txn_settings` once the login completes.
        if state.connection_state != ConnectionState::Connected {
            state.autocommit = enable;
            debug!(enable, "{OP}: stored for next connect");
            return SQL_SUCCESS;
        }
        true
    };
    debug_assert!(connected);

    if enable {
        switch_to_autocommit(dbc, OP)
    } else {
        switch_to_manual_commit(dbc, OP)
    }
}

/// Applies the reset performed while a pooled connection is acquired for reuse.
///
/// Mirrors msodbcsql's `SQL_COPT_SS_RESET_CONNECTION` handler
/// (`sqlcmisc.cpp:2373-2461`): reject any value but `SQL_RESET_CONNECTION_YES`
/// with HY024 (D7), roll back a live user transaction first (D4), then arm the
/// session reset. Pool checkout does not preserve transactions, so this never
/// uses RESETCONNECTIONSKIPTRAN.
///
/// A driver-begun transaction (autocommit switch or `SQLEndTran`) carries no
/// user work and is left for the reset to discard. msodbcsql rolls back any
/// active transaction here (`FIsLocalTranActive`, `sqlcmisc.cpp:2394`); the
/// difference is one round trip and is visible only in the server's session
/// views until the next request.
///
/// The reset is armed without I/O. RESETCONNECTION is a TDS packet-header bit
/// (MS-TDS 2.2.3.1.2), and the server resets the session before executing the
/// request that carries it.
///
/// Under MARS the engine arms the reset only on an idle connection. A statement
/// session dropped mid-response may still be settling in the background, so the
/// reset waits for it within `SQL_ATTR_CONNECTION_TIMEOUT`. A reset that cannot
/// be armed marks the connection dead and fails, so the pool discards it rather
/// than handing out a session that was never reset.
///
/// The two properties that would otherwise be lost to deferral are kept without
/// the round trip:
/// - **No stale client-side state.** `prepare_reset_connection` drops the
///   session-bound caches at arm time, so a borrower can never be served from a
///   prepared handle the reset is about to invalidate.
/// - **Fail at checkout.** `TdsClient` verifies the acknowledgement itself on
///   whichever request carries the bit: if that request's response lacks the
///   `ResetConnection` ENVCHANGE the client is marked dead and the request
///   fails. For `mssql-python` the carrier is the checkout
///   `SET TRANSACTION ISOLATION LEVEL READ COMMITTED` (D9/#343), so a failed
///   reset surfaces inside the pool's `reset()`; a consumer with a different
///   checkout sequence gets the same guarantee on whatever request it sends
///   first.
///
/// `server_isolation_unknown` is set here for a different reason: SQL Server's
/// reset does not restore the isolation level, so the driver's cached value can
/// no longer be trusted and the next `SQL_ATTR_TXN_ISOLATION` must not
/// short-circuit. It is set before the client is claimed so no concurrent
/// checkout can slip through against a stale cache.
///
/// This is *not* msodbcsql's behavior. msodbcsql arms the bit and then
/// immediately sends its own re-sync batch on the driver statement
/// (`sqlcmisc.cpp:2410-2446`), whose `BuildServerSideConnectOptions`
/// (`sqlcfunc.cpp:2007+`) re-emits `SET TRANSACTION ISOLATION LEVEL` and other
/// non-default session settings. It therefore pays a round trip here that this
/// driver does not, and it re-applies settings that this driver leaves to the
/// consumer's checkout SET. Today the only session setting emitted post-login is
/// the isolation level, so the two converge; as more are added (QUOTED_IDENTIFIER,
/// ANSI_NPW, CONCAT_NULL), `apply_post_connect_txn_settings` is the analogue that
/// would need to participate in the reset.
pub(super) fn reset_connection(dbc: &DbcHandle, value: u64) -> SqlReturn {
    const OP: &str = "SQLSetConnectAttrW(SQL_ATTR_RESET_CONNECTION)";

    {
        let Ok(mut state) = dbc.inner.lock() else {
            error!("{OP}: dbc mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut state);
        if value != u64::from(SQL_RESET_CONNECTION_YES) {
            error!(value, "{OP}: invalid value");
            post_diag(&mut state, ERR_INVALID_ATTRIBUTE_VALUE);
            return SQL_ERROR;
        }
    }

    // D4: read the transaction flag *before* claiming the client. Every other
    // claim site in this file does the same, and the ordering matters: if this
    // lock were taken after the claim and turned out to be poisoned, the early
    // return would drop the owned lease, leaving the wire checked out while
    // `connection_state` is still `Connected` — which the cached liveness read
    // interprets as "busy but healthy", so the pool would keep handing out a
    // connection that can never serve a request again.
    //
    // The isolation cache is invalidated in the same lock rather than after the
    // client is released: from the moment this connection is being recycled the
    // driver cannot vouch for the server's isolation level, and setting it here
    // leaves no window in which another thread's checkout SET could still
    // short-circuit. Arming may yet fail below, in which case the flag costs at
    // most one redundant SET on a connection the pool is about to discard.
    //
    // The cached database user goes with it, for the same reason and one more:
    // `release_dbc_client` below makes the client claimable again a few lines
    // before the post-arm block runs, so a clear deferred to there would leave a
    // window in which `SQL_USER_NAME` still answers from this borrower's
    // principal. Clearing here also covers the rollback-failure path, which
    // returns before that block is reached.
    let started = match dbc.inner.lock() {
        Ok(mut state) => {
            state.server_isolation_unknown = true;
            state.database_user_name = None;
            state.database_read_only = None;
            state.local_tran_started
        }
        Err(_) => {
            error!("{OP}: dbc mutex poisoned");
            return SQL_ERROR;
        }
    };

    // Sweep cursors before claiming, like every other connection-scoped
    // operation in this file. `claim_dbc_client` requires an idle connection,
    // and check-in with an undrained result set is ordinary: an application that
    // closes its connection without closing a cursor would otherwise make the
    // connection non-poolable, since the reset would fail and the pool would
    // discard a perfectly recyclable connection. msodbcsql reaches the same
    // outcome differently — it runs the reset on its own driver statement and
    // never contends with user cursors — but with a single `TdsClient` and no
    // MARS, sweeping is how this driver gets there.
    if close_all_cursors(dbc) == SQL_ERROR {
        return fail_cursor_close(dbc, OP);
    }

    // Claim the quiescent primary client: this rejects a busy connection (any
    // reserved or checked-out statement/MARS session) with ERR_CONNECTION_BUSY
    // and a disconnected DBC with ERR_CONNECTION_DOES_NOT_EXIST (08003, D7).
    let mut claim = ConnectionClaim::start();
    let mut client = match claim_dbc_client_for_reset(dbc, OP) {
        Ok(c) => c,
        Err(ret) => return ret,
    };

    // Close known user work before reuse instead of relying on the subsequent
    // reset to discard it. This also makes a rollback failure observable here,
    // so the pool discards the connection rather than reusing an uncertain
    // session. The ODBC flag can be stale, hence the descriptor guard.
    let rollback = if started && client.has_active_transaction() {
        debug!("{OP}: rolling back live local transaction before reset");
        match claim.timeout(dbc) {
            Ok(timeout) => dbc
                .runtime
                .block_on(client.rollback_transaction_with_options(None, None, timeout.options())),
            Err(error) => Err(error),
        }
    } else {
        Ok(())
    };
    let transaction_ended = rollback.is_ok();

    // Arm the reset. This costs no I/O: the bit rides the next request, and the
    // session-bound caches are dropped here so nothing stale can be used before
    // then. Under MARS the engine refuses to arm while anything else is active,
    // and the claim above has already excluded every statement and connection
    // lease, so all that can remain is a session settling in the background: a
    // dropped statement's (ATTENTION, then DONE_ATTN) or the rollback's own
    // response end. That settles on its own, so wait for it within what the
    // rollback left of the connection timeout rather than discarding the
    // connection; a fresh timeout would let the reset take twice as long.
    let result = rollback.and_then(|()| {
        if client.is_mars_enabled() {
            let remaining = claim.remaining(dbc)?;
            dbc.runtime
                .block_on(client.wait_for_mars_idle(Some(remaining), None))?;
            client.try_prepare_reset_connection(false)
        } else {
            client.prepare_reset_connection(false);
            Ok(())
        }
    });

    // A failed rollback or reset leaves the session in an unknown state; poison
    // the client so a subsequent SQL_ATTR_CONNECTION_DEAD read reports it dead
    // and the pool discards it, then restore it so SQLDisconnect can still tear
    // it down.
    if result.is_err() {
        client.mark_connection_dead();
    }
    release_dbc_client_and_publish(dbc, client, OP, |state| {
        if let Err(e) = result {
            // After a failed rollback the server may still hold the transaction,
            // so `local_tran_started` stays: claiming no transaction is open
            // would be a lie the next operation acts on. Once the rollback stage
            // passed, the transaction is known to have ended, and leaving the
            // flag would make SQLDisconnect refuse to tear down a dead connection.
            if transaction_ended {
                state.local_tran_started = false;
            }
            error!(%e, "{OP}: connection reset failed");
            post_tds_error(state, &e, SQLSTATE_08S01);
            return SQL_ERROR;
        }
        // The reset is armed; the server discards the transaction before it
        // processes the carrying request, so the driver's view catches up here.
        state.local_tran_started = false;
        state.applied_max_length = Some(0);
        state.textsize_generation = state.textsize_generation.wrapping_add(1);
        // The reset restores the login's defaults — security context included, so
        // an `EXECUTE AS` this borrower ran is undone — but the cached principal
        // would survive it. The catalog key cannot catch that: the reset returns
        // the session to the login's default database, which is usually the one
        // the entry was already keyed to, so the next borrower would get a cache
        // hit carrying the previous borrower's `USER_NAME()`. Re-asserted here with
        // the isolation flag; the clear that closes the window is the early one.
        state.database_user_name = None;
        state.database_read_only = None;
        // Re-assert the invalidation under the lock that records the completed arm,
        // and bump the generation. The early set above narrows the window before
        // arming; this pair is what makes the invalidation stick afterwards. A
        // checkout SET that claimed the client first and is clearing the flag around
        // now captured an older generation, so it will leave this newer invalidation
        // alone instead of short-circuiting the next checkout against a session this
        // reset just made unknown again.
        state.server_isolation_unknown = true;
        state.reset_generation = state.reset_generation.wrapping_add(1);
        debug!("{OP}: reset armed; it will be carried by the next request");
        SQL_SUCCESS
    })
    .unwrap_or_else(|ret| ret)
}

/// Manual-commit → autocommit. Any transaction holding user work is **committed**
/// with a `01000` warning; a driver-begun piggyback transaction is rolled back
/// silently (`sqlcconn.cpp:3692-3741`). The cursor sweep is `CommitAbortTran`'s,
/// so it ends a transaction exactly when user work started one.
fn switch_to_autocommit(dbc: &DbcHandle, op: &str) -> SqlReturn {
    // The sweep runs before the client is claimed, so another statement can
    // still add user work after this snapshot. The commit decision re-reads
    // the flag once the claim shuts that out, and work that ran after the
    // sweep is swept before the claim is released.
    let swept_as_ending = match dbc.inner.lock() {
        Ok(state) => state.local_tran_started,
        Err(_) => {
            error!("{op}: dbc mutex poisoned");
            return SQL_ERROR;
        }
    };
    #[cfg(test)]
    test_hooks::after_autocommit_snapshot();
    let mut spared = Vec::new();
    let sweep = if swept_as_ending {
        Sweep::EndTransaction
    } else {
        Sweep::Close
    };
    if sweep_cursors(dbc, sweep, Some(&mut spared)) == SQL_ERROR {
        return fail_cursor_close(dbc, op);
    }
    #[cfg(test)]
    test_hooks::after_ending_sweep();
    let (mut client, mut claim, had_user_txn) = match claim_dbc_client_exclusive(dbc, op, |state| {
        if state.autocommit {
            return PreClaimOutcome::Return(SQL_SUCCESS);
        }
        PreClaimOutcome::Continue(state.local_tran_started)
    }) {
        Ok(claimed) => claimed,
        Err(ret) => return ret,
    };
    #[cfg(test)]
    test_hooks::after_autocommit_decision();
    let result = if had_user_txn && client.has_active_transaction() {
        debug!("{op}: committing user transaction");
        match claim.timeout(dbc) {
            Ok(timeout) => dbc.runtime.block_on(client.commit_transaction_with_options(
                None,
                None,
                timeout.options(),
            )),
            Err(error) => Err(error),
        }
    } else if client.has_active_transaction() {
        debug!("{op}: rolling back driver-begun transaction");
        match claim.timeout(dbc) {
            Ok(timeout) => dbc
                .runtime
                .block_on(client.rollback_transaction_with_options(None, None, timeout.options())),
            Err(error) => Err(error),
        }
    } else {
        Ok(())
    };
    if had_user_txn {
        end_transaction_for_work_since_sweep(dbc, op, &mut spared);
    }
    release_dbc_client_and_publish(dbc, client, op, |state| {
        if had_user_txn {
            // A failed commit has an unknown server outcome, but retaining this
            // flag would make SQLDisconnect reject the connection with 25000.
            // Match end_transaction and msodbcsql's unconditional Return cleanup.
            state.local_tran_started = false;
        }
        if let Err(e) = result {
            if had_user_txn {
                error!(%e, "{op}: transaction-manager request failed");
                post_tds_error(state, &e, SQLSTATE_08007);
            } else {
                error!(%e, "{op}: rollback of driver-begun transaction failed");
                post_tds_error(state, &e, SQLSTATE_HY000);
            }
            return SQL_ERROR;
        }
        state.autocommit = true;
        state.local_tran_started = false;
        if had_user_txn {
            post_diag(state, WARN_TRANSACTION_COMMITTED);
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_SUCCESS
        }
    })
    .unwrap_or_else(|ret| ret)
}

/// Applies the transaction-ending sweep to what other statements ran between
/// the first sweep, which collected `spared`, and the client claim. Call
/// holding the client: that keeps new executes out and leaves every open
/// cursor with nothing to drain. A failure is logged rather than returned,
/// because the transaction has already ended.
fn end_transaction_for_work_since_sweep(dbc: &DbcHandle, op: &str, spared: &mut Vec<u64>) {
    if sweep_cursors(dbc, Sweep::EndTransactionForLateWork, Some(spared)) == SQL_ERROR {
        error!("{op}: ending the transaction for work since the sweep failed");
    }
}

#[cfg(test)]
pub(super) mod test_hooks {
    use std::cell::RefCell;
    use std::thread::LocalKey;

    type Hook = RefCell<Option<Box<dyn FnOnce()>>>;

    std::thread_local! {
        static AFTER_AUTOCOMMIT_SNAPSHOT: Hook = const { RefCell::new(None) };
        static AFTER_AUTOCOMMIT_DECISION: Hook = const { RefCell::new(None) };
        static AFTER_MANUAL_COMMIT_BEGIN: Hook = const { RefCell::new(None) };
        static AFTER_END_TRANSACTION_TM: Hook = const { RefCell::new(None) };
        static AFTER_ISOLATION_CLAIM: Hook = const { RefCell::new(None) };
        static AFTER_ENDING_SWEEP: Hook = const { RefCell::new(None) };
        static AFTER_CONNECTION_RELEASE: Hook = const { RefCell::new(None) };
        static AFTER_UNSENT_ARRAY_RELEASE: Hook = const { RefCell::new(None) };
        static AFTER_ISOLATION_BATCH: Hook = const { RefCell::new(None) };
        static BEFORE_TEXTSIZE_PUBLISH: Hook = const { RefCell::new(None) };
        static AFTER_BEGIN_MANUAL_TRANSACTION: Hook = const { RefCell::new(None) };
    }

    fn set(slot: &'static LocalKey<Hook>, hook: impl FnOnce() + 'static) {
        slot.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    fn run(slot: &'static LocalKey<Hook>) {
        if let Some(hook) = slot.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    /// Runs `hook` once, between `switch_to_autocommit`'s snapshot and its
    /// cursor sweep, on this thread.
    pub(in crate::api) fn set_after_autocommit_snapshot(hook: impl FnOnce() + 'static) {
        set(&AFTER_AUTOCOMMIT_SNAPSHOT, hook);
    }

    /// Runs `hook` once, right after `switch_to_autocommit` snapshots
    /// `had_user_txn` and before it sends `COMMIT`/`ROLLBACK`, on this thread.
    pub(super) fn set_after_autocommit_decision(hook: impl FnOnce() + 'static) {
        set(&AFTER_AUTOCOMMIT_DECISION, hook);
    }

    /// Runs `hook` once, after `switch_to_manual_commit`'s `BEGIN` and before
    /// it publishes `autocommit = false`, on this thread.
    pub(super) fn set_after_manual_commit_begin(hook: impl FnOnce() + 'static) {
        set(&AFTER_MANUAL_COMMIT_BEGIN, hook);
    }

    /// Runs `hook` once, after `end_transaction`'s `COMMIT`/`ROLLBACK` and
    /// before it publishes `local_tran_started = false`, on this thread.
    pub(super) fn set_after_end_transaction_tm(hook: impl FnOnce() + 'static) {
        set(&AFTER_END_TRANSACTION_TM, hook);
    }

    /// Runs `hook` once, after `set_txn_isolation` claims the client and before
    /// it rolls back an empty driver-begun transaction, on this thread.
    pub(super) fn set_after_isolation_claim(hook: impl FnOnce() + 'static) {
        set(&AFTER_ISOLATION_CLAIM, hook);
    }

    /// Runs `hook` once, between the cursor sweep of `switch_to_autocommit`, or
    /// of `end_transaction` with a transaction started, and its client claim,
    /// on this thread.
    pub(in crate::api) fn set_after_ending_sweep(hook: impl FnOnce() + 'static) {
        set(&AFTER_ENDING_SWEEP, hook);
    }

    /// Runs `hook` once, as soon as a connection-scoped operation releases the
    /// client and before it does anything else, on this thread.
    pub(in crate::api) fn set_after_connection_release(hook: impl FnOnce() + 'static) {
        set(&AFTER_CONNECTION_RELEASE, hook);
    }

    /// Runs `hook` once, after a parameter array that sent no set returns the
    /// client and before it restores the classification, on this thread.
    pub(in crate::api) fn set_after_unsent_array_release(hook: impl FnOnce() + 'static) {
        set(&AFTER_UNSENT_ARRAY_RELEASE, hook);
    }

    /// Runs `hook` once, between an isolation change's SET batch and its reopening
    /// of the driver's transaction, on this thread.
    pub(in crate::api) fn set_after_isolation_batch(hook: impl FnOnce() + 'static) {
        set(&AFTER_ISOLATION_BATCH, hook);
    }

    /// Runs `hook` once, right after `apply_statement_options`'s `SET TEXTSIZE`
    /// batch finishes on the wire and before it acquires the DBC lock to
    /// publish `applied_max_length`, on this thread.
    pub(super) fn set_before_textsize_publish(hook: impl FnOnce() + 'static) {
        set(&BEFORE_TEXTSIZE_PUBLISH, hook);
    }

    /// Runs `hook` once, after `begin_manual_transaction`'s `BEGIN` finishes
    /// and before it acquires the DBC lock, on this thread.
    pub(super) fn set_after_begin_manual_transaction(hook: impl FnOnce() + 'static) {
        set(&AFTER_BEGIN_MANUAL_TRANSACTION, hook);
    }

    pub(super) fn after_isolation_batch() {
        run(&AFTER_ISOLATION_BATCH);
    }

    pub(super) fn before_textsize_publish() {
        run(&BEFORE_TEXTSIZE_PUBLISH);
    }

    pub(super) fn after_begin_manual_transaction() {
        run(&AFTER_BEGIN_MANUAL_TRANSACTION);
    }

    pub(in crate::api) fn after_unsent_array_release() {
        run(&AFTER_UNSENT_ARRAY_RELEASE);
    }

    pub(super) fn after_autocommit_snapshot() {
        run(&AFTER_AUTOCOMMIT_SNAPSHOT);
    }

    pub(super) fn after_autocommit_decision() {
        run(&AFTER_AUTOCOMMIT_DECISION);
    }

    pub(super) fn after_manual_commit_begin() {
        run(&AFTER_MANUAL_COMMIT_BEGIN);
    }

    pub(super) fn after_end_transaction_tm() {
        run(&AFTER_END_TRANSACTION_TM);
    }

    pub(super) fn after_isolation_claim() {
        run(&AFTER_ISOLATION_CLAIM);
    }

    pub(super) fn after_ending_sweep() {
        run(&AFTER_ENDING_SWEEP);
    }

    pub(super) fn after_connection_release() {
        run(&AFTER_CONNECTION_RELEASE);
    }
}
/// Autocommit → manual-commit. Opens a transaction immediately so `@@TRANCOUNT`
/// reflects the new mode without waiting for a statement (`sqlcconn.cpp:3692`).
/// The transaction carries no user work yet, so `local_tran_started` stays false.
///
/// The eager begin is deliberate parity with msodbcsql rather than an
/// optimization, and it is not free: it costs a round trip at the switch and
/// leaves an empty transaction pinning the log and version store until the
/// application commits, rolls back, or disconnects. On a pooled connection that
/// can be the life of the pool entry. `set_txn_isolation` disposes of an open
/// transaction with `local_tran_started == false`; `end_transaction` and
/// disconnect leave it in place, as msodbcsql does.
fn switch_to_manual_commit(dbc: &DbcHandle, op: &str) -> SqlReturn {
    if close_all_cursors(dbc) == SQL_ERROR {
        return fail_cursor_close(dbc, op);
    }
    let (mut client, mut claim, ()) = match claim_dbc_client_exclusive(dbc, op, |state| {
        if !state.autocommit {
            return PreClaimOutcome::Return(SQL_SUCCESS);
        }
        PreClaimOutcome::Continue(())
    }) {
        Ok(claimed) => claimed,
        Err(ret) => return ret,
    };
    let result = if client.has_active_transaction() {
        Ok(())
    } else {
        // Re-checked under the transaction lock: under MARS another session may
        // begin the transaction first, as a concurrent switch can.
        let result = claim.timeout(dbc).and_then(|timeout| {
            dbc.runtime.block_on(client.begin_transaction_if_none(
                TransactionIsolationLevel::NoChange,
                None,
                timeout.options(),
            ))
        });
        // Undo a transaction this BEGIN opened before it failed (its ENVCHANGE
        // arrived before a timeout, say), so autocommit does not run inside it.
        // Without MARS it is rolled back. Under MARS a statement on another
        // session can run in it until a ROLLBACK reaches the server, which would
        // then silently undo that work, so the connection is retired at once.
        if result.is_err()
            && client.last_transaction_request_began()
            && !client.is_connection_dead()
        {
            if client.is_mars_enabled() {
                error!("{op}: a failed transaction begin left a MARS transaction; retiring");
                client.mark_connection_dead();
            } else if let Err(error) = claim.timeout(dbc).and_then(|timeout| {
                dbc.runtime
                    .block_on(client.rollback_transaction_with_options(
                        None,
                        None,
                        timeout.options(),
                    ))
            }) {
                error!(%error, "{op}: rollback after a failed transaction begin failed");
                client.mark_connection_dead();
            }
        }
        result.map(|_| ())
    };
    #[cfg(test)]
    test_hooks::after_manual_commit_begin();
    release_dbc_client_and_publish(dbc, client, op, |state| {
        if let Err(e) = result {
            error!(%e, "{op}: could not begin transaction");
            post_tds_error(state, &e, SQLSTATE_HY000);
            return SQL_ERROR;
        }
        state.autocommit = false;
        state.local_tran_started = false;
        SQL_SUCCESS
    })
    .unwrap_or_else(|ret| ret)
}

/// Applies `SQL_ATTR_TXN_ISOLATION` (msodbcsql `sqlcmisc.cpp:1754-1827`), and
/// its vendor spelling `SQL_COPT_SS_TXN_ISOLATION`.
/// Preserves application cursors and diagnostics; unread results make the
/// connection busy rather than being discarded.
pub(super) fn set_txn_isolation(dbc: &DbcHandle, value: u64) -> SqlReturn {
    const OP: &str = "SQLSetConnectAttrW(SQL_ATTR_TXN_ISOLATION)";

    let (level, tsql, autocommit, reset_generation) = {
        let Ok(mut state) = dbc.inner.lock() else {
            error!("{OP}: dbc mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut state);

        let Some((level, tsql)) = u32::try_from(value)
            .ok()
            .and_then(|level| txn_isolation_to_tsql(level).map(|tsql| (level, tsql)))
        else {
            error!(value, "{OP}: unsupported isolation level");
            post_diag(&mut state, ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED);
            return SQL_ERROR;
        };
        // Retain the cached-value shortcut: unlike msodbcsql's isolation
        // branch (`sqlcmisc.cpp:1761-1828`), this skips the busy/transaction
        // checks and round trip. It does not restore changes made by raw SQL.
        // Changing this pre-existing shortcut is tracked in #798.
        //
        // This cache tracks only isolation set through this attribute. Raw T-SQL
        // can therefore make SQLGetConnectAttr report a stale value.
        //
        // The short circuit is suppressed once a pooling reset has been armed.
        // SQL Server's reset does not restore the isolation level (D9), and the
        // previous borrower may have changed it through raw T-SQL this cache
        // never saw, so the cached value is no longer evidence about the server.
        // Forcing this batch to emit is what returns the session to the level
        // the new borrower asked for.
        //
        // It is never taken under MARS, as msodbcsql never takes one: a request
        // that overlapped the SET copies its older isolation level back when it
        // ends, with no ENVCHANGE (spec-ambiguities.md, MS-TDS 2.2.7.9 under
        // MARS), so the cached level does not show what the session has (#980).
        if level == state.txn_isolation && !state.server_isolation_unknown && !state.wire.is_mars()
        {
            debug!(value, "{OP}: already at this isolation level");
            return SQL_SUCCESS;
        }
        // Changing isolation mid-transaction would silently apply to the next
        // one instead of this one, so msodbcsql refuses it outright.
        if state.local_tran_started {
            error!("{OP}: a transaction is open");
            post_diag(&mut state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
            return SQL_ERROR;
        }
        if state.connection_state != ConnectionState::Connected {
            state.txn_isolation = level;
            debug!(value, "{OP}: stored for next connect");
            return SQL_SUCCESS;
        }
        // Captured *before* the round trip below and before the client is
        // released: that ordering is what makes the guard work. Capturing after
        // the send would read a generation a concurrent reset had already
        // bumped, and this batch would then clear an invalidation it never
        // satisfied. `a_reset_armed_mid_flight_is_not_cleared_by_the_older_isolation_set`
        // pins the guard; keep the capture here.
        (level, tsql, state.autocommit, state.reset_generation)
    };

    // msodbcsql closes only its private driver statement after the SET
    // (`sqlcmisc.cpp:1822`), never the application's statements.
    // Busy rejection retains the last applied isolation, unlike msodbcsql's
    // unconditional cache update (parity entry 38); #798 tracks the shortcut.
    //
    // In autocommit mode with no active transaction, keep the MARS lease shared
    // so an isolation SET can still run beside open MARS rowsets. Whenever a
    // transaction is already active or manual-commit mode is selected, take
    // the exclusive fence. A shared MARS claim remains SET-only even if a
    // sibling starts a transaction before the later check.
    let (mut client, mut claim, reset_generation, may_rollback) = if autocommit {
        let (client, claim) = match claim_dbc_client(dbc, OP) {
            Ok(claimed) => claimed,
            Err(ret) => return ret,
        };
        if client.has_active_transaction() {
            let _ = release_dbc_client(dbc, client);
            match claim_dbc_client_exclusive_with_claim(dbc, OP, claim, |state| {
                if state.local_tran_started {
                    error!("{OP}: a transaction is open");
                    post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
                    return PreClaimOutcome::Return(SQL_ERROR);
                }
                PreClaimOutcome::Continue(state.reset_generation)
            }) {
                Ok((client, claim, generation)) => (client, claim, generation, true),
                Err(ret) => return ret,
            }
        } else {
            let may_rollback = !client.is_mars_enabled();
            (client, claim, reset_generation, may_rollback)
        }
    } else {
        match claim_dbc_client_exclusive(dbc, OP, |state| {
            if state.local_tran_started {
                error!("{OP}: a transaction is open");
                post_diag(state, ERR_ATTRIBUTE_CANNOT_BE_SET_NOW);
                return PreClaimOutcome::Return(SQL_ERROR);
            }
            PreClaimOutcome::Continue(state.reset_generation)
        }) {
            Ok((client, claim, generation)) => (client, claim, generation, true),
            Err(ret) => return ret,
        }
    };
    #[cfg(test)]
    test_hooks::after_isolation_claim();

    // Under an exclusive claim, `local_tran_started` was false above, so a transaction was
    // begun by the driver (autocommit switch or `SQLEndTran`) and carries no
    // user work. A SET to SNAPSHOT inside it makes the next data access fail
    // with 3951, so close it, apply the change, and reopen it under the new
    // level (parity entry 46). Rolling back loses nothing.
    let reopen = may_rollback && client.has_active_transaction();
    let mut result = if reopen {
        debug!("{OP}: rolling back empty driver-begun transaction to apply isolation");
        match claim.timeout(dbc) {
            Ok(timeout) => dbc
                .runtime
                .block_on(client.rollback_transaction_with_options(None, None, timeout.options())),
            Err(error) => Err(error),
        }
    } else {
        Ok(())
    };
    if result.is_ok() {
        result = exec_batch(dbc, &mut client, tsql, &mut claim);
    }
    #[cfg(test)]
    test_hooks::after_isolation_batch();
    if result.is_ok() && reopen {
        // Atomic with the check: a manual-commit statement on another MARS
        // session may begin the transaction while it is closed.
        result = claim.timeout(dbc).and_then(|timeout| {
            dbc.runtime
                .block_on(client.begin_transaction_if_none(
                    TransactionIsolationLevel::NoChange,
                    None,
                    timeout.options(),
                ))
                .map(|_| ())
        });
    }
    release_dbc_client_and_publish(dbc, client, OP, |state| {
        state.txn_isolation = level;
        if let Err(e) = result {
            // The SET may have run before its drain or transaction reopen failed.
            // Keep the cache unknown so the next attempt emits again. An armed reset
            // going unacknowledged, `TdsClient` has already marked the connection
            // dead and `post_tds_error` maps it to 08S01 so the pool discards it.
            state.server_isolation_unknown = true;
            error!(%e, "{OP}: could not apply isolation level");
            post_tds_error(state, &e, SQLSTATE_HY000);
            return SQL_ERROR;
        }
        // The batch reached the server, so the cache and the session agree again —
        // unless a reset was armed while it was in flight, which made the server's
        // level unknown all over again. That newer invalidation is not this batch's
        // to clear.
        if !settle_isolation_invalidation(state, reset_generation) {
            debug!(
                "{OP}: a reset was armed while this batch was in flight; the server's isolation level is unknown again"
            );
        }
        debug!(tsql, "{OP}: isolation level applied");
        SQL_SUCCESS
    })
    .unwrap_or_else(|ret| ret)
}

/// Closes cursors and rolls back user work another thread started after
/// `SQLDisconnect`'s 25000 check. A driver-begun transaction is left to the
/// server's rollback at socket close, as msodbcsql does (`sqlcconn.cpp`,
/// `SQLDisconnect`). Best-effort: every failure is logged and swallowed, and no
/// diagnostic is posted, because the caller is already tearing the connection
/// down.
///
/// Skipped entirely once the process is exiting — see the round-trip guard
/// below. `SQLDisconnect` sits between `SQLFreeHandle(SQL_HANDLE_STMT)` and
/// `SQLFreeHandle(SQL_HANDLE_ENV)` in a host's teardown sequence, so it is on
/// the same `DLL_PROCESS_DETACH` path those two already guard.
pub(super) fn rollback_before_disconnect(dbc: &DbcHandle) {
    rollback_before_disconnect_inner(dbc, process_is_shutting_down())
}

/// The body of [`rollback_before_disconnect`], with the loader's shutdown flag
/// passed in rather than read, so the skip arm below — unreachable in a live
/// process — is testable.
fn rollback_before_disconnect_inner(dbc: &DbcHandle, process_is_shutting_down: bool) {
    const OP: &str = "SQLDisconnect(rollback)";

    // A cursor that will not close leaves the connection mid-batch, so the
    // rollback below cannot be sent. Disconnecting anyway is still correct:
    // the server rolls the transaction back when the socket closes.
    if close_all_cursors(dbc) == SQL_ERROR {
        error!("{OP}: could not close all cursors; the server will roll back on disconnect");
        return;
    }

    // Read with the exclusive claim, which shuts out further executes.
    let (client, user_work) = match dbc.inner.lock() {
        Ok(mut state) => (
            state.wire.claim_exclusive_connection().ok(),
            state.local_tran_started,
        ),
        Err(_) => {
            error!("{OP}: dbc mutex poisoned");
            return;
        }
    };
    // If another thread holds the wire, the server rolls back on disconnect.
    let Some(mut client) = client else {
        return;
    };
    // The rollback is a server round-trip, so it needs the scheduler's worker to
    // drive the socket — and that worker is gone if the host is disconnecting
    // from a static destructor or `onexit` handler during
    // `DLL_PROCESS_DETACH`, where `block_on` would park this thread forever
    // (AB#47510). Skipping costs nothing the exit does not already cost: the
    // server rolls the transaction back when the socket closes — the same
    // fallback the cursor-sweep bail-out above takes.
    if !user_work {
        debug!("{OP}: no user work — the server will roll back on disconnect");
    } else if process_is_shutting_down {
        debug!("{OP}: process is exiting — the server will roll back on disconnect");
    } else if client.has_active_transaction()
        && let Err(e) = ConnectionTimeout::new(dbc).and_then(|timeout| {
            dbc.runtime
                .block_on(client.rollback_transaction_with_options(None, None, timeout.options()))
        })
    {
        error!(%e, "{OP}: rollback failed; the server will roll back on disconnect");
    }
    // Nothing is recorded after it, and the caller tears the session down next.
    let _ = release_dbc_client(dbc, client);
}

/// Records that `DbcState::txn_isolation` once again reflects the server, so
/// `SQL_ATTR_TXN_ISOLATION` may take its same-value short circuit. Best-effort:
/// a poisoned lock only leaves the cache marked untrusted, which costs one
/// redundant SET rather than correctness.
///
/// **Post-connect only.** This clears the invalidation unconditionally, with no
/// `reset_generation` guard, which is safe solely because its one caller runs
/// right after login where no pool reset can be in flight. On a checkout path
/// use [`settle_isolation_invalidation`] instead — the two look interchangeable
/// at the call site, but only that one is race-safe.
fn mark_server_isolation_known(dbc: &DbcHandle) {
    match dbc.inner.lock() {
        Ok(mut state) => state.server_isolation_unknown = false,
        Err(_) => error!("dbc mutex poisoned; leaving the isolation cache marked untrusted"),
    }
}

/// Clears the isolation invalidation on behalf of an isolation SET that reached
/// the server, but only if no newer pool reset was armed while that SET was in
/// flight.
///
/// `captured_generation` is the value the SET read before it sent. A mismatch
/// means a reset armed after it went out, which made the server's isolation
/// level unknown all over again — an invalidation this older SET did not
/// satisfy and must not clear, or the next same-value checkout SET would
/// short-circuit and leave the previous borrower's level in place.
///
/// Returns whether the cache is trusted on return.
fn settle_isolation_invalidation(state: &mut DbcState, captured_generation: u64) -> bool {
    if state.reset_generation != captured_generation {
        return false;
    }
    state.server_isolation_unknown = false;
    true
}

/// Applies transaction attributes that were set before `SQLDriverConnect` and so
/// could not reach the server. Called once the login completes.
///
/// A settings failure on a usable session returns `SQL_SUCCESS_WITH_INFO`.
/// A retired connection or stale lease fails the connect instead.
#[must_use]
pub(super) fn apply_post_connect_txn_settings(dbc: &DbcHandle) -> SqlReturn {
    const OP: &str = "SQLDriverConnectW(transaction settings)";

    let (autocommit, isolation, diag_len) = match dbc.inner.lock() {
        Ok(state) => (
            state.autocommit,
            state.txn_isolation,
            state.diag_records().len(),
        ),
        Err(_) => {
            error!("{OP}: dbc mutex poisoned");
            return SQL_SUCCESS;
        }
    };
    if autocommit && isolation == SQL_TXN_READ_COMMITTED {
        // A fresh login is already at READ COMMITTED, so the cache and the
        // session agree even if this DBC carried an untrusted cache in from an
        // earlier pool reset.
        mark_server_isolation_known(dbc);
        return SQL_SUCCESS;
    }

    let (mut client, mut claim, ()) =
        match claim_dbc_client_exclusive(dbc, OP, |_| PreClaimOutcome::Continue(())) {
            Ok(claimed) => claimed,
            Err(_) => {
                // Unreachable right after a successful login, but the claim posts
                // its own error record before failing. The connect itself
                // succeeded, so returning SQL_SUCCESS with that record still on the
                // handle would show an application a connect failure that never
                // happened. Truncating rather than clearing keeps the server's
                // login INFO messages, which a SQL_SUCCESS_WITH_INFO result needs.
                if let Ok(mut state) = dbc.inner.lock() {
                    state.diag_records_mut().truncate(diag_len);
                }
                return SQL_SUCCESS;
            }
        };

    let mut failure = None;

    if isolation != SQL_TXN_READ_COMMITTED
        && let Some(tsql) = txn_isolation_to_tsql(isolation)
        && let Err(e) = exec_batch(dbc, &mut client, tsql, &mut claim)
    {
        error!(%e, "{OP}: could not apply pre-connect isolation level");
        let message = format!(
            "The transaction isolation level set before connecting could not be \
             applied to the session: {e}"
        );
        failure = Some((e, message));
    }
    let isolation_applied = failure.is_none();

    // Atomic with the check: the connection is published as connected before
    // these settings run, so a MARS statement may already begin a transaction.
    if !autocommit
        && !client.is_connection_dead()
        && !client.has_active_transaction()
        && let Err(e) = claim.timeout(dbc).and_then(|timeout| {
            dbc.runtime.block_on(client.begin_transaction_if_none(
                TransactionIsolationLevel::NoChange,
                None,
                timeout.options(),
            ))
        })
    {
        error!(%e, "{OP}: could not begin transaction for manual-commit mode");
        if client.is_connection_dead() || failure.is_none() {
            let message = format!("The manual-commit transaction could not be started: {e}");
            failure = Some((e, message));
        }
    }

    finish_post_connect_txn_settings(dbc, client, isolation_applied, failure, OP)
}

fn finish_post_connect_txn_settings(
    dbc: &DbcHandle,
    client: WireLease,
    isolation_applied: bool,
    failure: Option<(mssql_tds::error::Error, String)>,
    op: &str,
) -> SqlReturn {
    match release_dbc_client_and_publish(dbc, client, op, |state| {
        state.server_isolation_unknown = !isolation_applied;
        if let Some((error, message)) = failure {
            if state
                .wire
                .client()
                .is_some_and(|client| client.is_connection_dead())
            {
                super::disconnect::clear_session(dbc, state);
                post_tds_error(state, &error, SQLSTATE_08001);
                return SQL_ERROR;
            }
            post_sql_error(state, SQLSTATE_01000, 0, &message);
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_SUCCESS
        }
    }) {
        Ok(rc) | Err(rc) => rc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{
        SQL_ATTR_AUTOCOMMIT, SQL_ATTR_CONNECTION_DEAD, SQL_ATTR_CONNECTION_TIMEOUT,
        SQL_ATTR_RESET_CONNECTION, SQL_ATTR_TXN_ISOLATION, SQL_CD_FALSE, SQL_CD_TRUE, SQL_COMMIT,
        SQL_HANDLE_DBC, SQL_ROLLBACK, SqlHandle, SqlInteger, SqlPointer,
    };
    use crate::test_support::{
        MockServer, TestHandles, connect_mock_server, connect_to_mock_with,
        mars_dbc_awaiting_env_resync, mars_dbc_with_a_settling_session,
    };
    use mssql_mock_tds::{ATTENTION_DELAY_KEY, QueryResponse, TM_ROLLBACK_DELAY_KEY};
    use std::time::{Duration, Instant};

    const ISOLATION_SQL: &str = "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE";
    const SLOW_RESPONSE: Duration = Duration::from_secs(4);

    fn set_attr(h: &TestHandles, attribute: SqlInteger, value: u32) -> SqlReturn {
        unsafe {
            crate::api::SQLSetConnectAttrW(
                h.dbc,
                attribute,
                usize::try_from(value).unwrap() as SqlPointer,
                0,
            )
        }
    }

    fn get_attr(h: &TestHandles, attribute: SqlInteger) -> u32 {
        let mut value = u32::MAX;
        assert_eq!(
            unsafe {
                crate::api::SQLGetConnectAttrW(
                    h.dbc,
                    attribute,
                    std::ptr::from_mut(&mut value).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        value
    }

    fn connect_to_mock(h: &TestHandles, server: &MockServer) -> SqlReturn {
        connect_to_mock_with(h, server, "")
    }

    fn timeout_fixture(query: &str) -> (TestHandles, MockServer) {
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let server = connect_mock_server(
            dbc,
            query,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(SLOW_RESPONSE),
        );
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT), 1);
        (h, server)
    }

    fn assert_timed_out(h: &TestHandles, operation: impl FnOnce() -> SqlReturn) {
        let started = Instant::now();
        assert_eq!(operation(), SQL_ERROR);
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_millis(500)..Duration::from_secs(3)).contains(&elapsed),
            "connection timeout did not bound the operation: {elapsed:?}"
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, *b"HYT00");
        assert!(state.wire.client().is_some());
        assert!(state.wire.owner().is_none());
    }

    #[test]
    fn connection_timeout_options_keep_request_and_settlement_budgets_separate() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for (configured, settlement) in [(0, 120), (1, 1), (30, 30)] {
            dbc.set_connection_timeout(configured);
            let request = ConnectionTimeout::new(dbc).unwrap();
            assert_eq!(request.seconds, configured);
            assert_eq!(request.cancel.cancel_timeout_secs(), Some(settlement));
        }
    }

    #[test]
    fn connection_timeout_options_reject_a_poisoned_dbc() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| {
                        let _guard = dbc.inner.lock().unwrap();
                        panic!("poison the dbc lock");
                    })
                    .join()
                    .is_err()
            );
        });
        assert!(matches!(
            ConnectionTimeout::new(dbc),
            Err(mssql_tds::error::Error::ImplementationError(ref message))
                if message == "connection state is poisoned"
        ));
        dbc.inner.clear_poison();
    }

    #[test]
    fn connection_timeout_bounds_catalog_change() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = connect_mock_server(
            dbc,
            "USE [other]",
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        let catalog: Vec<u16> = "other\0".encode_utf16().collect();
        assert_timed_out(&h, || unsafe {
            crate::api::SQLSetConnectAttrW(
                h.dbc,
                crate::api::odbc_types::SQL_ATTR_CURRENT_CATALOG,
                catalog.as_ptr().cast_mut().cast(),
                crate::api::odbc_types::SQL_NTS.into(),
            )
        });
        assert_ne!(
            dbc.inner.lock().unwrap().current_catalog.as_deref(),
            Some("other")
        );
    }

    #[test]
    fn connection_timeout_does_not_override_statement_query_timeout() {
        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = connect_mock_server(
            dbc,
            "SELECT 1",
            QueryResponse::select_one().with_delay(Duration::from_secs(2)),
        );
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        assert_eq!(
            unsafe {
                crate::api::SQLSetStmtAttrW(
                    h.stmt,
                    crate::api::odbc_types::SQL_ATTR_QUERY_TIMEOUT,
                    3usize as _,
                    0,
                )
            },
            SQL_SUCCESS
        );
        let sql: Vec<u16> = "SELECT 1\0".encode_utf16().collect();
        let started = Instant::now();
        assert_eq!(
            unsafe {
                crate::api::SQLExecDirectW(
                    h.stmt,
                    sql.as_ptr(),
                    crate::api::odbc_types::SQL_NTS.into(),
                )
            },
            SQL_SUCCESS
        );
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!(unsafe { crate::api::SQLCloseCursor(h.stmt) }, SQL_SUCCESS);
    }

    fn begin_user_transaction(h: &TestHandles) {
        assert_eq!(
            set_attr(h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLFreeStmt(h.stmt, crate::api::odbc_types::SQL_CLOSE)
        });
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let state = dbc.inner.lock().unwrap();
        assert!(state.local_tran_started);
        assert!(state.wire.client().unwrap().has_active_transaction());
    }

    #[test]
    fn connection_timeout_bounds_isolation_and_allows_retry_after_ack() {
        let (h, server) = timeout_fixture(ISOLATION_SQL);
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE)
        });
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.txn_isolation, SQL_TXN_SERIALIZABLE);
            assert!(state.server_isolation_unknown);
            assert!(!state.wire.client().unwrap().is_connection_dead());
        }
        assert_eq!(get_attr(&h, SQL_ATTR_TXN_ISOLATION), SQL_TXN_SERIALIZABLE);
        assert_eq!(
            get_attr(&h, crate::api::odbc_types::SQL_COPT_SS_TXN_ISOLATION),
            SQL_TXN_SERIALIZABLE
        );
        server.register_query(
            ISOLATION_SQL,
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50001,
                16,
                "isolation retry reached the server",
            )),
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_ERROR
        );
        server.register_query(ISOLATION_SQL, QueryResponse::new(Vec::new(), Vec::new()));
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(get_attr(&h, SQL_ATTR_TXN_ISOLATION), SQL_TXN_SERIALIZABLE);
        assert!(!dbc.inner.lock().unwrap().server_isolation_unknown);
    }

    #[test]
    fn connection_timeout_bounds_missing_attention_ack_and_retires_connection() {
        let (h, server) = timeout_fixture(ISOLATION_SQL);
        server.register_query(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE)
        });
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
    }

    #[test]
    fn connection_timeout_bounds_the_pool_reset_carrier() {
        let (h, _server) = timeout_fixture("SET TRANSACTION ISOLATION LEVEL READ COMMITTED");
        assert_eq!(
            set_attr(&h, SQL_ATTR_RESET_CONNECTION, SQL_RESET_CONNECTION_YES),
            SQL_SUCCESS
        );
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_READ_COMMITTED)
        });
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(dbc.inner.lock().unwrap().server_isolation_unknown);
    }

    #[test]
    fn connection_timeout_bounds_autocommit_begin_and_zero_restores_unlimited_io() {
        let (h, server) = timeout_fixture(ISOLATION_SQL);
        server.set_tm_begin_delay(SLOW_RESPONSE);
        assert_timed_out(&h, || set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF));
        assert_eq!(get_attr(&h, SQL_ATTR_AUTOCOMMIT), SQL_AUTOCOMMIT_ON);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(
            !dbc.inner
                .lock()
                .unwrap()
                .wire
                .client()
                .unwrap()
                .has_active_transaction()
        );

        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 0), SQL_SUCCESS);
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT), 0);
        server.set_tm_begin_delay(Duration::from_millis(1200));
        let started = Instant::now();
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(get_attr(&h, SQL_ATTR_AUTOCOMMIT), SQL_AUTOCOMMIT_OFF);
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS
        );
    }

    #[test]
    fn connection_timeout_bounds_commit_and_rollback_without_stranding_the_wire() {
        for commit in [false, true] {
            let (h, server) = timeout_fixture(ISOLATION_SQL);
            begin_user_transaction(&h);
            server.set_tm_end_delay(commit, SLOW_RESPONSE);
            assert_timed_out(&h, || unsafe {
                crate::api::SQLEndTran(
                    SQL_HANDLE_DBC,
                    h.dbc,
                    if commit { SQL_COMMIT } else { SQL_ROLLBACK },
                )
            });
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert!(!dbc.inner.lock().unwrap().local_tran_started);
            server.set_tm_end_delay(commit, Duration::ZERO);
            // The next statement and EndTran still work after the timed-out end.
            server.register_query("SELECT 1", QueryResponse::select_one());
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
            });
            assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLFreeStmt(h.stmt, crate::api::odbc_types::SQL_CLOSE)
            });
            assert!(dbc.inner.lock().unwrap().local_tran_started);
            assert_eq!(
                unsafe {
                    crate::api::SQLEndTran(
                        SQL_HANDLE_DBC,
                        h.dbc,
                        if commit { SQL_COMMIT } else { SQL_ROLLBACK },
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
                SQL_SUCCESS
            );
        }
    }

    #[test]
    fn connection_timeout_bounds_both_autocommit_on_transaction_paths() {
        for user_work in [false, true] {
            let (h, server) = timeout_fixture(ISOLATION_SQL);
            if user_work {
                begin_user_transaction(&h);
            } else {
                assert_eq!(
                    set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
                    SQL_SUCCESS
                );
            }
            server.set_tm_end_delay(user_work, SLOW_RESPONSE);
            assert_timed_out(&h, || set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON));
            assert_eq!(get_attr(&h, SQL_ATTR_AUTOCOMMIT), SQL_AUTOCOMMIT_OFF);
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert!(!dbc.inner.lock().unwrap().local_tran_started);
        }
    }

    #[test]
    fn connection_timeout_during_reset_rollback_preserves_uncertain_transaction_state() {
        let (h, server) = timeout_fixture(ISOLATION_SQL);
        begin_user_transaction(&h);
        server.register_query(
            TM_ROLLBACK_DELAY_KEY,
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_RESET_CONNECTION, SQL_RESET_CONNECTION_YES)
        });
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(dbc.inner.lock().unwrap().local_tran_started);
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
    }

    #[test]
    fn connection_timeout_bounds_isolation_rollback_and_reopen() {
        let (h, server) = timeout_fixture(ISOLATION_SQL);
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        server.register_query(
            TM_ROLLBACK_DELAY_KEY,
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE)
        });

        server.register_query(TM_ROLLBACK_DELAY_KEY, QueryResponse::select_one());
        server.register_query(ISOLATION_SQL, QueryResponse::new(Vec::new(), Vec::new()));
        server.set_tm_begin_delay(SLOW_RESPONSE);
        assert_timed_out(&h, || {
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE)
        });
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.server_isolation_unknown);
            assert_eq!(state.txn_isolation, SQL_TXN_SERIALIZABLE);
        }
        server.set_tm_begin_delay(Duration::ZERO);
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_READ_COMMITTED),
            SQL_SUCCESS
        );
        assert!(!dbc.inner.lock().unwrap().server_isolation_unknown);
    }

    /// Disconnect rolls back only user work started after its 25000 check, so
    /// drive that path directly.
    #[test]
    fn connection_timeout_bounds_disconnect_rollback() {
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let server = connect_mock_server(
            dbc,
            TM_ROLLBACK_DELAY_KEY,
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        dbc.inner.lock().unwrap().local_tran_started = true;
        let started = Instant::now();
        rollback_before_disconnect_inner(dbc, false);
        let elapsed = started.elapsed();
        assert!((Duration::from_millis(500)..Duration::from_secs(3)).contains(&elapsed));
        dbc.inner.lock().unwrap().local_tran_started = false;
        assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
        drop(server);
    }

    #[test]
    fn connection_timeout_during_post_connect_does_not_return_a_dead_session() {
        let server_handles = TestHandles::with_env_dbc();
        let server_dbc = unsafe { handle_from_raw::<DbcHandle>(server_handles.dbc) };
        let server = connect_mock_server(server_dbc, ISOLATION_SQL, QueryResponse::select_one());
        server.set_tm_begin_delay(SLOW_RESPONSE);
        server.register_query(
            ATTENTION_DELAY_KEY,
            QueryResponse::select_one().with_delay(SLOW_RESPONSE),
        );
        let h = TestHandles::with_env_dbc();
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let started = Instant::now();
        assert_eq!(connect_to_mock(&h, &server), SQL_ERROR);
        assert!(started.elapsed() < Duration::from_secs(3));
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, *b"HYT00");
            assert_eq!(state.connection_state, ConnectionState::Disconnected);
            assert!(state.wire.client().is_none());
            assert!(state.effective_vendor_settings.is_none());
        }

        server.set_tm_begin_delay(Duration::ZERO);
        server.register_query(ATTENTION_DELAY_KEY, QueryResponse::select_one());
        assert_eq!(connect_to_mock(&h, &server), SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.connection_state, ConnectionState::Connected);
        assert!(state.wire.client().unwrap().has_active_transaction());
        assert!(!state.autocommit);
    }

    #[test]
    fn failed_preconnect_isolation_is_retried_even_when_the_requested_value_matches() {
        let server_handles = TestHandles::with_env_dbc();
        let server_dbc = unsafe { handle_from_raw::<DbcHandle>(server_handles.dbc) };
        let server = connect_mock_server(
            server_dbc,
            ISOLATION_SQL,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(SLOW_RESPONSE),
        );
        let h = TestHandles::with_env_dbc();
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(connect_to_mock(&h, &server), SQL_SUCCESS_WITH_INFO);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, *b"01000");
            assert!(state.server_isolation_unknown);
            assert!(!state.wire.client().unwrap().is_connection_dead());
        }

        server.register_query(
            ISOLATION_SQL,
            QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50001,
                16,
                "isolation retry reached the server",
            )),
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_ERROR
        );
        assert!(
            dbc.inner.lock().unwrap().diag_records()[0]
                .message
                .contains("isolation retry reached the server")
        );
        server.register_query(ISOLATION_SQL, QueryResponse::new(Vec::new(), Vec::new()));
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert!(!dbc.inner.lock().unwrap().server_isolation_unknown);
    }

    #[test]
    fn failed_manual_mode_begin_rolls_back_or_retires_the_started_transaction() {
        use mssql_mock_tds::protocol::{
            TM_BEGIN_XACT, TM_ROLLBACK_XACT, build_attention_ack_packet, build_done_token,
            build_prelogin_response_with_fedauth, build_transaction_manager_response,
            parse_transaction_manager_request,
        };
        use mssql_mock_tds::server::ConnectionProcessor;
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::EncryptionSetting;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn response_packet(payload: &[u8], final_packet: bool, id: u8) -> Vec<u8> {
            let length = u16::try_from(8 + payload.len()).unwrap().to_be_bytes();
            let mut packet = vec![4, u8::from(final_packet), length[0], length[1], 0, 0, id, 0];
            packet.extend_from_slice(payload);
            packet
        }

        for rollback_stalls in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let server_runtime = tokio::runtime::Runtime::new().unwrap();
            let rollbacks = Arc::new(AtomicUsize::new(0));
            let observed_rollbacks = Arc::clone(&rollbacks);
            let (address, server) = server_runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let task = tokio::spawn(async move {
                    tokio::time::timeout(Duration::from_secs(10), async move {
                        let (mut socket, peer) = listener.accept().await.unwrap();
                        let registry =
                            Arc::new(tokio::sync::Mutex::new(mssql_mock_tds::QueryRegistry::new()));
                        let mut processor = ConnectionProcessor::new(0, peer, registry, None);
                        let mut pending_tail = None;
                        let mut transaction_open = false;
                        loop {
                            let mut header = [0u8; 8];
                            if let Err(error) = socket.read_exact(&mut header).await {
                                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
                                break;
                            }
                            let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                            let mut body = vec![0; length - header.len()];
                            socket.read_exact(&mut body).await.unwrap();
                            if header[0] == 0x12 {
                                socket
                                    .write_all(&build_prelogin_response_with_fedauth(false, true))
                                    .await
                                    .unwrap();
                                continue;
                            }
                            if header[0] == 0x0e {
                                let request = parse_transaction_manager_request(&body).unwrap();
                                match request {
                                    TM_BEGIN_XACT => {
                                        transaction_open = true;
                                        let tokens = build_transaction_manager_response(request);
                                        let split = tokens.len() - build_done_token(0).len();
                                        socket
                                            .write_all(&response_packet(&tokens[..split], false, 1))
                                            .await
                                            .unwrap();
                                        pending_tail =
                                            Some(response_packet(&tokens[split..], true, 2));
                                    }
                                    TM_ROLLBACK_XACT => {
                                        rollbacks.fetch_add(1, Ordering::SeqCst);
                                        if rollback_stalls {
                                            pending_tail = Some(Vec::new());
                                        } else {
                                            transaction_open = false;
                                            socket
                                                .write_all(&response_packet(
                                                    &build_transaction_manager_response(request),
                                                    true,
                                                    1,
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                    }
                                    _ => panic!("unexpected transaction request {request}"),
                                }
                                continue;
                            }
                            if header[0] == 6 {
                                let tail = pending_tail.take().unwrap();
                                socket.write_all(&tail).await.unwrap();
                                socket
                                    .write_all(&build_attention_ack_packet())
                                    .await
                                    .unwrap();
                                continue;
                            }
                            if header[0] == 1 {
                                assert!(
                                    !transaction_open,
                                    "autocommit must not inherit the failed BEGIN"
                                );
                            }
                            processor.buffer_mut().extend_from_slice(&header);
                            processor.buffer_mut().extend_from_slice(&body);
                            if let Some(response) =
                                processor.process_packet(&mut socket).await.unwrap()
                            {
                                socket.write_all(&response).await.unwrap();
                            }
                        }
                    })
                    .await
                    .unwrap();
                });
                (address, task)
            });
            let mut context = ClientContext::default();
            context.user_name = "sa".to_string();
            context.password = "unused-by-the-mock-server".to_string();
            context.database = "master".to_string();
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            context.encryption_options.trust_server_certificate = true;
            let client = dbc
                .runtime
                .block_on(TdsConnectionProvider {}.create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                ))
                .unwrap();
            {
                let mut state = dbc.inner.lock().unwrap();
                state.wire.install(client);
                state.connection_state = ConnectionState::Connected;
            }
            assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
            let started = Instant::now();
            assert_eq!(
                set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
                SQL_ERROR
            );
            assert!(started.elapsed() < Duration::from_secs(4));
            {
                let state = dbc.inner.lock().unwrap();
                assert_eq!(state.diag_records()[0].sql_state, *b"HYT00");
                assert!(state.autocommit);
                assert!(!state.local_tran_started);
                let client = state.wire.client().unwrap();
                assert_eq!(client.is_connection_dead(), rollback_stalls);
                if !rollback_stalls {
                    assert!(!client.has_active_transaction());
                }
            }
            assert_eq!(observed_rollbacks.load(Ordering::SeqCst), 1);
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
                },
                if rollback_stalls {
                    SQL_ERROR
                } else {
                    SQL_SUCCESS
                }
            );
            server.abort();
        }
    }

    #[test]
    fn isolation_changes_preserve_statement_diagnostics() {
        use crate::api::SQLSetConnectAttrW;
        use crate::api::odbc_types::{
            SQL_ATTR_TXN_ISOLATION, SQL_COPT_SS_TXN_ISOLATION, SqlPointer,
        };
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};

        for attribute in [SQL_ATTR_TXN_ISOLATION, SQL_COPT_SS_TXN_ISOLATION] {
            let mut h = TestHandles::with_env_dbc_stmt();
            let extra = h.alloc_extra_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            {
                let mut state = dbc.inner.lock().unwrap();
                state
                    .wire
                    .put_client_for_test(tds_client_from_tokens(vec![done_no_more()]));
                post_sql_error(&mut state, SQLSTATE_HY000, 0, "old connection error");
            }
            for handle in [h.stmt, extra] {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(handle) };
                let mut state = stmt.inner.lock().unwrap();
                post_sql_error(&mut state, SQLSTATE_HY000, 42, "statement error");
                post_sql_error(&mut state, SQLSTATE_01000, 43, "statement warning");
            }

            assert_eq!(
                unsafe {
                    SQLSetConnectAttrW(
                        h.dbc,
                        attribute,
                        usize::try_from(SQL_TXN_SERIALIZABLE).unwrap() as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.txn_isolation, SQL_TXN_SERIALIZABLE);
            assert!(state.diag_records().is_empty());
            drop(state);
            for handle in [h.stmt, extra] {
                let stmt = unsafe { handle_from_raw::<StmtHandle>(handle) };
                let state = stmt.inner.lock().unwrap();
                let records = state.diag_records();
                assert_eq!(records.len(), 2);
                assert_eq!(records[0].sql_state, SQLSTATE_HY000);
                assert_eq!(records[0].native_error, 42);
                assert!(records[0].message.ends_with("statement error"));
                assert_eq!(records[1].sql_state, SQLSTATE_01000);
                assert_eq!(records[1].native_error, 43);
                assert!(records[1].message.ends_with("statement warning"));
            }
        }
    }

    #[test]
    fn isolation_changes_preserve_cursors_and_reject_pending_results() {
        use crate::api::odbc_types::{
            SQL_ATTR_TXN_ISOLATION, SQL_C_SLONG, SQL_COPT_SS_TXN_ISOLATION, SQL_NO_DATA, SqlPointer,
        };
        use crate::api::sqlstate::ERR_CONNECTION_BUSY;
        use crate::api::{
            SQLCloseCursor, SQLExecDirectW, SQLFetch, SQLGetData, SQLNumResultCols,
            SQLSetConnectAttrW,
        };
        use crate::test_support::{TestHandles, assert_last_diag, connect_mock_server};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

        for attribute in [SQL_ATTR_TXN_ISOLATION, SQL_COPT_SS_TXN_ISOLATION] {
            for pending in [false, true] {
                let h = TestHandles::with_env_dbc_stmt();
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                let server = connect_mock_server(
                    dbc,
                    "SELECT isolation_probe",
                    QueryResponse::new(
                        vec![ColumnDefinition::new("value", SqlDataType::Int)],
                        (1..=3)
                            .map(|value| Row::new(vec![ColumnValue::Int(value)]))
                            .collect(),
                    ),
                );
                server.register_query(
                    txn_isolation_to_tsql(SQL_TXN_SERIALIZABLE).unwrap(),
                    QueryResponse::new(vec![], vec![]),
                );
                let sql: Vec<u16> = "SELECT isolation_probe".encode_utf16().collect();
                assert_eq!(
                    unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap()) },
                    SQL_SUCCESS
                );
                assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
                if !pending {
                    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
                    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
                    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
                }
                let set_isolation = || unsafe {
                    SQLSetConnectAttrW(
                        h.dbc,
                        attribute,
                        usize::try_from(SQL_TXN_SERIALIZABLE).unwrap() as SqlPointer,
                        0,
                    )
                };
                assert_eq!(
                    set_isolation(),
                    if pending { SQL_ERROR } else { SQL_SUCCESS }
                );
                {
                    let state = dbc.inner.lock().unwrap();
                    assert_eq!(
                        state.txn_isolation,
                        if pending {
                            SQL_TXN_READ_COMMITTED
                        } else {
                            SQL_TXN_SERIALIZABLE
                        }
                    );
                    assert_eq!(
                        state.wire.statement_owner(),
                        if pending { Some(h.stmt) } else { None }
                    );
                    if pending {
                        assert_last_diag(state.diag_records(), ERR_CONNECTION_BUSY);
                    }
                }
                let mut columns = 0;
                assert_eq!(
                    unsafe { SQLNumResultCols(h.stmt, &mut columns) },
                    SQL_SUCCESS
                );
                assert_eq!(columns, 1);
                if pending {
                    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
                    let mut value = 0i32;
                    let mut length = 0;
                    assert_eq!(
                        unsafe {
                            SQLGetData(
                                h.stmt,
                                1,
                                SQL_C_SLONG,
                                std::ptr::from_mut(&mut value).cast(),
                                4,
                                &mut length,
                            )
                        },
                        SQL_SUCCESS
                    );
                    assert_eq!((value, length), (2, 4));
                }
                assert_eq!(unsafe { SQLCloseCursor(h.stmt) }, SQL_SUCCESS);
                if pending {
                    assert_eq!(set_isolation(), SQL_SUCCESS);
                    assert_eq!(
                        dbc.inner.lock().unwrap().txn_isolation,
                        SQL_TXN_SERIALIZABLE
                    );
                }
            }
        }
    }

    #[test]
    fn isolation_changes_reject_a_pending_result_after_the_first_is_exhausted() {
        use crate::api::odbc_types::{
            SQL_ATTR_TXN_ISOLATION, SQL_C_SLONG, SQL_COPT_SS_TXN_ISOLATION, SQL_NO_DATA, SqlPointer,
        };
        use crate::api::sqlstate::ERR_CONNECTION_BUSY;
        use crate::api::{
            SQLCloseCursor, SQLExecDirectW, SQLFetch, SQLGetData, SQLMoreResults,
            SQLSetConnectAttrW,
        };
        use crate::test_support::{TestHandles, assert_last_diag};
        use mssql_tds::test_client_support::{
            done_no_more, tds_client_from_int_rowsets_with_trailing_tokens,
        };

        for attribute in [SQL_ATTR_TXN_ISOLATION, SQL_COPT_SS_TXN_ISOLATION] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            dbc.inner.lock().unwrap().wire.put_client_for_test(
                tds_client_from_int_rowsets_with_trailing_tokens(
                    vec![vec![vec![1]], vec![vec![2]]],
                    vec![done_no_more()],
                ),
            );
            let sql: Vec<u16> = "SELECT 1; SELECT 2".encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
            });
            assert_eq!(SQL_SUCCESS, unsafe { SQLFetch(h.stmt) });
            assert_eq!(SQL_NO_DATA, unsafe { SQLFetch(h.stmt) });
            {
                let mut state = stmt.inner.lock().unwrap();
                assert!(state.result_set_exhausted);
                assert!(!state.batch_exhausted);
                post_sql_error(&mut state, SQLSTATE_01000, 42, "statement warning");
            }
            let set_isolation = || unsafe {
                SQLSetConnectAttrW(
                    h.dbc,
                    attribute,
                    usize::try_from(SQL_TXN_SERIALIZABLE).unwrap() as SqlPointer,
                    0,
                )
            };
            assert_eq!(SQL_ERROR, set_isolation());
            {
                let state = dbc.inner.lock().unwrap();
                assert_last_diag(state.diag_records(), ERR_CONNECTION_BUSY);
                assert_eq!(state.txn_isolation, SQL_TXN_READ_COMMITTED);
                assert_eq!(state.wire.statement_owner(), Some(h.stmt));
            }
            {
                let state = stmt.inner.lock().unwrap();
                assert!(state.result_set_exhausted);
                assert!(!state.batch_exhausted);
                let records = state.diag_records();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].sql_state, SQLSTATE_01000);
                assert_eq!(records[0].native_error, 42);
                assert!(records[0].message.ends_with("statement warning"));
            }
            assert_eq!(SQL_SUCCESS, unsafe { SQLMoreResults(h.stmt) });
            assert_eq!(SQL_SUCCESS, unsafe { SQLFetch(h.stmt) });
            let mut value = 0i32;
            let mut length = 0;
            assert_eq!(SQL_SUCCESS, unsafe {
                SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    std::ptr::from_mut(&mut value).cast(),
                    4,
                    &mut length,
                )
            });
            assert_eq!((value, length), (2, 4));
            assert_eq!(SQL_SUCCESS, unsafe { SQLCloseCursor(h.stmt) });
            assert_eq!(SQL_SUCCESS, set_isolation());
            assert_eq!(
                dbc.inner.lock().unwrap().txn_isolation,
                SQL_TXN_SERIALIZABLE
            );
        }
    }

    #[test]
    fn textsize_changes_once_and_failed_set_does_not_cache_success() {
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens_capturing};
        use std::sync::atomic::Ordering;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        // One server response: any additional batch will run out of tokens.
        let (mut client, sent) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let mut apply = |length| {
            stmt.max_length.store(length, Ordering::Relaxed);
            apply_statement_options(
                dbc,
                stmt,
                &mut client,
                "test",
                0,
                Instant::now(),
                &CancelHandle::new(),
            )
        };
        apply(0).unwrap();
        assert!(sent.lock().unwrap().is_empty());
        apply(8000).unwrap();
        let batch_size = sent.lock().unwrap().len();
        assert!(batch_size > 0);
        apply(8000).unwrap();
        assert_eq!(sent.lock().unwrap().len(), batch_size);
        assert!(apply(0).is_err());
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, None);
    }

    #[test]
    fn textsize_timeout_leaves_statement_and_connection_reusable() {
        use crate::api::odbc_types::{SQL_ATTR_MAX_LENGTH, SQL_ATTR_QUERY_TIMEOUT, SQL_C_SLONG};
        use crate::api::{SQLExecDirectW, SQLFetch, SQLGetData, SQLSetStmtAttrW};

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let set = "SET TEXTSIZE 8000";
        let server = connect_mock_server(
            dbc,
            set,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(SLOW_RESPONSE),
        );
        for (attr, value) in [
            (SQL_ATTR_QUERY_TIMEOUT, 1usize),
            (SQL_ATTR_MAX_LENGTH, 8000),
        ] {
            assert_eq!(SQL_SUCCESS, unsafe {
                SQLSetStmtAttrW(h.stmt, attr, value as SqlPointer, 0)
            });
        }
        let execute = |sql: &str| {
            let sql: Vec<u16> = sql.encode_utf16().collect();
            unsafe { SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap()) }
        };

        assert_eq!(SQL_ERROR, execute("SELECT 0"));
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records()[0].sql_state,
            *b"HYT00"
        );
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, None);

        server.register_query(set, QueryResponse::new(Vec::new(), Vec::new()));
        server.register_query("SELECT 1", QueryResponse::select_one());
        assert_eq!(SQL_SUCCESS, execute("SELECT 1"));
        assert_eq!(SQL_SUCCESS, unsafe { SQLFetch(h.stmt) });
        let mut value = 0i32;
        let mut length = 0;
        assert_eq!(SQL_SUCCESS, unsafe {
            SQLGetData(
                h.stmt,
                1,
                SQL_C_SLONG,
                std::ptr::from_mut(&mut value).cast(),
                4,
                &mut length,
            )
        });
        assert_eq!((value, length), (1, 4));
    }

    fn exec_and_close(stmt: SqlHandle, sql: &str) {
        let sql: Vec<u16> = sql.encode_utf16().collect();
        let len = SqlInteger::try_from(sql.len()).unwrap();
        assert_eq!(
            unsafe { crate::api::SQLExecDirectW(stmt, sql.as_ptr(), len) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { crate::api::SQLCloseCursor(stmt) }, SQL_SUCCESS);
    }

    /// Under MARS the SET runs beside the sibling's batch, which copies its own
    /// isolation level back when it ends. Setting the level the driver still
    /// reports must reach the server, as it does on msodbcsql, rather than take
    /// the cached-value shortcut (#980).
    #[test]
    fn a_mars_isolation_set_is_sent_again_after_a_sibling_ends() {
        use crate::test_support::mars_sibling_with_rows_pending;

        let server = MockServer::start();
        let mut h = TestHandles::with_env_dbc();
        let sibling = mars_sibling_with_rows_pending(&mut h, &server, |_| {});

        let sent = server.mars_sql_batch_count();
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(server.mars_sql_batch_count() - sent, 1);
        assert_eq!(unsafe { crate::api::SQLCloseCursor(sibling) }, SQL_SUCCESS);

        let sent = server.mars_sql_batch_count();
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(
            server.mars_sql_batch_count() - sent,
            1,
            "the level the sibling's batch may have undone is set again"
        );
        assert_eq!(get_attr(&h, SQL_ATTR_TXN_ISOLATION), SQL_TXN_SERIALIZABLE);
    }

    /// Under MARS a statement's TEXTSIZE, sent beside another statement's
    /// batch, can be undone when that batch ends and copies its own TEXTSIZE
    /// back, so the next execute sends it again where msodbcsql trusts its
    /// cache (#981; parity-deviations.md, 50).
    #[test]
    fn a_mars_textsize_is_sent_again_after_a_sibling_ends() {
        use crate::api::odbc_types::SQL_ATTR_MAX_LENGTH;
        use crate::test_support::mars_sibling_with_rows_pending;

        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        let sibling = mars_sibling_with_rows_pending(&mut h, &server, |stmt| {
            assert_eq!(
                unsafe {
                    crate::api::SQLSetStmtAttrW(stmt, SQL_ATTR_MAX_LENGTH, 8000usize as _, 0)
                },
                SQL_SUCCESS
            );
        });
        let batches_to_execute = || {
            let sent = server.mars_sql_batch_count();
            exec_and_close(h.stmt, "SELECT 1");
            server.mars_sql_batch_count() - sent
        };

        assert_eq!(
            batches_to_execute(),
            2,
            "SET TEXTSIZE -1 runs beside the sibling's batch, then SELECT 1"
        );
        assert_eq!(unsafe { crate::api::SQLCloseCursor(sibling) }, SQL_SUCCESS);
        assert_eq!(
            batches_to_execute(),
            2,
            "the TEXTSIZE the sibling's batch may have copied back is set again"
        );
    }

    /// A TEXTSIZE whose SET ran alone is final: nothing was running to copy an
    /// older one back, so the next execute sends no SET, as on msodbcsql.
    #[test]
    fn a_mars_textsize_set_alone_is_not_sent_again() {
        use crate::api::odbc_types::SQL_ATTR_MAX_LENGTH;

        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_MAX_LENGTH, 8000usize as _, 0) },
            SQL_SUCCESS
        );
        let batches_to_execute = || {
            let sent = server.mars_sql_batch_count();
            exec_and_close(h.stmt, "SELECT 1");
            server.mars_sql_batch_count() - sent
        };

        assert_eq!(batches_to_execute(), 2, "SET TEXTSIZE 8000, then SELECT 1");
        assert_eq!(batches_to_execute(), 1, "the TEXTSIZE set alone is kept");
    }

    /// The SET is judged once its response has ended: a request admitted while
    /// it still ran overlaps it too, so its TEXTSIZE is sent again.
    #[test]
    fn a_mars_textsize_overlapped_while_it_runs_is_sent_again() {
        use crate::api::odbc_types::SQL_ATTR_MAX_LENGTH;

        let server = MockServer::start();
        server.register_query(
            "SET TEXTSIZE 8000",
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(300)),
        );
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe { crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_MAX_LENGTH, 8000usize as _, 0) },
            SQL_SUCCESS
        );
        let other = h.alloc_extra_stmt();

        let sent = server.mars_sql_batch_count();
        let raw = h.stmt as usize;
        std::thread::scope(|scope| {
            let setting = scope.spawn(move || exec_and_close(raw as SqlHandle, "SELECT 1"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while server.mars_sql_batch_count() == sent {
                assert!(
                    Instant::now() < deadline,
                    "the SET never reached the server"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            exec_and_close(other, "SELECT 1");
            setting.join().unwrap();
        });

        let sent = server.mars_sql_batch_count();
        exec_and_close(h.stmt, "SELECT 1");
        assert_eq!(
            server.mars_sql_batch_count() - sent,
            2,
            "the SET another request overlapped while it ran is sent again"
        );
    }

    /// Regression for TOCTOU between `SET TEXTSIZE` finishing on the wire and
    /// publishing `applied_max_length` under the DBC lock:
    /// 1. A sibling running `SET TEXTSIZE 8000` between `SET TEXTSIZE -1` and
    ///    its cache publication must not have its invalidation clobbered by a
    ///    stale `Some(0)` so later unlimited queries skip their `SET`.
    /// 2. While `SET TEXTSIZE 8000` is in flight (before publication), the old
    ///    `Some(0)` must already be invalidated so a concurrent unlimited query
    ///    cannot skip `SET TEXTSIZE -1`.
    /// 3. A sibling MARS request that does not touch `textsize_generation`
    ///    (here an autocommit `SQL_ATTR_TXN_ISOLATION` SET) arriving before
    ///    publication must still be observed by sampling `has_run_alone()`
    ///    under the publication DBC lock.
    #[test]
    fn a_mars_textsize_overlapped_before_cache_publication_is_sent_again() {
        use crate::api::odbc_types::SQL_ATTR_MAX_LENGTH;
        use std::cell::Cell;
        use std::rc::Rc;

        let set_max_len = |stmt: SqlHandle, len: usize| {
            assert_eq!(
                unsafe { crate::api::SQLSetStmtAttrW(stmt, SQL_ATTR_MAX_LENGTH, len as _, 0) },
                SQL_SUCCESS
            );
        };

        // Sub-case 1: Statement 1 (unlimited 0) finishes `SET TEXTSIZE -1`
        // alone, then Statement 2 (`max_length = 8000`) runs before Statement 1
        // acquires the DBC lock to publish `applied_max_length`.
        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let stmt_16000 = h.alloc_extra_stmt();
        let stmt_8000 = h.alloc_extra_stmt();
        set_max_len(stmt_16000, 16000);
        set_max_len(stmt_8000, 8000);
        exec_and_close(stmt_16000, "SELECT 1");
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, Some(16000));

        let stmt_8000_raw = stmt_8000 as usize;
        test_hooks::set_before_textsize_publish(move || {
            exec_and_close(stmt_8000_raw as SqlHandle, "SELECT 1");
        });
        exec_and_close(h.stmt, "SELECT 1");
        assert_eq!(
            dbc.inner.lock().unwrap().applied_max_length,
            None,
            "stale Some(0) must not clobber sibling's TEXTSIZE 8000 invalidation"
        );
        let sent = server.mars_sql_batch_count();
        exec_and_close(h.stmt, "SELECT 1");
        assert_eq!(
            server.mars_sql_batch_count() - sent,
            2,
            "later unlimited query must re-send SET TEXTSIZE -1"
        );

        // Sub-case 2: In-flight `SET TEXTSIZE 8000` must invalidate the prior
        // `Some(0)` before sending so a concurrent unlimited statement does not
        // skip `SET TEXTSIZE -1` after `SET TEXTSIZE 8000` finished on the wire.
        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, Some(0));
        let stmt_8000 = h.alloc_extra_stmt();
        set_max_len(stmt_8000, 8000);
        let stmt_0_raw = h.stmt as usize;
        let stmt_0_batches = Rc::new(Cell::new(0usize));
        let record_batches = Rc::clone(&stmt_0_batches);
        // Capture server batch count inside the hook around stmt_0's execution.
        let server_ptr = &server as *const MockServer as usize;
        test_hooks::set_before_textsize_publish(move || {
            let server = unsafe { &*(server_ptr as *const MockServer) };
            let before = server.mars_sql_batch_count();
            exec_and_close(stmt_0_raw as SqlHandle, "SELECT 1");
            record_batches.set(server.mars_sql_batch_count() - before);
        });
        exec_and_close(stmt_8000, "SELECT 1");
        assert_eq!(
            stmt_0_batches.get(),
            2,
            "concurrent unlimited statement must send SET TEXTSIZE -1 while TEXTSIZE 8000 is in flight"
        );
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, None);

        // Sub-case 3: A sibling MARS request that does not touch
        // `textsize_generation` (autocommit isolation SET) arrives between
        // `SET TEXTSIZE -1` and publication; sampling `has_run_alone()` under
        // the publication DBC lock catches the overlap.
        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let stmt_16000 = h.alloc_extra_stmt();
        set_max_len(stmt_16000, 16000);
        exec_and_close(stmt_16000, "SELECT 1");
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, Some(16000));
        let dbc_raw = h.dbc as usize;
        test_hooks::set_before_textsize_publish(move || {
            assert_eq!(
                unsafe {
                    crate::api::SQLSetConnectAttrW(
                        dbc_raw as SqlHandle,
                        SQL_ATTR_TXN_ISOLATION,
                        usize::try_from(SQL_TXN_SERIALIZABLE).unwrap() as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
        });
        exec_and_close(h.stmt, "SELECT 1");
        assert_eq!(
            dbc.inner.lock().unwrap().applied_max_length,
            None,
            "overlap admitted before DBC lock must be observed under the publication lock"
        );
        let sent = server.mars_sql_batch_count();
        exec_and_close(h.stmt, "SELECT 1");
        assert_eq!(server.mars_sql_batch_count() - sent, 2);
    }

    /// Under MARS in manual-commit mode, if a sibling statement changes
    /// `TEXTSIZE` while `begin_manual_transaction` is in flight, this statement
    /// must re-read `applied_max_length` after `BEGIN` rather than skipping
    /// `SET TEXTSIZE` on its stale pre-`BEGIN` snapshot.
    #[test]
    fn a_mars_textsize_changed_during_manual_begin_is_not_skipped() {
        use crate::api::odbc_types::{SQL_ATTR_MAX_LENGTH, SQL_AUTOCOMMIT_OFF};
        use mssql_tds::message::transaction_management::TransactionManagementType;
        use std::cell::Cell;
        use std::rc::Rc;

        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        dbc.runtime
            .block_on(mars.execute_shared_transaction_request(
                TransactionManagementType::Commit {
                    name: None,
                    create_txn_params: None,
                },
                ExecuteOptions::default(),
            ))
            .unwrap();
        assert_eq!(dbc.inner.lock().unwrap().applied_max_length, Some(0));

        let stmt_8000 = h.alloc_extra_stmt();
        assert_eq!(
            unsafe {
                crate::api::SQLSetStmtAttrW(stmt_8000, SQL_ATTR_MAX_LENGTH, 8000usize as _, 0)
            },
            SQL_SUCCESS
        );
        let stmt_8000_raw = stmt_8000 as usize;
        let sibling_batches = Rc::new(Cell::new(0usize));
        let record_sibling = Rc::clone(&sibling_batches);
        let server_ptr = &server as *const MockServer as usize;
        test_hooks::set_after_begin_manual_transaction(move || {
            let server = unsafe { &*(server_ptr as *const MockServer) };
            let before = server.mars_sql_batch_count();
            exec_and_close(stmt_8000_raw as SqlHandle, "SELECT 1");
            record_sibling.set(server.mars_sql_batch_count() - before);
        });
        let total_before = server.mars_sql_batch_count();
        exec_and_close(h.stmt, "SELECT 1");
        let total_batches = server.mars_sql_batch_count() - total_before;
        assert_eq!(
            sibling_batches.get(),
            2,
            "sibling sent SET TEXTSIZE 8000 + SELECT 1"
        );
        assert_eq!(
            total_batches - sibling_batches.get(),
            2,
            "statement must re-check applied_max_length after BEGIN and send SET TEXTSIZE -1"
        );
    }

    /// Independently of MARS `has_run_alone()`, `textsize_generation` prevents
    /// an earlier `apply_statement_options` from clobbering a later one that
    /// ran between its wire batch and its DBC lock publication.
    #[test]
    fn textsize_generation_rejects_stale_publication_even_without_mars() {
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};
        use std::sync::atomic::Ordering;

        let mut h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt_1 = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let stmt_2_raw = h.alloc_extra_stmt();
        dbc.inner.lock().unwrap().applied_max_length = Some(4096);
        stmt_1.max_length.store(0, Ordering::Relaxed);

        let dbc_raw = h.dbc as usize;
        let stmt_2_addr = stmt_2_raw as usize;
        test_hooks::set_before_textsize_publish(move || {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc_raw as SqlHandle) };
            let stmt_2 = unsafe { handle_from_raw::<StmtHandle>(stmt_2_addr as SqlHandle) };
            stmt_2.max_length.store(8000, Ordering::Relaxed);
            let mut client_2 = tds_client_from_tokens(vec![done_no_more()]);
            apply_statement_options(
                dbc,
                stmt_2,
                &mut client_2,
                "test-2",
                0,
                Instant::now(),
                &CancelHandle::new(),
            )
            .unwrap();
        });

        let mut client_1 = tds_client_from_tokens(vec![done_no_more()]);
        apply_statement_options(
            dbc,
            stmt_1,
            &mut client_1,
            "test-1",
            0,
            Instant::now(),
            &CancelHandle::new(),
        )
        .unwrap();
        assert_eq!(
            dbc.inner.lock().unwrap().applied_max_length,
            None,
            "earlier apply_statement_options must not publish stale Some(0) over a newer textsize_generation"
        );
    }

    /// Only a TEXTSIZE the driver sent can be undone. Under MARS, statements
    /// that keep the login's TEXTSIZE send no SET at all.
    #[test]
    fn mars_statements_at_the_login_textsize_send_no_set() {
        let server = MockServer::start();
        server.register_query("SELECT 1", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let other = h.alloc_extra_stmt();
        for stmt in [h.stmt, other, h.stmt] {
            let sent = server.mars_sql_batch_count();
            exec_and_close(stmt, "SELECT 1");
            assert_eq!(server.mars_sql_batch_count() - sent, 1);
        }
    }

    #[test]
    fn implicit_begin_records_server_transaction_even_when_its_response_fails() {
        use mssql_tds::test_client_support::{
            env_change_begin_transaction, tds_client_from_tokens,
        };
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner.lock().unwrap().autocommit = false;
        let mut client = tds_client_from_tokens(vec![env_change_begin_transaction(42)]);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let result = apply_statement_options(
            dbc,
            stmt,
            &mut client,
            "test",
            0,
            Instant::now(),
            &CancelHandle::new(),
        );
        assert!(result.is_err(), "the response has no terminating DONE");
        assert!(client.has_active_transaction());
        assert!(dbc.inner.lock().unwrap().local_tran_started);
    }

    #[test]
    fn isolation_maps_to_expected_tsql() {
        assert_eq!(
            txn_isolation_to_tsql(SQL_TXN_READ_UNCOMMITTED),
            Some("SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED")
        );
        assert_eq!(
            txn_isolation_to_tsql(SQL_TXN_READ_COMMITTED),
            Some("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        );
        assert_eq!(
            txn_isolation_to_tsql(SQL_TXN_REPEATABLE_READ),
            Some("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        );
        assert_eq!(
            txn_isolation_to_tsql(SQL_TXN_SERIALIZABLE),
            Some("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        );
        assert_eq!(
            txn_isolation_to_tsql(SQL_TXN_SS_SNAPSHOT),
            Some("SET TRANSACTION ISOLATION LEVEL SNAPSHOT")
        );
    }

    #[test]
    fn isolation_rejects_unsupported_values() {
        // 0 (unset), 3 and 0x10 are not single accepted bits; 0x03 in particular
        // is a two-bit combination msodbcsql also rejects.
        for level in [0, 3, 5, 0x10, 0x40, u32::MAX] {
            assert_eq!(txn_isolation_to_tsql(level), None, "level {level:#x}");
        }
    }

    #[test]
    fn replaced_session_is_rejected_between_restoration_and_publication() {
        use std::cell::Cell;

        use crate::api::sqlstate::SQLSTATE_08003;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(Vec::new()));
            state
                .wire
                .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
                .unwrap()
        };
        {
            let mut state = dbc.inner.lock().unwrap();
            drop(state.wire.uninstall());
            state.session_generation = state.session_generation.wrapping_add(1);
            state.wire.install(tds_client_from_tokens(Vec::new()));
        }

        let published = Cell::new(false);

        assert_eq!(
            release_dbc_client_and_publish(dbc, client, "test", |state| {
                published.set(true);
                state.autocommit = false;
            }),
            Err(SQL_ERROR)
        );

        assert!(!published.get());
        let state = dbc.inner.lock().unwrap();
        assert!(state.autocommit);
        assert!(state.wire.client().is_some());
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_08003);
    }

    #[test]
    fn post_connect_settings_publish_nothing_from_a_stale_lease() {
        use crate::api::sqlstate::SQLSTATE_08003;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = {
            let mut state = dbc.inner.lock().unwrap();
            state.server_isolation_unknown = true;
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(Vec::new()));
            state
                .wire
                .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
                .unwrap()
        };
        {
            let mut state = dbc.inner.lock().unwrap();
            drop(state.wire.uninstall());
            state.session_generation = state.session_generation.wrapping_add(1);
            state.wire.install(tds_client_from_tokens(Vec::new()));
        }

        assert_eq!(
            finish_post_connect_txn_settings(
                dbc,
                client,
                true,
                Some((
                    mssql_tds::error::Error::ProtocolError("old session error".to_string()),
                    "old session warning".to_string(),
                )),
                "test",
            ),
            SQL_ERROR
        );

        let state = dbc.inner.lock().unwrap();
        assert!(state.server_isolation_unknown);
        assert_eq!(state.diag_records().len(), 1);
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_08003);
    }

    #[test]
    fn closing_cursors_clears_statement_diagnostics() {
        // msodbcsql's sweep calls SQLFreeStmt(SQL_CLOSE) on every statement
        // (sqlctran.cpp:302-323), and that entry point frees the statement's
        // errors before it inspects the cursor state (sqlccmd.cpp:379-380). The
        // records go even on a statement that never opened a cursor.
        use crate::test_support::TestHandles;
        use crate::{error::HasDiagnostics, handles::StmtHandle};

        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut stmt_state = stmt.inner.lock().unwrap();
            post_sql_error(&mut stmt_state, SQLSTATE_HY000, 0, "statement failed");
            assert_eq!(stmt_state.diag_records().len(), 1);
        }

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(close_all_cursors(dbc), SQL_SUCCESS);

        assert!(
            stmt.inner.lock().unwrap().diag_records().is_empty(),
            "the cursor sweep must clear diagnostics on child statements, as msodbcsql does"
        );
    }

    #[test]
    fn end_tran_sweeps_cursors_even_with_no_transaction_started() {
        // This driver advertises SQL_CB_CLOSE unconditionally, so the Driver
        // Manager marks every statement cursor-closed after a successful
        // SQLEndTran — including the autocommit no-op, where
        // `local_tran_started` is never true. If the sweep were skipped there,
        // the driver and the DM would disagree about the cursor and the
        // application would be wedged. Clearing the statement's diagnostics is
        // the observable side effect of the sweep having run.
        use crate::test_support::TestHandles;
        use crate::{error::HasDiagnostics, handles::StmtHandle};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut stmt_state = stmt.inner.lock().unwrap();
            post_sql_error(&mut stmt_state, SQLSTATE_HY000, 0, "statement failed");
        }

        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert!(!dbc.inner.lock().unwrap().local_tran_started);
        assert_eq!(end_transaction(dbc, true, "test"), SQL_SUCCESS);

        assert!(
            stmt.inner.lock().unwrap().diag_records().is_empty(),
            "the no-transaction path must still sweep cursors"
        );
    }

    #[test]
    fn reset_connection_rejects_non_yes_value() {
        // D7: only SQL_RESET_CONNECTION_YES(1) is valid; anything else is HY024.
        // Value validation runs before the connection is claimed.
        use crate::api::odbc_types::{SQL_ATTR_RESET_CONNECTION, SQL_COPT_SS_RESET_CONNECTION};
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::api::sqlstate::SQLSTATE_HY024;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        for attribute in [SQL_ATTR_RESET_CONNECTION, SQL_COPT_SS_RESET_CONNECTION] {
            let ret = unsafe { sql_set_connect_attr_w(h.dbc, attribute, 2usize as _, 0) };
            assert_eq!(ret, SQL_ERROR);
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                SQLSTATE_HY024
            );
        }
    }

    #[test]
    fn reset_connection_on_disconnected_dbc_is_08003() {
        // D7: reset on a connection that does not exist surfaces 08003, the
        // diagnostic `claim_dbc_client` posts for the disconnected case.
        use crate::api::odbc_types::{SQL_ATTR_RESET_CONNECTION, SQL_RESET_CONNECTION_YES};
        use crate::api::set_connect_attr::sql_set_connect_attr_w;
        use crate::api::sqlstate::SQLSTATE_08003;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;

        let h = TestHandles::with_env_dbc();
        let ret = unsafe {
            sql_set_connect_attr_w(
                h.dbc,
                SQL_ATTR_RESET_CONNECTION,
                SQL_RESET_CONNECTION_YES as usize as _,
                0,
            )
        };
        assert_eq!(ret, SQL_ERROR);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records()[0].sql_state,
            SQLSTATE_08003
        );
    }

    #[test]
    fn reset_connection_rejects_busy_connection() {
        // An open cursor / in-progress result set pins `active_stmt`; the reset
        // must not touch a busy connection.
        use std::ffi::c_void;

        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![]));
            state
                .wire
                .set_owner_for_test(Some(std::ptr::dangling_mut::<c_void>()));
        }

        assert_eq!(reset_connection(dbc, 1), SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_HY000);
        // The busy connection was rejected without taking the client.
        assert!(state.wire.client().is_some());
    }

    #[test]
    fn reset_connection_arms_and_clears_local_tran() {
        // A successful reset drives the acknowledging round trip, leaves the idle
        // client in place, and clears the driver-side transaction flag (D4).
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(tds_client_from_tokens(vec![
                env_change_reset_connection(),
                done_no_more(),
            ]));
            state.local_tran_started = true;
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert!(!state.local_tran_started);
        let client = state.wire.client().expect("client restored after reset");
        assert!(
            !client.is_connection_dead(),
            "a reset that was acknowledged must leave the connection reusable"
        );
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn reset_connection_rolls_back_live_transaction_first() {
        // D4: when the borrower left a live local transaction, the reset rolls it
        // back before resetting so the next borrower cannot inherit it. This is
        // the defense-in-depth branch mssql-python's own SQLEndTran normally
        // pre-empts, so it needs its own coverage: script a BeginTransaction
        // ENVCHANGE so `has_active_transaction()` is true, then assert the client
        // ends with no active transaction and an acknowledged reset.
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, env_change_rollback_transaction,
            tds_client_from_tokens_in_transaction,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            let client = tds_client_from_tokens_in_transaction(
                vec![
                    // Rollback leg: the TM request the reset issues first.
                    env_change_rollback_transaction(),
                    done_no_more(),
                    // Reset leg: the acknowledging ENVCHANGE for the reset itself.
                    env_change_reset_connection(),
                    done_no_more(),
                ],
                0xDEAD_BEEF,
            );
            assert!(
                client.has_active_transaction(),
                "precondition: the client must start with a live transaction"
            );
            state.wire.put_client_for_test(client);
            state.local_tran_started = true;
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert!(!state.local_tran_started);
        let client = state.wire.client().expect("client restored after reset");
        assert!(
            !client.has_active_transaction(),
            "the live transaction must be rolled back before the reset"
        );
        assert!(!client.is_connection_dead());
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn armed_reset_clears_the_transaction_descriptor_so_checkout_sends_no_rollback() {
        // Regression: a full RESETCONNECTION discards the server-side
        // transaction, so the driver must stop believing one is open. The
        // reachable case is mssql-python's default autocommit=False: the
        // bookkeeping transaction from `switch_to_manual_commit` leaves a live
        // descriptor with `local_tran_started == false`, so neither check-in
        // `SQLEndTran` nor the reset's own D4 rollback sends a TM request. If the
        // descriptor survived, `set_txn_isolation`'s `reopen` branch would send a
        // rollback carrying the reset bit; the server honors the bit first,
        // discards the transaction, and answers 3903 — failing every checkout.
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens_in_transaction,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            // Only the isolation SET should reach the wire: one batch, then the
            // reset acknowledgement. A stray rollback would consume these first
            // and strand the SET.
            let client = tds_client_from_tokens_in_transaction(
                vec![env_change_reset_connection(), done_no_more()],
                0xDEAD_BEEF,
            );
            assert!(client.has_active_transaction());
            state.wire.put_client_for_test(client);
            // The driver-begun transaction carries no user work.
            state.local_tran_started = false;
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        {
            let state = dbc.inner.lock().unwrap();
            let client = state.wire.client().expect("client restored after arming");
            assert!(
                !client.has_active_transaction(),
                "arming a full reset must drop the transaction the reset discards"
            );
        }

        // The pool's checkout re-apply: it must send only the SET.
        assert_eq!(
            set_txn_isolation(dbc, u64::from(SQL_TXN_READ_COMMITTED)),
            SQL_SUCCESS
        );
        let state = dbc.inner.lock().unwrap();
        let client = state.wire.client().expect("client restored");
        assert!(
            !client.reset_pending(),
            "the SET must have carried the bit and collected the acknowledgement"
        );
        assert!(!client.is_connection_dead());
    }

    #[test]
    fn failed_rollback_leaves_local_tran_started_set() {
        // The rollback failing means the reset was never armed and the server may
        // still hold the transaction. Clearing `local_tran_started` would record
        // that none is open — a lie the next operation would act on, e.g.
        // SQLDisconnect skipping its 25000 guard.
        use crate::api::sqlstate::SQLSTATE_08S01;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens_in_transaction;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            // No tokens: the rollback round trip runs dry and fails.
            state
                .wire
                .put_client_for_test(tds_client_from_tokens_in_transaction(vec![], 0xDEAD_BEEF));
            state.local_tran_started = true;
            state.database_user_name = Some(crate::handles::dbc::CachedDatabaseUserName {
                catalog: "master".to_string(),
                database_change_count: 0,
                value: "impersonated_user".to_string(),
            });
        }

        assert_eq!(reset_connection(dbc, 1), SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_08S01);
        assert!(
            state.local_tran_started,
            "a failed rollback must not clear the driver's transaction flag"
        );
        assert!(
            state.server_isolation_unknown,
            "the connection is being recycled, so the cached isolation level is no longer \
             evidence about the server even though arming failed"
        );
        assert!(
            state.database_user_name.is_none(),
            "this path returns before the post-arm block, so only the early clear can have \
             dropped the principal — and it must, since the client was handed back"
        );
    }

    #[test]
    fn reset_connection_sweeps_an_open_cursor_instead_of_rejecting() {
        // Check-in with an undrained result set is ordinary (the application
        // closed its connection without closing the cursor). Rejecting it would
        // make the connection non-poolable, so the reset sweeps cursors first
        // like every other connection-scoped operation.
        use crate::error::HasDiagnostics;
        use crate::handles::StmtHandle;
        use crate::handles::stmt::STMT_STATE_CURSOR_OPEN;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            // A statement holds an open cursor, so the connection looks busy to
            // `claim_dbc_client` until the sweep runs.
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().set_state(STMT_STATE_CURSOR_OPEN);

            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(tds_client_from_tokens(vec![
                // Drained by the cursor sweep.
                done_no_more(),
                // Collected later by the request that carries the reset bit.
                env_change_reset_connection(),
                done_no_more(),
            ]));
            state.wire.set_owner_for_test(Some(h.stmt));
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert!(state.diag_records().is_empty());
        assert!(
            state.wire.statement_owner().is_none(),
            "the sweep must release the cursor claim"
        );
        assert!(state.server_isolation_unknown);
    }

    #[test]
    fn reset_connection_arms_without_any_io() {
        // Arming performs no round trip, so it succeeds even against a client
        // with no queued tokens — that is the whole point of the no-RTT design.
        // It invalidates the isolation cache so the checkout SET cannot
        // short-circuit, and drops session-bound state immediately.
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![]));
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        let state = dbc.inner.lock().unwrap();
        assert!(state.diag_records().is_empty());
        assert!(
            state.server_isolation_unknown,
            "the reset leaves the server's isolation level unknown, so the checkout SET must emit"
        );
        let client = state.wire.client().expect("client restored after arming");
        assert!(
            client.reset_pending(),
            "the acknowledgement is outstanding until the carrying request completes"
        );
        assert!(
            !client.is_connection_dead(),
            "arming must not poison a healthy connection"
        );
    }

    #[test]
    fn reset_connection_drops_the_cached_database_user() {
        // A pooled connection is the case this protects: one borrower can
        // `EXECUTE AS USER` and prime `SQL_USER_NAME`, and the reset undoes the
        // impersonation without touching the cache. The catalog key cannot
        // notice, because the reset returns the session to the same default
        // database the entry was keyed to — so the next borrower would read the
        // previous borrower's principal.
        use crate::handles::dbc::CachedDatabaseUserName;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![]));
            state.database_user_name = Some(CachedDatabaseUserName {
                catalog: "master".to_string(),
                database_change_count: 0,
                value: "impersonated_user".to_string(),
            });
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);

        assert!(
            dbc.inner.lock().unwrap().database_user_name.is_none(),
            "the next borrower must not inherit this session's principal"
        );
    }

    /// A MARS session dropped mid-response may still be settling when the pool
    /// resets the connection: the reset waits for it rather than retiring a
    /// healthy connection, and the next request carries the reset.
    #[test]
    fn reset_connection_waits_for_a_settling_mars_session() {
        let (h, server) = mars_dbc_with_a_settling_session(Duration::from_millis(500));
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.diag_records().is_empty());
            let client = state.wire.client().unwrap();
            assert!(!client.is_connection_dead());
            assert!(client.reset_pending());
        }
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_FALSE);
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
        });
        server.wait_for_mars_resets(1);
    }

    /// A MARS connection that broke beyond recovery cannot be reset: the reset
    /// reports the broken link instead of claiming success.
    #[test]
    fn reset_connection_reports_a_broken_mars_connection() {
        let server = MockServer::start();
        let h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .client()
            .unwrap()
            .abort_mars_transport();

        assert_eq!(reset_connection(dbc, 1), SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, *b"08S01");
        assert!(state.wire.client().is_some(), "restored for teardown");
        drop(state);
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
        assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
    }

    /// A MARS reset that runs out of connection timeout waiting for a settling
    /// session fails and discards the connection. Its transaction stage passed,
    /// so no transaction is left recorded to block SQLDisconnect.
    #[test]
    fn failed_mars_reset_leaves_the_connection_disconnectable() {
        let (h, _server) = mars_dbc_with_a_settling_session(Duration::from_secs(3));
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
        // Stale: the server has no transaction, so the rollback stage passes.
        dbc.inner.lock().unwrap().local_tran_started = true;

        let started = Instant::now();
        assert_eq!(reset_connection(dbc, 1), SQL_ERROR);
        assert!(started.elapsed() < Duration::from_millis(2500));
        {
            let state = dbc.inner.lock().unwrap();
            assert_eq!(state.diag_records()[0].sql_state, *b"HYT00");
            assert!(!state.local_tran_started);
        }
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
        assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
    }

    /// A MARS reset's wait for sessions to settle gets what its rollback left
    /// of `SQL_ATTR_CONNECTION_TIMEOUT`: after a rollback answered in 1.2 of 2
    /// seconds whose last packet the server sends 1.5 seconds later, the reset
    /// fails with HYT00 at about 2.2 seconds and discards the connection,
    /// instead of succeeding at 2.7; a last packet 0.3 seconds later fits, and
    /// the next statement runs.
    #[test]
    fn mars_reset_waits_for_sessions_within_what_its_rollback_left() {
        use crate::api::odbc_types::{
            SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_SUCCESS_WITH_INFO,
        };

        for (tail, fits) in [
            (Duration::from_millis(1500), false),
            (Duration::from_millis(300), true),
        ] {
            let server = MockServer::start_with_smp_config(mssql_mock_tds::SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(tail),
                ..Default::default()
            });
            server.register_query("SELECT 1", QueryResponse::select_one());
            let h = TestHandles::with_env_dbc_stmt();
            assert_eq!(
                connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
                SQL_SUCCESS
            );
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert_eq!(
                set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
                SQL_SUCCESS
            );
            let settled = Instant::now() + Duration::from_secs(5);
            while dbc
                .inner
                .lock()
                .unwrap()
                .wire
                .client()
                .unwrap()
                .active_mars_request_count()
                > 0
            {
                assert!(Instant::now() < settled, "the BEGIN never settled");
                std::thread::sleep(Duration::from_millis(5));
            }
            server.set_tm_end_delay(false, Duration::from_millis(1200));
            assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 2), SQL_SUCCESS);
            dbc.inner.lock().unwrap().local_tran_started = true;

            let started = Instant::now();
            let rc = reset_connection(dbc, 1);
            let elapsed = started.elapsed();

            if fits {
                assert_eq!(rc, SQL_SUCCESS, "{elapsed:?}");
                exec_and_close(h.stmt, "SELECT 1");
                assert_eq!(
                    set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
                    SQL_SUCCESS_WITH_INFO,
                    "commits the SELECT's transaction with 01000"
                );
            } else {
                assert_eq!(rc, SQL_ERROR, "{elapsed:?}");
                assert_eq!(
                    dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                    *b"HYT00"
                );
                assert!(
                    (Duration::from_secs(2)..Duration::from_millis(2600)).contains(&elapsed),
                    "{elapsed:?}"
                );
                assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_TRUE);
            }
            assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
        }
    }

    /// A connection-scoped request's MARS admission counts against its
    /// `SQL_ATTR_CONNECTION_TIMEOUT`, as a statement's counts against its query
    /// timeout: admitted after 1.5 of 2 seconds, an isolation SET the server
    /// answers 1.5 seconds later fails with HYT00 instead of getting a timeout of
    /// its own, while one that fits what is left succeeds. The next request runs
    /// after either.
    #[test]
    fn mars_connection_request_charges_its_admission_to_the_connection_timeout() {
        for (answered_after, fits) in [
            (Duration::from_millis(1500), false),
            (Duration::from_millis(200), true),
        ] {
            let (h, server) = mars_dbc_awaiting_env_resync(Duration::from_millis(1500));
            server.register_query(
                ISOLATION_SQL,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(answered_after),
            );
            server.register_query("SELECT 1", QueryResponse::select_one());
            assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 2), SQL_SUCCESS);

            let started = Instant::now();
            let rc = set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE);
            let elapsed = started.elapsed();

            if fits {
                assert_eq!(rc, SQL_SUCCESS, "{elapsed:?}");
            } else {
                assert_eq!(rc, SQL_ERROR, "{elapsed:?}");
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                assert_eq!(
                    dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                    *b"HYT00"
                );
                assert!(
                    (Duration::from_secs(2)..Duration::from_millis(2900)).contains(&elapsed),
                    "{elapsed:?}"
                );
            }
            exec_and_close(h.stmt, "SELECT 1");
        }
    }

    /// All three connection claims (shared, exclusive, and idle lookup) give
    /// their wait for a MARS session what the connection timeout has left after
    /// waiting for the DBC lock, so the wait ends at the operation's deadline:
    /// with the lock held for 1.5 of 2 seconds and admission blocked behind a
    /// resync, each fails with a timeout at about 2.5 seconds rather than 3.5,
    /// while a resync that ends within the timeout admits it. Their callers
    /// read the DBC under its lock before the claim's clock starts, so the test
    /// calls the claims directly. A statement runs after each.
    #[test]
    fn mars_connection_claims_give_admission_what_the_dbc_lock_left() {
        for (kind, resync, held, fits) in [
            (
                "shared",
                Duration::from_secs(3),
                Duration::from_millis(1500),
                false,
            ),
            (
                "exclusive",
                Duration::from_secs(3),
                Duration::from_millis(1500),
                false,
            ),
            (
                "lookup",
                Duration::from_secs(3),
                Duration::from_millis(1500),
                false,
            ),
            (
                "shared",
                Duration::from_millis(500),
                Duration::from_millis(300),
                true,
            ),
            (
                "exclusive",
                Duration::from_millis(500),
                Duration::from_millis(300),
                true,
            ),
            (
                "lookup",
                Duration::from_millis(500),
                Duration::from_millis(300),
                true,
            ),
        ] {
            let (h, server) = mars_dbc_awaiting_env_resync(resync);
            server.register_query("SELECT 1", QueryResponse::select_one());
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.set_connection_timeout(2);
            let lock = dbc.inner.lock().unwrap();
            let (outcome, elapsed) = std::thread::scope(|scope| {
                let claiming = scope.spawn(|| {
                    let started = Instant::now();
                    let outcome = match kind {
                        "lookup" => match claim_idle_dbc_client(dbc, 2) {
                            Ok((lease, ..)) => Ok(release_dbc_client(dbc, lease)),
                            Err(failure) => Err(matches!(
                                failure,
                                IdleClaimFailure::Admission(TdsError::TimeoutError(_))
                            )),
                        },
                        "exclusive" => match claim_dbc_client_exclusive(dbc, "SQLEndTran", |_| {
                            PreClaimOutcome::Continue(())
                        }) {
                            Ok((lease, _, ())) => Ok(release_dbc_client(dbc, lease)),
                            Err(_) => {
                                Err(dbc.inner.lock().unwrap().diag_records()[0].sql_state
                                    == *b"HYT00")
                            }
                        },
                        _ => match claim_dbc_client(dbc, "SQLSetConnectAttrW") {
                            Ok((lease, _)) => Ok(release_dbc_client(dbc, lease)),
                            Err(_) => {
                                Err(dbc.inner.lock().unwrap().diag_records()[0].sql_state
                                    == *b"HYT00")
                            }
                        },
                    };
                    (outcome, started.elapsed())
                });
                std::thread::sleep(held);
                drop(lock);
                claiming.join().unwrap()
            });
            if fits {
                assert_eq!(outcome, Ok(true), "kind {kind}: {elapsed:?}");
                assert!(elapsed < Duration::from_secs(2), "kind {kind}: {elapsed:?}");
            } else {
                assert_eq!(outcome, Err(true), "kind {kind}: {elapsed:?}");
                assert!(
                    (Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
                    "kind {kind}: {elapsed:?}"
                );
            }
            exec_and_close(h.stmt, "SELECT 1");
        }
    }

    /// In manual-commit mode each statement begins the transaction when the
    /// server has none; two MARS statements doing so at once begin one between
    /// them.
    #[test]
    fn mars_statements_begin_one_manual_commit_transaction_between_them() {
        use crate::api::odbc_types::{SQL_AUTOCOMMIT_OFF, SqlHandle};
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;
        use mssql_tds::message::transaction_management::TransactionManagementType;

        let server = MockServer::start();
        server.set_tm_begin_delay(Duration::from_millis(300));
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        // The transaction ends without the statements seeing it.
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        dbc.runtime
            .block_on(mars.execute_shared_transaction_request(
                TransactionManagementType::Commit {
                    name: None,
                    create_txn_params: None,
                },
                ExecuteOptions::default(),
            ))
            .unwrap();

        let statements = [h.alloc_extra_stmt() as usize, h.alloc_extra_stmt() as usize];
        let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
        std::thread::scope(|scope| {
            let runs = statements.map(|stmt| {
                let sql = &sql;
                scope.spawn(move || unsafe {
                    crate::api::SQLExecDirectW(
                        stmt as SqlHandle,
                        sql.as_ptr(),
                        sql.len().try_into().unwrap(),
                    )
                })
            });
            for run in runs {
                assert_eq!(run.join().unwrap(), SQL_SUCCESS);
            }
        });
        let begins = server
            .transaction_manager_requests()
            .iter()
            .filter(|(kind, _)| *kind == TM_BEGIN_XACT)
            .count();
        assert_eq!(
            begins, 2,
            "one for manual-commit mode, one for both statements"
        );
    }

    /// A MARS statement fetched to its end hands its session back while the
    /// server may still owe the packet that ends its response; SQLEndTran's
    /// COMMIT waits for that, as SQL Server refuses it meanwhile with 3981
    /// (spec-ambiguities.md, MS-TDS 2.2.5.3.2).
    #[test]
    fn mars_commit_waits_for_a_fetched_statements_response_end() {
        use crate::api::odbc_types::{SQL_AUTOCOMMIT_OFF, SQL_NO_DATA};
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, Row, SqlDataType};

        let server = MockServer::start_with_smp_config(mssql_mock_tds::SmpMockConfig {
            empty_eom_after_response: true,
            empty_eom_delay: Some(Duration::from_millis(300)),
            ..Default::default()
        });
        server.register_query(
            "SELECT V",
            QueryResponse::new(
                vec![ColumnDefinition::new("v", SqlDataType::Int)],
                vec![Row::new(vec![ColumnValue::Int(1)])],
            ),
        );
        let h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let sql: Vec<u16> = "SELECT V".encode_utf16().collect();
        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
        });
        assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
        assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });

        assert_eq!(SQL_SUCCESS, unsafe {
            crate::api::SQLEndTran(SQL_HANDLE_DBC, h.dbc, SQL_COMMIT)
        });
        assert_eq!(server.tm_requests_beside_pending(), Vec::<u16>::new());
    }

    /// Switches to manual-commit mode made at once on a MARS connection begin
    /// one transaction between them: the first switch holds the exclusive
    /// admission fence so an overlapping second switch is rejected as busy
    /// (`HY000`), and a switch arriving once it finishes is a no-op.
    #[test]
    fn concurrent_mars_manual_commit_switches_begin_one_transaction() {
        use crate::api::odbc_types::{SQL_AUTOCOMMIT_OFF, SqlHandle};
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;

        let server = MockServer::start();
        server.set_tm_begin_delay(Duration::from_millis(400));
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let dbc_raw = h.dbc as usize;
        let (first_rc, second_rc) = std::thread::scope(|scope| {
            let first = scope.spawn(move || unsafe {
                crate::api::SQLSetConnectAttrW(
                    dbc_raw as SqlHandle,
                    SQL_ATTR_AUTOCOMMIT,
                    usize::try_from(SQL_AUTOCOMMIT_OFF).unwrap() as SqlPointer,
                    0,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !dbc
                .inner
                .lock()
                .unwrap()
                .wire
                .is_leased_to(WireOwner::Connection)
            {
                assert!(
                    Instant::now() < deadline,
                    "first switch never claimed fence"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let second_rc = set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF);
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                *b"HY000"
            );
            (first.join().unwrap(), second_rc)
        });
        assert_eq!((first_rc, second_rc), (SQL_SUCCESS, SQL_ERROR));
        // A follow-up switch after publication is a free no-op.
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let begins = server
            .transaction_manager_requests()
            .iter()
            .filter(|(kind, _)| *kind == TM_BEGIN_XACT)
            .count();
        assert_eq!(begins, 1);
    }

    /// An isolation change reopening the driver's empty transaction checks for
    /// one under the transaction lock (`begin_transaction_if_none`): if another
    /// MARS session begins one after the `SET` batch runs, the reopen finds it
    /// instead of sending a second `BEGIN`. (ODBC statements are excluded by
    /// the exclusive fence; see
    /// `mars_manual_commit_isolation_change_fences_out_a_writer_before_rollback`.)
    #[test]
    fn mars_isolation_reopen_keeps_a_transaction_another_session_began() {
        use crate::api::odbc_types::{SQL_AUTOCOMMIT_OFF, SqlHandle};
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;
        use mssql_tds::message::transaction_management::TransactionManagementType;

        let server = MockServer::start();
        let h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        let dbc_raw = h.dbc as usize;
        test_hooks::set_after_isolation_batch(move || {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc_raw as SqlHandle) };
            dbc.runtime
                .block_on(mars.execute_shared_transaction_request(
                    TransactionManagementType::Begin(CreateTxnParams {
                        level: TransactionIsolationLevel::NoChange,
                        name: None,
                    }),
                    ExecuteOptions::default(),
                ))
                .unwrap();
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        let begins = server
            .transaction_manager_requests()
            .iter()
            .filter(|(kind, _)| *kind == TM_BEGIN_XACT)
            .count();
        assert_eq!(
            begins, 2,
            "the switch's and the other session's, which the reopen found"
        );
    }

    /// A switch whose BEGIN times out beside another session's successful one
    /// leaves that transaction alone: under MARS a transaction active after a
    /// failed BEGIN can be another session's, so it is neither rolled back nor
    /// treated as a reason to retire the connection.
    #[test]
    fn mars_manual_commit_switch_that_times_out_keeps_another_sessions_transaction() {
        use crate::api::odbc_types::{SQL_AUTOCOMMIT_OFF, SQL_CD_FALSE};
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;
        use mssql_tds::message::transaction_management::TransactionManagementType;

        // Another MARS session's BEGIN answers after 1 s, and its session reads
        // the packet ending that response 0.6 s later, holding the transaction
        // lock; the ODBC switch, bounded by 1 s, times out waiting for the lock
        // with HYT00 after that BEGIN succeeded.
        let server = MockServer::start_with_smp_config(mssql_mock_tds::SmpMockConfig {
            empty_eom_after_response: true,
            empty_eom_delay: Some(Duration::from_millis(600)),
            ..Default::default()
        });
        server.set_tm_begin_delay(Duration::from_millis(1000));
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        let (other_res, switch_rc) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                dbc.runtime
                    .block_on(mars.execute_shared_transaction_request(
                        TransactionManagementType::Begin(CreateTxnParams {
                            level: TransactionIsolationLevel::NoChange,
                            name: None,
                        }),
                        ExecuteOptions::default(),
                    ))
            });
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
            let switch_rc = set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF);
            (first.join().unwrap(), switch_rc)
        });
        assert!(other_res.is_ok(), "{other_res:?}");
        assert_eq!(switch_rc, SQL_ERROR);
        assert_eq!(
            dbc.inner.lock().unwrap().diag_records()[0].sql_state,
            *b"HYT00",
            "switch must time out on the transaction lock, not divert to Busy"
        );
        assert_eq!(get_attr(&h, SQL_ATTR_CONNECTION_DEAD), SQL_CD_FALSE);
        let requests: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(requests, [TM_BEGIN_XACT], "no compensating ROLLBACK");
    }

    /// The MARS counterpart of
    /// `failed_manual_mode_begin_rolls_back_or_retires_the_started_transaction`:
    /// a switch whose BEGIN times out after its response began the transaction
    /// retires the connection, so autocommit cannot run inside it, and sends
    /// no ROLLBACK, which could silently undo another session's work in it.
    /// One that times out before anything began keeps the connection.
    #[test]
    fn mars_manual_commit_switch_failing_after_its_begin_began_retires_the_connection() {
        use crate::api::odbc_types::SQL_AUTOCOMMIT_OFF;
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;

        for began in [false, true] {
            let server = MockServer::start();
            if began {
                server.set_tm_begin_completion_delay(Duration::from_secs(3));
            } else {
                server.set_tm_begin_delay(Duration::from_secs(3));
            }
            server.register_query("SELECT 1", QueryResponse::select_one());
            let h = TestHandles::with_env_dbc_stmt();
            assert_eq!(
                connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
                SQL_SUCCESS
            );
            assert_eq!(set_attr(&h, SQL_ATTR_CONNECTION_TIMEOUT, 1), SQL_SUCCESS);
            assert_eq!(
                set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
                SQL_ERROR
            );
            {
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                let state = dbc.inner.lock().unwrap();
                assert_eq!(state.diag_records()[0].sql_state, *b"HYT00", "{began}");
                assert!(state.autocommit);
                assert_eq!(
                    state.wire.client().unwrap().is_connection_dead(),
                    began,
                    "{began}"
                );
            }
            let requests: Vec<u16> = server
                .transaction_manager_requests()
                .iter()
                .map(|(kind, _)| *kind)
                .collect();
            assert_eq!(
                requests,
                [TM_BEGIN_XACT],
                "{began}: no compensating ROLLBACK"
            );
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            assert_eq!(
                unsafe {
                    crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
                },
                if began { SQL_ERROR } else { SQL_SUCCESS },
                "{began}"
            );
        }
    }

    /// Under MARS, `switch_to_autocommit` holds an exclusive admission fence
    /// from its `had_user_txn` snapshot through publishing `autocommit = true`:
    /// a writer arriving after the `had_user_txn == false` snapshot is rejected
    /// as busy (`HY000`) instead of completing an `INSERT` that the rollback
    /// immediately undoes, and a writer already mid-execute causes the switch
    /// itself to fail as busy without rolling back that writer's transaction.
    #[test]
    fn mars_autocommit_switch_fences_out_a_writer_after_its_work_state_snapshot() {
        use crate::api::odbc_types::{
            SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_SUCCESS_WITH_INFO, SqlHandle,
        };
        use mssql_mock_tds::protocol::{TM_BEGIN_XACT, TM_COMMIT_XACT, TM_ROLLBACK_XACT};
        use std::cell::Cell;
        use std::rc::Rc;

        // Sub-case 1: writer arrives after `had_user_txn == false` snapshot,
        // before `ROLLBACK` is sent.
        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let writer = h.alloc_extra_stmt();
        let writer_rc = Rc::new(Cell::new(None));
        let writer_state = Rc::new(Cell::new([0u8; 5]));
        let record_rc = Rc::clone(&writer_rc);
        let record_state = Rc::clone(&writer_state);
        let writer_raw = writer as usize;
        let batches_before = server.mars_sql_batch_count();
        test_hooks::set_after_autocommit_decision(move || {
            let sql: Vec<u16> = "INSERT INTO t VALUES (1)".encode_utf16().collect();
            let rc = unsafe {
                crate::api::SQLExecDirectW(
                    writer_raw as SqlHandle,
                    sql.as_ptr(),
                    sql.len().try_into().unwrap(),
                )
            };
            record_rc.set(Some(rc));
            let stmt = unsafe { handle_from_raw::<StmtHandle>(writer_raw as SqlHandle) };
            let state = stmt.inner.lock().unwrap();
            if let Some(diag) = state.diag_records.first() {
                record_state.set(diag.sql_state);
            }
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS
        );
        assert_eq!(
            writer_rc.get(),
            Some(SQL_ERROR),
            "writer must be fenced out instead of completing an INSERT that gets rolled back"
        );
        assert_eq!(writer_state.get(), *b"HY000");
        assert_eq!(
            server.mars_sql_batch_count() - batches_before,
            0,
            "fenced writer must send no INSERT batch during the switch"
        );
        let tm: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(tm, [TM_BEGIN_XACT, TM_ROLLBACK_XACT]);
        assert_eq!(get_attr(&h, SQL_ATTR_AUTOCOMMIT), SQL_AUTOCOMMIT_ON);

        // Retrying the INSERT after the switch runs in autocommit mode cleanly.
        exec_and_close(writer, "INSERT INTO t VALUES (1)");
        assert_eq!(server.mars_sql_batch_count() - batches_before, 1);

        // Sub-case 2: a writer already holds a MARS statement lease (started
        // right after `sweep_cursors` finished, before the exclusive claim)
        // when `switch_to_autocommit` claims the wire; the switch is rejected
        // as busy without rolling back, and once the writer finishes the next
        // switch commits its work.
        let server = MockServer::start();
        server.register_query(
            "INSERT SLOW",
            QueryResponse::select_one().with_delay(Duration::from_millis(600)),
        );
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let dbc_raw = h.dbc as usize;
        let writer = h.alloc_extra_stmt();
        let writer_raw = writer as usize;
        let writing_slot: Rc<std::cell::RefCell<Option<std::thread::JoinHandle<SqlReturn>>>> =
            Rc::new(std::cell::RefCell::new(None));
        let slot_for_hook = Rc::clone(&writing_slot);
        test_hooks::set_after_ending_sweep(move || {
            let writing = std::thread::spawn(move || {
                let sql: Vec<u16> = "INSERT SLOW".encode_utf16().collect();
                unsafe {
                    crate::api::SQLExecDirectW(
                        writer_raw as SqlHandle,
                        sql.as_ptr(),
                        sql.len().try_into().unwrap(),
                    )
                }
            });
            let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc_raw as SqlHandle) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while !dbc
                .inner
                .lock()
                .unwrap()
                .wire
                .owns_statement(writer_raw as SqlHandle)
            {
                assert!(
                    Instant::now() < deadline,
                    "writer never claimed its MARS slot"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            *slot_for_hook.borrow_mut() = Some(writing);
        });
        let switch_rc = set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON);
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let switch_state = dbc
            .inner
            .lock()
            .unwrap()
            .diag_records()
            .first()
            .map(|d| d.sql_state);
        let autocommit_after = get_attr(&h, SQL_ATTR_AUTOCOMMIT);
        let writing = writing_slot
            .borrow_mut()
            .take()
            .expect("after_ending_sweep hook must have run");
        let writer_rc = writing.join().unwrap();
        assert_eq!(
            switch_rc, SQL_ERROR,
            "switch must not roll back an in-flight writer's transaction"
        );
        assert_eq!(switch_state, Some(*b"HY000"));
        assert_eq!(autocommit_after, SQL_AUTOCOMMIT_OFF);
        assert_eq!(writer_rc, SQL_SUCCESS);
        assert_eq!(unsafe { crate::api::SQLCloseCursor(writer) }, SQL_SUCCESS);
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS_WITH_INFO,
            "after the writer completes, switching to autocommit commits its work"
        );
        let tm: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(tm, [TM_BEGIN_XACT, TM_COMMIT_XACT]);
    }

    /// Under MARS, `switch_to_manual_commit` holds the exclusive fence through
    /// publishing `autocommit = false`, so a writer cannot run an `INSERT`
    /// inside the newly opened transaction while `autocommit` still reads true
    /// and then have `local_tran_started` published as `false`.
    #[test]
    fn mars_manual_commit_switch_fences_out_a_writer_before_publication() {
        use crate::api::odbc_types::{
            SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_SUCCESS_WITH_INFO, SqlHandle,
        };
        use mssql_mock_tds::protocol::{TM_BEGIN_XACT, TM_COMMIT_XACT};
        use std::cell::Cell;
        use std::rc::Rc;

        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let writer = h.alloc_extra_stmt();
        let writer_rc = Rc::new(Cell::new(None));
        let record_rc = Rc::clone(&writer_rc);
        let writer_raw = writer as usize;
        let batches_before = server.mars_sql_batch_count();
        test_hooks::set_after_manual_commit_begin(move || {
            let sql: Vec<u16> = "INSERT INTO t VALUES (1)".encode_utf16().collect();
            record_rc.set(Some(unsafe {
                crate::api::SQLExecDirectW(
                    writer_raw as SqlHandle,
                    sql.as_ptr(),
                    sql.len().try_into().unwrap(),
                )
            }));
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        assert_eq!(writer_rc.get(), Some(SQL_ERROR));
        assert_eq!(server.mars_sql_batch_count() - batches_before, 0);

        exec_and_close(writer, "INSERT INTO t VALUES (1)");
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS_WITH_INFO
        );
        let tm: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(tm, [TM_BEGIN_XACT, TM_COMMIT_XACT]);
    }

    /// Under MARS, `SQLEndTran` holds the exclusive fence through publishing
    /// `local_tran_started = false`, so a writer cannot run an `INSERT` into
    /// the auto-begun next transaction and have `local_tran_started` wiped back
    /// to `false` (which would cause a subsequent autocommit switch to silently
    /// roll it back).
    #[test]
    fn mars_end_transaction_fences_out_a_writer_before_publication() {
        use crate::api::odbc_types::{
            SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_SUCCESS_WITH_INFO, SqlHandle,
        };
        use mssql_mock_tds::protocol::{TM_BEGIN_XACT, TM_COMMIT_XACT};
        use std::cell::Cell;
        use std::rc::Rc;

        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let first = h.alloc_extra_stmt();
        let writer = h.alloc_extra_stmt();
        exec_and_close(first, "INSERT INTO t VALUES (1)");

        let writer_rc = Rc::new(Cell::new(None));
        let record_rc = Rc::clone(&writer_rc);
        let writer_raw = writer as usize;
        let batches_before = server.mars_sql_batch_count();
        test_hooks::set_after_end_transaction_tm(move || {
            let sql: Vec<u16> = "INSERT INTO t VALUES (1)".encode_utf16().collect();
            record_rc.set(Some(unsafe {
                crate::api::SQLExecDirectW(
                    writer_raw as SqlHandle,
                    sql.as_ptr(),
                    sql.len().try_into().unwrap(),
                )
            }));
        });
        assert_eq!(
            unsafe { crate::api::SQLEndTran(SQL_HANDLE_DBC, h.dbc, SQL_COMMIT) },
            SQL_SUCCESS
        );
        assert_eq!(writer_rc.get(), Some(SQL_ERROR));
        assert_eq!(server.mars_sql_batch_count() - batches_before, 0);

        exec_and_close(writer, "INSERT INTO t VALUES (1)");
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS_WITH_INFO
        );
        let tm: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(tm, [TM_BEGIN_XACT, TM_COMMIT_XACT, TM_COMMIT_XACT]);
    }

    /// Under MARS in manual-commit mode, `SQL_ATTR_TXN_ISOLATION` holds the
    /// exclusive fence across rolling back the empty driver-begun transaction,
    /// applying the `SET`, and reopening it, so a writer cannot complete an
    /// `INSERT` after the `local_tran_started == false` check and have it
    /// silently rolled back.
    #[test]
    fn mars_manual_commit_isolation_change_fences_out_a_writer_before_rollback() {
        use crate::api::odbc_types::{
            SQL_AUTOCOMMIT_OFF, SQL_AUTOCOMMIT_ON, SQL_SUCCESS_WITH_INFO, SqlHandle,
        };
        use mssql_mock_tds::protocol::{TM_BEGIN_XACT, TM_COMMIT_XACT, TM_ROLLBACK_XACT};
        use std::cell::Cell;
        use std::rc::Rc;

        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
            SQL_SUCCESS
        );
        let writer = h.alloc_extra_stmt();
        let writer_rc = Rc::new(Cell::new(None));
        let record_rc = Rc::clone(&writer_rc);
        let writer_raw = writer as usize;
        let batches_before = server.mars_sql_batch_count();
        test_hooks::set_after_isolation_claim(move || {
            let sql: Vec<u16> = "INSERT INTO t VALUES (1)".encode_utf16().collect();
            record_rc.set(Some(unsafe {
                crate::api::SQLExecDirectW(
                    writer_raw as SqlHandle,
                    sql.as_ptr(),
                    sql.len().try_into().unwrap(),
                )
            }));
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(writer_rc.get(), Some(SQL_ERROR));
        // Only the SET TRANSACTION ISOLATION LEVEL batch ran, not the fenced INSERT.
        assert_eq!(server.mars_sql_batch_count() - batches_before, 1);

        exec_and_close(writer, "INSERT INTO t VALUES (1)");
        assert_eq!(
            set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON),
            SQL_SUCCESS_WITH_INFO
        );
        let tm: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(
            tm,
            [
                TM_BEGIN_XACT,
                TM_ROLLBACK_XACT,
                TM_BEGIN_XACT,
                TM_COMMIT_XACT
            ]
        );

        // Sub-case 2: autocommit mode where an active server transaction is
        // already open (e.g. raw BEGIN TRAN or a switch that raced the initial
        // lock); `set_txn_isolation` upgrades its shared lease to the exclusive
        // fence before rolling back, still excluding a concurrent writer.
        use mssql_tds::message::transaction_management::TransactionManagementType;
        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        dbc.runtime
            .block_on(mars.execute_shared_transaction_request(
                TransactionManagementType::Begin(CreateTxnParams {
                    level: TransactionIsolationLevel::NoChange,
                    name: None,
                }),
                ExecuteOptions::default(),
            ))
            .unwrap();
        let writer = h.alloc_extra_stmt();
        let writer_rc = Rc::new(Cell::new(None));
        let record_rc = Rc::clone(&writer_rc);
        let writer_raw = writer as usize;
        let batches_before = server.mars_sql_batch_count();
        test_hooks::set_after_isolation_claim(move || {
            let sql: Vec<u16> = "INSERT INTO t VALUES (1)".encode_utf16().collect();
            record_rc.set(Some(unsafe {
                crate::api::SQLExecDirectW(
                    writer_raw as SqlHandle,
                    sql.as_ptr(),
                    sql.len().try_into().unwrap(),
                )
            }));
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        assert_eq!(writer_rc.get(), Some(SQL_ERROR));
        assert_eq!(server.mars_sql_batch_count() - batches_before, 1);
    }

    #[test]
    fn mars_isolation_shared_claim_does_not_rollback_a_new_sibling_transaction() {
        use mssql_mock_tds::protocol::TM_BEGIN_XACT;
        use mssql_tds::message::transaction_management::TransactionManagementType;

        let server = MockServer::start();
        server.register_query("INSERT INTO t VALUES (1)", QueryResponse::select_one());
        let mut h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().unwrap();
        let dbc_raw = h.dbc as usize;
        let writer_raw = h.alloc_extra_stmt() as usize;
        test_hooks::set_after_isolation_claim(move || {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(dbc_raw as SqlHandle) };
            dbc.runtime
                .block_on(mars.execute_shared_transaction_request(
                    TransactionManagementType::Begin(CreateTxnParams {
                        level: TransactionIsolationLevel::NoChange,
                        name: None,
                    }),
                    ExecuteOptions::default(),
                ))
                .unwrap();
            exec_and_close(writer_raw as SqlHandle, "INSERT INTO t VALUES (1)");
        });
        assert_eq!(
            set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
            SQL_SUCCESS
        );
        let requests: Vec<u16> = server
            .transaction_manager_requests()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(requests, [TM_BEGIN_XACT]);
        assert_eq!(server.mars_sql_batch_count(), 2);
        server.assert_no_protocol_violations();
    }

    #[test]
    fn unacknowledged_reset_poisons_client_on_the_carrying_request() {
        // The carrying request is where a failed reset surfaces, and `TdsClient`
        // is what detects it: if the batch's response lacks the ResetConnection
        // ENVCHANGE the session was never reset, so the client fails the request
        // and marks itself dead. This driver only has to map that to 08S01 so
        // the pool discards the connection, while restoring the client so
        // SQLDisconnect can still tear it down.
        use crate::api::sqlstate::SQLSTATE_08S01;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            // The batch completes, but with no ResetConnection acknowledgement.
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![done_no_more()]));
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        // The pool's checkout re-apply of READ COMMITTED carries the armed bit.
        assert_eq!(
            set_txn_isolation(dbc, u64::from(SQL_TXN_READ_COMMITTED)),
            SQL_ERROR
        );

        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_08S01);
        assert!(
            state.server_isolation_unknown,
            "the SET never took effect, so the server's isolation level is still unknown"
        );
        let client = state.wire.client().expect("client restored for teardown");
        assert!(
            client.is_connection_dead(),
            "an unacknowledged reset must poison the client so the pool discards it"
        );
    }

    #[test]
    fn armed_reset_suppresses_the_isolation_short_circuit() {
        // The same-value short circuit would normally skip the checkout SET when
        // the borrower never changed isolation (D6). A reset leaves the server's
        // isolation level unknown — SQL Server's reset does not restore it (D9)
        // — so the SET must emit anyway, proven here by the reset being
        // acknowledged, which only happens on a real round trip.
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(tds_client_from_tokens(vec![
                env_change_reset_connection(),
                done_no_more(),
            ]));
            // The borrower never changed isolation: the cache already holds the
            // value the pool is about to re-apply.
            state.txn_isolation = SQL_TXN_READ_COMMITTED;
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        assert_eq!(
            set_txn_isolation(dbc, u64::from(SQL_TXN_READ_COMMITTED)),
            SQL_SUCCESS
        );

        let state = dbc.inner.lock().unwrap();
        assert!(
            !state.server_isolation_unknown,
            "the SET reached the server, so the cache and the session agree again"
        );
        let client = state.wire.client().expect("client restored");
        assert!(
            !client.reset_pending(),
            "the SET must have emitted and collected the reset acknowledgement"
        );
        assert!(!client.is_connection_dead());
    }

    #[test]
    fn a_reset_armed_mid_flight_is_not_cleared_by_the_older_isolation_set() {
        // Race guard: a checkout SET can read the invalidation, claim the client,
        // and reach the server *before* a concurrent `reset_connection` arms its
        // reset. If that older SET then cleared the flag, the next same-value
        // checkout SET would short-circuit against a session the newer reset had
        // made unknown again — recreating the cross-borrower isolation leak.
        //
        // The interleaving lives inside the SET's own round trip, so the guard is
        // driven directly: the arm bumps the generation the SET captured before
        // it sent.
        //
        // This exercises the helper, not `set_txn_isolation`'s capture *ordering*
        // — reorder that capture to after the round trip and this test still
        // passes. Forcing the real interleaving needs two threads racing a live
        // round trip, which the scripted transport cannot express; the ordering
        // is pinned by the comment at the capture site instead.
        use crate::test_support::TestHandles;

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut state = dbc.inner.lock().unwrap();

        let captured = state.reset_generation;
        // A reset arms while the SET is on the wire, exactly as
        // `reset_connection` does on its success path.
        state.server_isolation_unknown = true;
        state.reset_generation = state.reset_generation.wrapping_add(1);

        assert!(
            !settle_isolation_invalidation(&mut state, captured),
            "a SET that predates the newer reset must not report the cache trusted"
        );
        assert!(
            state.server_isolation_unknown,
            "the newer reset's invalidation must survive the older SET"
        );

        // The SET issued *after* that arm does satisfy it.
        let captured = state.reset_generation;
        assert!(settle_isolation_invalidation(&mut state, captured));
        assert!(!state.server_isolation_unknown);
    }

    #[test]
    fn arming_a_reset_bumps_the_generation_and_reasserts_the_invalidation() {
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let before = {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![]));
            state.reset_generation
        };

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);

        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.reset_generation, before.wrapping_add(1));
        assert!(state.server_isolation_unknown);
    }

    #[test]
    fn reset_then_checkout_isolation_reapplies_read_committed() {
        // D9/B4: a borrower raised isolation to SERIALIZABLE via the attribute.
        // At checkout the pool resets (acked eagerly here) and re-applies READ
        // COMMITTED, which `sp_reset_connection` does not restore. The isolation
        // SET differs from the cached SERIALIZABLE, so it emits a real batch and
        // the cached level lands back at READ COMMITTED.
        use crate::api::odbc_types::SQL_TXN_READ_COMMITTED as READ_COMMITTED;
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(tds_client_from_tokens(vec![
                // SET TRANSACTION ISOLATION LEVEL SERIALIZABLE
                done_no_more(),
                // reset round trip
                env_change_reset_connection(),
                done_no_more(),
                // SET TRANSACTION ISOLATION LEVEL READ COMMITTED
                done_no_more(),
            ]));
        }

        assert_eq!(
            set_txn_isolation(dbc, u64::from(SQL_TXN_SERIALIZABLE)),
            SQL_SUCCESS
        );
        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        assert_eq!(
            set_txn_isolation(dbc, u64::from(READ_COMMITTED)),
            SQL_SUCCESS
        );

        let state = dbc.inner.lock().unwrap();
        assert_eq!(
            state.txn_isolation, READ_COMMITTED,
            "checkout must re-apply READ COMMITTED after the reset"
        );
        assert!(
            !state.wire.client().unwrap().is_connection_dead(),
            "the connection stays reusable across reset + isolation re-apply"
        );
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn checkout_cycle_reuses_one_physical_connection() {
        // B5: the mssql-python checkout lifecycle on a single physical client —
        // acquire (reset, eagerly acked) → setautocommit(False) (begin-txn) →
        // check-in → next acquire (reset again). One scripted client services the
        // whole sequence, proving the same physical connection is reused and stays
        // reusable rather than being reconnected underneath.
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_reset_connection, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state.wire.put_client_for_test(tds_client_from_tokens(vec![
                // acquire: reset round trip
                env_change_reset_connection(),
                done_no_more(),
                // setautocommit(False): begin transaction
                done_no_more(),
                // setautocommit(True) on the way back: no active txn, no I/O
                // next acquire: reset round trip
                env_change_reset_connection(),
                done_no_more(),
            ]));
        }

        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);
        assert_eq!(
            set_autocommit(dbc, u64::from(SQL_AUTOCOMMIT_OFF)),
            SQL_SUCCESS
        );
        assert!(!dbc.inner.lock().unwrap().autocommit);
        assert_eq!(
            set_autocommit(dbc, u64::from(SQL_AUTOCOMMIT_ON)),
            SQL_SUCCESS
        );
        assert!(dbc.inner.lock().unwrap().autocommit);
        assert_eq!(reset_connection(dbc, 1), SQL_SUCCESS);

        let state = dbc.inner.lock().unwrap();
        let client = state
            .wire
            .client()
            .expect("same client reused across cycle");
        assert!(!client.is_connection_dead());
        assert!(state.diag_records().is_empty());
    }

    #[test]
    fn enabling_autocommit_commits_user_work_and_publishes_the_warning() {
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_commit_transaction, tds_client_from_tokens_in_transaction,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens_in_transaction(
                    vec![env_change_commit_transaction(), done_no_more()],
                    0xDEAD_BEEF,
                ));
            state.autocommit = false;
            state.local_tran_started = true;
        }

        assert_eq!(
            set_autocommit(dbc, u64::from(SQL_AUTOCOMMIT_ON)),
            SQL_SUCCESS_WITH_INFO
        );

        let state = dbc.inner.lock().unwrap();
        assert!(state.autocommit);
        assert!(!state.local_tran_started);
        assert!(
            !state
                .wire
                .client()
                .expect("client restored after commit")
                .has_active_transaction()
        );
        assert_eq!(state.diag_records().len(), 1);
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_01000);
    }

    #[test]
    fn failed_autocommit_commit_does_not_strand_the_local_transaction_flag() {
        use crate::error::HasDiagnostics;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens_in_transaction;

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens_in_transaction(
                    Vec::new(),
                    0xDEAD_BEEF,
                ));
            state.autocommit = false;
            state.local_tran_started = true;
        }

        assert_eq!(set_autocommit(dbc, u64::from(SQL_AUTOCOMMIT_ON)), SQL_ERROR);

        let state = dbc.inner.lock().unwrap();
        assert!(!state.autocommit);
        assert!(
            !state.local_tran_started,
            "a failed commit must not leave SQLDisconnect blocked by stale bookkeeping"
        );
        assert_eq!(state.diag_records().len(), 1);
        assert_eq!(state.diag_records()[0].sql_state, SQLSTATE_08007);
    }

    /// The AB#47510 guard on the `SQLDisconnect` rollback. A host that
    /// disconnects from a static destructor or `onexit` handler reaches this
    /// after the loader has terminated the runtime's worker, where
    /// `block_on(rollback_transaction())` can never complete. The flag is
    /// threaded in because a live test process always reads it as `false`;
    /// without that seam this arm is dead code under test.
    ///
    /// The transaction is left open on the client, which is what proves no
    /// rollback was sent — the server discards it when the socket closes.
    #[test]
    fn rollback_before_disconnect_skips_the_round_trip_while_the_process_is_exiting() {
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_rollback_transaction, tds_client_from_tokens_in_transaction,
        };

        let h = TestHandles::with_env_dbc();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        {
            let mut state = dbc.inner.lock().unwrap();
            // Queued so a rollback that *is* sent completes and clears the
            // transaction. That is what makes "still active" below evidence of
            // a skip rather than of a round-trip that merely failed.
            state
                .wire
                .put_client_for_test(tds_client_from_tokens_in_transaction(
                    vec![env_change_rollback_transaction(), done_no_more()],
                    1,
                ));
            state.local_tran_started = true;
        }

        rollback_before_disconnect_inner(dbc, true);

        let state = dbc.inner.lock().unwrap();
        let client = state
            .wire
            .client()
            .expect("the client must be handed back so teardown stays consistent");
        assert!(
            client.has_active_transaction(),
            "the transaction must be left open — a skipped rollback sends nothing"
        );
        assert!(
            state.diag_records().is_empty(),
            "this path is best-effort and must post no diagnostic"
        );
    }

    /// AB#49225: an execute while a connection-scoped operation holds the
    /// client must get the busy error.
    /// `SQLDisconnect` and a reconnect can land while a connection-scoped
    /// operation has the session checked out. The operation's outcome belonged
    /// to the torn-down session, so none of it may reach the replacement.
    #[test]
    fn an_operation_whose_session_ended_records_nothing_on_the_replacement() {
        use crate::error::HasDiagnostics;
        use crate::test_support::{TestHandles, connect_mock_server};
        use mssql_tds::test_client_support::tds_client_from_tokens;
        use std::time::{Duration, Instant};

        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _server = connect_mock_server(
            dbc,
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            mssql_mock_tds::QueryResponse::select_one().with_delay(Duration::from_millis(500)),
        );
        let before = dbc.inner.lock().unwrap().txn_isolation;

        let rc = std::thread::scope(|scope| {
            let set = scope.spawn(|| set_txn_isolation(dbc, u64::from(SQL_TXN_SERIALIZABLE)));
            let deadline = Instant::now() + Duration::from_secs(2);
            while dbc.inner.lock().unwrap().wire.client().is_some() {
                assert!(
                    Instant::now() < deadline,
                    "the SET never checked out the session"
                );
                std::thread::yield_now();
            }
            let mut state = dbc.inner.lock().unwrap();
            drop(state.wire.uninstall());
            state.wire.install(tds_client_from_tokens(Vec::new()));
            drop(state);
            set.join().unwrap()
        });

        assert_eq!(rc, SQL_ERROR);
        let state = dbc.inner.lock().unwrap();
        assert_eq!(state.txn_isolation, before);
        assert!(
            state.wire.client().is_some(),
            "the replacement keeps its client"
        );
        assert_eq!(
            state.diag_records().last().unwrap().sql_state,
            ERR_CONNECTION_DOES_NOT_EXIST.state
        );
    }

    #[test]
    fn a_connection_operation_in_flight_reports_busy_to_an_execute() {
        use crate::api::exec_common::{claim_connection_unbounded, return_client_idle};
        use crate::api::sqlstate::ERR_CONNECTION_BUSY;
        use crate::handles::wire::WireLease;
        use crate::test_support::TestHandles;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        type Claim = fn(&DbcHandle) -> WireLease;
        let claims: [(&str, Claim); 2] = [
            ("SQLEndTran", |dbc| {
                claim_dbc_client(dbc, "SQLEndTran").unwrap().0
            }),
            ("SQL_USER_NAME / alias-type lookup", |dbc| {
                try_claim_idle_dbc_client(dbc, 0).unwrap().0
            }),
        ];
        for (name, claim) in claims {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(Vec::new()));

            let lease = claim(dbc);
            assert!(
                matches!(
                    claim_connection_unbounded(dbc, stmt, h.stmt, "SQLExecDirectW"),
                    Err(SQL_ERROR)
                ),
                "{name}"
            );
            {
                let ss = stmt.inner.lock().unwrap();
                assert_eq!(ss.diag_records.len(), 1, "{name}");
                assert!(
                    ss.diag_records[0]
                        .message
                        .ends_with(ERR_CONNECTION_BUSY.text),
                    "{name}: {}",
                    ss.diag_records[0].message
                );
            }

            assert!(release_dbc_client(dbc, lease));
            let lease = claim_connection_unbounded(dbc, stmt, h.stmt, "SQLExecDirectW")
                .unwrap_or_else(|_| panic!("{name}: the released wire must be claimable"));
            return_client_idle(dbc, h.stmt, lease);
        }
    }

    mod auto_begin {
        use super::*;
        use crate::api::odbc_types::{SQL_CLOSE, SQL_COPT_SS_AUTOBEGINTXN, SQL_HANDLE_ENV};
        use mssql_mock_tds::protocol::{
            BEGIN_NEXT_XACT_DESCRIPTOR, TM_BEGIN_NEW_XACT, TM_BEGIN_XACT, TM_COMMIT_XACT,
            TM_ROLLBACK_XACT,
        };

        const NO_BEGIN: Option<u8> = Some(0);

        fn fixture() -> (TestHandles, MockServer) {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let server =
                connect_mock_server(dbc, ISOLATION_SQL, QueryResponse::new(vec![], vec![]));
            (h, server)
        }

        fn exec(h: &TestHandles, sql: &str) {
            let sql: Vec<u16> = sql.encode_utf16().collect();
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len().try_into().unwrap())
            });
            assert_eq!(SQL_SUCCESS, unsafe {
                crate::api::SQLFreeStmt(h.stmt, SQL_CLOSE)
            });
        }

        fn end_tran(h: &TestHandles, commit: bool) -> SqlReturn {
            let completion = if commit { SQL_COMMIT } else { SQL_ROLLBACK };
            unsafe { crate::api::SQLEndTran(SQL_HANDLE_DBC, h.dbc, completion) }
        }

        /// `(local_tran_started, has_active_transaction())`.
        fn txn_state(h: &TestHandles) -> (bool, bool) {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let state = dbc.inner.lock().unwrap();
            let active = state.wire.client().unwrap().has_active_transaction();
            (state.local_tran_started, active)
        }

        fn requests_since(server: &MockServer, from: usize) -> Vec<(u16, Option<u8>)> {
            server.transaction_manager_requests()[from..].to_vec()
        }

        #[test]
        fn end_tran_begins_the_next_transaction_in_the_same_request() {
            for (on_env, commit, request) in [
                (false, true, TM_COMMIT_XACT),
                (false, false, TM_ROLLBACK_XACT),
                (true, true, TM_COMMIT_XACT),
            ] {
                let (h, server) = fixture();
                begin_user_transaction(&h);
                let from = server.transaction_manager_requests().len();
                let rc = if on_env {
                    unsafe { crate::api::SQLEndTran(SQL_HANDLE_ENV, h.env, SQL_COMMIT) }
                } else {
                    end_tran(&h, commit)
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(
                    requests_since(&server, from),
                    [(request, Some(TM_BEGIN_NEW_XACT))]
                );
                assert_eq!(txn_state(&h), (false, true), "no user work yet");

                let from = server.transaction_manager_requests().len();
                exec(&h, "SELECT 1");
                assert!(
                    requests_since(&server, from).is_empty(),
                    "no separate BEGIN"
                );
                assert_eq!(
                    server.request_transaction_descriptors().last(),
                    Some(&BEGIN_NEXT_XACT_DESCRIPTOR),
                    "the statement runs in the transaction the commit began"
                );
                assert_eq!(txn_state(&h), (true, true));
            }
        }

        #[test]
        fn autobegin_off_leaves_the_begin_to_the_next_statement() {
            let (h, server) = fixture();
            assert_eq!(set_attr(&h, SQL_COPT_SS_AUTOBEGINTXN, 0), SQL_SUCCESS);
            begin_user_transaction(&h);
            let from = server.transaction_manager_requests().len();
            assert_eq!(end_tran(&h, true), SQL_SUCCESS);
            assert_eq!(txn_state(&h), (false, false));
            exec(&h, "SELECT 1");
            assert_eq!(
                requests_since(&server, from),
                [(TM_COMMIT_XACT, NO_BEGIN), (TM_BEGIN_XACT, None)]
            );
            assert_eq!(txn_state(&h), (true, true));
        }

        #[test]
        fn autobegin_is_unchecked_settable_before_connect_and_write_only() {
            use crate::error::HasDiagnostics;
            let h = TestHandles::with_env_dbc();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            assert!(dbc.inner.lock().unwrap().auto_begin_txn, "on by default");
            // msodbcsql reads the stored UINT_PTR through a 32-bit BOOL.
            let mut cases = vec![(0usize, false), (7, true), (0, false), (1, true)];
            #[cfg(target_pointer_width = "64")]
            cases.push((1 << 32, false));
            for (value, expected) in cases {
                let rc = unsafe {
                    crate::api::SQLSetConnectAttrW(
                        h.dbc,
                        SQL_COPT_SS_AUTOBEGINTXN,
                        value as SqlPointer,
                        0,
                    )
                };
                assert_eq!(rc, SQL_SUCCESS, "{value:#x}");
                assert_eq!(
                    dbc.inner.lock().unwrap().auto_begin_txn,
                    expected,
                    "{value:#x}"
                );
            }
            let mut value = 0u32;
            let rc = unsafe {
                crate::api::SQLGetConnectAttrW(
                    h.dbc,
                    SQL_COPT_SS_AUTOBEGINTXN,
                    std::ptr::from_mut(&mut value).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, SQL_ERROR);
            assert_eq!(
                dbc.inner.lock().unwrap().diag_records()[0].sql_state,
                *b"HY092"
            );
        }

        #[test]
        fn end_tran_without_new_work_sends_nothing_and_keeps_the_replacement() {
            let (h, server) = fixture();
            begin_user_transaction(&h);
            assert_eq!(end_tran(&h, true), SQL_SUCCESS);
            let from = server.transaction_manager_requests().len();
            for commit in [false, true, false] {
                assert_eq!(end_tran(&h, commit), SQL_SUCCESS);
            }
            assert!(requests_since(&server, from).is_empty());
            assert_eq!(txn_state(&h), (false, true));
        }

        #[test]
        fn autocommit_on_after_end_tran_rolls_back_the_replacement_without_a_warning() {
            let (h, server) = fixture();
            begin_user_transaction(&h);
            assert_eq!(end_tran(&h, true), SQL_SUCCESS);
            let from = server.transaction_manager_requests().len();
            let rc = set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_ON);
            assert_eq!(rc, SQL_SUCCESS);
            assert_eq!(
                requests_since(&server, from),
                [(TM_ROLLBACK_XACT, NO_BEGIN)]
            );
            assert_eq!(txn_state(&h), (false, false));
        }

        #[test]
        fn disconnect_after_end_tran_is_allowed_and_sends_nothing() {
            for (switch_only, commit) in [(false, false), (false, true), (true, false)] {
                let (h, server) = fixture();
                if switch_only {
                    assert_eq!(
                        set_attr(&h, SQL_ATTR_AUTOCOMMIT, SQL_AUTOCOMMIT_OFF),
                        SQL_SUCCESS
                    );
                } else {
                    begin_user_transaction(&h);
                    assert_eq!(end_tran(&h, commit), SQL_SUCCESS);
                }
                assert_eq!(txn_state(&h), (false, true));
                let from = server.transaction_manager_requests().len();
                assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
                assert!(
                    requests_since(&server, from).is_empty(),
                    "the server rolls the empty transaction back at socket close"
                );
            }
        }

        #[test]
        fn isolation_change_after_end_tran_reopens_the_replacement_under_the_new_level() {
            let (h, server) = fixture();
            begin_user_transaction(&h);
            assert_eq!(end_tran(&h, true), SQL_SUCCESS);
            let from = server.transaction_manager_requests().len();
            assert_eq!(
                set_attr(&h, SQL_ATTR_TXN_ISOLATION, SQL_TXN_SERIALIZABLE),
                SQL_SUCCESS
            );
            assert_eq!(
                requests_since(&server, from),
                [(TM_ROLLBACK_XACT, NO_BEGIN), (TM_BEGIN_XACT, None)]
            );
            assert_eq!(txn_state(&h), (false, true));
        }
    }
}
