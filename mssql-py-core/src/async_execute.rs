// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Asynchronous command execution for [`crate::async_cursor::PyAsyncCursor`].

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Instant;

use mssql_tds::connection::tds_client::{
    ExecuteOptions, PreparedStatement, ResultSet, StatementId, StatementResult,
    StreamedParamStatus, TdsClient,
};
use mssql_tds::error::{Error, SqlInfoMessage};
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use mssql_tds::query::metadata::ColumnMetadata;
use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator, PyList, PyTuple};
use tokio::sync::Mutex;
use tracing::instrument::WithSubscriber;

use crate::async_cursor::{PyAsyncCursor, map_claim_error};
use crate::async_description::{DescriptionState, materialize};
use crate::async_errors::{InternalError, map_tds_error};
use crate::async_fetch::{BufferedResults, BufferedRowSet, FetchState, FetchStatus};
use crate::async_handle::LogicalConnection;
use crate::async_parameters::{
    ParameterBindingPlan, ParameterMetadata, bind_parameters, parse_input_sizes,
};
use crate::async_query_recovery::{QueryControl, query_future_into_py};
use crate::async_session::{
    AsyncConnectionState, CursorId, ExecuteClaim, OperationId, PreflightTask, SessionOperationGuard,
};
use crate::async_tracing::{in_cursor_operation_span, record_result_set_status};
use crate::async_tvp::{RowStreamError, StreamingExecution, prepare_streams};
use crate::row_writer::PyRowWriter;
use crate::types::ParameterHint;

const EXECUTEMANY_PREFLIGHT_CHUNK_SIZE: usize = 256;
const EXECUTEMANY_EXECUTION_YIELD_INTERVAL: usize = 256;
const EXECUTEMANY_BUFFER_YIELD_INTERVAL: usize = 256;

#[cfg(debug_assertions)]
// Process-global test seam: no unrelated execute may publish while it is armed.
static EXECUTE_PUBLICATION_HOOK: crate::async_fetch::PublicationHook =
    crate::async_fetch::PublicationHook::new();

#[cfg(debug_assertions)]
#[pyfunction]
pub(crate) fn _arm_execute_publication_pause<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    EXECUTE_PUBLICATION_HOOK.arm_python(py)
}

#[cfg(debug_assertions)]
#[pyfunction]
pub(crate) fn _release_execute_publication_pause() {
    release_execute_publication_pause();
}

#[cfg(debug_assertions)]
pub(crate) fn release_execute_publication_pause() {
    EXECUTE_PUBLICATION_HOOK.release();
}

async fn yield_at_interval(completed: usize, interval: usize, phase: &'static str) {
    if completed.is_multiple_of(interval) {
        tracing::trace!(
            phase,
            completed,
            "PyAsyncCursor::executemany: yielding at {phase} interval; completed={completed}"
        );
        tokio::task::yield_now().await;
    }
}

fn get_or_create_binding_plan<'a>(
    plan: &'a mut Option<ParameterBindingPlan>,
    operation: &str,
    named: bool,
) -> PyResult<&'a ParameterBindingPlan> {
    if plan.is_none() {
        *plan = Some(ParameterBindingPlan::new(operation, named)?);
    }
    Ok(plan.as_ref().expect("binding plan was initialized"))
}

/// Cursor-local state for prepared execution and deferred handle cleanup.
#[derive(Default)]
pub(crate) struct PreparedState {
    statement: Option<PreparedStatement>,
    parameter_signature: Vec<ParameterMetadata>,
    orphaned: Option<StatementId>,
}

impl PreparedState {
    pub(crate) fn take_statement_ids(&mut self) -> [Option<StatementId>; 2] {
        let current = self.statement.as_mut().and_then(PreparedStatement::take_id);
        let orphaned = self.orphaned.take();
        self.statement = None;
        self.parameter_signature.clear();
        [current, orphaned]
    }
}

/// Release cursor-local server handles through an already validated client borrow.
pub(crate) async fn release_prepared_statements(
    client: &mut TdsClient,
    prepared_state: &Mutex<PreparedState>,
    timeout: u32,
) -> Result<(), Error> {
    let statement_ids = prepared_state.lock().await.take_statement_ids();
    let mut released = None;
    for statement_id in statement_ids.into_iter().flatten() {
        if released == Some(statement_id) {
            continue;
        }
        client
            .unprepare(
                statement_id,
                ExecuteOptions {
                    timeout: Some(timeout),
                    ..Default::default()
                },
            )
            .await?;
        released = Some(statement_id);
    }
    Ok(())
}

fn should_replace_prepared_statement(
    state: &PreparedState,
    operation: &str,
    parameter_signature: &[ParameterMetadata],
    reset_cursor: bool,
) -> bool {
    reset_cursor
        || state
            .statement
            .as_ref()
            .is_none_or(|statement| statement.sql() != operation)
        || state.parameter_signature != parameter_signature
}

struct ExecuteRequest<'a> {
    operation: Cow<'a, str>,
    rpc_parameters: Vec<RpcParameter>,
    parameter_signature: Vec<ParameterMetadata>,
    use_prepare: bool,
    reset_cursor: bool,
    timeout: u32,
    autocommit: bool,
    drain_previous: bool,
    streaming: Option<StreamingExecution>,
    /// One absolute deadline spans an implicit BEGIN, session recovery and the
    /// statement, instead of each step restarting the timeout. Set for pooled leases.
    shared_deadline: bool,
}

fn rowcount_from_rows_affected(rows_affected: Option<u64>) -> i64 {
    rows_affected
        .and_then(|count| i64::try_from(count).ok())
        .unwrap_or(-1)
}

fn accumulate_rowcount(total: &mut Option<i64>, count: i64) {
    if count < 0 {
        *total = None;
    } else if let Some(current) = *total {
        *total = current.checked_add(count);
    }
}

/// Execution snapshot retaining the logical parent until protocol work settles.
pub(crate) struct ExecuteResources {
    client: Arc<LogicalConnection>,
    dispatch: Option<tracing::Dispatch>,
    prepared_state: Arc<Mutex<PreparedState>>,
    autocommit: bool,
    session_state: Arc<AsyncConnectionState>,
    cursor_id: CursorId,
    timeout: u32,
    input_sizes: Option<Vec<ParameterHint>>,
    input_sizes_generation: u64,
    cleanup_required: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    fetch_state: Arc<FetchState>,
    description_state: Arc<DescriptionState>,
    rowcount: Arc<AtomicI64>,
    buffered_results: Arc<BufferedResults>,
}

impl ExecuteResources {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        client: Arc<LogicalConnection>,
        dispatch: Option<tracing::Dispatch>,
        prepared_state: Arc<Mutex<PreparedState>>,
        autocommit: bool,
        session_state: Arc<AsyncConnectionState>,
        cursor_id: CursorId,
        timeout: u32,
        input_sizes: Option<Vec<ParameterHint>>,
        input_sizes_generation: u64,
        cleanup_required: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        fetch_state: Arc<FetchState>,
        description_state: Arc<DescriptionState>,
        rowcount: Arc<AtomicI64>,
        buffered_results: Arc<BufferedResults>,
    ) -> Self {
        Self {
            client,
            dispatch,
            prepared_state,
            autocommit,
            session_state,
            cursor_id,
            timeout,
            input_sizes,
            input_sizes_generation,
            cleanup_required,
            closed,
            fetch_state,
            description_state,
            rowcount,
            buffered_results,
        }
    }
}

enum ExecuteOutcome {
    NoRows(i64),
    TerminalNoRows(i64),
    Rows(Vec<ColumnMetadata>),
}

impl ExecuteOutcome {
    fn has_open_batch(&self) -> bool {
        !matches!(self, Self::TerminalNoRows(_))
    }

    fn has_rows(&self) -> bool {
        matches!(self, Self::Rows(_))
    }

    fn fetch_status(&self) -> FetchStatus {
        match self {
            Self::NoRows(_) => FetchStatus::NoResultSet,
            Self::TerminalNoRows(_) => FetchStatus::TerminalNoRows,
            Self::Rows(_) => FetchStatus::Ready,
        }
    }

    fn result_set_status(&self) -> &'static str {
        match self {
            Self::NoRows(_) | Self::TerminalNoRows(_) => "no_rows",
            Self::Rows(_) => "rows",
        }
    }

    fn rowcount(&self) -> i64 {
        match self {
            Self::NoRows(rowcount) | Self::TerminalNoRows(rowcount) => *rowcount,
            Self::Rows(_) => -1,
        }
    }
}

struct ExecuteFailure {
    error: Error,
    break_connection: bool,
    python_error: Option<Box<PyErr>>,
}

impl ExecuteFailure {
    fn broken(error: Error) -> Self {
        Self {
            error,
            break_connection: true,
            python_error: None,
        }
    }

    fn after_request(client: &TdsClient, error: Error, request_admitted: bool) -> Self {
        Self {
            error,
            break_connection: request_admitted && client.is_connection_dead(),
            python_error: None,
        }
    }

    fn breaks_session(&self, has_open_batch: bool) -> bool {
        has_open_batch || self.break_connection
    }
}

impl From<Error> for ExecuteFailure {
    fn from(error: Error) -> Self {
        Self {
            error,
            break_connection: false,
            python_error: None,
        }
    }
}

fn control_command_failure(
    client: &TdsClient,
    error: Error,
    request_admitted: bool,
) -> ExecuteFailure {
    if !request_admitted
        || (matches!(error, Error::OperationCancelledError(_))
            && !client.has_open_batch()
            && !client.is_connection_dead())
    {
        error.into()
    } else {
        ExecuteFailure::broken(error)
    }
}

fn operation_timeout_error() -> Error {
    Error::TimeoutError(mssql_tds::error::TimeoutErrorType::String(
        "Query timeout expired".to_string(),
    ))
}

/// TDS budgets are whole seconds, so round the remaining time up; the caller's
/// absolute timer, not this rounding, decides when the operation expires.
fn step_timeout(
    timeout: u32,
    deadline: Option<tokio::time::Instant>,
) -> Result<Option<u32>, ExecuteFailure> {
    let Some(deadline) = deadline else {
        return Ok((timeout != 0).then_some(timeout));
    };
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(operation_timeout_error().into());
    }
    Ok(Some(
        remaining
            .as_nanos()
            .div_ceil(1_000_000_000)
            .min(u128::from(u32::MAX)) as u32,
    ))
}

