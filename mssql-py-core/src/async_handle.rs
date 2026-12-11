// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Revocable physical ownership shared by async connections, cursors, and work.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mssql_tds::connection::tds_client::{
    ExecuteOptions, PreparedStatement, ResultSet, StatementId, StatementResult,
    StreamedParamStatus, TdsClient, TdsRequest,
};
use mssql_tds::core::TdsResult;
use mssql_tds::datatypes::row_writer::RowWriter;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::error::{Error, SqlInfoMessage, TimeoutErrorType};
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use mssql_tds::query::metadata::ColumnMetadata;
use pyo3::prelude::*;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard, OwnedMutexGuard, watch};
use tokio::time::{Instant, timeout_at};
use tracing::instrument::WithSubscriber;

use crate::async_errors::{OperationalError, map_pool_error, map_tds_error};
use crate::async_session::{AsyncConnectionState, ClaimError, CursorId, OperationId};
use crate::pool::session::PoolLease;

pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(crate) enum CloseMode {
    Rollback,
    Commit,
}

pub(crate) type CloseResult = Result<(), Arc<PyErr>>;
type CloseReceiver = watch::Receiver<Option<CloseResult>>;

pub(crate) fn check_cleanup_deadline(deadline: Instant) -> TdsResult<()> {
    if Instant::now() >= deadline {
        return Err(Error::TimeoutError(TimeoutErrorType::String(
            "Connection cleanup timed out; connection discarded".to_owned(),
        )));
    }
    Ok(())
}

struct CloseCompletion {
    state: Arc<AsyncConnectionState>,
    sender: watch::Sender<Option<CloseResult>>,
    completed: bool,
}

impl Drop for CloseCompletion {
    fn drop(&mut self) {
        if !self.completed {
            self.state.mark_broken();
            self.state.mark_closed();
            self.sender
                .send_replace(Some(Err(Arc::new(OperationalError::new_err(
                    "Connection cleanup was interrupted; connection discarded",
                )))));
        }
    }
}

/// Unique physical ownership behind one revocable logical cell.
pub(crate) enum ConnHandle {
    Direct(Box<TdsClient>),
    Pooled(Box<PoolLease>),
}

impl ConnHandle {
    /// Borrow the physical client without transferring ownership out of its handle.
    pub(crate) fn client_mut(&mut self) -> &mut TdsClient {
        match self {
            Self::Direct(client) => client,
            Self::Pooled(lease) => lease.client_mut(),
        }
    }
}

/// Per-cursor execution guard abstracting single-session [`TdsClient`] vs
/// concurrent MARS [`TdsRequest`] without duplicating cursor/execute/fetch logic.
pub(crate) enum CursorClientGuard<'a> {
    Single(MappedMutexGuard<'a, TdsClient>),
    Mars(OwnedMutexGuard<TdsRequest>),
    #[cfg(test)]
    Direct(&'a mut TdsClient),
}

impl CursorClientGuard<'_> {
    pub(crate) fn on_rows(&self) -> bool {
        match self {
            Self::Single(c) => c.on_rows(),
            Self::Mars(r) => r.on_rows(),
            #[cfg(test)]
            Self::Direct(c) => c.on_rows(),
        }
    }

    pub(crate) fn get_metadata(&self) -> &Vec<ColumnMetadata> {
        match self {
            Self::Single(c) => c.get_metadata(),
            Self::Mars(r) => r.get_metadata(),
            #[cfg(test)]
            Self::Direct(c) => c.get_metadata(),
        }
    }

    pub(crate) async fn next_row_into(
        &mut self,
        writer: &mut (dyn RowWriter + Send),
    ) -> TdsResult<bool> {
        match self {
            Self::Single(c) => c.next_row_into(writer).await,
            Self::Mars(r) => r.next_row_into(writer).await,
            #[cfg(test)]
            Self::Direct(c) => c.next_row_into(writer).await,
        }
    }

    pub(crate) fn has_open_batch(&self) -> bool {
        match self {
            Self::Single(c) => c.has_open_batch(),
            Self::Mars(r) => r.has_open_batch(),
            #[cfg(test)]
            Self::Direct(c) => c.has_open_batch(),
        }
    }

    pub(crate) fn has_active_transaction(&self) -> bool {
        match self {
            Self::Single(c) => c.has_active_transaction(),
            Self::Mars(r) => r.has_active_transaction(),
            #[cfg(test)]
            Self::Direct(c) => c.has_active_transaction(),
        }
    }

    pub(crate) fn is_connection_dead(&self) -> bool {
        match self {
            Self::Single(c) => c.is_connection_dead(),
            Self::Mars(r) => r.is_connection_dead(),
            #[cfg(test)]
            Self::Direct(c) => c.is_connection_dead(),
        }
    }

    pub(crate) fn requests_admitted(&self) -> u64 {
        match self {
            Self::Single(c) => c.requests_admitted(),
            Self::Mars(r) => r.requests_admitted(),
            #[cfg(test)]
            Self::Direct(c) => c.requests_admitted(),
        }
    }

    pub(crate) fn take_info_messages(&mut self) -> Vec<SqlInfoMessage> {
        match self {
            Self::Single(c) => c.take_info_messages(),
            Self::Mars(r) => r.take_info_messages(),
            #[cfg(test)]
            Self::Direct(c) => c.take_info_messages(),
        }
    }

    pub(crate) fn take_dml_result_counts(&mut self) -> Vec<i64> {
        match self {
            Self::Single(c) => c.take_dml_result_counts(),
            Self::Mars(r) => r.take_dml_result_counts(),
            #[cfg(test)]
            Self::Direct(c) => c.take_dml_result_counts(),
        }
    }

    pub(crate) async fn close_query(&mut self) -> TdsResult<()> {
        match self {
            Self::Single(c) => c.close_query().await,
            Self::Mars(r) => r.close_query().await,
            #[cfg(test)]
            Self::Direct(c) => c.close_query().await,
        }
    }

    pub(crate) async fn advance(&mut self) -> TdsResult<StatementResult> {
        match self {
            Self::Single(c) => c.advance().await,
            Self::Mars(r) => r.advance().await,
            #[cfg(test)]
            Self::Direct(c) => c.advance().await,
        }
    }

    pub(crate) async fn execute<'a>(
        &mut self,
        sql_command: String,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StatementResult> {
        match self {
            Self::Single(c) => c.execute(sql_command, options).await,
            Self::Mars(r) => r.execute(sql_command, options).await,
            #[cfg(test)]
            Self::Direct(c) => c.execute(sql_command, options).await,
        }
    }

    pub(crate) async fn execute_sp_executesql<'a>(
        &mut self,
        sql_command: String,
        parameters: Vec<RpcParameter>,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StatementResult> {
        match self {
            Self::Single(c) => {
                c.execute_sp_executesql(sql_command, parameters, options)
                    .await
            }
            Self::Mars(r) => {
                r.execute_sp_executesql(sql_command, parameters, options)
                    .await
            }
            #[cfg(test)]
            Self::Direct(c) => {
                c.execute_sp_executesql(sql_command, parameters, options)
                    .await
            }
        }
    }

    pub(crate) async fn execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        parameters: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StatementResult> {
        match self {
            Self::Single(c) => {
                c.execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
            Self::Mars(r) => {
                r.execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
            #[cfg(test)]
            Self::Direct(c) => {
                c.execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
        }
    }

    pub(crate) async fn begin_sp_executesql<'a>(
        &mut self,
        sql: String,
        parameters: Vec<RpcParameter>,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StreamedParamStatus> {
        match self {
            Self::Single(c) => c.begin_sp_executesql(sql, parameters, options).await,
            Self::Mars(r) => r.begin_sp_executesql(sql, parameters, options).await,
            #[cfg(test)]
            Self::Direct(c) => c.begin_sp_executesql(sql, parameters, options).await,
        }
    }

    pub(crate) async fn begin_execute_prepared<'a>(
        &mut self,
        statement: &mut PreparedStatement,
        parameters: Vec<RpcParameter>,
        orphaned: &mut Option<StatementId>,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<StreamedParamStatus> {
        match self {
            Self::Single(c) => {
                c.begin_execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
            Self::Mars(r) => {
                r.begin_execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
            #[cfg(test)]
            Self::Direct(c) => {
                c.begin_execute_prepared(statement, parameters, orphaned, options)
                    .await
            }
        }
    }

    pub(crate) async fn write_streamed_tvp_cells(&mut self, cells: &[SqlType]) -> TdsResult<()> {
        match self {
            Self::Single(c) => c.write_streamed_tvp_cells(cells).await,
            Self::Mars(r) => r.write_streamed_tvp_cells(cells).await,
            #[cfg(test)]
            Self::Direct(c) => c.write_streamed_tvp_cells(cells).await,
        }
    }

    pub(crate) async fn end_streamed_param(&mut self) -> TdsResult<StreamedParamStatus> {
        match self {
            Self::Single(c) => c.end_streamed_param().await,
            Self::Mars(r) => r.end_streamed_param().await,
            #[cfg(test)]
            Self::Direct(c) => c.end_streamed_param().await,
        }
    }

    pub(crate) async fn end_execute_prepared_param(
        &mut self,
        statement: &mut PreparedStatement,
        orphaned: &mut Option<StatementId>,
    ) -> TdsResult<StreamedParamStatus> {
        match self {
            Self::Single(c) => c.end_execute_prepared_param(statement, orphaned).await,
            Self::Mars(r) => r.end_execute_prepared_param(statement, orphaned).await,
            #[cfg(test)]
            Self::Direct(c) => c.end_execute_prepared_param(statement, orphaned).await,
        }
    }

    pub(crate) async fn cancel_streamed_write(&mut self) -> TdsResult<()> {
        match self {
            Self::Single(c) => {
                c.cancel_streamed_write().await;
                Ok(())
            }
            Self::Mars(r) => r.cancel_streamed_write().await,
            #[cfg(test)]
            Self::Direct(c) => {
                c.cancel_streamed_write().await;
                Ok(())
            }
        }
    }

    pub(crate) async fn unprepare<'a>(
        &mut self,
        statement_id: StatementId,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<()> {
        match self {
            Self::Single(c) => c.unprepare(statement_id, options).await,
            Self::Mars(r) => r.unprepare(statement_id, options).await,
            #[cfg(test)]
            Self::Direct(c) => c.unprepare(statement_id, options).await,
        }
    }

    /// Under MARS the check is atomic with the BEGIN, so concurrent cursors
    /// begin one transaction between them.
    pub(crate) async fn begin_transaction_if_none<'a>(
        &mut self,
        isolation_level: TransactionIsolationLevel,
        name: Option<String>,
        options: ExecuteOptions<'a>,
    ) -> TdsResult<bool> {
        match self {
            Self::Single(c) => {
                c.begin_transaction_if_none(isolation_level, name, options)
                    .await
            }
            Self::Mars(r) => {
                r.begin_transaction_if_none(isolation_level, name, options)
                    .await
            }
            #[cfg(test)]
            Self::Direct(c) => {
                c.begin_transaction_if_none(isolation_level, name, options)
                    .await
            }
        }
    }

    pub(crate) async fn send_attention_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> TdsResult<bool> {
        match self {
            Self::Single(c) => c.send_attention_with_timeout(timeout).await,
            Self::Mars(r) => r.send_attention_with_timeout(timeout).await,
            #[cfg(test)]
            Self::Direct(c) => c.send_attention_with_timeout(timeout).await,
        }
    }
}

/// `mssql-tds` revokes every MARS request created before an idle recovery of
/// the connection, except the one whose command recovered it. An idle cursor
/// takes `fresh` (just created on its connection) in place of a revoked
/// request; one with results pending keeps its request and reports the error.
/// Recovery follows only a break with no results pending and no transaction
/// open, and a pooled connection's cursors are closed before the pool revokes
/// their requests, so a replaced request never had anything left to lose.
pub(crate) fn renew_if_revoked(current: &mut TdsRequest, fresh: Option<TdsRequest>) {
    if let Some(fresh) = fresh
        && !current.has_open_batch()
        && current.checkout_generation() != fresh.checkout_generation()
    {
        *current = fresh;
    }
}

/// Last-owner destruction discards the client without asynchronous cleanup.
pub(crate) struct LogicalConnection {
    handle: Mutex<Option<ConnHandle>>,
    mars_enabled: bool,
    mars_requests: StdMutex<HashMap<CursorId, Arc<Mutex<TdsRequest>>>>,
    pub(crate) state: Arc<AsyncConnectionState>,
    close: StdMutex<Option<CloseReceiver>>,
    pub(crate) cleanup_timeout: Duration,
}

impl LogicalConnection {
    /// Create fresh logical state owning one direct client; no pool checkout occurs.
    pub(crate) fn new(client: TdsClient) -> Self {
        Self::from_handle(ConnHandle::Direct(Box::new(client)), CLOSE_TIMEOUT)
    }

    pub(crate) fn from_handle(mut handle: ConnHandle, cleanup_timeout: Duration) -> Self {
        let mars_enabled = handle.client_mut().is_mars_enabled();
        Self {
            handle: Mutex::new(Some(handle)),
            mars_enabled,
            mars_requests: StdMutex::new(HashMap::new()),
            state: Arc::new(AsyncConnectionState::new_with_mars(mars_enabled)),
            close: StdMutex::new(None),
            cleanup_timeout,
        }
    }

    /// An error before the first result can leave unread tokens without an open batch.
    pub(crate) fn discard_on_error(&self, error: &Error) {
        if !matches!(error, Error::SqlServerError { .. }) {
            self.state.mark_for_discard();
        }
    }

    /// Only used before Python delivery, when no application operation can hold access.
    pub(crate) fn discard_undelivered(&self) {
        self.state.mark_broken();
        match self.handle.try_lock() {
            Ok(mut handle) => {
                drop(handle.take());
            }
            Err(error) => {
                // Do not panic: publication guards also call this during Drop.
                // Broken state prevents reuse; final-owner drop discards any retained handle.
                tracing::error!(%error, "Undelivered connection unexpectedly has an active borrower")
            }
        }
    }

    pub(crate) fn is_mars_enabled(&self) -> bool {
        self.mars_enabled
    }

    pub(crate) fn remove_mars_request(&self, cursor_id: CursorId) {
        if self.mars_enabled {
            self.mars_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&cursor_id);
        }
    }

    /// Drains the pending results of every MARS cursor request, as a
    /// single-session transaction request drains the shared session first.
    /// SQL Server rejects COMMIT and ROLLBACK while requests of the
    /// transaction have pending results (error 3981), and a request dropped
    /// with unread results inside a transaction retires the connection.
    ///
    /// Returns any informational messages captured on the failing request
    /// alongside its error so callers can attach them to the mapped exception.
    pub(crate) async fn drain_mars_requests(&self) -> Result<(), (Error, Vec<SqlInfoMessage>)> {
        if !self.mars_enabled {
            return Ok(());
        }
        let requests: Vec<_> = self
            .mars_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for request in requests {
            let mut request = request.lock().await;
            if let Err(error) = request.close_query().await {
                let info_messages = request.take_info_messages();
                return Err((error, info_messages));
            }
        }
        Ok(())
    }

    /// The first close owns teardown; cancelling a waiter does not cancel that owner.
    pub(crate) fn start_close(
        self: &Arc<Self>,
        mode: CloseMode,
        budget: Duration,
        dispatch: Option<tracing::Dispatch>,
    ) -> CloseReceiver {
        let mut close = self.close.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(receiver) = close.as_ref() {
            return receiver.clone();
        }
        let deadline = Instant::now() + budget;
        let mut tasks = self.state.take_close_tasks();
        let (sender, receiver) = watch::channel(None);
        *close = Some(receiver.clone());
        let connection = self.clone();
        let completion = CloseCompletion {
            state: self.state.clone(),
            sender,
            completed: false,
        };
        let future = async move {
            let mut completion = completion;
            let settled = timeout_at(deadline, async {
                while let Some(result) = tasks.join_next().await {
                    if let Err(error) = result {
                        if error.is_cancelled() {
                            tracing::debug!(%error, "Joining cancelled async operation during close");
                        } else {
                            connection.state.mark_broken();
                            tracing::warn!(%error, "Async operation interrupted during close");
                        }
                    }
                }
            })
            .await;
            let result = if settled.is_err() {
                connection.state.mark_broken();
                tasks.abort_all();
                // Join even after the deadline: an abort request is not destruction.
                while tasks.join_next().await.is_some() {}
                drop(connection.handle.lock().await.take());
                connection
                    .mars_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                Err(OperationalError::new_err(
                    "Connection cleanup timed out while settling operations; connection discarded",
                ))
            } else {
                let drained = match timeout_at(deadline, connection.drain_mars_requests()).await {
                    Ok(result) => result.map_err(|(error, info_messages)| {
                        map_tds_error("Connection cleanup failed", error, info_messages)
                    }),
                    Err(_) => Err(OperationalError::new_err(
                        "Connection cleanup timed out; connection discarded",
                    )),
                };
                connection
                    .mars_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                let handle = connection.handle.lock().await.take();
                match handle {
                    None => drained.map(|()| None),
                    Some(handle) if drained.is_err() => {
                        connection.state.mark_broken();
                        drop(handle);
                        drained.map(|()| None)
                    }
                    Some(handle) if connection.state.is_broken() => {
                        drop(handle);
                        match mode {
                            CloseMode::Commit => Err(OperationalError::new_err(
                                "Cannot commit a broken connection; connection discarded",
                            )),
                            CloseMode::Rollback => Ok(None),
                        }
                    }
                    Some(handle) => {
                        match timeout_at(
                            deadline,
                            Self::finalize_handle(handle, &connection.state, mode, deadline),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_) => Err(OperationalError::new_err(
                                "Connection cleanup timed out; connection discarded",
                            )),
                        }
                    }
                }
            };
            connection.state.complete_close(
                mode,
                deadline,
                result,
                |returned, discard| {
                    if let Some((mut lease, deadline)) = returned {
                        if discard {
                            lease.mark_discard();
                        }
                        lease.finish_release(deadline)?;
                    }
                    Ok(())
                },
                &completion.sender,
            );
            completion.completed = true;
            tracing::info!(
                discard = connection.state.must_discard(),
                "PyAsyncConnection::close: connection closed"
            );
        };
        pyo3_async_runtimes::tokio::get_runtime().spawn(async move {
            match dispatch {
                Some(dispatch) => future.with_subscriber(dispatch).await,
                None => future.await,
            }
        });
        receiver
    }

    pub(crate) async fn wait_closed(mut receiver: CloseReceiver) -> PyResult<()> {
        loop {
            let result = receiver.borrow_and_update().clone();
            if let Some(result) = result {
                return result.map_err(|error| {
                    Python::attach(|py| {
                        let original = error.value(py);
                        let value = original.get_type().call1((original.str()?,))?;
                        for attribute in ["sql_errors", "info_messages", "pool_reason"] {
                            if original.hasattr(attribute)? {
                                value.setattr(attribute, original.getattr(attribute)?)?;
                            }
                        }
                        Ok::<_, PyErr>(PyErr::from_value(value))
                    })
                    .unwrap_or_else(|error| error)
                });
            }
            receiver.changed().await.map_err(|_| {
                OperationalError::new_err("Connection cleanup ended without an outcome")
            })?;
        }
    }

    /// Validate queued claims only after gaining exclusive physical access.
    pub(crate) async fn lock_operation(
        &self,
        operation_id: OperationId,
    ) -> Result<MappedMutexGuard<'_, TdsClient>, ClaimError> {
        let handle = self.handle.lock().await;
        let client =
            MutexGuard::try_map(handle, |handle| handle.as_mut().map(ConnHandle::client_mut))
                .map_err(|_| ClaimError::Closed)?;
        self.state.validate_operation(operation_id)?;
        Ok(client)
    }

    /// Acquires cursor execution access: dedicated [`TdsRequest`] when MARS is
    /// enabled (zero cross-cursor mutex contention), or the shared [`TdsClient`]
    /// on non-MARS connections.
    pub(crate) async fn lock_cursor_operation(
        &self,
        operation_id: OperationId,
    ) -> Result<CursorClientGuard<'_>, ClaimError> {
        if !self.mars_enabled {
            return Ok(CursorClientGuard::Single(
                self.lock_operation(operation_id).await?,
            ));
        }
        let cursor_id = self
            .state
            .cursor_id_for_operation(operation_id)
            .ok_or(ClaimError::Busy)?;
        let req_arc = {
            let map = self.mars_requests.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&cursor_id).cloned()
        };
        let guard = match req_arc {
            Some(arc) => self.lock_renewed(arc).await,
            None => {
                let created = {
                    let guard = self.handle.lock().await;
                    match guard.as_ref() {
                        Some(ConnHandle::Direct(client)) => {
                            client.create_request().map_err(|_| ClaimError::Broken)?
                        }
                        Some(ConnHandle::Pooled(lease)) => lease
                            .create_mars_request()
                            .map_err(|_| ClaimError::Broken)?,
                        None => return Err(ClaimError::Closed),
                    }
                };
                let req_arc = {
                    let mut map = self.mars_requests.lock().unwrap_or_else(|e| e.into_inner());
                    Arc::clone(
                        map.entry(cursor_id)
                            .or_insert_with(|| Arc::new(Mutex::new(created))),
                    )
                };
                req_arc.lock_owned().await
            }
        };
        self.state.validate_operation(operation_id)?;
        Ok(CursorClientGuard::Mars(guard))
    }

    /// Locks a cursor's MARS request, renewed if a sibling's recovery revoked
    /// it (see [`renew_if_revoked`]). Only an idle, revoked request takes the
    /// handle lock, which a transaction request holds throughout, and it
    /// releases the request lock first, since those take them in the other
    /// order.
    async fn lock_renewed(&self, request: Arc<Mutex<TdsRequest>>) -> OwnedMutexGuard<TdsRequest> {
        let guard = Arc::clone(&request).lock_owned().await;
        if guard.has_open_batch() || guard.is_generation_current() {
            return guard;
        }
        drop(guard);
        let fresh = match self.handle.lock().await.as_ref() {
            Some(ConnHandle::Direct(client)) => client.create_request().ok(),
            Some(ConnHandle::Pooled(lease)) => lease.create_mars_request().ok(),
            None => None,
        };
        let mut guard = request.lock_owned().await;
        renew_if_revoked(&mut guard, fresh);
        guard
    }

    async fn finalize_handle(
        mut handle: ConnHandle,
        state: &AsyncConnectionState,
        mode: CloseMode,
        deadline: Instant,
    ) -> PyResult<Option<(Box<PoolLease>, Instant)>> {
        let client = handle.client_mut();
        let result = async {
            check_cleanup_deadline(deadline)?;
            client.close_query().await?;
            // A drained cursor's session can still be settling; SQL Server
            // refuses COMMIT and ROLLBACK (3981, ending the transaction) while it
            // owes that response's last packet (spec-ambiguities.md, MS-TDS
            // 2.2.5.3.2). Bounded by the caller's cleanup deadline.
            client.wait_for_mars_idle(None, None).await?;
            check_cleanup_deadline(deadline)
        }
        .await;
        result.map_err(|error| {
            map_tds_error(
                "Connection cleanup failed",
                error,
                client.take_info_messages(),
            )
        })?;
        // This mutex-protected check authorizes finalization after draining.
        if state.is_broken_before_deadline(deadline).map_err(|error| {
            map_tds_error(
                "Connection cleanup failed",
                error,
                client.take_info_messages(),
            )
        })? {
            return match mode {
                CloseMode::Commit => Err(OperationalError::new_err(
                    "Cannot commit a broken connection; connection discarded",
                )),
                CloseMode::Rollback => Ok(None),
            };
        }
        let result = async {
            if client.has_active_transaction() {
                match mode {
                    CloseMode::Commit => client.commit_transaction(None, None).await?,
                    CloseMode::Rollback => client.rollback_transaction(None, None).await?,
                }
            }
            check_cleanup_deadline(deadline)
        }
        .await;
        result.map_err(|error| {
            map_tds_error(
                "Connection cleanup failed",
                error,
                client.take_info_messages(),
            )
        })?;
        match handle {
            ConnHandle::Direct(mut client) => {
                client.close_connection().await.map_err(|error| {
                    map_tds_error(
                        "Connection cleanup failed",
                        error,
                        client.take_info_messages(),
                    )
                })?;
                check_cleanup_deadline(deadline)
                    .map(|()| None)
                    .map_err(|error| {
                        map_tds_error(
                            "Connection cleanup failed",
                            error,
                            client.take_info_messages(),
                        )
                    })
            }
            ConnHandle::Pooled(mut lease) => {
                if state.must_discard() {
                    lease.mark_discard();
                }
                let deadline = lease
                    .prepare_release(deadline)
                    .await
                    .map_err(map_pool_error)?;
                Ok(Some((lease, deadline)))
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn take_for_close(&self) -> Option<ConnHandle> {
        self.state.begin_close();
        self.handle.lock().await.take()
    }
}

/// A MARS connection to `mssql-mock-tds` (configured by `config`) inside a
/// shared transaction whose cursor 1 has read one row of a result larger than
/// the client's receive window, so the server still holds unsent output on
/// that session.
#[cfg(test)]
pub(crate) async fn mars_connection_with_pending_cursor(
    config: mssql_mock_tds::SmpMockConfig,
) -> (
    Arc<LogicalConnection>,
    Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
    tokio::sync::oneshot::Sender<()>,
) {
    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SqlDataType,
    };
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(config);
    let addr = server.local_addr();
    let rows = (0..100_000)
        .map(|n| Row::new(vec![ColumnValue::Int(n)]))
        .collect();
    server.query_registry().lock().await.register(
        "SELECT BIG",
        QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
    );
    let store = server.connection_store();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

    let mut ctx = ClientContext::default();
    ctx.user_name = "sa".to_string();
    ctx.password = "MockPass123!".to_string();
    ctx.database = "master".to_string();
    ctx.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    ctx.mars_enabled = true;
    let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
    let client = TdsConnectionProvider {}
        .create_client(ctx, &datasource, None)
        .await
        .expect("MARS connect");
    let connection = Arc::new(LogicalConnection::new(client));

    let (begin, _) = connection.state.claim_connection_operation().unwrap();
    connection
        .lock_operation(begin)
        .await
        .unwrap()
        .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
        .await
        .expect("BEGIN");
    connection.state.release_operation(begin);

    let claim = connection.state.claim_execute(1).unwrap();
    {
        let mut cursor = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .unwrap();
        cursor
            .execute("SELECT BIG".into(), ExecuteOptions::default())
            .await
            .expect("execute on cursor 1");
        let mut writer = mssql_tds::datatypes::row_writer::DefaultRowWriter::new(1);
        assert!(cursor.next_row_into(&mut writer).await.unwrap());
    }
    assert!(connection.state.finish_execute(claim.operation_id, true));
    (connection, store, shutdown)
}

/// A MARS connection to `mssql-mock-tds` inside a shared transaction whose
/// cursor 1 read its response's final DONE, while the server holds that
/// response's last packet for `tail`: the session settles in the background,
/// and the server counts the request as pending until it does.
#[cfg(test)]
pub(crate) async fn mars_connection_with_settling_tail(
    tail: Duration,
) -> (
    Arc<LogicalConnection>,
    Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
    tokio::sync::oneshot::Sender<()>,
) {
    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SmpMockConfig,
        SqlDataType,
    };
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig {
            empty_eom_after_response: true,
            empty_eom_delay: Some(tail),
            ..Default::default()
        });
    let addr = server.local_addr();
    server.query_registry().lock().await.register(
        "SELECT TAIL",
        QueryResponse::new(
            vec![ColumnDefinition::new("n", SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(1)])],
        ),
    );
    let store = server.connection_store();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

    let mut ctx = ClientContext::default();
    ctx.user_name = "sa".to_string();
    ctx.password = "MockPass123!".to_string();
    ctx.database = "master".to_string();
    ctx.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    ctx.mars_enabled = true;
    let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
    let client = TdsConnectionProvider {}
        .create_client(ctx, &datasource, None)
        .await
        .expect("MARS connect");
    let connection = Arc::new(LogicalConnection::new(client));

    let (begin, _) = connection.state.claim_connection_operation().unwrap();
    {
        let mut primary = connection.lock_operation(begin).await.unwrap();
        primary
            .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
            .await
            .expect("BEGIN");
        // The BEGIN's own response ends with a held packet too.
        primary.wait_for_mars_idle(Some(5), None).await.unwrap();
    }
    connection.state.release_operation(begin);

    let claim = connection.state.claim_execute(1).unwrap();
    {
        let mut cursor = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .unwrap();
        cursor
            .execute("SELECT TAIL".into(), ExecuteOptions::default())
            .await
            .expect("execute on cursor 1");
        let mut writer = mssql_tds::datatypes::row_writer::DefaultRowWriter::new(1);
        assert!(cursor.next_row_into(&mut writer).await.unwrap());
        assert!(!cursor.next_row_into(&mut writer).await.unwrap());
        cursor.close_query().await.unwrap();
    }
    assert!(connection.state.finish_execute(claim.operation_id, true));
    {
        let (probe, _) = connection.state.claim_connection_operation().unwrap();
        let primary = connection.lock_operation(probe).await.unwrap();
        assert_eq!(
            primary.active_mars_request_count(),
            1,
            "cursor 1's session still settles"
        );
        drop(primary);
        connection.state.release_operation(probe);
    }
    (connection, store, shutdown)
}