/// Cancels instead of dropping the work at the deadline: TDS then stops a
/// reconnect or settles the sent request with ATTENTION before returning.
/// The clock is checked before every poll of `work`, so a worker resuming past
/// the deadline cancels first and cannot let ready recovery send the statement.
/// It is checked again after the poll that completes `work`, so a poll that
/// outlasts the deadline is not accepted either; such work performs no further
/// I/O, so [`with_client_deadline`] settles any batch it left open. Work that
/// only finishes after the deadline is reported as timed out; its cancelled
/// handle must not reach a later read or row.
async fn with_operation_deadline<T>(
    deadline: tokio::time::Instant,
    cancel: &mssql_tds::core::CancelHandle,
    work: impl Future<Output = Result<T, ExecuteFailure>>,
) -> Result<T, ExecuteFailure> {
    tokio::pin!(work);
    let timer = tokio::time::sleep_until(deadline);
    tokio::pin!(timer);
    let finished = std::future::poll_fn(|cx| {
        // The timer wakes this task; the clock decides, even before the timer fires.
        if timer.as_mut().poll(cx).is_ready() || tokio::time::Instant::now() >= deadline {
            return std::task::Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    })
    .await;
    let late = match finished {
        Some(result) if tokio::time::Instant::now() < deadline => return result,
        // Completed during a poll that crossed the deadline: never poll it again.
        Some(result) => {
            cancel.cancel();
            result
        }
        None => {
            cancel.cancel();
            work.await
        }
    };
    match late {
        Ok(_) => Err(operation_timeout_error().into()),
        Err(mut failure) => {
            if matches!(failure.error, Error::OperationCancelledError(_)) {
                failure.error = operation_timeout_error();
            }
            Err(failure)
        }
    }
}

fn operation_deadline(request: &ExecuteRequest<'_>) -> Option<tokio::time::Instant> {
    (request.shared_deadline && request.timeout != 0).then(|| {
        tokio::time::Instant::now() + std::time::Duration::from_secs(request.timeout.into())
    })
}

/// Runs `work` on `client` within `deadline`, then settles any batch the
/// expired deadline left open (see [`settle_expired_batch`]). A batch whose
/// ATTENTION already failed inside `work`, such as a replaced result drained
/// under this deadline, is closed but leaves its transport open and dead;
/// that transport is dropped too, so the server stops the abandoned work.
async fn with_client_deadline<T>(
    client: &mut TdsClient,
    deadline: Option<tokio::time::Instant>,
    cancel: &mssql_tds::core::CancelHandle,
    work: impl AsyncFnOnce(&mut TdsClient) -> Result<T, ExecuteFailure>,
) -> Result<T, ExecuteFailure> {
    // Boxed: the statement future is large and the callers run on worker stacks.
    let Some(deadline) = deadline else {
        return Box::pin(work(client)).await;
    };
    let mut result = with_operation_deadline(deadline, cancel, Box::pin(work(&mut *client))).await;
    if let Err(failure) = &mut result
        && (client.has_open_batch() || (failure.break_connection && client.is_connection_dead()))
        && tokio::time::Instant::now() >= deadline
    {
        settle_expired_batch(client, cancel, failure).await;
    }
    result
}

/// Work that completes in the poll crossing its deadline may have read only
/// the start of a response, so no further I/O stops the batch still running
/// on the server. ATTENTION ends it; if that cannot settle, dropping the
/// transport does, without a graceful shutdown that could outlast the
/// timeout. Either way the connection is discarded.
async fn settle_expired_batch(
    client: &mut TdsClient,
    cancel: &mssql_tds::core::CancelHandle,
    failure: &mut ExecuteFailure,
) {
    failure.break_connection = true;
    if !client.is_connection_dead() {
        match client
            .cancel_query(cancel.cancel_timeout_secs().unwrap_or(0))
            .await
        {
            Ok(()) if !client.has_open_batch() => return,
            Ok(()) => {}
            Err(error) => tracing::warn!(%error, "Cancelling a timed-out batch failed"),
        }
    }
    client.abort_connection();
}

async fn execute_on_client(
    client: &mut TdsClient,
    prepared_state: &Mutex<PreparedState>,
    claim: &ExecuteClaim,
    request: ExecuteRequest<'_>,
) -> Result<ExecuteOutcome, ExecuteFailure> {
    let deadline = operation_deadline(&request);
    with_client_deadline(
        client,
        deadline,
        &claim.cancel_handle,
        async |client: &mut TdsClient| {
            execute_steps(client, prepared_state, claim, request, deadline).await
        },
    )
    .await
}

async fn execute_steps(
    client: &mut TdsClient,
    prepared_state: &Mutex<PreparedState>,
    claim: &ExecuteClaim,
    request: ExecuteRequest<'_>,
    deadline: Option<tokio::time::Instant>,
) -> Result<ExecuteOutcome, ExecuteFailure> {
    let ExecuteRequest {
        operation,
        rpc_parameters,
        parameter_signature,
        use_prepare,
        reset_cursor,
        timeout,
        autocommit,
        drain_previous,
        mut streaming,
        shared_deadline: _,
    } = request;

    if drain_previous {
        // The replaced statement's own handle never sees this operation's deadline.
        client
            .close_query_with_cancel(&claim.cancel_handle)
            .await
            .map_err(|error| ExecuteFailure::after_request(client, error, true))?;
    }
    // The outer timer checks the deadline only before each poll; TDS also
    // checks it when recovery completes and before writing the request.
    let step_options = |timeout| ExecuteOptions {
        timeout,
        cancel: Some(&claim.cancel_handle),
        deadline: deadline.map(tokio::time::Instant::into_std),
        ..Default::default()
    };
    if !autocommit && !client.has_active_transaction() {
        let requests_admitted = client.requests_admitted();
        client
            .begin_transaction_with_options(
                TransactionIsolationLevel::NoChange,
                None,
                step_options(step_timeout(timeout, deadline)?),
            )
            .await
            .map_err(|error| {
                control_command_failure(
                    client,
                    error,
                    client.requests_admitted() != requests_admitted,
                )
            })?;
    }
    // Recovery during an implicit BEGIN consumes the statement's remaining budget.
    let options = step_options(step_timeout(timeout, deadline)?);

    let requests_admitted = client.requests_admitted();
    let mut python_error = None;
    let first = if use_prepare {
        // TODO(performance): Benchmark prepared-statement reuse independently
        // from placeholder scanning and scalar conversion.
        let mut state = prepared_state.lock().await;
        let replace_statement = should_replace_prepared_statement(
            &state,
            operation.as_ref(),
            &parameter_signature,
            reset_cursor,
        );
        if replace_statement {
            if let Some(mut statement) = state.statement.take()
                && let Some(statement_id) = statement.take_id()
            {
                state.orphaned = Some(statement_id);
            }
            state.statement = Some(PreparedStatement::new(operation.into_owned()));
            state.parameter_signature = parameter_signature;
        }
        let PreparedState {
            statement,
            parameter_signature: _,
            orphaned,
        } = &mut *state;
        let statement = statement
            .as_mut()
            .expect("prepared statement was initialized");
        if let Some(streaming) = streaming.as_mut() {
            match client
                .begin_execute_prepared(statement, rpc_parameters, orphaned, options)
                .await
            {
                Ok(status) => {
                    send_tvp_rows(
                        client,
                        status,
                        streaming,
                        Some((statement, orphaned)),
                        &mut python_error,
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        } else {
            client
                .execute_prepared(statement, rpc_parameters, orphaned, options)
                .await
        }
    } else if rpc_parameters.is_empty() {
        client.execute(operation.into_owned(), options).await
    } else if let Some(streaming) = streaming.as_mut() {
        match client
            .begin_sp_executesql(operation.into_owned(), rpc_parameters, options)
            .await
        {
            Ok(status) => send_tvp_rows(client, status, streaming, None, &mut python_error).await,
            Err(error) => Err(error),
        }
    } else {
        client
            .execute_sp_executesql(operation.into_owned(), rpc_parameters, options)
            .await
    };
    if first.is_err() && streaming.is_some() {
        client.cancel_streamed_write().await;
    }
    let first = first.map_err(|error| {
        let mut failure = ExecuteFailure::after_request(
            client,
            error,
            client.requests_admitted() != requests_admitted,
        );
        failure.python_error = python_error.map(Box::new);
        failure
    })?;
    Ok(match first {
        StatementResult::Rows => ExecuteOutcome::Rows(client.get_metadata().clone()),
        StatementResult::NoRows { rows_affected } if client.has_open_batch() => {
            ExecuteOutcome::NoRows(rowcount_from_rows_affected(rows_affected))
        }
        StatementResult::NoRows { rows_affected } => {
            ExecuteOutcome::TerminalNoRows(rowcount_from_rows_affected(rows_affected))
        }
        StatementResult::End => ExecuteOutcome::TerminalNoRows(-1),
    })
}

async fn send_tvp_rows(
    client: &mut TdsClient,
    mut status: StreamedParamStatus,
    execution: &mut StreamingExecution,
    mut prepared: Option<(&mut PreparedStatement, &mut Option<StatementId>)>,
    python_error: &mut Option<PyErr>,
) -> Result<StatementResult, Error> {
    let mut preserve_error = |error| {
        *python_error = Some(error);
        Error::UsageError("Python TVP row producer failed".to_string())
    };
    loop {
        let param_name = match status {
            StreamedParamStatus::Complete(result) => return Ok(result),
            StreamedParamStatus::NeedData { param_name } => param_name,
        };
        let position = execution
            .streams
            .iter()
            .position(|(name, _)| *name == param_name)
            .ok_or_else(|| {
                Error::UsageError("No Python row source for streamed TVP".to_string())
            })?;
        let (_, stream) = execution.streams.remove(position);
        while let Some(values) = stream.next(execution).await.map_err(|error| match error {
            RowStreamError::Cancelled => {
                Error::OperationCancelledError("Async query was cancelled".to_string())
            }
            RowStreamError::Python(error) => preserve_error(error),
        })? {
            client.write_streamed_tvp_cells(&values).await?;
        }
        status = match prepared.as_mut() {
            Some((statement, orphaned)) => {
                client
                    .end_execute_prepared_param(statement, orphaned)
                    .await?
            }
            None => client.end_streamed_param().await?,
        };
    }
}

struct ExecuteManyRequest {
    operation: String,
    parameter_sets: Vec<BoundParameterSet>,
    use_prepare: bool,
    timeout: u32,
    autocommit: bool,
    shared_deadline: bool,
}

type BoundParameterSet = (Vec<RpcParameter>, Vec<ParameterMetadata>);

struct ExecuteManyFailure {
    failure: ExecuteFailure,
    row_index: usize,
}

struct ExecuteManyBindingState {
    operation: String,
    iterator: Py<PyIterator>,
    hints: Option<Vec<ParameterHint>>,
    parameter_sets: Vec<BoundParameterSet>,
    plan: Option<ParameterBindingPlan>,
    named: Option<bool>,
}

struct ExecuteManyPreflightGuard {
    cursor_id: CursorId,
    dispatch: Option<tracing::Dispatch>,
    completed: bool,
}

impl ExecuteManyPreflightGuard {
    fn new(cursor_id: CursorId, dispatch: Option<tracing::Dispatch>) -> Self {
        Self {
            cursor_id,
            dispatch,
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for ExecuteManyPreflightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _guard = self.dispatch.as_ref().map(tracing::dispatcher::set_default);
            tracing::warn!(
                cursor_id = self.cursor_id,
                "PyAsyncCursor::executemany: interrupted during parameter preflight; cursor_id={}; connection remains usable",
                self.cursor_id
            );
        }
    }
}

struct ExecuteManyInterruptionGuard {
    cursor_id: CursorId,
    operation_id: OperationId,
    phase: &'static str,
    dispatch: Option<tracing::Dispatch>,
    completed: bool,
}

impl ExecuteManyInterruptionGuard {
    fn new(
        cursor_id: CursorId,
        operation_id: OperationId,
        dispatch: Option<tracing::Dispatch>,
    ) -> Self {
        Self {
            cursor_id,
            operation_id,
            phase: "execution",
            dispatch,
            completed: false,
        }
    }

    fn set_phase(&mut self, phase: &'static str) {
        self.phase = phase;
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for ExecuteManyInterruptionGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _guard = self.dispatch.as_ref().map(tracing::dispatcher::set_default);
            tracing::warn!(
                cursor_id = self.cursor_id,
                operation_id = self.operation_id,
                phase = self.phase,
                "PyAsyncCursor::executemany: interrupted; cursor_id={}; operation_id={}; phase={}; connection marked broken",
                self.cursor_id,
                self.operation_id,
                self.phase
            );
        }
    }
}

/// Executes one executemany row and buffers every result its batch produces.
async fn execute_row(
    client: &mut TdsClient,
    prepared_state: &Mutex<PreparedState>,
    claim: &ExecuteClaim,
    request: ExecuteRequest<'_>,
    deadline: Option<tokio::time::Instant>,
    results: &mut VecDeque<BufferedRowSet>,
    total: &mut Option<i64>,
) -> Result<(), ExecuteFailure> {
    match execute_steps(client, prepared_state, claim, request, deadline).await? {
        ExecuteOutcome::Rows(metadata) => {
            results.push_back(read_buffered_row_set(client, metadata).await?);
        }
        ExecuteOutcome::NoRows(count) | ExecuteOutcome::TerminalNoRows(count) => {
            accumulate_rowcount(total, count);
        }
    }
    while client.has_open_batch() {
        let next = client
            .advance()
            .await
            .map_err(|error| ExecuteFailure::after_request(client, error, true))?;
        match next {
            StatementResult::Rows => {
                let metadata = client.get_metadata().clone();
                results.push_back(read_buffered_row_set(client, metadata).await?);
            }
            StatementResult::NoRows { rows_affected } => {
                accumulate_rowcount(total, rowcount_from_rows_affected(rows_affected));
            }
            StatementResult::End => break,
        }
    }
    Ok(())
}

async fn execute_many_on_client(
    client: &mut TdsClient,
    prepared_state: &Mutex<PreparedState>,
    claim: &ExecuteClaim,
    request: ExecuteManyRequest,
) -> Result<(i64, VecDeque<BufferedRowSet>), ExecuteManyFailure> {
    let ExecuteManyRequest {
        operation,
        parameter_sets,
        use_prepare,
        timeout,
        autocommit,
        shared_deadline,
    } = request;
    let mut total = Some(0_i64);
    let mut results = VecDeque::new();

    if parameter_sets.is_empty() && claim.drain_previous {
        client
            .close_query()
            .await
            .map_err(|error| control_command_failure(client, error, true))
            .map_err(|failure| ExecuteManyFailure {
                failure,
                row_index: 0,
            })?;
    }

    for (row_index, (rpc_parameters, parameter_signature)) in parameter_sets.into_iter().enumerate()
    {
        let request = ExecuteRequest {
            operation: Cow::Borrowed(&operation),
            rpc_parameters,
            parameter_signature,
            use_prepare,
            reset_cursor: row_index == 0,
            timeout,
            autocommit,
            drain_previous: row_index == 0 && claim.drain_previous,
            streaming: None,
            shared_deadline,
        };
        // A row's deadline also covers buffering its results and later statements.
        let deadline = operation_deadline(&request);
        with_client_deadline(
            client,
            deadline,
            &claim.cancel_handle,
            async |client: &mut TdsClient| {
                execute_row(
                    client,
                    prepared_state,
                    claim,
                    request,
                    deadline,
                    &mut results,
                    &mut total,
                )
                .await
            },
        )
        .await
        .map_err(|failure| ExecuteManyFailure { failure, row_index })?;
        client.take_dml_result_counts();
        yield_at_interval(
            row_index + 1,
            EXECUTEMANY_EXECUTION_YIELD_INTERVAL,
            "execution",
        )
        .await;
    }

    Ok((
        if results.is_empty() {
            total.unwrap_or(-1)
        } else {
            -1
        },
        results,
    ))
}

async fn read_buffered_row_set(
    client: &mut TdsClient,
    metadata: Vec<ColumnMetadata>,
) -> Result<BufferedRowSet, ExecuteFailure> {
    let mut rows = VecDeque::new();
    loop {
        let mut writer = PyRowWriter::new(metadata.len());
        if !client
            .next_row_into(&mut writer)
            .await
            .map_err(|error| ExecuteFailure::after_request(client, error, true))?
        {
            break;
        }
        rows.push_back(writer);
        yield_at_interval(
            rows.len(),
            EXECUTEMANY_BUFFER_YIELD_INTERVAL,
            "result_buffering",
        )
        .await;
    }
    Ok(BufferedRowSet { metadata, rows })
}

async fn bind_parameter_sets(
    operation: String,
    seq_of_parameters: Py<PyAny>,
    hints: Option<Vec<ParameterHint>>,
) -> PyResult<(String, Vec<BoundParameterSet>)> {
    let iterator = Python::attach(|py| {
        seq_of_parameters
            .bind(py)
            .try_iter()
            .map(Bound::<PyIterator>::unbind)
    })?;
    let mut state = ExecuteManyBindingState {
        operation,
        iterator,
        hints,
        parameter_sets: Vec::new(),
        plan: None,
        named: None,
    };
    loop {
        let (next_state, exhausted) = tokio::task::spawn_blocking(move || {
            Python::attach(|py| bind_parameter_chunk(py, state))
        })
        .await
        .map_err(|error| {
            PyRuntimeError::new_err(format!(
                "ExecuteMany parameter binding task failed: {error}"
            ))
        })??;
        state = next_state;
        if exhausted {
            break;
        }
        tokio::task::yield_now().await;
    }
    let ExecuteManyBindingState {
        operation,
        parameter_sets,
        plan,
        ..
    } = state;
    Ok((
        plan.map_or_else(|| operation, |plan| plan.operation().to_string()),
        parameter_sets,
    ))
}

fn bind_parameter_chunk(
    py: Python<'_>,
    mut state: ExecuteManyBindingState,
) -> PyResult<(ExecuteManyBindingState, bool)> {
    let mut iterator = state.iterator.bind(py).clone();
    for _ in 0..EXECUTEMANY_PREFLIGHT_CHUNK_SIZE {
        let Some(row) = iterator.next() else {
            return Ok((state, true));
        };
        let row = row?;
        let row_index = state.parameter_sets.len();
        let row_is_named = row.cast::<PyDict>().is_ok();
        let row_is_positional = row.cast::<PyTuple>().is_ok()
            || row.cast::<PyList>().is_ok()
            || row.get_type().name()? == "Row";
        if !row_is_named && !row_is_positional {
            return Err(PyTypeError::new_err(format!(
                "executemany parameter row {row_index} must be a tuple, list, Row, or dict"
            )));
        }
        if state.named.is_some_and(|named| named != row_is_named) {
            return Err(PyTypeError::new_err(format!(
                "Mixed parameter types in executemany at row {row_index}"
            )));
        }
        state.named = Some(row_is_named);

        let plan = get_or_create_binding_plan(&mut state.plan, &state.operation, row_is_named)?;
        let parameter_set = plan
            .bind_row(&row, state.hints.as_deref())
            .map_err(|error| {
                if error.is_instance_of::<PyTypeError>(py) {
                    PyTypeError::new_err(format!("executemany parameter row {row_index}: {error}"))
                } else {
                    error
                }
            })?;
        state.parameter_sets.push(parameter_set);
    }
    Ok((state, false))
}

fn map_execute_error(error: Error, info_messages: Vec<SqlInfoMessage>) -> PyErr {
    tracing::debug!("PyAsyncCursor::execute: failed: {error}");
    map_tds_error(
        "PyAsyncCursor.execute failed while executing query",
        error,
        info_messages,
    )
}

async fn settle_cancelled_execute(
    connection: &LogicalConnection,
    operation_id: OperationId,
    guard: &mut SessionOperationGuard,
    control: &QueryControl,
) -> PyResult<()> {
    let mut client = connection
        .lock_operation(operation_id)
        .await
        .map_err(|error| {
            guard.settle(false);
            control.complete_if_released();
            map_claim_error(error)
        })?;
    let result = control.settle_open_batch(&mut client).await;
    drop(client);
    guard.settle(result.is_err());
    control.complete_if_released();
    result
}

fn cancelled_execute_error() -> PyErr {
    map_execute_error(
        Error::OperationCancelledError("Async query was cancelled".to_string()),
        Vec::new(),
    )
}

pub(crate) fn set_input_sizes(
    cursor: &mut PyAsyncCursor,
    sizes: &Bound<'_, PyAny>,
) -> PyResult<()> {
    cursor.replace_input_sizes(parse_input_sizes(sizes)?)
}

fn consume_input_sizes(cursor: &Py<PyAsyncCursor>, generation: u64) {
    Python::attach(|py| {
        let mut cursor = cursor.borrow_mut(py);
        if cursor.input_sizes_generation() == generation {
            cursor.clear_input_sizes();
        }
    });
}

pub(crate) fn execute<'py>(
    cursor: Py<PyAsyncCursor>,
    py: Python<'py>,
    operation: String,
    parameters: &Bound<'_, PyTuple>,
    use_prepare: bool,
    reset_cursor: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let resources = cursor.borrow(py).execute_resources()?;
    let ExecuteResources {
        client,
        dispatch,
        prepared_state,
        autocommit,
        session_state,
        cursor_id,
        timeout,
        input_sizes,
        input_sizes_generation,
        cleanup_required,
        closed: _,
        fetch_state,
        description_state,
        rowcount,
        buffered_results,
    } = resources;
    let mut streams = Vec::new();
    let (operation, rpc_parameters, parameter_signature) =
        bind_parameters(operation, parameters, input_sizes.as_deref(), &mut streams)?;
    let streams = prepare_streams(py, streams)?;
    client.operation_loop(py)?;
    // A refused claim must not build, or fail to build, a scope that retires
    // the lease another cursor holds.
    let claim = session_state
        .claim_execute(cursor_id)
        .map_err(map_claim_error)?;
    let operation_auth = {
        let _guard = dispatch.as_ref().map(tracing::dispatcher::set_default);
        client.operation_auth(py)
    }
    .inspect_err(|_| session_state.release_operation(claim.operation_id))?;
    let mut request = ExecuteRequest {
        operation: Cow::Owned(operation),
        rpc_parameters,
        parameter_signature,
        use_prepare,
        reset_cursor,
        timeout,
        autocommit,
        drain_previous: claim.drain_previous,
        streaming: None,
        shared_deadline: false,
    };
    let operation_id = claim.operation_id;
    let future_state = session_state.clone();
    let previous_fetch_status = fetch_state.replace(FetchStatus::NoResultSet);
    let future_fetch_state = fetch_state.clone();
    let previous_description = description_state.replace(None);
    let future_description_state = description_state.clone();
    let previous_rowcount = rowcount.swap(-1, Ordering::AcqRel);
    let previous_buffered_results = buffered_results.replace(VecDeque::new());
    let future_rowcount = rowcount.clone();
    let query_control = QueryControl::for_delivery(
        session_state.clone(),
        "execute",
        client.clone(),
        fetch_state.clone(),
        description_state.clone(),
        buffered_results.clone(),
        cursor.clone_ref(py).into_any(),
    );
    query_control.register_execute(operation_id);
    let worker_control = query_control.clone();
    request.streaming = (!streams.is_empty()).then(|| StreamingExecution {
        streams,
        cancelled: claim.cancel_handle.child_token(),
    });

    let future = async move {
        let mut operation_guard = SessionOperationGuard::new(future_state, operation_id);
        cleanup_required.store(true, Ordering::Release);
        tracing::info!(
            "PyAsyncCursor::execute: executing query; parameter_count={}, use_prepare={}, reset_cursor={}",
            request.rpc_parameters.len(),
            request.use_prepare,
            request.reset_cursor
        );

        let (result, info_messages, has_open_batch) = {
            let mut client = client
                .lock_operation_with_auth(operation_id, operation_auth)
                .await
                .map_err(|error| {
                    operation_guard.settle(false);
                    map_claim_error(error)
                })?;
            request.shared_deadline = client.is_pooled();
            let mut result = execute_on_client(&mut client, &prepared_state, &claim, request).await;
            if let Err(failure) = &result {
                client.observe_error(&failure.error);
            }
            // A failed credential check must not publish completed work.
            if let Err(error) = client.finish_auth()
                && result.is_ok()
            {
                result = Err(ExecuteFailure::broken(error));
            }
            let info_messages = if matches!(
                result,
                Err(ExecuteFailure {
                    error: Error::SqlServerError { .. },
                    ..
                })
            ) {
                client.take_info_messages()
            } else {
                Vec::new()
            };
            let has_open_batch = client.has_open_batch();
            (result, info_messages, has_open_batch)
        };

        match result {
            Ok(outcome) => {
                let next_rowcount = outcome.rowcount();
                let has_open_batch = outcome.has_open_batch();
                let has_result_set = outcome.has_rows();
                let fetch_status = outcome.fetch_status();
                record_result_set_status(outcome.result_set_status());
                let metadata = match outcome {
                    ExecuteOutcome::Rows(metadata) => Some(metadata),
                    ExecuteOutcome::NoRows(_) | ExecuteOutcome::TerminalNoRows(_) => None,
                };
                let column_count = metadata.as_ref().map_or(0, Vec::len);
                consume_input_sizes(&cursor, input_sizes_generation);
                let description_started = Instant::now();
                let description = tokio::select! {
                    result = materialize(metadata) => result,
                    () = worker_control.cancelled() => {
                        settle_cancelled_execute(&client, operation_id, &mut operation_guard, &worker_control).await?;
                        return Err(cancelled_execute_error());
                    }
                };
                #[cfg(debug_assertions)]
                EXECUTE_PUBLICATION_HOOK.pause_if_armed().await;
                let description = match description {
                    Ok(description) => description,
                    Err(error) => {
                        if !operation_guard.finish_execute(has_open_batch) {
                            settle_cancelled_execute(
                                &client,
                                operation_id,
                                &mut operation_guard,
                                &worker_control,
                            )
                            .await?;
                            return Err(cancelled_execute_error());
                        }
                        worker_control.complete_if_released();
                        tracing::error!(
                            "PyAsyncCursor::execute: cursor description materialization failed; column_count={column_count}; elapsed_ms={}; error={error}",
                            description_started.elapsed().as_millis()
                        );
                        return Err(InternalError::new_err(format!(
                            "Query executed but cursor description materialization failed: {error}"
                        )));
                    }
                };
                if !operation_guard.finish_execute(has_open_batch) {
                    settle_cancelled_execute(
                        &client,
                        operation_id,
                        &mut operation_guard,
                        &worker_control,
                    )
                    .await?;
                    return Err(cancelled_execute_error());
                }
                let description_materialization_ms = description_started.elapsed().as_millis();
                future_rowcount.store(next_rowcount, Ordering::Release);
                future_description_state.replace(description);
                future_fetch_state.set(fetch_status);
                worker_control.complete_if_released();
                tracing::info!(
                    "PyAsyncCursor::execute: query executed successfully; has_result_set={has_result_set}; column_count={column_count}; description_materialization_ms={description_materialization_ms}; has_open_batch={has_open_batch}"
                );
                Ok(cursor)
            }
            Err(error) => {
                record_result_set_status("error");
                // Producer errors have already gone through withdrawal; settlement
                // discards the session if recovery failed.
                if error.python_error.is_none() {
                    client.discard_on_error(&error.error);
                }
                operation_guard.settle(error.breaks_session(has_open_batch));
                worker_control.complete_if_released();
                Err(error
                    .python_error
                    .map(|error| *error)
                    .unwrap_or_else(|| map_execute_error(error.error, info_messages)))
            }
        }
    };
    let future = in_cursor_operation_span(future, cursor_id, operation_id, "execute", "pending");
    let future = async move {
        match dispatch {
            Some(dispatch) => future.with_subscriber(dispatch).await,
            None => future.await,
        }
    };

    match query_future_into_py(py, future, query_control) {
        Ok(awaitable) => Ok(awaitable),
        Err(error) => {
            session_state.release_operation(operation_id);
            fetch_state.set(previous_fetch_status);
            description_state.replace(previous_description);
            rowcount.store(previous_rowcount, Ordering::Release);
            buffered_results.replace(previous_buffered_results);
            Err(error)
        }
    }
}

pub(crate) fn executemany<'py>(
    cursor: Py<PyAsyncCursor>,
    py: Python<'py>,
    operation: String,
    seq_of_parameters: &Bound<'_, PyAny>,
    use_prepare: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let resources = cursor.borrow(py).execute_resources()?;
    let ExecuteResources {
        client,
        dispatch,
        prepared_state,
        autocommit,
        session_state,
        cursor_id,
        timeout,
        input_sizes,
        input_sizes_generation,
        cleanup_required,
        closed,
        fetch_state,
        description_state,
        rowcount,
        buffered_results,
    } = resources;
    let seq_of_parameters = seq_of_parameters.clone().unbind();
    let operation_loop = client.operation_loop(py)?;
    let trace_dispatch = dispatch.clone();
    let task_state = session_state.clone();
    let query_control = QueryControl::for_delivery(
        session_state.clone(),
        "executemany",
        client.clone(),
        fetch_state.clone(),
        description_state.clone(),
        buffered_results.clone(),
        cursor.clone_ref(py).into_any(),
    );
    let worker_control = Arc::clone(&query_control);

    let future = move |preflight_task: Arc<PreflightTask>| async move {
        let started = Instant::now();
        let preflight_started = Instant::now();
        let mut preflight_guard = ExecuteManyPreflightGuard::new(cursor_id, trace_dispatch.clone());
        tracing::debug!(
            cursor_id,
            "PyAsyncCursor::executemany: parameter preflight started; cursor_id={cursor_id}"
        );
        let preflight = tokio::select! {
            result = bind_parameter_sets(operation, seq_of_parameters, input_sizes) => result,
            () = worker_control.cancelled() => {
                worker_control.complete();
                return Err(cancelled_execute_error());
            }
        };
        let preflight_ms = preflight_started.elapsed().as_millis();
        let (operation, parameter_sets) = match preflight {
            Ok(bound) => {
                preflight_guard.complete();
                bound
            }
            Err(error) => {
                preflight_guard.complete();
                tracing::error!(
                    cursor_id,
                    preflight_ms,
                    error = %error,
                    "PyAsyncCursor::executemany: parameter preflight failed; cursor_id={cursor_id}; preflight_ms={preflight_ms}; error={error}"
                );
                return Err(error);
            }
        };
        let parameter_count = parameter_sets.first().map_or(0, |set| set.0.len());
        let batch_count = parameter_sets.len();
        tracing::debug!(
            cursor_id,
            batch_count,
            parameter_count,
            preflight_ms,
            "PyAsyncCursor::executemany: parameter preflight completed; cursor_id={cursor_id}; batch_count={batch_count}; parameter_count={parameter_count}; preflight_ms={preflight_ms}"
        );
        let mut request = ExecuteManyRequest {
            operation,
            parameter_sets,
            use_prepare,
            timeout,
            autocommit,
            shared_deadline: false,
        };
        if closed.load(Ordering::Acquire) {
            return Err(PyRuntimeError::new_err("Cursor is closed"));
        }
        let claim = preflight_task
            .claim_execute(cursor_id)
            .map_err(map_claim_error)?;
        let operation_id = claim.operation_id;
        // Built only once claimed, on the caller's loop, as execute does.
        let operation_auth = match operation_loop {
            Some(locals) => {
                let client = client.clone();
                pyo3_async_runtimes::tokio::scope(locals, async move {
                    Python::attach(|py| client.operation_auth(py))
                })
                .await
            }
            None => Ok(None),
        }
        .inspect_err(|_| session_state.release_operation(operation_id))?;
        worker_control.register_execute(operation_id);
        let execution = async move {
            fetch_state.set(FetchStatus::NoResultSet);
            description_state.replace(None);
            rowcount.store(-1, Ordering::Release);
            buffered_results.replace(VecDeque::new());
            let mut operation_guard =
                SessionOperationGuard::new(session_state.clone(), operation_id);
            let mut interruption_guard =
                ExecuteManyInterruptionGuard::new(cursor_id, operation_id, trace_dispatch);
            cleanup_required.store(true, Ordering::Release);
            tracing::info!(
                batch_count,
                parameter_count,
                use_prepare,
                preflight_ms,
                "PyAsyncCursor::executemany: executing parameter rows; batch_count={batch_count}; parameter_count={parameter_count}; use_prepare={use_prepare}; preflight_ms={preflight_ms}"
            );

            let execution_started = Instant::now();
            let (result, info_messages, has_open_batch) = {
                let mut client = client
                    .lock_operation_with_auth(operation_id, operation_auth)
                    .await
                    .map_err(|error| {
                        operation_guard.settle(false);
                        interruption_guard.complete();
                        worker_control.complete_if_released();
                        map_claim_error(error)
                    })?;
                request.shared_deadline = client.is_pooled();
                let mut result =
                    execute_many_on_client(&mut client, &prepared_state, &claim, request).await;
                if let Err(failure) = &result {
                    client.observe_error(&failure.failure.error);
                }
                // A failed credential check must not publish completed rows.
                if let Err(error) = client.finish_auth()
                    && result.is_ok()
                {
                    result = Err(ExecuteManyFailure {
                        failure: ExecuteFailure::broken(error),
                        row_index: batch_count.saturating_sub(1),
                    });
                }
                let info_messages = if result.is_err() {
                    client.take_info_messages()
                } else {
                    Vec::new()
                };
                let has_open_batch = client.has_open_batch();
                (result, info_messages, has_open_batch)
            };
            let execution_ms = execution_started.elapsed().as_millis();

            match result {
                Ok((total_rows_affected, results)) => {
                    let produced_rows = !results.is_empty();
                    let result_set_count = results.len();
                    let buffered_row_count = results
                        .iter()
                        .map(|result| result.rows.len())
                        .sum::<usize>();
                    let total_rows_affected = if batch_count == 0 {
                        0
                    } else {
                        total_rows_affected
                    };
                    let metadata = results.front().map(|result| result.metadata.clone());
                    interruption_guard.set_phase("description_materialization");
                    let description_started = Instant::now();
                    let materialized = tokio::select! {
                        result = materialize(metadata) => result,
                        () = worker_control.cancelled() => {
                            settle_cancelled_execute(&client, operation_id, &mut operation_guard, &worker_control).await?;
                            interruption_guard.complete();
                            return Err(cancelled_execute_error());
                        }
                    };
                    #[cfg(debug_assertions)]
                    EXECUTE_PUBLICATION_HOOK.pause_if_armed().await;
                    let description = match materialized {
                        Ok(description) => description,
                        Err(error) => {
                            let description_materialization_ms =
                                description_started.elapsed().as_millis();
                            record_result_set_status("error");
                            operation_guard.settle(false);
                            interruption_guard.complete();
                            worker_control.complete_if_released();
                            tracing::error!(
                                batch_count,
                                result_set_count,
                                buffered_row_count,
                                preflight_ms,
                                execution_ms,
                                description_materialization_ms,
                                error = %error,
                                "PyAsyncCursor::executemany: cursor description materialization failed; batch_count={batch_count}; result_set_count={result_set_count}; buffered_row_count={buffered_row_count}; preflight_ms={preflight_ms}; execution_ms={execution_ms}; description_materialization_ms={description_materialization_ms}; error={error}"
                            );
                            return Err(InternalError::new_err(format!(
                                "ExecuteMany completed but cursor description materialization failed: {error}"
                            )));
                        }
                    };
                    let description_materialization_ms = description_started.elapsed().as_millis();
                    if !operation_guard.finish_execute(produced_rows) {
                        settle_cancelled_execute(
                            &client,
                            operation_id,
                            &mut operation_guard,
                            &worker_control,
                        )
                        .await?;
                        interruption_guard.complete();
                        return Err(cancelled_execute_error());
                    }
                    buffered_results.replace(results);
                    description_state.replace(description);
                    fetch_state.set(if produced_rows {
                        FetchStatus::Ready
                    } else if batch_count > 0 {
                        FetchStatus::TerminalNoRows
                    } else {
                        FetchStatus::NoResultSet
                    });
                    rowcount.store(total_rows_affected, Ordering::Release);
                    interruption_guard.complete();
                    // Empty input dispatches no operation, so preserve hints for the next execution.
                    if batch_count > 0 {
                        consume_input_sizes(&cursor, input_sizes_generation);
                    }
                    worker_control.complete_if_released();
                    record_result_set_status(if produced_rows {
                        "rows_drained"
                    } else {
                        "no_rows"
                    });
                    let elapsed_ms = started.elapsed().as_millis();
                    tracing::info!(
                        batch_count,
                        total_rows_affected,
                        produced_rows,
                        result_set_count,
                        buffered_row_count,
                        preflight_ms,
                        execution_ms,
                        description_materialization_ms,
                        elapsed_ms,
                        "PyAsyncCursor::executemany: completed; batch_count={batch_count}; total_rows_affected={total_rows_affected}; produced_rows={produced_rows}; result_set_count={result_set_count}; buffered_row_count={buffered_row_count}; preflight_ms={preflight_ms}; execution_ms={execution_ms}; description_materialization_ms={description_materialization_ms}; elapsed_ms={elapsed_ms}"
                    );
                    Ok(cursor)
                }
                Err(error) => {
                    record_result_set_status("error");
                    client.discard_on_error(&error.failure.error);
                    let connection_marked_broken = error.failure.breaks_session(has_open_batch);
                    operation_guard.settle(connection_marked_broken);
                    interruption_guard.complete();
                    fetch_state.set(FetchStatus::NoResultSet);
                    description_state.replace(None);
                    rowcount.store(-1, Ordering::Release);
                    buffered_results.replace(VecDeque::new());
                    worker_control.complete_if_released();
                    let elapsed_ms = started.elapsed().as_millis();
                    tracing::error!(
                        failed_row_index = error.row_index,
                        connection_marked_broken,
                        preflight_ms,
                        execution_ms,
                        elapsed_ms,
                        error = %error.failure.error,
                        "PyAsyncCursor::executemany: failed; failed_row_index={}; connection_marked_broken={connection_marked_broken}; preflight_ms={preflight_ms}; execution_ms={execution_ms}; elapsed_ms={elapsed_ms}; error={}",
                        error.row_index,
                        error.failure.error
                    );
                    let error = map_tds_error(
                        &format!(
                            "PyAsyncCursor.executemany failed while executing parameter row {}",
                            error.row_index
                        ),
                        error.failure.error,
                        info_messages,
                    );
                    Err(error)
                }
            }
        };
        in_cursor_operation_span(execution, cursor_id, operation_id, "executemany", "pending").await
    };
    let future = move |preflight_task| async move {
        let future = future(preflight_task);
        match dispatch {
            Some(dispatch) => future.with_subscriber(dispatch).await,
            None => future.await,
        }
    };

    query_future_into_py(py, task_state.run_tracked_preflight(future), query_control)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use mssql_tds::connection::tds_client::PreparedStatement;
    use mssql_tds::error::Error;
    use mssql_tds::test_client_support::tds_client_from_tokens_capturing;

    use super::{
        EXECUTEMANY_BUFFER_YIELD_INTERVAL, EXECUTEMANY_EXECUTION_YIELD_INTERVAL, ExecuteFailure,
        ParameterMetadata, PreparedState, accumulate_rowcount, control_command_failure,
        get_or_create_binding_plan, rowcount_from_rows_affected, settle_cancelled_execute,
        should_replace_prepared_statement, yield_at_interval,
    };
    use crate::async_handle::LogicalConnection;
    use crate::async_query_recovery::QueryControl;
    use crate::async_session::{
        AsyncConnectionState, ClaimError, ConnectionLifecycle, SessionOperationGuard,
    };

    #[tokio::test]
    async fn json_snapshot_batch_owns_values_across_binding_awaits() {
        use crate::json::JsonSnapshot;
        use crate::types::ParameterHint;
        use mssql_tds::datatypes::sqltypes::SqlType;
        use pyo3::prelude::*;
        use pyo3::types::{PyList, PyTuple};

        let rows = Python::attach(|py| {
            let snapshot = py.get_type::<JsonSnapshot>().call1((" [null] ",)).unwrap();
            let row = PyTuple::new(py, [&snapshot]).unwrap();
            let null_row = PyTuple::new(py, [py.None()]).unwrap();
            PyList::new(py, [row, null_row])
                .unwrap()
                .into_any()
                .unbind()
        });
        let (_, sets) = super::bind_parameter_sets(
            "SELECT ?".into(),
            rows,
            Some(vec![ParameterHint::new(244, 0, 0).unwrap()]),
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        let SqlType::Json(Some(json)) = sets[0].0[0].get_value().unwrap() else {
            panic!("snapshot must bind native JSON");
        };
        assert_eq!(json.bytes, b" [null] ");
        assert_eq!(sets[1].0[0].get_value().unwrap(), &SqlType::Json(None));
        assert_eq!(sets[0].1, sets[1].1);
    }

    #[tokio::test]
    async fn json_snapshot_batch_preserves_producer_exception_and_stops_consumption() {
        use crate::json::JsonSnapshot;
        use pyo3::prelude::*;
        use pyo3::types::PyModule;

        let (rows, module, original) = Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                cr"
pulled = []
error = RuntimeError('producer failed')
def rows(snapshot):
    try:
        pulled.append(1)
        yield (snapshot,)
        raise error
        pulled.append(2)
    finally:
        pulled.append('closed')
",
                c"snapshot_producer.py",
                c"snapshot_producer",
            )
            .unwrap();
            let snapshot = py.get_type::<JsonSnapshot>().call1(("{}",)).unwrap();
            let rows = module.getattr("rows").unwrap().call1((snapshot,)).unwrap();
            let original = module.getattr("error").unwrap().unbind();
            (rows.unbind(), module.unbind(), original)
        });
        let error = super::bind_parameter_sets("SELECT ?".into(), rows, None)
            .await
            .unwrap_err();
        Python::attach(|py| {
            assert!(error.value(py).is(original.bind(py)));
            assert_eq!(
                module
                    .bind(py)
                    .getattr("pulled")
                    .unwrap()
                    .repr()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "[1, 'closed']"
            );
        });
    }

    #[test]
    fn pre_submission_failures_preserve_idle_recovery_but_not_an_open_batch() {
        let (mut client, _) = tds_client_from_tokens_capturing(Vec::new());
        client.mark_connection_dead();
        for error in [
            Error::TokenAcquisitionCancelled,
            Error::OperationCancelledError("cancelled".into()),
            Error::SessionRecoveryFailed {
                attempts: 3,
                message: "retries exhausted".into(),
            },
            Error::ConnectionError("provider failed".into()),
        ] {
            let failure = ExecuteFailure::after_request(&client, error, false);
            assert!(!failure.breaks_session(false));
            assert!(failure.breaks_session(true));
        }
        assert!(ExecuteFailure::broken(Error::TokenAcquisitionCancelled).breaks_session(false));
    }

    #[test]
    fn control_failure_only_retires_dead_transport_after_request_admission() {
        let (mut client, _) = tds_client_from_tokens_capturing(Vec::new());
        client.mark_connection_dead();
        assert!(client.is_connection_dead());
        for admitted in [false, true] {
            for error in [
                Error::OperationCancelledError("cancelled".into()),
                Error::SessionRecoveryFailed {
                    attempts: 3,
                    message: "retries exhausted".into(),
                },
                Error::ConnectionError("provider failed".into()),
            ] {
                assert_eq!(
                    control_command_failure(&client, error, admitted).breaks_session(false),
                    admitted
                );
            }
        }
    }

    #[test]
    fn failed_request_recovery_retires_a_closed_batch_before_releasing_ownership() {
        for error in [
            Error::OperationCancelledError("ATTENTION failed".into()),
            Error::TimeoutError(mssql_tds::error::TimeoutErrorType::String(
                "ATTENTION timed out".into(),
            )),
        ] {
            let state = Arc::new(AsyncConnectionState::new());
            let claim = state.claim_execute(1).unwrap();
            let mut guard = SessionOperationGuard::new(Arc::clone(&state), claim.operation_id);
            let (mut client, _) = tds_client_from_tokens_capturing(Vec::new());
            client.mark_connection_dead();
            let failure = ExecuteFailure::after_request(&client, error, true);
            guard.settle(failure.breaks_session(false));

            assert_eq!(state.ensure_open(), Err(ClaimError::Broken));
            assert_eq!(state.claim_execute(2).unwrap_err(), ClaimError::Broken);
            assert!(state.must_discard());
        }
        let (client, _) = tds_client_from_tokens_capturing(Vec::new());
        let failure = ExecuteFailure::after_request(
            &client,
            Error::OperationCancelledError("ATTENTION acknowledged".into()),
            true,
        );
        assert!(!failure.breaks_session(false));
    }

    #[tokio::test(start_paused = true)]
    async fn operation_steps_share_one_rounded_up_deadline() {
        use std::time::Duration;

        assert_eq!(super::step_timeout(0, None).ok(), Some(None));
        assert_eq!(super::step_timeout(7, None).ok(), Some(Some(7)));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(2_200);
        assert_eq!(super::step_timeout(7, Some(deadline)).ok(), Some(Some(3)));
        tokio::time::advance(Duration::from_millis(1_500)).await;
        assert_eq!(super::step_timeout(7, Some(deadline)).ok(), Some(Some(1)));
        tokio::time::advance(Duration::from_millis(700)).await;
        let failure =
            super::step_timeout(7, Some(deadline)).expect_err("an expired deadline sends nothing");
        assert!(matches!(failure.error, Error::TimeoutError(_)));
        assert!(!failure.breaks_session(false));
    }

    #[tokio::test(start_paused = true)]
    async fn operation_deadline_cancels_work_at_the_absolute_deadline() {
        use mssql_tds::core::CancelHandle;
        use std::time::Duration;

        let cancel = CancelHandle::new();
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(1_500);
        let token = cancel.child_token();
        // Stands in for TDS: stop at cancellation, then report it.
        let failure = super::with_operation_deadline(deadline, &cancel, async move {
            token.cancelled().await;
            Err::<(), _>(Error::OperationCancelledError("cancelled".into()).into())
        })
        .await
        .unwrap_err();
        assert!(matches!(failure.error, Error::TimeoutError(_)));
        assert_eq!(started.elapsed(), Duration::from_millis(1_500));

        // Work that completes after the deadline is still a timeout.
        let cancel = CancelHandle::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let token = cancel.child_token();
        let failure = super::with_operation_deadline(deadline, &cancel, async move {
            token.cancelled().await;
            Ok(())
        })
        .await
        .expect_err("late success must not be published");
        assert!(matches!(failure.error, Error::TimeoutError(_)));

        // A worker resuming past the deadline cannot publish work it finds ready.
        let cancel = CancelHandle::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        tokio::time::advance(Duration::from_secs(2)).await;
        let failure = super::with_operation_deadline(deadline, &cancel, async { Ok(5) })
            .await
            .expect_err("ready work past the deadline must not be published");
        assert!(matches!(failure.error, Error::TimeoutError(_)));
        let failure = super::with_operation_deadline(deadline, &cancel, async {
            Err::<(), _>(Error::OperationCancelledError("cancelled".into()).into())
        })
        .await
        .expect_err("cancelled work stays a failure");
        assert!(matches!(failure.error, Error::TimeoutError(_)));

        // Other failures, and work finishing first, are left untouched.
        let cancel = CancelHandle::new();
        let token = cancel.child_token();
        let failure = super::with_operation_deadline(deadline, &cancel, async move {
            token.cancelled().await;
            Err::<(), _>(Error::ConnectionClosed("closed".into()).into())
        })
        .await
        .unwrap_err();
        assert!(matches!(failure.error, Error::ConnectionClosed(_)));
        let cancel = CancelHandle::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert_eq!(
            super::with_operation_deadline(deadline, &cancel, async { Ok(5) })
                .await
                .ok(),
            Some(5)
        );
        assert!(!cancel.child_token().is_cancelled());
    }

    #[tokio::test]
    async fn deadline_passing_during_the_completing_poll_is_a_timeout() {
        use mssql_tds::core::CancelHandle;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        for late in ["success", "cancelled", "closed"] {
            let cancel = CancelHandle::new();
            let polls = Arc::new(AtomicUsize::new(0));
            let counted = polls.clone();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
            // The clock is still before the deadline when this single poll starts.
            let work = std::future::poll_fn(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                std::task::Poll::Ready(match late {
                    "success" => Ok(5),
                    "cancelled" => Err(Error::OperationCancelledError("cancelled".into()).into()),
                    _ => Err(Error::ConnectionClosed("closed".into()).into()),
                })
            });
            let failure = super::with_operation_deadline(deadline, &cancel, work)
                .await
                .expect_err("work completed after its deadline must not be published");
            assert_eq!(polls.load(Ordering::SeqCst), 1, "{late}");
            assert!(cancel.child_token().is_cancelled(), "{late}");
            if late == "closed" {
                assert!(matches!(failure.error, Error::ConnectionClosed(_)));
            } else {
                assert!(matches!(failure.error, Error::TimeoutError(_)), "{late}");
            }
        }
    }

    /// A batch still running when its deadline passes in the completing poll
    /// is cancelled before the timeout is reported: ATTENTION settles it, and
    /// when the server does not acknowledge in time, the transport is closed.
    #[tokio::test]
    async fn deadline_passing_during_the_completing_poll_settles_a_running_batch() {
        use mssql_mock_tds::query_response::ATTENTION_DELAY_KEY;
        use mssql_mock_tds::{MockTdsServer, QueryResponse};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection::tds_client::{StatementResult, TdsClient};
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{CancelHandle, EncryptionSetting};
        use std::time::Duration;

        for acknowledged in [true, false] {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let connections = server.connection_store();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                // Without ATTENTION the batch would run for a minute.
                registry.stall_before_final_done("SELECT 1", Duration::from_secs(60));
                if !acknowledged {
                    registry.register(
                        ATTENTION_DELAY_KEY,
                        QueryResponse::new(Vec::new(), Vec::new())
                            .with_delay(Duration::from_secs(3)),
                    );
                }
            }
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::default();
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            let mut client = TdsConnectionProvider {}
                .create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                )
                .await
                .unwrap();
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(1);
            let started = std::time::Instant::now();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            let failure = super::with_client_deadline(
                &mut client,
                Some(deadline),
                &cancel,
                async |client: &mut TdsClient| {
                    let first = client.execute("SELECT 1".to_string(), ()).await;
                    // Outlast the deadline in the poll that completes the work.
                    std::thread::sleep(
                        deadline.saturating_duration_since(tokio::time::Instant::now())
                            + Duration::from_millis(50),
                    );
                    let first = first.map_err(ExecuteFailure::from)?;
                    assert_eq!(first, StatementResult::Rows);
                    assert!(client.has_open_batch());
                    Ok(())
                },
            )
            .await
            .expect_err("work completed after its deadline must not be published");

            assert!(matches!(failure.error, Error::TimeoutError(_)));
            assert!(failure.breaks_session(false));
            assert!(!client.has_open_batch());
            assert!(started.elapsed() < Duration::from_secs(10));
            if acknowledged {
                // DONE_ATTN left the stream synchronized for the next request.
                assert!(!client.is_connection_dead());
                client.execute("SELECT 2".to_string(), ()).await.unwrap();
                client.close_query().await.unwrap();
            } else {
                assert!(client.is_connection_dead());
                let closed = async {
                    loop {
                        let connections = connections.lock().await;
                        if connections
                            .all()
                            .keys()
                            .all(|&id| connections.is_transport_closed(id))
                        {
                            break;
                        }
                        drop(connections);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(10), closed)
                    .await
                    .expect("the server's session ends when the transport closes");
            }
            drop(client);
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    /// When ATTENTION cannot settle an expired batch, its transport is dropped
    /// without a graceful shutdown: a close that stays pending or fails must
    /// neither delay the timeout nor keep the stream.
    #[tokio::test]
    async fn unsettled_expired_batch_releases_its_transport_without_graceful_close() {
        use mssql_tds::connection::tds_client::{StatementResult, TdsClient};
        use mssql_tds::core::CancelHandle;
        use mssql_tds::test_client_support::{
            ScriptedClose, col_metadata, done_select_no_more, int_columns,
            tds_client_pausing_before_with_close,
        };
        use std::time::Duration;

        for close in [ScriptedClose::Pending, ScriptedClose::Fails] {
            // The final DONE never arrives, so settlement cannot complete.
            let (mut client, released) = tds_client_pausing_before_with_close(
                vec![col_metadata(int_columns(1)), done_select_no_more()],
                vec![vec![vec![1]]],
                1,
                close,
            );
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(1);
            let started = std::time::Instant::now();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            let failure = tokio::time::timeout(
                Duration::from_secs(5),
                super::with_client_deadline(
                    &mut client,
                    Some(deadline),
                    &cancel,
                    async |client: &mut TdsClient| {
                        let first = client.execute("SELECT 1".to_string(), ()).await;
                        std::thread::sleep(
                            deadline.saturating_duration_since(tokio::time::Instant::now())
                                + Duration::from_millis(20),
                        );
                        assert_eq!(first.map_err(ExecuteFailure::from)?, StatementResult::Rows);
                        Ok(())
                    },
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{close:?}: the timeout waited on a graceful close"))
            .expect_err("work completed after its deadline must not be published");

            assert!(matches!(failure.error, Error::TimeoutError(_)), "{close:?}");
            assert!(failure.breaks_session(false), "{close:?}");
            assert!(!client.has_open_batch(), "{close:?}");
            assert!(client.is_connection_dead(), "{close:?}");
            assert!(
                released.load(Ordering::SeqCst),
                "{close:?}: the transport outlived the timeout"
            );
            assert!(started.elapsed() < Duration::from_secs(2), "{close:?}");
        }
    }

    /// Replacing an unread result drains it under the new operation's
    /// deadline: ATTENTION settles the old batch at that deadline instead of
    /// the drain waiting out the old statement's own, much longer, timeout.
    #[tokio::test]
    async fn deadline_settles_a_replaced_result_before_its_own_timeout() {
        use mssql_mock_tds::MockTdsServer;
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection::tds_client::{ExecuteOptions, StatementResult};
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::EncryptionSetting;
        use std::time::Duration;

        use super::{
            ExecuteManyRequest, ExecuteRequest, execute_many_on_client, execute_on_client,
        };

        for many in [false, true] {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            server
                .query_registry()
                .lock()
                .await
                .stall_before_final_done("SELECT 1", Duration::from_secs(60));
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::default();
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            let mut client = TdsConnectionProvider {}
                .create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                )
                .await
                .unwrap();
            let state = AsyncConnectionState::new();
            let replaced = state.claim_execute(1).unwrap();
            let first = client
                .execute(
                    "SELECT 1".to_string(),
                    ExecuteOptions::new()
                        .timeout_secs(30)
                        .cancel(&replaced.cancel_handle),
                )
                .await
                .unwrap();
            assert_eq!(first, StatementResult::Rows);
            assert!(state.finish_execute(replaced.operation_id, true));
            let claim = state.claim_execute(1).unwrap();
            assert!(claim.drain_previous);
            let prepared = tokio::sync::Mutex::new(PreparedState::default());

            let started = std::time::Instant::now();
            let work = async {
                if many {
                    execute_many_on_client(
                        &mut client,
                        &prepared,
                        &claim,
                        ExecuteManyRequest {
                            operation: "SELECT 2".into(),
                            parameter_sets: vec![(Vec::new(), Vec::new())],
                            use_prepare: false,
                            timeout: 1,
                            autocommit: true,
                            shared_deadline: true,
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|failure| failure.failure)
                } else {
                    execute_on_client(
                        &mut client,
                        &prepared,
                        &claim,
                        ExecuteRequest {
                            operation: std::borrow::Cow::Borrowed("SELECT 2"),
                            rpc_parameters: Vec::new(),
                            parameter_signature: Vec::new(),
                            use_prepare: false,
                            reset_cursor: true,
                            timeout: 1,
                            autocommit: true,
                            drain_previous: claim.drain_previous,
                            streaming: None,
                            shared_deadline: true,
                        },
                    )
                    .await
                    .map(|_| ())
                }
            };
            let failure = tokio::time::timeout(Duration::from_secs(10), work)
                .await
                .unwrap_or_else(|_| panic!("many={many}: the drain outlived the deadline"))
                .expect_err("an unsettled previous result must time out");
            assert!(
                matches!(failure.error, Error::TimeoutError(_)),
                "many={many}: {}",
                failure.error
            );
            assert!(started.elapsed() < Duration::from_secs(5), "many={many}");
            // DONE_ATTN ended the replaced batch and left the stream synchronized.
            assert!(!client.is_connection_dead(), "many={many}");
            assert!(!client.has_open_batch(), "many={many}");
            assert!(!failure.breaks_session(false), "many={many}");
            client.execute("SELECT 3".to_string(), ()).await.unwrap();
            client.close_query().await.unwrap();
            drop(client);
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    /// When the deadline interrupts the drain of a replaced result and its
    /// ATTENTION is not acknowledged, the drain closes the batch but keeps the
    /// dead transport. The timeout still releases that transport, so the
    /// server ends the old batch without waiting for the client to be dropped.
    #[tokio::test]
    async fn failed_settlement_of_a_replaced_result_releases_its_transport() {
        use mssql_mock_tds::query_response::ATTENTION_DELAY_KEY;
        use mssql_mock_tds::{MockTdsServer, QueryResponse};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection::tds_client::{ExecuteOptions, StatementResult};
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::EncryptionSetting;
        use std::time::Duration;

        use super::{
            ExecuteManyRequest, ExecuteRequest, execute_many_on_client, execute_on_client,
        };

        for many in [false, true] {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let connections = server.connection_store();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                registry.stall_before_final_done("SELECT 1", Duration::from_secs(60));
                registry.register(
                    ATTENTION_DELAY_KEY,
                    QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(3)),
                );
            }
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::default();
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            let mut client = TdsConnectionProvider {}
                .create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                )
                .await
                .unwrap();
            let state = AsyncConnectionState::new();
            let replaced = state.claim_execute(1).unwrap();
            let first = client
                .execute(
                    "SELECT 1".to_string(),
                    ExecuteOptions::new()
                        .timeout_secs(30)
                        .cancel(&replaced.cancel_handle),
                )
                .await
                .unwrap();
            assert_eq!(first, StatementResult::Rows);
            assert!(state.finish_execute(replaced.operation_id, true));
            let mut claim = state.claim_execute(1).unwrap();
            assert!(claim.drain_previous);
            // Settlement gives up before the server acknowledges ATTENTION.
            claim.cancel_handle.set_cancel_timeout_secs(1);
            let prepared = tokio::sync::Mutex::new(PreparedState::default());

            let started = std::time::Instant::now();
            let work = async {
                if many {
                    execute_many_on_client(
                        &mut client,
                        &prepared,
                        &claim,
                        ExecuteManyRequest {
                            operation: "SELECT 2".into(),
                            parameter_sets: vec![(Vec::new(), Vec::new())],
                            use_prepare: false,
                            timeout: 1,
                            autocommit: true,
                            shared_deadline: true,
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|failure| failure.failure)
                } else {
                    execute_on_client(
                        &mut client,
                        &prepared,
                        &claim,
                        ExecuteRequest {
                            operation: std::borrow::Cow::Borrowed("SELECT 2"),
                            rpc_parameters: Vec::new(),
                            parameter_signature: Vec::new(),
                            use_prepare: false,
                            reset_cursor: true,
                            timeout: 1,
                            autocommit: true,
                            drain_previous: claim.drain_previous,
                            streaming: None,
                            shared_deadline: true,
                        },
                    )
                    .await
                    .map(|_| ())
                }
            };
            let failure = tokio::time::timeout(Duration::from_secs(10), work)
                .await
                .unwrap_or_else(|_| panic!("many={many}: the drain outlived the deadline"))
                .expect_err("an unsettled previous result must time out");
            assert!(
                matches!(failure.error, Error::TimeoutError(_)),
                "many={many}: {}",
                failure.error
            );
            assert!(started.elapsed() < Duration::from_secs(3), "many={many}");
            assert!(client.is_connection_dead(), "many={many}");
            assert!(!client.has_open_batch(), "many={many}");
            assert!(failure.breaks_session(false), "many={many}");

            // The client is still alive: only a released transport ends the session.
            let closed = async {
                loop {
                    let connections = connections.lock().await;
                    if !connections.all().is_empty()
                        && connections
                            .all()
                            .keys()
                            .all(|&id| connections.is_transport_closed(id))
                    {
                        break;
                    }
                    drop(connections);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), closed)
                .await
                .unwrap_or_else(|_| panic!("many={many}: the dead transport outlived the timeout"));
            drop(client);
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_deadline_cancels_before_polling_ready_work() {
        use mssql_tds::core::CancelHandle;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        // Stands in for TDS: a reconnect may still finish once cancelled, but the
        // request is written only if its handle is not cancelled by then.
        let cancel = CancelHandle::new();
        let token = cancel.child_token();
        let sent = Arc::new(AtomicBool::new(false));
        let statement = sent.clone();
        let (ready, recovered) = tokio::sync::oneshot::channel::<()>();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut work = Box::pin(super::with_operation_deadline(
            deadline,
            &cancel,
            async move {
                let _ = recovered.await;
                if token.is_cancelled() {
                    return Err(Error::OperationCancelledError("cancelled".into()).into());
                }
                statement.store(true, Ordering::SeqCst);
                Ok(())
            },
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(&mut cx).is_pending());
        // The worker is not polled while the deadline passes and recovery completes.
        tokio::time::advance(Duration::from_secs(2)).await;
        ready.send(()).unwrap();
        let Poll::Ready(result) = work.as_mut().poll(&mut cx) else {
            panic!("an expired operation must settle without waiting");
        };
        let failure = result.expect_err("expired work must time out");
        assert!(matches!(failure.error, Error::TimeoutError(_)));
        assert!(
            !sent.load(Ordering::SeqCst),
            "the statement was sent after the deadline"
        );
    }

    #[tokio::test]
    async fn late_resumed_recovery_sends_no_statement_and_discards_the_lease() {
        use crate::async_handle::{ConnHandle, LogicalConnection};
        use crate::pool::config::PoolConfig;
        use crate::pool::connection::{AuthBinding, ConnectSpec, PoolKey, SqlConnectionFactory};
        use crate::pool::control::AcquireControl;
        use crate::pool::manager::AsyncPoolManager;
        use mssql_mock_tds::MockTdsServer;
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
        use mssql_tds::test_client_support::{WakeRecorder, relay_holding_login_ack};
        use std::task::Context;
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        use super::{
            ExecuteManyRequest, ExecuteRequest, execute_many_on_client, execute_on_client,
        };

        for many in [false, true] {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            // Connection one is the recovery's.
            let (address, mut held, release) =
                relay_holding_login_ack(server.local_addr(), 1).await;
            let connections = server.connection_store();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                registry.set_session_recovery(true);
                registry.set_reset_connection_ack(true);
            }
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::with_data_source(&format!(
                "tcp:{},{}",
                address.ip(),
                address.port()
            ));
            context.user_name = "test-user".into();
            context.password = "test-password".into();
            context.connect_retry_count = 1;
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::PreferOff,
                trust_server_certificate: true,
                ..Default::default()
            };
            let spec = ConnectSpec::new(
                context,
                AuthBinding::new(vec![1].into_boxed_slice()).unwrap(),
            );
            let budget = Duration::from_secs(5);
            let config = PoolConfig::new(budget, budget, budget)
                .unwrap()
                .with_max_size(1)
                .unwrap();
            let manager = AsyncPoolManager::new(config.clone()).unwrap();
            manager.enable(config).unwrap();
            let acquire = || {
                manager.acquire(
                    PoolKey::new(vec![9].into_boxed_slice()).unwrap(),
                    &spec,
                    &SqlConnectionFactory,
                    mssql_tds::message::transaction_management::TransactionIsolationLevel::ReadCommitted
                        .try_into()
                        .unwrap(),
                    AcquireControl::from_timeout(
                        tokio::time::Instant::now(),
                        budget,
                        CancellationToken::new(),
                    )
                    .unwrap(),
                )
            };
            let lease = acquire().await.unwrap().unwrap();
            let logical = Arc::new(LogicalConnection::from_handle(
                ConnHandle::Pooled(Box::new(lease)),
                budget,
            ));
            let claim = logical.state.claim_execute(1).unwrap();
            {
                let mut access = logical.lock_operation(claim.operation_id).await.unwrap();
                // The borrowed session was lost while idle; the next request recovers.
                access.mark_connection_dead();
                let admitted = access.requests_admitted();
                let prepared = tokio::sync::Mutex::new(PreparedState::default());
                let claim = &claim;
                let client = &mut *access;
                let mut work = Box::pin(async move {
                    if many {
                        execute_many_on_client(
                            client,
                            &prepared,
                            claim,
                            ExecuteManyRequest {
                                operation: "SELECT 1".into(),
                                parameter_sets: vec![(Vec::new(), Vec::new())],
                                use_prepare: false,
                                timeout: 1,
                                autocommit: true,
                                shared_deadline: true,
                            },
                        )
                        .await
                        .map(|_| ())
                        .map_err(|failure| failure.failure)
                    } else {
                        execute_on_client(
                            client,
                            &prepared,
                            claim,
                            ExecuteRequest {
                                operation: std::borrow::Cow::Borrowed("SELECT 1"),
                                rpc_parameters: Vec::new(),
                                parameter_signature: Vec::new(),
                                use_prepare: false,
                                reset_cursor: true,
                                timeout: 1,
                                autocommit: true,
                                drain_previous: false,
                                streaming: None,
                                shared_deadline: true,
                            },
                        )
                        .await
                        .map(|_| ())
                    }
                });
                let wakes = Arc::new(WakeRecorder::default());
                let waker = wakes.waker();
                let mut cx = Context::from_waker(&waker);
                let first_poll = tokio::time::Instant::now();
                assert!(work.as_mut().poll(&mut cx).is_pending());
                let expired = tokio::time::Instant::now() + Duration::from_secs(1);
                // Drive recovery until the server has acknowledged its login.
                tokio::time::timeout(budget, async {
                    loop {
                        tokio::select! {
                            biased;
                            held = &mut held => break held.unwrap(),
                            () = tokio::time::sleep(Duration::from_millis(5)) => {}
                        }
                        assert!(work.as_mut().poll(&mut cx).is_pending());
                    }
                })
                .await
                .unwrap();
                // Recovery now waits only on its own transport's read of that acknowledgement.
                assert!(work.as_mut().poll(&mut cx).is_pending());
                wakes.reset();
                release.send(()).unwrap();
                tokio::time::timeout(budget, wakes.woken())
                    .await
                    .expect("the client transport never reported the acknowledgement readable");
                assert!(
                    tokio::time::Instant::now() < first_poll + Duration::from_secs(1),
                    "many={many}: a timer, not the client transport, woke recovery"
                );
                // The deadline passes before the next poll, which then finds
                // recovery complete and the deadline expired together.
                tokio::time::sleep_until(expired).await;
                let failure = work.await.expect_err("late recovery must time out");
                assert!(
                    matches!(failure.error, Error::TimeoutError(_)),
                    "many={many}: {}",
                    failure.error
                );
                // Recovery completed, so the session is synchronized, but nothing was sent.
                assert!(!access.is_connection_dead(), "many={many}");
                assert_eq!(access.connection_recovery_count(), 1, "many={many}");
                assert_eq!(access.requests_admitted(), admitted, "many={many}");
                // As the execute worker does for every non-server error.
                logical.discard_on_error(&failure.error);
            }
            assert!(logical.state.must_discard(), "many={many}");
            {
                let store = connections.lock().await;
                let recovered = store
                    .all()
                    .iter()
                    .filter(|(id, _)| {
                        store
                            .login_details(**id)
                            .is_some_and(|login| login.recovery_login)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(recovered.len(), 1, "many={many}");
                assert!(
                    recovered
                        .iter()
                        .all(|(_, info)| info.transaction_descriptor_headers.is_empty()),
                    "many={many}: an application request reached the server"
                );
            }
            logical.state.release_operation(claim.operation_id);
            // Close's return path on this test's runtime, which owns the lease.
            let Some(ConnHandle::Pooled(mut lease)) = logical.take_for_close().await else {
                panic!("the pooled handle is still owned by its logical connection");
            };
            if logical.state.must_discard() {
                lease.mark_discard();
            }
            lease.release().await.unwrap();
            // max_size=1: the timed-out lease was destroyed, its slot released and
            // the next borrow opens a new physical connection.
            let logins = connections.lock().await.count();
            drop(
                tokio::time::timeout(Duration::from_secs(2), acquire())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(connections.lock().await.count(), logins + 1, "many={many}");
            manager.shutdown().await.unwrap();
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    /// Sleeps when `message` is logged, standing in for work that outlasts a
    /// deadline inside the poll that logs it.
    struct SleepOnEvent {
        message: &'static str,
        sleep: std::time::Duration,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SleepOnEvent {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Message<'a>(&'a str, bool);
            impl tracing::field::Visit for Message<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" && format!("{value:?}") == self.0 {
                        self.1 = true;
                    }
                }
            }
            let mut message = Message(self.message, false);
            event.record(&mut message);
            if message.1 {
                std::thread::sleep(self.sleep);
            }
        }
    }

    /// The deadline passes while recovery is adopted, inside a poll that began
    /// before it: no statement, prepared RPC or executemany row is admitted or
    /// written, and the recovered session stays usable.
    #[tokio::test]
    async fn deadline_crossed_while_adopting_recovery_sends_no_statement() {
        use mssql_mock_tds::MockTdsServer;
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::EncryptionSetting;
        use std::time::Duration;
        use tracing_subscriber::layer::SubscriberExt;

        use super::{
            ExecuteManyRequest, ExecuteRequest, execute_many_on_client, execute_on_client,
        };

        let _crossing =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(SleepOnEvent {
                message: "Reconnection successful",
                sleep: Duration::from_millis(1_100),
            }));
        for (many, use_prepare) in [(false, false), (false, true), (true, false)] {
            let case = format!("many={many}, use_prepare={use_prepare}");
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            let connections = server.connection_store();
            server
                .query_registry()
                .lock()
                .await
                .set_session_recovery(true);
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::default();
            context.user_name = "test-user".into();
            context.password = "test-password".into();
            context.connect_retry_count = 1;
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            let mut client = TdsConnectionProvider {}
                .create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                )
                .await
                .unwrap();
            client.mark_connection_dead();
            let admitted = client.requests_admitted();
            let state = AsyncConnectionState::new();
            let claim = state.claim_execute(1).unwrap();
            let prepared = tokio::sync::Mutex::new(PreparedState::default());
            let failure = if many {
                execute_many_on_client(
                    &mut client,
                    &prepared,
                    &claim,
                    ExecuteManyRequest {
                        operation: "SELECT 1".into(),
                        parameter_sets: vec![(Vec::new(), Vec::new())],
                        use_prepare,
                        timeout: 1,
                        autocommit: true,
                        shared_deadline: true,
                    },
                )
                .await
                .map(drop)
                .map_err(|failure| failure.failure)
            } else {
                execute_on_client(
                    &mut client,
                    &prepared,
                    &claim,
                    ExecuteRequest {
                        operation: std::borrow::Cow::Borrowed("SELECT 1"),
                        rpc_parameters: Vec::new(),
                        parameter_signature: Vec::new(),
                        use_prepare,
                        reset_cursor: true,
                        timeout: 1,
                        autocommit: true,
                        drain_previous: false,
                        streaming: None,
                        shared_deadline: true,
                    },
                )
                .await
                .map(drop)
            }
            .expect_err("a deadline crossed before sending must time out");
            assert!(
                matches!(failure.error, Error::TimeoutError(_)),
                "{case}: {}",
                failure.error
            );
            {
                let store = connections.lock().await;
                let (_, recovered) = store
                    .all()
                    .iter()
                    .find(|(id, _)| {
                        store
                            .login_details(**id)
                            .is_some_and(|login| login.recovery_login)
                    })
                    .unwrap();
                assert!(
                    recovered.transaction_descriptor_headers.is_empty(),
                    "{case}: the statement reached the server after its deadline"
                );
            }
            assert_eq!(client.requests_admitted(), admitted, "{case}");
            assert_eq!(client.connection_recovery_count(), 1, "{case}");
            assert!(!client.is_connection_dead(), "{case}");
            assert!(!client.has_open_batch(), "{case}");
            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            client.close_query().await.unwrap();
            drop(client);
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn shared_deadline_spans_implicit_begin_recovery_and_the_statement() {
        use async_trait::async_trait;
        use mssql_mock_tds::{MockTdsServer, QueryResponse};
        use mssql_tds::connection::client_context::{
            ClientContext, EntraIdTokenFactory, TdsAuthenticationMethod,
        };
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionSetting, TdsResult};
        use std::time::Duration;

        use super::{ExecuteRequest, execute_on_client};

        // The recovery login, not the first login, is slow.
        #[derive(Clone)]
        struct SlowRecovery(Arc<AtomicUsize>);

        #[async_trait]
        impl EntraIdTokenFactory for SlowRecovery {
            async fn create_token(
                &self,
                _: String,
                _: String,
                _: TdsAuthenticationMethod,
            ) -> TdsResult<Vec<u8>> {
                if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Ok("opaque".encode_utf16().flat_map(u16::to_le_bytes).collect())
            }
        }

        for shared in [true, false] {
            let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
            let address = server.local_addr();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                registry.set_session_recovery(true);
                registry.register(
                    "SELECT 1",
                    QueryResponse::select_one().with_delay(Duration::from_secs(2)),
                );
            }
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
            let mut context = ClientContext::default();
            context.connect_retry_count = 1;
            context.encryption_options.mode = EncryptionSetting::PreferOff;
            context.tds_authentication_method =
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential;
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
                Box::new(SlowRecovery(Arc::new(AtomicUsize::new(0)))),
            );
            let mut client = TdsConnectionProvider {}
                .create_client(
                    context,
                    &format!("tcp:{},{}", address.ip(), address.port()),
                    None,
                )
                .await
                .unwrap();
            client.mark_connection_dead();
            let state = AsyncConnectionState::new();
            let claim = state.claim_execute(1).unwrap();
            let started = std::time::Instant::now();
            let result = execute_on_client(
                &mut client,
                &tokio::sync::Mutex::new(PreparedState::default()),
                &claim,
                ExecuteRequest {
                    operation: std::borrow::Cow::Borrowed("SELECT 1"),
                    rpc_parameters: Vec::new(),
                    parameter_signature: Vec::new(),
                    use_prepare: false,
                    reset_cursor: true,
                    timeout: 3,
                    autocommit: false,
                    drain_previous: false,
                    streaming: None,
                    shared_deadline: shared,
                },
            )
            .await;
            let elapsed = started.elapsed();
            assert_eq!(client.connection_recovery_count(), 1);
            if shared {
                // Recovery in BEGIN leaves about one second for a two-second statement.
                let failure = result.err().expect("the shared budget must expire");
                assert!(
                    matches!(failure.error, Error::TimeoutError(_)),
                    "{}",
                    failure.error
                );
                assert!(elapsed < Duration::from_millis(3_900), "{elapsed:?}");
            } else {
                // The unshared statement restarts its three-second timeout after BEGIN.
                assert!(result.is_ok());
                assert!(elapsed >= Duration::from_secs(4), "{elapsed:?}");
                client.close_query().await.unwrap();
            }
            drop(client);
            shutdown.send(()).unwrap();
            server_task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn implicit_begin_recovery_failure_preserves_retryability() {
        use async_trait::async_trait;
        use mssql_mock_tds::MockTdsServer;
        use mssql_tds::connection::client_context::{
            ClientContext, EntraIdTokenFactory, TdsAuthenticationMethod,
        };
        use mssql_tds::connection::tds_client::ResultSet;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionSetting, TdsResult};
        use mssql_tds::security::SecurityError;

        use super::{
            ExecuteManyRequest, ExecuteRequest, execute_many_on_client, execute_on_client,
        };

        #[derive(Clone)]
        struct Credential {
            calls: Arc<AtomicUsize>,
            transient: bool,
        }

        #[async_trait]
        impl EntraIdTokenFactory for Credential {
            async fn create_token(
                &self,
                _spn: String,
                _sts_url: String,
                _auth_method: TdsAuthenticationMethod,
            ) -> TdsResult<Vec<u8>> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(if self.transient {
                        Error::ConnectionError("controlled transient login failure".into())
                    } else {
                        Error::Security(SecurityError::AuthenticationDenied(
                            "controlled provider failure".into(),
                        ))
                    });
                }
                Ok("begin-recovery-token"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect())
            }
        }

        for executemany in [false, true] {
            for transient in [false, true] {
                let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
                let address = server.local_addr();
                server
                    .query_registry()
                    .lock()
                    .await
                    .set_session_recovery(true);
                let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
                let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
                let calls = Arc::new(AtomicUsize::new(0));
                let mut context = ClientContext::default();
                context.database = "master".into();
                context.connect_retry_count = 1;
                context.connect_retry_interval = 0;
                context.encryption_options.mode = EncryptionSetting::PreferOff;
                context.tds_authentication_method =
                    TdsAuthenticationMethod::ActiveDirectoryTokenCredential;
                context.auth_method_map.insert(
                    TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
                    Box::new(Credential {
                        calls: Arc::clone(&calls),
                        transient,
                    }),
                );
                let mut client = TdsConnectionProvider {}
                    .create_client(
                        context,
                        &format!("tcp:{},{}", address.ip(), address.port()),
                        None,
                    )
                    .await
                    .unwrap();
                let state = Arc::new(AsyncConnectionState::new());
                let prepared = tokio::sync::Mutex::new(PreparedState::default());
                let request = || ExecuteRequest {
                    operation: std::borrow::Cow::Borrowed("SELECT 1"),
                    rpc_parameters: Vec::new(),
                    parameter_signature: Vec::new(),
                    use_prepare: false,
                    reset_cursor: true,
                    timeout: 5,
                    autocommit: false,
                    drain_previous: false,
                    streaming: None,
                    shared_deadline: false,
                };
                let initial = state.claim_execute(1).unwrap();
                assert!(
                    execute_on_client(&mut client, &prepared, &initial, request())
                        .await
                        .is_ok()
                );
                client.close_query().await.unwrap();
                assert!(client.has_active_transaction());
                client.commit_transaction(None, None).await.unwrap();
                assert!(!client.has_active_transaction());
                state.release_operation(initial.operation_id);
                client.mark_connection_dead();
                let admitted = client.requests_admitted();

                let claim = state.claim_execute(1).unwrap();
                let failure = if executemany {
                    execute_many_on_client(
                        &mut client,
                        &prepared,
                        &claim,
                        ExecuteManyRequest {
                            operation: "SELECT 1".into(),
                            parameter_sets: vec![(Vec::new(), Vec::new())],
                            use_prepare: false,
                            timeout: 5,
                            autocommit: false,
                            shared_deadline: false,
                        },
                    )
                    .await
                    .err()
                    .expect("implicit BEGIN recovery must fail")
                    .failure
                } else {
                    execute_on_client(&mut client, &prepared, &claim, request())
                        .await
                        .err()
                        .expect("implicit BEGIN recovery must fail")
                };
                assert_eq!(
                    matches!(failure.error, Error::SessionRecoveryFailed { .. }),
                    transient
                );
                if !transient {
                    assert!(matches!(failure.error, Error::Security(_)));
                }
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                assert_eq!(client.requests_admitted(), admitted);
                assert!(client.is_connection_dead());
                assert!(!client.has_open_batch());
                let mut guard = SessionOperationGuard::new(Arc::clone(&state), claim.operation_id);
                guard.settle(failure.breaks_session(client.has_open_batch()));
                assert_eq!(state.ensure_open(), Ok(()));

                let retry = state.claim_execute(2).unwrap();
                assert!(
                    execute_on_client(&mut client, &prepared, &retry, request())
                        .await
                        .is_ok()
                );
                assert_eq!(calls.load(Ordering::SeqCst), 3);
                assert!(!client.is_connection_dead());
                assert!(client.has_active_transaction());
                assert!(client.requests_admitted() > admitted);
                client.close_query().await.unwrap();
                client.commit_transaction(None, None).await.unwrap();
                state.release_operation(retry.operation_id);
                client.close().await.unwrap();
                shutdown.send(()).unwrap();
                server_task.await.unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn buffered_read_and_previous_batch_drain_retire_a_dead_closed_batch() {
        use mssql_tds::connection::tds_client::ResultSet;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_select_no_more, tds_client_pausing_before,
        };

        use super::{ExecuteRequest, execute_on_client, read_buffered_row_set};

        for drain_previous in [false, true] {
            let mut client = tds_client_pausing_before(
                vec![col_metadata_empty(), done_select_no_more()],
                Vec::new(),
                1,
            );
            let state = Arc::new(AsyncConnectionState::new());
            let mut claim = state.claim_execute(1).unwrap();
            client.execute("SELECT 1".into(), ()).await.unwrap();
            let requests_admitted = client.requests_admitted();
            client.mark_connection_dead();
            let metadata = client.get_metadata().clone();
            let failure = if drain_previous {
                assert!(state.finish_execute(claim.operation_id, true));
                claim = state.claim_execute(1).unwrap();
                assert!(claim.drain_previous);
                execute_on_client(
                    &mut client,
                    &tokio::sync::Mutex::new(PreparedState::default()),
                    &claim,
                    ExecuteRequest {
                        operation: std::borrow::Cow::Borrowed("SELECT 2"),
                        rpc_parameters: Vec::new(),
                        parameter_signature: Vec::new(),
                        use_prepare: false,
                        reset_cursor: true,
                        timeout: 0,
                        autocommit: true,
                        drain_previous: true,
                        streaming: None,
                        shared_deadline: false,
                    },
                )
                .await
                .err()
                .expect("previous batch drain must time out")
            } else {
                read_buffered_row_set(&mut client, metadata)
                    .await
                    .err()
                    .expect("buffered read must time out")
            };
            assert!(matches!(failure.error, Error::TimeoutError(_)));
            assert!(!client.has_open_batch());
            assert_eq!(client.requests_admitted(), requests_admitted);
            let mut guard = SessionOperationGuard::new(Arc::clone(&state), claim.operation_id);
            guard.settle(failure.breaks_session(client.has_open_batch()));
            assert_eq!(state.ensure_open(), Err(ClaimError::Broken));
            assert_eq!(state.claim_execute(2).unwrap_err(), ClaimError::Broken);
        }
    }

    #[test]
    fn failed_attention_recovery_rejects_settlement_and_sibling_reuse() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        use mssql_mock_tds::query_response::ATTENTION_DELAY_KEY;
        use mssql_mock_tds::{MockTdsServer, QueryResponse};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::EncryptionSetting;
        use pyo3::prelude::*;
        use pyo3::types::{PyCFunction, PyDict};

        use crate::async_cursor::PyAsyncCursor;
        use crate::async_errors::{InterfaceError, OperationalError};

        let runtime = pyo3_async_runtimes::tokio::get_runtime();
        for operation in ["execute", "executemany"] {
            let (connection, connections, shutdown, server_task) = runtime.block_on(async {
                let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
                let address = server.local_addr();
                let connections = server.connection_store();
                {
                    let registry = server.query_registry();
                    let mut registry = registry.lock().await;
                    let delayed = QueryResponse::select_one().with_delay(Duration::from_secs(8));
                    registry.register(ATTENTION_DELAY_KEY, delayed.clone());
                    registry.register("SELECT recovery_test", delayed);
                }
                let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
                let server_task = tokio::spawn(server.run_with_shutdown(shutdown_rx));
                let mut context = ClientContext::default();
                context.user_name = "mock-user".into();
                context.password = "mock-password".into();
                context.encryption_options.mode = EncryptionSetting::PreferOff;
                let client = TdsConnectionProvider {}
                    .create_client(
                        context,
                        &format!("tcp:{},{}", address.ip(), address.port()),
                        None,
                    )
                    .await
                    .unwrap();
                (
                    Arc::new(LogicalConnection::new(client)),
                    connections,
                    shutdown,
                    server_task,
                )
            });
            let state = Arc::clone(&connection.state);
            let result = Python::attach(|py| {
                let globals = PyDict::new(py);
                for (name, cursor_id) in [("cursor", 1), ("sibling", 2)] {
                    let cursor = PyAsyncCursor::new(
                        Arc::clone(&connection),
                        None,
                        Arc::new(AtomicBool::new(true)),
                        Arc::clone(&state),
                        cursor_id,
                        1,
                    );
                    globals
                        .set_item(name, Py::new(py, cursor).unwrap())
                        .unwrap();
                }
                globals.set_item("operation", operation).unwrap();
                let has_request = PyCFunction::new_closure(py, None, None, move |_, _| {
                    let received = runtime.block_on(async {
                        connections
                            .lock()
                            .await
                            .all()
                            .values()
                            .any(|info| !info.transaction_descriptor_headers.is_empty())
                    });
                    Ok::<bool, PyErr>(received)
                })
                .unwrap();
                globals.set_item("has_request", has_request).unwrap();
                globals
                    .set_item("OperationalError", py.get_type::<OperationalError>())
                    .unwrap();
                globals
                    .set_item("InterfaceError", py.get_type::<InterfaceError>())
                    .unwrap();
                py.run(
                    cr"import asyncio
async def run():
    if operation == 'executemany':
        pending = cursor.executemany('SELECT recovery_test', [()], use_prepare=False)
    else:
        pending = cursor.execute('SELECT recovery_test', use_prepare=False)
    async def wait_for_request():
        while not has_request():
            await asyncio.sleep(0.01)
    await asyncio.wait_for(wait_for_request(), 2)
    cancelled_join = pending._cancel_and_settle()
    cancelled_join.cancel()
    try:
        await cancelled_join
    except asyncio.CancelledError:
        pass
    try:
        await asyncio.wait_for(pending, 12)
    except OperationalError as error:
        assert 'cancel' in str(error).lower(), str(error)
    else:
        raise AssertionError('The request must fail after unacknowledged ATTENTION')
    try:
        await asyncio.wait_for(asyncio.shield(pending._cancel_and_settle()), 2)
    except InterfaceError as error:
        assert 'broken' in str(error).lower(), str(error)
    else:
        raise AssertionError('Failed ATTENTION must not report successful settlement')
    try:
        await sibling.execute('SELECT 1', use_prepare=False)
    except InterfaceError as error:
        assert 'broken' in str(error).lower(), str(error)
    else:
        raise AssertionError('Failed ATTENTION must reject sibling reuse')
asyncio.run(run())",
                    Some(&globals),
                    None,
                )
            });
            shutdown.send(()).unwrap();
            runtime.block_on(server_task).unwrap().unwrap();
            result.unwrap_or_else(|error| panic!("{operation}: {error}"));
            assert!(state.must_discard());
        }
    }

    #[tokio::test]
    async fn cancelled_execute_settlement_rejects_stale_claim_without_breaking_replacement() {
        let (client, _) = tds_client_from_tokens_capturing(Vec::new());
        let connection = LogicalConnection::new(client);
        let state = Arc::clone(&connection.state);
        let original = state.claim_execute(1).unwrap();
        let mut guard = SessionOperationGuard::new(Arc::clone(&state), original.operation_id);
        let control = QueryControl::new(Arc::clone(&state), "execute");
        control.register_execute(original.operation_id);
        state.release_operation(original.operation_id);
        let replacement = state.claim_execute(2).unwrap();

        let error =
            settle_cancelled_execute(&connection, original.operation_id, &mut guard, &control)
                .await
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Connection is busy with another cursor operation")
        );
        drop(guard);
        control.cancel();
        assert!(!state.is_broken());
        assert!(
            connection
                .lock_operation(replacement.operation_id)
                .await
                .is_ok()
        );
        assert!(state.finish_execute(replacement.operation_id, false));
    }

    fn prepared_state(sql: &str, signature: Vec<ParameterMetadata>) -> PreparedState {
        PreparedState {
            statement: Some(PreparedStatement::new(sql.to_string())),
            parameter_signature: signature,
            orphaned: None,
        }
    }

    async fn assert_yields_at_boundary(interval: usize) {
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker_ticks = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            ticker_ticks.fetch_add(1, Ordering::Release);
        });

        yield_at_interval(interval - 1, interval, "test").await;
        assert_eq!(ticks.load(Ordering::Acquire), 0);

        yield_at_interval(interval, interval, "test").await;
        assert_eq!(ticks.load(Ordering::Acquire), 1);
        ticker.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn executemany_yields_at_execution_and_buffer_boundaries() {
        assert_yields_at_boundary(EXECUTEMANY_EXECUTION_YIELD_INTERVAL).await;
        assert_yields_at_boundary(EXECUTEMANY_BUFFER_YIELD_INTERVAL).await;
    }

    #[tokio::test]
    async fn implicit_transactions_inherit_session_isolation_after_commit_and_rollback() {
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        use mssql_tds::test_client_support::{
            done_no_more, env_change_begin_transaction, env_change_commit_transaction,
            env_change_rollback_transaction, tds_client_from_tokens_capturing,
        };

        let (mut client, sent) = tds_client_from_tokens_capturing(vec![
            done_no_more(),
            env_change_begin_transaction(7),
            done_no_more(),
            done_no_more(),
            env_change_commit_transaction(),
            done_no_more(),
            env_change_begin_transaction(8),
            done_no_more(),
            done_no_more(),
            env_change_rollback_transaction(),
            done_no_more(),
            env_change_begin_transaction(9),
            done_no_more(),
            done_no_more(),
        ]);
        client
            .initialize_session(TransactionIsolationLevel::Serializable, ())
            .await
            .unwrap();
        let state = AsyncConnectionState::new();
        let claim = state.claim_execute(1).unwrap();
        let prepared = tokio::sync::Mutex::new(PreparedState::default());
        for iteration in 0..3 {
            sent.lock().unwrap().clear();
            let result = super::execute_on_client(
                &mut client,
                &prepared,
                &claim,
                super::ExecuteRequest {
                    operation: "SELECT 1".into(),
                    rpc_parameters: Vec::new(),
                    parameter_signature: Vec::new(),
                    use_prepare: false,
                    reset_cursor: false,
                    timeout: 0,
                    autocommit: false,
                    drain_previous: false,
                    streaming: None,
                    shared_deadline: false,
                },
            )
            .await;
            assert!(result.is_ok());
            assert!(client.has_active_transaction());
            {
                let sent = sent.lock().unwrap();
                assert_eq!(sent[0], 0x0e, "Expected a transaction-manager request");
                let headers = u32::from_le_bytes(sent[8..12].try_into().unwrap()) as usize;
                let begin = 8 + headers;
                assert_eq!(&sent[begin..begin + 2], &5_u16.to_le_bytes());
                assert_eq!(sent[begin + 2], 0, "BEGIN must preserve session isolation");
            }
            match iteration {
                0 => client.commit_transaction(None, None).await.unwrap(),
                1 => client.rollback_transaction(None, None).await.unwrap(),
                _ => (),
            }
        }
    }

    #[pyo3::pyfunction]
    fn execute_streaming_mock<'py>(
        py: pyo3::Python<'py>,
        parameters: &pyo3::Bound<'py, pyo3::PyAny>,
        use_prepare: bool,
        expect_abort: bool,
    ) -> pyo3::PyResult<pyo3::Bound<'py, pyo3::PyAny>> {
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{done_no_more, int_columns, return_value};
        use mssql_tds::token::tokenitems::ReturnValueStatus;
        use pyo3::prelude::*;
        use pyo3::types::{PyCFunction, PyTuple};

        let state = Arc::new(AsyncConnectionState::new());
        let claim = state.claim_execute(1).unwrap();
        let control = QueryControl::new(state, "execute");
        control.register_execute(claim.operation_id);
        let cancel_control = control.clone();
        let cancel = PyCFunction::new_closure(py, None, None, move |_, _| {
            cancel_control.cancel();
            Ok::<_, PyErr>(())
        })?;
        let parameters = parameters.call1((cancel,))?.cast_into::<PyTuple>()?;
        let mut streams = Vec::new();
        let (operation, rpc_parameters, parameter_signature) =
            super::bind_parameters("SELECT ?, ?".into(), &parameters, None, &mut streams)?;
        let streaming = super::StreamingExecution {
            streams: super::prepare_streams(py, streams)?,
            cancelled: claim.cancel_handle.child_token(),
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut tokens = Vec::new();
            if use_prepare && !expect_abort {
                tokens.push(return_value(ReturnValue {
                    param_ordinal: 0,
                    param_name: "@handle".into(),
                    value: ColumnValues::Int(17),
                    column_metadata: Box::new(int_columns(1).remove(0)),
                    status: ReturnValueStatus::OutputParam,
                }));
            }
            tokens.extend([done_no_more(), done_no_more()]);
            let (mut client, sent) = tds_client_from_tokens_capturing(tokens);
            let prepared = tokio::sync::Mutex::new(PreparedState::default());
            let result = super::execute_on_client(
                &mut client,
                &prepared,
                &claim,
                super::ExecuteRequest {
                    operation: operation.into(),
                    rpc_parameters,
                    parameter_signature,
                    use_prepare,
                    reset_cursor: false,
                    timeout: 0,
                    autocommit: true,
                    drain_previous: false,
                    streaming: Some(streaming),
                    shared_deadline: false,
                },
            )
            .await;
            assert_eq!(result.is_err(), expect_abort);
            {
                let wire = sent.lock().unwrap();
                assert!(wire.len() > 4096, "The row must flush multiple packets");
                assert_eq!(wire[0], 0x03, "Expected an RPC request");
                if expect_abort {
                    assert_eq!(
                        &wire[wire.len() - 7..wire.len() - 4],
                        &[0x03, 0x00, 0x08],
                        "Withdrawal must end with an empty EOM | IGNORE packet"
                    );
                }
            }
            assert!(!client.has_open_batch());
            assert!(!client.is_connection_dead());
            assert!(client.execute("SELECT 1".into(), ()).await.is_ok());
            match result {
                Ok(_) => Ok(()),
                Err(failure) => Err(failure
                    .python_error
                    .map(|error| *error)
                    .unwrap_or_else(|| super::map_execute_error(failure.error, Vec::new()))),
            }
        })
    }

    #[test]
    fn producer_failure_preserves_pool_reuse_only_after_successful_withdrawal() {
        use std::sync::atomic::AtomicBool;

        use mssql_tds::test_client_support::done_no_more;
        use pyo3::prelude::*;
        use pyo3::types::{PyCFunction, PyDict};

        use crate::async_cursor::PyAsyncCursor;
        use crate::async_errors::InterfaceError;

        crate::async_runtime::init();
        for prepared in [false, true] {
            for (flush_row, recovery_fails) in [(false, false), (true, false), (true, true)] {
                let tokens = if recovery_fails {
                    Vec::new()
                } else {
                    vec![done_no_more(), done_no_more()]
                };
                let (client, _) = tds_client_from_tokens_capturing(tokens);
                let connection = Arc::new(LogicalConnection::new(client));
                let state = Arc::clone(&connection.state);
                Python::attach(|py| {
                    let globals = PyDict::new(py);
                    for (name, cursor_id) in [("cursor", 1), ("sibling", 2)] {
                        let cursor = PyAsyncCursor::new(
                            Arc::clone(&connection),
                            None,
                            Arc::new(AtomicBool::new(true)),
                            Arc::clone(&state),
                            cursor_id,
                            0,
                        );
                        globals
                            .set_item(name, Py::new(py, cursor).unwrap())
                            .unwrap();
                    }
                    let observed_state = Arc::clone(&state);
                    globals
                        .set_item(
                            "must_discard",
                            PyCFunction::new_closure(py, None, None, move |_, _| {
                                Ok::<_, PyErr>(observed_state.must_discard())
                            })
                            .unwrap(),
                        )
                        .unwrap();
                    globals.set_item("prepared", prepared).unwrap();
                    globals.set_item("flush_row", flush_row).unwrap();
                    globals.set_item("recovery_fails", recovery_fails).unwrap();
                    globals
                        .set_item("InterfaceError", py.get_type::<InterfaceError>())
                        .unwrap();
                    globals
                        .set_item(
                            "TVP",
                            py.get_type::<crate::async_tvp::PyStreamingTableValuedParameter>(),
                        )
                        .unwrap();
                    globals
                        .set_item("Snapshot", py.get_type::<crate::json::JsonSnapshot>())
                        .unwrap();
                    py.run(
                        c"
import asyncio
async def run():
    original = ValueError('original producer error')
    def rows():
        if flush_row:
            yield [Snapshot('[\"' + 'x' * 12000 + '\"]')]
        raise original
    try:
        await cursor.execute('SELECT ?', (TVP('dbo.T', [244], rows()),), use_prepare=prepared)
    except ValueError as error:
        assert error is original
    else:
        raise AssertionError('Producer failure must propagate')
    assert must_discard() == recovery_fails, (prepared, flush_row, recovery_fails)
    try:
        await sibling.execute('SELECT 1', use_prepare=False)
    except InterfaceError:
        assert recovery_fails
    else:
        assert not recovery_fails
asyncio.run(run())
",
                        Some(&globals),
                        None,
                    )
                    .unwrap();
                });
            }
        }
    }

    #[test]
    fn streaming_execute_preserves_producer_errors_withdrawal_and_cancellation_type() {
        use pyo3::prelude::*;
        use pyo3::types::{PyDict, PyModule};

        crate::async_runtime::init();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            let module = PyModule::new(py, "_stream_execute_test").unwrap();
            module
                .add_function(pyo3::wrap_pyfunction!(execute_streaming_mock, &module).unwrap())
                .unwrap();
            globals
                .set_item("execute", module.getattr("execute_streaming_mock").unwrap())
                .unwrap();
            globals
                .set_item(
                    "TVP",
                    py.get_type::<crate::async_tvp::PyStreamingTableValuedParameter>(),
                )
                .unwrap();
            globals
                .set_item("Snapshot", py.get_type::<crate::json::JsonSnapshot>())
                .unwrap();
            globals
                .set_item(
                    "OperationalError",
                    py.get_type::<crate::async_errors::OperationalError>(),
                )
                .unwrap();
            py.run(
                c"
import asyncio
async def run():
    for prepared in [False, True]:
        for mode in ['success', 'producer_error', 'cancel']:
            original = RuntimeError('original producer error')
            calls = []
            def parameters(cancel):
                def rows():
                    calls.append(0)
                    yield [Snapshot('[\"' + 'x' * 12000 + '\"]')]
                    calls.append(1)
                    if mode == 'producer_error':
                        raise original
                    if mode == 'cancel':
                        cancel()
                    yield [None]
                return (TVP('dbo.T', [244], rows()), 7)
            try:
                await asyncio.wait_for(execute(parameters, prepared, mode != 'success'), 10)
            except OperationalError as error:
                assert mode == 'cancel' and 'cancel' in str(error).lower()
            except RuntimeError as error:
                assert mode == 'producer_error' and error is original, (mode, error)
            else:
                assert mode == 'success'
            assert calls == [0, 1], calls
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }

    #[test]
    fn executemany_reuses_parameter_binding_plan() {
        let mut plan = None;
        let first = get_or_create_binding_plan(&mut plan, "SELECT ?", false).unwrap() as *const _;

        let reused =
            get_or_create_binding_plan(&mut plan, "SELECT %(value)s", false).unwrap() as *const _;

        assert_eq!(first, reused);
    }

    #[test]
    fn rows_affected_overflow_is_unknown() {
        assert_eq!(rowcount_from_rows_affected(None), -1);
        assert_eq!(rowcount_from_rows_affected(Some(i64::MAX as u64)), i64::MAX);
        assert_eq!(rowcount_from_rows_affected(Some(i64::MAX as u64 + 1)), -1);
        assert_eq!(rowcount_from_rows_affected(Some(u64::MAX)), -1);
    }

    #[test]
    fn unknown_rowcount_latches_the_aggregate() {
        let mut total = Some(0_i64);
        accumulate_rowcount(&mut total, 2);
        assert_eq!(total, Some(2));

        accumulate_rowcount(&mut total, -1);
        assert_eq!(total, None);

        accumulate_rowcount(&mut total, 5);
        assert_eq!(total, None);
    }

    #[test]
    fn rowcount_aggregate_overflow_is_unknown() {
        let mut total = Some(i64::MAX - 1);
        accumulate_rowcount(&mut total, 5);
        assert_eq!(total, None);

        accumulate_rowcount(&mut total, 1);
        assert_eq!(total, None);
    }

    #[test]
    fn broken_execute_failure_marks_connection_for_breakage() {
        let failure = ExecuteFailure::broken(Error::ProtocolError("BEGIN failed".to_string()));

        assert!(failure.break_connection);
        assert_eq!(failure.error.to_string(), "Protocol Error: BEGIN failed");
    }

    #[test]
    fn compatible_prepared_statement_is_reused_when_reset_is_false() {
        let signature = vec![ParameterMetadata::Scalar("int")];
        let state = prepared_state("SELECT @P1", signature.clone());

        assert!(!should_replace_prepared_statement(
            &state,
            "SELECT @P1",
            &signature,
            false,
        ));
    }

    #[test]
    fn prepared_statement_is_replaced_for_each_incompatible_input() {
        let signature = vec![ParameterMetadata::Scalar("int")];
        let state = prepared_state("SELECT @P1", signature.clone());

        assert!(should_replace_prepared_statement(
            &state,
            "SELECT @P1",
            &signature,
            true
        ));
        assert!(should_replace_prepared_statement(
            &state,
            "SELECT @P1 + 1",
            &signature,
            false
        ));
        assert!(should_replace_prepared_statement(
            &state,
            "SELECT @P1",
            &[ParameterMetadata::Scalar("bigint")],
            false,
        ));
        assert!(should_replace_prepared_statement(
            &PreparedState::default(),
            "SELECT @P1",
            &signature,
            false,
        ));
    }

    #[test]
    fn handled_error_releases_reusable_session() {
        let state = Arc::new(AsyncConnectionState::new());
        let claim = state.claim_execute(1).unwrap();
        let mut guard = SessionOperationGuard::new(Arc::clone(&state), claim.operation_id);

        guard.settle(false);

        assert_eq!(state.lifecycle(), ConnectionLifecycle::Open);
        assert!(state.claim_execute(2).is_ok());
    }

    #[test]
    fn handled_error_breaks_session_with_open_batch() {
        let state = Arc::new(AsyncConnectionState::new());
        let claim = state.claim_execute(1).unwrap();
        let mut guard = SessionOperationGuard::new(Arc::clone(&state), claim.operation_id);

        guard.settle(true);

        assert_eq!(state.lifecycle(), ConnectionLifecycle::Broken);
        assert_eq!(state.claim_execute(2).unwrap_err(), ClaimError::Broken);
    }
}