/// A MARS connection to `mssql-mock-tds` inside a shared transaction whose
/// cursor 1 has an unread result set followed by INFO tokens and a trailing
/// server error, while the primary client carries its own INFO message from
/// `BEGIN`.
#[cfg(test)]
pub(crate) async fn mars_connection_with_failing_cursor_drain() -> (
    Arc<LogicalConnection>,
    Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
    tokio::sync::oneshot::Sender<()>,
) {
    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, InfoMessage, MockTdsServer, QueryResponse,
        ResultSetResponse, Row, SmpMockConfig, SqlDataType, TM_INFO_KEY, TerminalError,
    };
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server")
        .with_smp_config(SmpMockConfig::default());
    let addr = server.local_addr();
    let registry = server.query_registry();
    {
        let mut reg = registry.lock().await;
        reg.register(
            TM_INFO_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_info_tokens(vec![InfoMessage::new(
                50010,
                10,
                "primary begin info",
            )]),
        );
        reg.register_result_sets(
            "SELECT FAIL_DRAIN",
            vec![
                ResultSetResponse::new(
                    QueryResponse::new(
                        vec![ColumnDefinition::new("n", SqlDataType::Int)],
                        vec![Row::new(vec![ColumnValue::Int(1)])],
                    )
                    .with_info_tokens(vec![InfoMessage::new(
                        50001,
                        10,
                        "before rows",
                    )]),
                    Vec::new(),
                ),
                ResultSetResponse::new(
                    QueryResponse::error_only(TerminalError::new(50000, 16, "cursor drain failed"))
                        .with_info_tokens(vec![InfoMessage::new(50002, 10, "before drain error")]),
                    Vec::new(),
                ),
            ],
        );
    }
    let store = server.connection_store();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

    let mut ctx = ClientContext::default();
    ctx.user_name = "sa".to_string();
    ctx.password = "MockPass123!".to_string();
    ctx.database = "master".to_string();
    ctx.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };
    ctx.mars_enabled = true;
    let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
    let client = TdsConnectionProvider {}
        .create_client(ctx, &datasource, None)
        .await
        .expect("MARS connect");
    let connection = Arc::new(LogicalConnection::new(client));

    let (begin, _) = connection.state.claim_connection_operation().unwrap();
    connection
        .lock_operation(begin)
        .await
        .unwrap()
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .expect("BEGIN");
    connection.state.release_operation(begin);

    let claim = connection.state.claim_execute(1).unwrap();
    {
        let mut cursor = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .unwrap();
        assert_eq!(
            cursor
                .execute("SELECT FAIL_DRAIN".into(), ExecuteOptions::default())
                .await
                .expect("execute on cursor 1"),
            StatementResult::Rows
        );
    }
    assert!(connection.state.finish_execute(claim.operation_id, true));
    (connection, store, shutdown)
}

/// Waits for every mock connection in `store` to close its transport and
/// asserts that none recorded SMP/TDS protocol violations.
#[cfg(test)]
pub(crate) async fn assert_no_protocol_violations(
    store: &Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let store = store.lock().await;
            let ids: Vec<u64> = store.all().keys().copied().collect();
            if ids.iter().all(|&id| store.is_transport_closed(id)) {
                for id in ids {
                    if let Some(smp) = store.smp_details(id) {
                        assert!(
                            smp.protocol_violations.is_empty(),
                            "SMP protocol violations on connection {id}: {:?}",
                            smp.protocol_violations
                        );
                    }
                }
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a mock connection is still open"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Request types of the transaction manager requests the mock received.
#[cfg(test)]
pub(crate) async fn transaction_request_types(
    store: &Mutex<mssql_mock_tds::ConnectionStore>,
) -> Vec<u16> {
    let store = store.lock().await;
    let (_, info) = store.all().iter().next().expect("mock connection");
    info.transaction_manager_requests
        .iter()
        .map(|&(request_type, _)| request_type)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use mssql_tds::test_client_support::tds_client_from_tokens_capturing;

    use super::*;

    fn connection() -> (Arc<LogicalConnection>, Arc<std::sync::Mutex<Vec<u8>>>) {
        let (client, transport) = tds_client_from_tokens_capturing(Vec::new());
        (Arc::new(LogicalConnection::new(client)), transport)
    }

    #[tokio::test]
    async fn valid_operation_borrows_without_transferring_ownership() {
        let (connection, transport) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let client = connection.lock_operation(operation).await.unwrap();
        assert!(!client.has_open_batch());
        assert_eq!(Arc::strong_count(&transport), 2);
        drop(client);
        connection.state.release_operation(operation);
        assert!(connection.handle.lock().await.is_some());
    }

    #[tokio::test]
    async fn queued_operation_is_rejected_after_close_begins() {
        let (connection, _) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let held = connection.handle.lock().await;
        let mut queued = Box::pin(connection.lock_operation(operation));
        assert!(matches!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        connection.state.begin_close();
        drop(held);
        assert!(matches!(queued.await, Err(ClaimError::Closing)));
    }

    #[tokio::test]
    async fn queued_operation_is_rejected_after_ownership_changes() {
        let (connection, _) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let held = connection.handle.lock().await;
        let mut queued = Box::pin(connection.lock_operation(operation));
        assert!(matches!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        connection.state.release_operation(operation);
        let (replacement, _) = connection.state.claim_connection_operation().unwrap();
        drop(held);
        assert!(matches!(queued.await, Err(ClaimError::Busy)));
        assert!(connection.lock_operation(replacement).await.is_ok());
    }

    #[tokio::test]
    async fn missing_claim_and_terminal_lifecycle_cannot_borrow() {
        let (connection, _) = connection();
        assert!(matches!(
            connection.lock_operation(0).await,
            Err(ClaimError::Busy)
        ));
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        connection.state.mark_broken();
        assert!(matches!(
            connection.lock_operation(operation).await,
            Err(ClaimError::Broken)
        ));
        connection.state.mark_closed();
        assert!(matches!(
            connection.lock_operation(operation).await,
            Err(ClaimError::Closed)
        ));
    }

    #[tokio::test]
    async fn close_waits_for_the_current_borrow_before_removing_the_handle() {
        let (connection, transport) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let held = connection.lock_operation(operation).await.unwrap();
        let mut closing = Box::pin(connection.take_for_close());
        assert!(matches!(
            closing
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        assert_eq!(connection.state.ensure_open(), Err(ClaimError::Closing));
        assert_eq!(Arc::strong_count(&transport), 2);
        drop(held);
        let handle = closing.await.unwrap();
        assert!(connection.handle.lock().await.is_none());
        drop(handle);
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test]
    async fn closed_cell_cannot_lend_the_removed_client() {
        let (connection, transport) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let cursor = connection.clone();
        let handle = connection.take_for_close().await.unwrap();
        connection.state.mark_closed();
        assert!(matches!(
            cursor.lock_operation(operation).await,
            Err(ClaimError::Closed)
        ));
        assert_eq!(Arc::strong_count(&transport), 2);
        drop(handle);
        assert_eq!(Arc::strong_count(&transport), 1);
        assert!(connection.take_for_close().await.is_none());
    }

    #[tokio::test]
    async fn late_fetch_cancellation_cannot_reacquire_a_revoked_client() {
        let (connection, transport) = connection();
        let execute = connection.state.claim_execute(1).unwrap();
        connection.state.finish_execute(execute.operation_id, true);
        let fetch = connection.state.claim_fetch(1).unwrap();
        drop(connection.lock_operation(fetch.operation_id).await.unwrap());

        let handle = connection.take_for_close().await.unwrap();
        connection.state.mark_closed();
        drop(handle);
        assert_eq!(Arc::strong_count(&transport), 1);
        assert!(
            !connection
                .state
                .cancel_fetch(fetch.operation_id, fetch.fetch_id)
        );
        assert_eq!(
            connection
                .state
                .finish_fetch(fetch.operation_id, fetch.fetch_id, false, true),
            crate::async_session::FetchCompletion::NoLongerActive
        );
        assert!(matches!(
            connection.lock_operation(fetch.operation_id).await,
            Err(ClaimError::Closed)
        ));
        connection.state.release_operation(fetch.operation_id);
        assert_eq!(connection.state.ensure_open(), Err(ClaimError::Closed));
        assert!(connection.handle.lock().await.is_none());
        assert!(transport.lock().unwrap().is_empty());
    }

    #[test]
    fn retained_cursor_keeps_client_until_last_owner_drops() {
        let (connection, transport) = connection();
        let cursor = connection.clone();
        let sibling = connection.clone();
        let weak = Arc::downgrade(&connection);
        drop(connection);
        assert_eq!(Arc::strong_count(&transport), 2);
        drop(cursor);
        assert_eq!(Arc::strong_count(&transport), 2);
        assert!(sibling.state.ensure_open().is_ok());
        drop(sibling);
        assert!(weak.upgrade().is_none());
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test]
    async fn concurrent_close_waits_for_registered_work_even_after_waiter_is_dropped() {
        let (connection, transport) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = connection.clone();
        let (result, _) = connection
            .state
            .spawn_task(async move {
                let _client = worker.lock_operation(operation).await.unwrap();
                started.send(()).unwrap();
                wait.await.unwrap();
            })
            .unwrap();
        ready.await.unwrap();
        let first = connection.start_close(CloseMode::Rollback, CLOSE_TIMEOUT, None);
        assert!(first.borrow().is_none());
        drop(first);
        let second = connection.start_close(CloseMode::Commit, Duration::ZERO, None);
        assert!(second.borrow().is_none());
        assert_eq!(connection.state.ensure_open(), Err(ClaimError::Closing));
        release.send(()).unwrap();
        LogicalConnection::wait_closed(second).await.unwrap();
        result.await.unwrap();
        assert_eq!(Arc::strong_count(&transport), 1);
        assert!(connection.handle.lock().await.is_none());
        assert!(transport.lock().unwrap().is_empty());
        connection.state.mark_broken();
        assert_eq!(connection.state.ensure_open(), Err(ClaimError::Closed));
    }

    #[tokio::test]
    async fn cancelled_preflight_does_not_break_clean_close() {
        let (connection, transport) = connection();
        let (started, ready) = tokio::sync::oneshot::channel();
        let pending = tokio::spawn(connection.state.clone().run_tracked_preflight(
            move |_| async move {
                started.send(()).unwrap();
                std::future::pending::<PyResult<()>>().await
            },
        ));
        ready.await.unwrap();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());

        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        assert!(!connection.state.is_broken());
        assert!(connection.handle.lock().await.is_none());
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test]
    async fn cancelled_completed_execution_never_commits_on_clean_exit() {
        use crate::async_session::SessionOperationGuard;
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_begin_transaction, env_change_commit_transaction,
        };

        let (client, transport) = tds_client_from_tokens_capturing(vec![
            env_change_begin_transaction(7),
            done_no_more(),
            env_change_commit_transaction(),
            done_no_more(),
        ]);
        let connection = Arc::new(LogicalConnection::new(client));
        let worker = connection.clone();
        let (release, wait) = tokio::sync::oneshot::channel();
        let (completed, completion) = tokio::sync::oneshot::channel();
        let mut waiter = Box::pin(connection.state.clone().run_tracked_preflight(
            move |preflight| async move {
                wait.await.unwrap();
                let claim = preflight.claim_execute(1).unwrap();
                let mut guard =
                    SessionOperationGuard::new(worker.state.clone(), claim.operation_id);
                {
                    let mut client = worker.lock_operation(claim.operation_id).await.unwrap();
                    client
                        .execute(
                            "INSERT INTO test VALUES (1)".into(),
                            ExecuteOptions::default(),
                        )
                        .await
                        .unwrap();
                    client.close_query().await.unwrap();
                    assert!(client.has_active_transaction());
                }
                guard.finish_execute(false);
                completed.send(()).unwrap();
                Ok(())
            },
        ));
        assert!(
            waiter
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        release.send(()).unwrap();
        completion.await.unwrap();
        let execution_bytes = transport.lock().unwrap().len();
        drop(waiter);

        let error = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot commit a broken connection")
        );
        assert_eq!(transport.lock().unwrap().len(), execution_bytes);
        assert_eq!(Arc::strong_count(&transport), 1);
        assert!(connection.handle.lock().await.is_none());
    }

    #[tokio::test]
    async fn late_waiter_cancellation_cannot_commit_or_publish_success() {
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::async_session::SessionOperationGuard;
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction,
        };
        use tracing::{Subscriber, span::Attributes};
        use tracing_subscriber::{Layer, layer::Context as LayerContext, prelude::*};

        type Waiter = Pin<Box<dyn Future<Output = PyResult<()>> + Send>>;
        struct CancelAtPhase {
            phase: &'static str,
            waiter: Arc<StdMutex<Option<Waiter>>>,
            cancelled: Arc<AtomicBool>,
        }
        impl<S: Subscriber> Layer<S> for CancelAtPhase {
            fn on_new_span(
                &self,
                attributes: &Attributes<'_>,
                _id: &tracing::span::Id,
                _context: LayerContext<'_, S>,
            ) {
                if attributes.metadata().name() == self.phase {
                    let waiter = self.waiter.lock().unwrap().take().unwrap();
                    drop(waiter);
                    self.cancelled.store(true, Ordering::Release);
                }
            }
        }

        for (phase, mode) in [
            ("close_query", CloseMode::Commit),
            ("commit_transaction", CloseMode::Commit),
            ("close_connection", CloseMode::Commit),
            ("close_query", CloseMode::Rollback),
        ] {
            let (mut client, transport) = tds_client_from_tokens_capturing(vec![
                env_change_begin_transaction(7),
                col_metadata_empty(),
                done_no_more(),
                env_change_commit_transaction(),
                done_no_more(),
            ]);
            client
                .execute("SELECT 1".into(), ExecuteOptions::default())
                .await
                .unwrap();
            assert!(client.has_active_transaction());
            assert!(client.has_open_batch());
            let initial_bytes = transport.lock().unwrap().len();
            let connection = Arc::new(LogicalConnection::new(client));
            let state = connection.state.clone();
            let (release, wait) = tokio::sync::oneshot::channel();
            let (completed, completion) = tokio::sync::oneshot::channel();
            let mut waiter: Waiter = Box::pin(state.clone().run_tracked_preflight(
                move |preflight| async move {
                    wait.await.unwrap();
                    let claim = preflight.claim_execute(1).unwrap();
                    let mut guard = SessionOperationGuard::new(state, claim.operation_id);
                    guard.finish_execute(true);
                    completed.send(()).unwrap();
                    Ok(())
                },
            ));
            assert!(
                waiter
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            release.send(()).unwrap();
            completion.await.unwrap();
            let cancelled = Arc::new(AtomicBool::new(false));
            let subscriber = tracing_subscriber::Registry::default().with(CancelAtPhase {
                phase,
                waiter: Arc::new(StdMutex::new(Some(waiter))),
                cancelled: cancelled.clone(),
            });
            let result = LogicalConnection::wait_closed(connection.start_close(
                mode,
                CLOSE_TIMEOUT,
                Some(tracing::Dispatch::new(subscriber)),
            ))
            .await;
            assert!(cancelled.load(Ordering::Acquire), "{phase}");
            match mode {
                CloseMode::Commit => {
                    let error = result.unwrap_err();
                    let expected = if phase == "close_query" {
                        "Cannot commit a broken connection"
                    } else {
                        "outcome may be unknown"
                    };
                    assert!(error.to_string().contains(expected), "{phase}: {error}");
                    Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
                    let repeated = LogicalConnection::wait_closed(connection.start_close(
                        CloseMode::Rollback,
                        Duration::ZERO,
                        None,
                    ))
                    .await
                    .unwrap_err();
                    assert_eq!(repeated.to_string(), error.to_string());
                }
                CloseMode::Rollback => result.unwrap(),
            }
            assert!(connection.state.is_broken());
            if phase == "close_query" {
                assert_eq!(transport.lock().unwrap().len(), initial_bytes);
            } else {
                assert!(transport.lock().unwrap().len() > initial_bytes);
            }
            assert_eq!(Arc::strong_count(&transport), 1);
            assert!(connection.handle.lock().await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn close_publication_rechecks_cancellation_and_original_deadline() {
        use crate::async_session::ConnectionLifecycle;

        for (mode, cancelled, expired, failed) in [
            (CloseMode::Commit, true, false, false),
            (CloseMode::Rollback, true, false, false),
            (CloseMode::Commit, false, true, false),
            (CloseMode::Commit, false, false, false),
            (CloseMode::Commit, true, true, true),
        ] {
            let state = AsyncConnectionState::new();
            state.begin_close();
            let deadline = Instant::now() + Duration::from_secs(1);
            if cancelled {
                state.mark_broken();
            }
            if expired {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            let result = if failed {
                Err(OperationalError::new_err("original cleanup failure"))
            } else {
                Ok(())
            };
            let (sender, receiver) = watch::channel(None);
            state.complete_close(mode, deadline, result, |(), _| Ok(()), &sender);
            assert_eq!(state.lifecycle(), ConnectionLifecycle::Closed);
            let outcome = receiver.borrow().clone().unwrap();
            if failed || expired || cancelled && matches!(mode, CloseMode::Commit) {
                let error = outcome.unwrap_err();
                let expected = if failed {
                    "original cleanup failure"
                } else if expired {
                    "timed out"
                } else {
                    "outcome may be unknown"
                };
                assert!(error.to_string().contains(expected));
                assert!(state.is_broken());
                assert!(state.must_discard());
            } else {
                outcome.unwrap();
                state.mark_broken();
                assert!(receiver.borrow().as_ref().unwrap().is_ok());
            }
        }
    }

    #[tokio::test]
    async fn close_timeout_joins_task_destruction_before_reporting_outcome() {
        let (connection, transport) = connection();
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let worker = connection.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (result, _) = connection
            .state
            .spawn_task(async move {
                let _client = worker.lock_operation(operation).await.unwrap();
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .unwrap();
        ready.await.unwrap();
        let receiver = connection.start_close(CloseMode::Commit, Duration::from_millis(10), None);
        let error = LogicalConnection::wait_closed(receiver).await.unwrap_err();
        Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
        assert!(result.await.is_err());
        assert_eq!(Arc::strong_count(&transport), 1);
        assert!(connection.handle.lock().await.is_none());
        let error = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn expired_cleanup_budget_cannot_send_a_commit_or_report_success() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction,
        };
        let (mut client, transport) = tds_client_from_tokens_capturing(vec![
            env_change_begin_transaction(7),
            col_metadata_empty(),
            done_no_more(),
            env_change_commit_transaction(),
            done_no_more(),
        ]);
        client
            .execute("SELECT 1".into(), ExecuteOptions::default())
            .await
            .unwrap();
        let initial_bytes = transport.lock().unwrap().len();
        let connection = Arc::new(LogicalConnection::new(client));
        let error = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            Duration::from_nanos(1),
            None,
        ))
        .await
        .unwrap_err();
        Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
        assert!(error.to_string().contains("timed out"));
        assert_eq!(transport.lock().unwrap().len(), initial_bytes);
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn drained_client_keeps_the_original_cleanup_deadline() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction,
        };
        let (mut client, transport) = tds_client_from_tokens_capturing(vec![
            env_change_begin_transaction(7),
            col_metadata_empty(),
            done_no_more(),
            env_change_commit_transaction(),
            done_no_more(),
        ]);
        client
            .execute("SELECT 1".into(), ExecuteOptions::default())
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        client.close_query().await.unwrap();
        let initial_bytes = transport.lock().unwrap().len();
        tokio::time::advance(Duration::from_secs(2)).await;
        let error = LogicalConnection::finalize_handle(
            ConnHandle::Direct(Box::new(client)),
            &AsyncConnectionState::new(),
            CloseMode::Commit,
            deadline,
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert_eq!(transport.lock().unwrap().len(), initial_bytes);
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test]
    async fn broken_clean_exit_reports_failure_without_sending_a_commit() {
        for mode in [CloseMode::Commit, CloseMode::Rollback] {
            let (connection, transport) = connection();
            connection.state.mark_broken();
            let result =
                LogicalConnection::wait_closed(connection.start_close(mode, CLOSE_TIMEOUT, None))
                    .await;
            match mode {
                CloseMode::Commit => {
                    let error = result.unwrap_err();
                    Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
                    assert!(
                        error
                            .to_string()
                            .contains("Cannot commit a broken connection")
                    );
                }
                CloseMode::Rollback => result.unwrap(),
            }
            assert_eq!(Arc::strong_count(&transport), 1);
            assert!(transport.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn close_takes_dormant_results_and_drains_before_transaction_completion() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction, env_change_rollback_transaction,
        };
        for mode in [CloseMode::Commit, CloseMode::Rollback] {
            let ack = match mode {
                CloseMode::Commit => env_change_commit_transaction(),
                CloseMode::Rollback => env_change_rollback_transaction(),
            };
            let (mut client, transport) = tds_client_from_tokens_capturing(vec![
                env_change_begin_transaction(7),
                col_metadata_empty(),
                done_no_more(),
                ack,
                done_no_more(),
            ]);
            client
                .execute("SELECT 1".into(), ExecuteOptions::default())
                .await
                .unwrap();
            assert!(client.has_open_batch());
            assert!(client.has_active_transaction());
            let connection = Arc::new(LogicalConnection::new(client));
            let claim = connection.state.claim_execute(1).unwrap();
            connection.state.finish_execute(claim.operation_id, true);
            LogicalConnection::wait_closed(connection.start_close(mode, CLOSE_TIMEOUT, None))
                .await
                .unwrap();
            assert!(!connection.state.must_discard());
            assert_eq!(Arc::strong_count(&transport), 1);
            let bytes = transport.lock().unwrap();
            let first_packet_length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
            assert_eq!(
                bytes[first_packet_length], 14,
                "transaction request follows drain"
            );
        }
    }

    #[tokio::test]
    async fn failed_commit_is_not_retried_or_followed_by_rollback() {
        use mssql_tds::test_client_support::tds_client_from_tokens_in_transaction;
        let client = tds_client_from_tokens_in_transaction(Vec::new(), 7);
        let connection = Arc::new(LogicalConnection::new(client));
        let error = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Connection cleanup failed"));
        assert!(connection.state.must_discard());
        assert!(connection.handle.lock().await.is_none());
        let repeated = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap_err();
        assert_eq!(repeated.to_string(), error.to_string());
    }

    #[tokio::test]
    async fn delayed_drain_error_never_sends_a_transaction_request() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction, sql_error,
        };
        let (mut client, transport) = tds_client_from_tokens_capturing(vec![
            env_change_begin_transaction(7),
            col_metadata_empty(),
            sql_error(50000, 16, "delayed failure"),
            done_no_more(),
        ]);
        client
            .execute("SELECT 1".into(), ExecuteOptions::default())
            .await
            .unwrap();
        let connection = Arc::new(LogicalConnection::new(client));
        let error = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap_err();
        assert!(error.to_string().contains("delayed failure"));
        let bytes = transport.lock().unwrap();
        let first_packet_length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        assert_eq!(
            bytes.len(),
            first_packet_length,
            "only the original batch was sent"
        );
        assert_eq!(Arc::strong_count(&transport), 1);
    }

    #[tokio::test]
    async fn settled_cancellation_does_not_silently_replace_a_clean_exit_commit() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction,
        };
        let (mut client, transport) = tds_client_from_tokens_capturing(vec![
            env_change_begin_transaction(7),
            col_metadata_empty(),
            done_no_more(),
            env_change_commit_transaction(),
            done_no_more(),
        ]);
        client
            .execute("SELECT 1".into(), ExecuteOptions::default())
            .await
            .unwrap();
        let connection = Arc::new(LogicalConnection::new(client));
        let execute = connection.state.claim_execute(1).unwrap();
        connection.state.finish_execute(execute.operation_id, true);
        let fetch = connection.state.claim_fetch(1).unwrap();
        assert!(
            connection
                .state
                .cancel_fetch(fetch.operation_id, fetch.fetch_id)
        );
        connection.state.release_operation(fetch.operation_id);
        assert!(connection.state.must_discard());
        assert!(!connection.state.is_broken());
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        assert!(!connection.state.is_broken());
        assert!(connection.state.must_discard());
        let bytes = transport.lock().unwrap();
        let first_packet_length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        assert_eq!(
            bytes[first_packet_length], 14,
            "clean exit still sends its transaction request"
        );
    }

    #[tokio::test]
    async fn mars_logical_connection_concurrent_cursors_and_close_barrier() {
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SmpMockConfig,
            SqlDataType,
        };
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig::default());
        let addr = server.local_addr();
        let store = server.connection_store();
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT A",
                QueryResponse::new(
                    vec![ColumnDefinition::new("a", SqlDataType::Int)],
                    vec![
                        Row::new(vec![ColumnValue::Int(10)]),
                        Row::new(vec![ColumnValue::Int(11)]),
                    ],
                ),
            );
            reg.register(
                "SELECT B",
                QueryResponse::new(
                    vec![ColumnDefinition::new("b", SqlDataType::Int)],
                    vec![
                        Row::new(vec![ColumnValue::Int(20)]),
                        Row::new(vec![ColumnValue::Int(21)]),
                    ],
                ),
            );
        }
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });
        tokio::time::sleep(Duration::from_millis(25)).await;

        let mut ctx = ClientContext::default();
        ctx.user_name = "sa".to_string();
        ctx.password = "MockPass123!".to_string();
        ctx.database = "master".to_string();
        ctx.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        ctx.mars_enabled = true;
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let client = TdsConnectionProvider {}
            .create_client(ctx, &datasource, None)
            .await
            .expect("MARS connect");
        assert!(client.is_mars_enabled());

        let connection = Arc::new(LogicalConnection::new(client));
        assert!(connection.is_mars_enabled());

        // Claim execute on two distinct cursors simultaneously without Busy contention.
        let claim1 = connection.state.claim_execute(1).expect("claim cursor 1");
        let claim2 = connection.state.claim_execute(2).expect("claim cursor 2");

        let mut c1 = connection
            .lock_cursor_operation(claim1.operation_id)
            .await
            .expect("lock cursor 1");
        let mut c2 = connection
            .lock_cursor_operation(claim2.operation_id)
            .await
            .expect("lock cursor 2");

        assert_eq!(
            c1.execute("SELECT A".into(), ExecuteOptions::default())
                .await
                .expect("exec A"),
            StatementResult::Rows
        );
        assert_eq!(
            c2.execute("SELECT B".into(), ExecuteOptions::default())
                .await
                .expect("exec B"),
            StatementResult::Rows
        );

        let mut w1 = mssql_tds::datatypes::row_writer::DefaultRowWriter::new(1);
        let mut w2 = mssql_tds::datatypes::row_writer::DefaultRowWriter::new(1);
        assert!(c1.next_row_into(&mut w1).await.unwrap());
        assert_eq!(
            w1.take_row(),
            vec![mssql_tds::datatypes::column_values::ColumnValues::Int(10)]
        );
        assert!(c2.next_row_into(&mut w2).await.unwrap());
        assert_eq!(
            w2.take_row(),
            vec![mssql_tds::datatypes::column_values::ColumnValues::Int(20)]
        );
        assert!(c1.next_row_into(&mut w1).await.unwrap());
        assert_eq!(
            w1.take_row(),
            vec![mssql_tds::datatypes::column_values::ColumnValues::Int(11)]
        );
        assert!(c2.next_row_into(&mut w2).await.unwrap());
        assert_eq!(
            w2.take_row(),
            vec![mssql_tds::datatypes::column_values::ColumnValues::Int(21)]
        );
        assert!(!c1.next_row_into(&mut w1).await.unwrap());
        assert!(!c2.next_row_into(&mut w2).await.unwrap());

        c1.close_query().await.unwrap();
        c2.close_query().await.unwrap();
        drop(c1);
        drop(c2);
        connection.state.release_operation(claim1.operation_id);
        connection.state.release_operation(claim2.operation_id);
        connection.remove_mars_request(1);
        connection.remove_mars_request(2);

        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("clean MARS close");
        drop(connection);
        super::assert_no_protocol_violations(&store).await;

        let _ = shutdown_tx.send(());
        let _ = server_task.await;
    }

    /// A MARS cursor whose batch fails still reports the messages the batch
    /// produced, although the failure ended its response and returned its
    /// request's session: they are what the raised error carries.
    #[tokio::test]
    async fn mars_cursor_keeps_the_messages_of_a_failed_batch() {
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, InfoMessage, LeadingError, MockTdsServer, QueryResponse,
            Row, SmpMockConfig, SqlDataType,
        };
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig::default());
        let addr = server.local_addr();
        let store = server.connection_store();
        server.query_registry().lock().await.register(
            "SELECT FAILS",
            QueryResponse::new(
                vec![ColumnDefinition::new("a", SqlDataType::Int)],
                vec![Row::new(vec![ColumnValue::Int(1)])],
            )
            .with_leading_error(LeadingError::new(50000, 16, "failed first"))
            .with_info_tokens(vec![InfoMessage::new(50001, 10, "then printed")]),
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let mut ctx = ClientContext::default();
        ctx.user_name = "sa".to_string();
        ctx.password = "MockPass123!".to_string();
        ctx.database = "master".to_string();
        ctx.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        ctx.mars_enabled = true;
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let client = TdsConnectionProvider {}
            .create_client(ctx, &datasource, None)
            .await
            .expect("MARS connect");
        let connection = Arc::new(LogicalConnection::new(client));

        let claim = connection.state.claim_execute(1).expect("claim cursor 1");
        let mut cursor = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .expect("lock cursor 1");
        let failed = cursor
            .execute("SELECT FAILS".into(), ExecuteOptions::default())
            .await;
        assert!(
            matches!(failed, Err(mssql_tds::error::Error::SqlServerError { .. })),
            "{failed:?}"
        );
        assert!(!cursor.has_open_batch());
        let messages: Vec<_> = cursor
            .take_info_messages()
            .into_iter()
            .map(|info| info.message)
            .collect();
        assert_eq!(messages, ["then printed"]);

        drop(cursor);
        connection.state.release_operation(claim.operation_id);
        connection.remove_mars_request(1);
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("clean MARS close");
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown_tx.send(());
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn mars_close_with_commit_drains_cursor_results_first() {
        let (connection, store, shutdown) =
            super::mars_connection_with_pending_cursor(mssql_mock_tds::SmpMockConfig::default())
                .await;
        // Dropping cursor 1's request with unread results inside the transaction
        // would retire the connection, and SQL Server rejects the COMMIT (3981).
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("close drains cursor 1, then commits");
        assert_eq!(
            super::transaction_request_types(&store).await,
            vec![5, 7],
            "BEGIN, then COMMIT"
        );
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    }

    /// Two MARS cursors starting a manual-commit transaction at once begin
    /// one between them: each checks under the transaction lock, so one COMMIT
    /// ends their work (`@@TRANCOUNT` 2 would leave it uncommitted).
    #[tokio::test]
    async fn mars_cursors_beginning_at_once_begin_one_transaction() {
        use mssql_mock_tds::{MockTdsServer, QueryResponse, SmpMockConfig, TM_BEGIN_DELAY_KEY};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig::default());
        let addr = server.local_addr();
        server.query_registry().lock().await.register(
            TM_BEGIN_DELAY_KEY,
            QueryResponse::select_one().with_delay(Duration::from_millis(300)),
        );
        let store = server.connection_store();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let mut ctx = ClientContext::default();
        ctx.user_name = "sa".to_string();
        ctx.password = "MockPass123!".to_string();
        ctx.database = "master".to_string();
        ctx.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        ctx.mars_enabled = true;
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let client = TdsConnectionProvider {}
            .create_client(ctx, &datasource, None)
            .await
            .expect("MARS connect");
        let connection = Arc::new(LogicalConnection::new(client));

        let claim1 = connection.state.claim_execute(1).unwrap();
        let claim2 = connection.state.claim_execute(2).unwrap();
        let mut c1 = connection
            .lock_cursor_operation(claim1.operation_id)
            .await
            .unwrap();
        let mut c2 = connection
            .lock_cursor_operation(claim2.operation_id)
            .await
            .unwrap();
        assert!(!c1.has_active_transaction() && !c2.has_active_transaction());
        let (a, b) = tokio::join!(
            c1.begin_transaction_if_none(
                TransactionIsolationLevel::NoChange,
                None,
                ExecuteOptions::default()
            ),
            c2.begin_transaction_if_none(
                TransactionIsolationLevel::NoChange,
                None,
                ExecuteOptions::default()
            ),
        );
        assert_eq!(
            [a.unwrap(), b.unwrap()]
                .into_iter()
                .filter(|&began| began)
                .count(),
            1
        );
        assert_eq!(super::transaction_request_types(&store).await, vec![5]);
        drop(c1);
        drop(c2);
        connection.state.release_operation(claim1.operation_id);
        connection.state.release_operation(claim2.operation_id);

        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("commit on close");
        assert_eq!(
            super::transaction_request_types(&store).await,
            vec![5, 7],
            "one BEGIN, one COMMIT"
        );
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
        let _ = server_task.await;
    }

    /// Closing with COMMIT waits for a cursor's session to settle first: SQL
    /// Server refuses the COMMIT (3981) while it owes that response's last
    /// packet, ending the transaction.
    #[tokio::test]
    async fn mars_close_with_commit_waits_for_a_settling_session() {
        let (connection, store, shutdown) =
            super::mars_connection_with_settling_tail(Duration::from_millis(300)).await;
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("close waits for cursor 1's session, then commits");
        assert_eq!(
            super::transaction_request_types(&store).await,
            vec![5, 7],
            "BEGIN, then COMMIT"
        );
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    }

    #[tokio::test]
    async fn mars_close_preserves_failing_cursor_drain_info_messages() {
        use crate::async_errors::DatabaseError;
        use pyo3::types::{PyAnyMethods, PyDict, PyList};

        for mode in [CloseMode::Commit, CloseMode::Rollback] {
            let (connection, store, shutdown) =
                super::mars_connection_with_failing_cursor_drain().await;
            let error =
                LogicalConnection::wait_closed(connection.start_close(mode, CLOSE_TIMEOUT, None))
                    .await
                    .expect_err("close must surface cursor drain failure");
            Python::attach(|py| {
                assert!(error.is_instance_of::<DatabaseError>(py), "{error:?}");
                let value = error.value(py);
                let sql_errors = value.getattr("sql_errors").unwrap();
                let sql_errors = sql_errors.cast::<PyList>().unwrap();
                let error_numbers: Vec<u32> = sql_errors
                    .iter()
                    .map(|item| {
                        item.cast::<PyDict>()
                            .unwrap()
                            .get_item("number")
                            .unwrap()
                            .unwrap()
                            .extract()
                            .unwrap()
                    })
                    .collect();
                assert_eq!(error_numbers, vec![50000]);

                let info_messages = value.getattr("info_messages").unwrap();
                let info_messages = info_messages.cast::<PyList>().unwrap();
                let messages: Vec<(u32, String)> = info_messages
                    .iter()
                    .map(|item| {
                        let dict = item.cast::<PyDict>().unwrap();
                        (
                            dict.get_item("number").unwrap().unwrap().extract().unwrap(),
                            dict.get_item("message")
                                .unwrap()
                                .unwrap()
                                .extract()
                                .unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(
                    messages,
                    vec![
                        (50001, "before rows".to_string()),
                        (50002, "before drain error".to_string()),
                    ]
                );
            });
            drop(connection);
            super::assert_no_protocol_violations(&store).await;
            let _ = shutdown.send(());
        }
    }

    /// A MARS connection to `mssql-mock-tds` with session recovery negotiated,
    /// so a connection that breaks while idle reconnects on its next command.
    async fn recoverable_mars_connection() -> (
        Arc<LogicalConnection>,
        Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        use mssql_mock_tds::{
            ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SmpMockConfig,
            SqlDataType,
        };
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let ints = |values: std::ops::Range<i32>| {
            QueryResponse::new(
                vec![ColumnDefinition::new("n", SqlDataType::Int)],
                values
                    .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                    .collect(),
            )
        };
        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("bind mock server")
            .with_smp_config(SmpMockConfig::default());
        let addr = server.local_addr();
        {
            let registry = server.query_registry();
            let mut registry = registry.lock().await;
            registry.register("SELECT 1", ints(1..2));
            registry.register("SELECT BIG", ints(0..100_000));
            registry.set_session_recovery(true);
        }
        let store = server.connection_store();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move { server.run_with_shutdown(shutdown_rx).await });

        let mut ctx = ClientContext::default();
        ctx.user_name = "sa".to_string();
        ctx.password = "MockPass123!".to_string();
        ctx.database = "master".to_string();
        ctx.encryption_options = EncryptionOptions {
            mode: EncryptionSetting::PreferOff,
            trust_server_certificate: true,
            host_name_in_cert: None,
            server_certificate: None,
        };
        ctx.mars_enabled = true;
        ctx.connect_retry_count = 1;
        ctx.connect_retry_interval = 0;
        let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
        let client = TdsConnectionProvider {}
            .create_client(ctx, &datasource, None)
            .await
            .expect("MARS connect");
        (Arc::new(LogicalConnection::new(client)), store, shutdown)
    }

    /// Runs `sql` on cursor `cursor_id` as an execute operation does, reading
    /// every row or only the first; `Ok(true)` when rows are left unread.
    async fn run_on_cursor(
        connection: &LogicalConnection,
        cursor_id: CursorId,
        sql: &str,
        read_all: bool,
    ) -> TdsResult<bool> {
        let claim = connection.state.claim_execute(cursor_id).expect("claim");
        let ran = async {
            let mut cursor = connection
                .lock_cursor_operation(claim.operation_id)
                .await
                .expect("lock the cursor's request");
            if claim.drain_previous {
                cursor.close_query().await?;
            }
            cursor
                .execute(sql.to_string(), ExecuteOptions::default())
                .await?;
            let mut writer = mssql_tds::datatypes::row_writer::DefaultRowWriter::new(1);
            if read_all {
                while cursor.next_row_into(&mut writer).await? {}
            } else {
                assert!(cursor.next_row_into(&mut writer).await?);
            }
            Ok(cursor.has_open_batch())
        }
        .await;
        match ran {
            Ok(open) => assert!(connection.state.finish_execute(claim.operation_id, open)),
            Err(_) => connection.state.release_operation(claim.operation_id),
        }
        ran
    }

    async fn cursor_generation(connection: &LogicalConnection, cursor_id: CursorId) -> u64 {
        let request = connection
            .mars_requests
            .lock()
            .unwrap()
            .get(&cursor_id)
            .cloned()
            .expect("the cursor's request");
        request.lock().await.checkout_generation()
    }

    /// Breaks the physical connection; `true` when it waits for recovery.
    async fn break_transport(connection: &LogicalConnection) -> bool {
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let client = connection.lock_operation(operation).await.unwrap();
        client.abort_mars_transport();
        let recoverable = client.mars_awaits_recovery();
        drop(client);
        connection.state.release_operation(operation);
        recoverable
    }

    async fn recoveries(connection: &LogicalConnection) -> u32 {
        let (operation, _) = connection.state.claim_connection_operation().unwrap();
        let count = connection
            .lock_operation(operation)
            .await
            .unwrap()
            .connection_recovery_count();
        connection.state.release_operation(operation);
        count
    }

    /// As on the sync cursor: once a sibling's command recovers a connection
    /// that broke while idle, an idle cursor runs on a new request rather than
    /// failing on the revoked one, over the one recovered connection.
    #[tokio::test]
    async fn mars_idle_cursor_takes_a_new_request_after_a_siblings_recovery() {
        let (connection, store, shutdown) = recoverable_mars_connection().await;
        for cursor_id in [1, 2] {
            assert!(
                !run_on_cursor(&connection, cursor_id, "SELECT 1", true)
                    .await
                    .unwrap()
            );
        }
        let before = cursor_generation(&connection, 2).await;
        assert!(break_transport(&connection).await);

        let recovering = run_on_cursor(&connection, 1, "SELECT 1", true).await;
        assert!(recovering.is_ok(), "{recovering:?}");
        let renewed = run_on_cursor(&connection, 2, "SELECT 1", true).await;
        assert!(renewed.is_ok(), "{renewed:?}");

        let recovered = cursor_generation(&connection, 1).await;
        assert_ne!(recovered, before);
        assert_eq!(cursor_generation(&connection, 2).await, recovered);
        assert_eq!(recoveries(&connection).await, 1);
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    }

    /// A break with a cursor's results pending, or inside a transaction, is not
    /// recovered: the cursors' next commands fail rather than run on new
    /// requests.
    #[tokio::test]
    async fn mars_cursors_fail_after_a_break_with_results_pending_or_a_transaction_open() {
        for pending in [true, false] {
            let (connection, store, shutdown) = recoverable_mars_connection().await;
            if !pending {
                let (begin, _) = connection.state.claim_connection_operation().unwrap();
                connection
                    .lock_operation(begin)
                    .await
                    .unwrap()
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .expect("BEGIN");
                connection.state.release_operation(begin);
            }
            let (sql, read_all) = if pending {
                ("SELECT BIG", false)
            } else {
                ("SELECT 1", true)
            };
            assert_eq!(
                run_on_cursor(&connection, 1, sql, read_all).await.unwrap(),
                pending
            );
            assert!(
                !run_on_cursor(&connection, 2, "SELECT 1", true)
                    .await
                    .unwrap()
            );
            assert!(!break_transport(&connection).await, "pending {pending}");

            for cursor_id in [1, 2] {
                let failed = run_on_cursor(&connection, cursor_id, "SELECT 1", true).await;
                assert!(
                    matches!(failed, Err(Error::ConnectionClosed(_))),
                    "pending {pending}, cursor {cursor_id}: {failed:?}"
                );
            }
            assert_eq!(recoveries(&connection).await, 0, "pending {pending}");
            drop(connection);
            super::assert_no_protocol_violations(&store).await;
            let _ = shutdown.send(());
        }
    }

    /// A MARS cursor's operation does not wait for the connection's handle
    /// while its request is current, so a transaction request holding the
    /// handle does not hold up sibling cursors.
    #[tokio::test]
    async fn mars_cursor_runs_while_the_handle_is_held() {
        let (connection, store, shutdown) = recoverable_mars_connection().await;
        assert!(
            !run_on_cursor(&connection, 1, "SELECT 1", true)
                .await
                .unwrap()
        );
        let held = connection.handle.lock().await;
        let ran = tokio::time::timeout(
            Duration::from_secs(5),
            run_on_cursor(&connection, 1, "SELECT 1", true),
        )
        .await;
        drop(held);
        assert!(matches!(ran, Ok(Ok(false))), "{ran:?}");
        drop(connection);
        super::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    }
}
