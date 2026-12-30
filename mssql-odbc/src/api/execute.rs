// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLExecute — execute a prepared statement with the
//! currently bound parameter values.

use tracing::{debug, error};

use std::time::Instant;

use mssql_tds::connection::tds_client::{
    ExecuteOptions, PreparedBatchResult, PreparedBatchRowResult, PreparedStatement, StatementId,
    StreamedParamStatus,
};
use mssql_tds::core::CancelHandle;
use mssql_tds::error::Error as TdsError;
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;

use super::exec_common::{
    BoundParamSet, ParamsWithDae, build_named_params, build_named_params_for_row,
    build_positional_params, claim_connection, deduct_query_timeout, fail_with_tds,
    finish_execute_with_param_warning, park_dae_client, park_deferred_dae,
    publish_scalar_processed, query_timeout_expired_error, return_client_idle,
    snapshot_bound_params,
};
use super::sqlstate::*;
use super::txn::apply_statement_options;
use crate::api::odbc_types::{
    SQL_ERROR, SQL_INVALID_HANDLE, SQL_NO_ROWCOUNT_TOTAL, SQL_PARAM_ERROR, SQL_PARAM_IGNORE,
    SQL_PARAM_INPUT, SQL_PARAM_PROCEED, SQL_PARAM_SUCCESS, SQL_PARAM_SUCCESS_WITH_INFO,
    SQL_PARAM_UNUSED, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlHandle, SqlReturn, SqlULen,
    SqlUSmallInt,
};
use crate::conversion::param_convert::{is_data_at_exec_indicator, is_output_direction};
use crate::error::free_errors;
use crate::error::post_sql_error;
use crate::handles::stmt::{
    DaeParam, EscapeTranslation, PreparedPlan, STMT_STATE_CURSOR_OPEN, STMT_STATE_EXEC_CONTEXT,
    STMT_STATE_EXEC_STARTED, StmtState,
};
use crate::handles::wire::LeaseReturn;
use crate::handles::wire::WireLease;
use crate::handles::{DescHandle, HandleType, StmtHandle, handle_from_raw};

/// Executes the prepared statement on `statement_handle`.
///
/// # Safety
/// `statement_handle` must be a valid `StmtHandle` allocated by `SQLAllocHandle`.
/// For each non-data-at-execution parameter, the currently bound value,
/// indicator, and octet-length buffers must remain readable according to the
/// bound C type and lengths. When `SQL_ATTR_PARAM_BIND_OFFSET_PTR` is non-null,
/// these readable extents begin at each bound base plus the pointed-to signed
/// byte offset, which may be negative, so every allocation must cover that
/// displaced range. The offset pointer itself must remain readable for one
/// `SqlLen`.
pub(crate) unsafe fn sql_execute(statement_handle: SqlHandle) -> SqlReturn {
    crate::ffi_entry!(
        "SQLExecute",
        statement_handle,
        debug!(?statement_handle, "SQLExecute called"),
        unsafe { sql_execute_impl(statement_handle) }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`.
/// For each non-data-at-execution parameter, the currently bound value,
/// indicator, and octet-length buffers must remain readable according to the
/// bound C type and lengths. When `SQL_ATTR_PARAM_BIND_OFFSET_PTR` is non-null,
/// these readable extents begin at each bound base plus the pointed-to signed
/// byte offset, which may be negative, so every allocation must cover that
/// displaced range. The offset pointer itself must remain readable for one
/// `SqlLen`.
unsafe fn sql_execute_impl(statement_handle: SqlHandle) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLExecute: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLExecute: handle is not a STMT"
    );

    sql_execute_safe(statement_handle, stmt)
}

/// Values gathered under the STMT lock before any network I/O.
struct Execution {
    named_params: Vec<RpcParameter>,
    fractional_truncated: bool,
    /// The prepared plan moved out of `StmtState` for the execute; written
    /// back afterward (possibly re-prepared with a fresh handle).
    prepared: PreparedPlan,
    /// A prepared statement's still-live handle, superseded by a prior rebind /
    /// re-prepare, dropped by piggyback on this execute.
    orphaned: Option<StatementId>,
    /// `SQL_ATTR_QUERY_TIMEOUT` in effect for this statement, in seconds; `0`
    /// means no timeout.
    query_timeout: u32,
}

/// Values gathered when at least one bound parameter carries a data-at-execution
/// indicator and the statement will be streamed via `begin_execute_prepared`.
struct DaeExecution {
    /// Full parameter list in original order; DAE entries have `data_at_exec()`
    /// set and carry a `None` value.
    params: Vec<RpcParameter>,
    /// The streamed parameters, in original parameter order.
    dae_params: Vec<DaeParam>,
    tvp_row_counts: std::collections::BTreeMap<usize, usize>,
    fractional_truncated: bool,
    prepared: PreparedPlan,
    orphaned: Option<StatementId>,
    /// `SQL_ATTR_QUERY_TIMEOUT` in effect for this statement, in seconds; `0`
    /// means no timeout.
    query_timeout: u32,
}

struct BatchExecution {
    bound_params: Vec<Option<crate::params::ParamSnapshot>>,
    active_rows: Vec<usize>,
    marker_count: usize,
    bind_offset: isize,
    param_bind_type: SqlULen,
    outputs: ParamArrayOutputs,
    prepared: PreparedPlan,
    orphaned: Option<StatementId>,
    query_timeout: u32,
}

#[derive(Debug, Clone, Copy)]
struct ParamArrayOutputs {
    paramset_size: SqlULen,
    param_status_ptr: *mut SqlUSmallInt,
    params_processed_ptr: *mut SqlULen,
}

#[derive(Debug)]
pub(crate) struct BatchClientResults {
    outputs: ParamArrayOutputs,
    client_side_failures: usize,
    truncated_rows: Vec<usize>,
    rows_affected: Option<i64>,
    processed: SqlULen,
}

enum ExecutionStaging {
    Ready(Execution),
    NeedData(DaeExecution),
    Batch(BatchExecution),
}

struct PreparedRows<'a> {
    bound_params: &'a [Option<crate::params::ParamSnapshot>],
    active_rows: std::slice::Iter<'a, usize>,
    marker_count: usize,
    bind_offset: isize,
    param_bind_type: SqlULen,
    failures: Vec<(usize, DiagMsg)>,
    truncated_rows: Vec<usize>,
}

impl Iterator for PreparedRows<'_> {
    type Item = Result<(usize, Vec<RpcParameter>), TdsError>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = *self.active_rows.next()?;
        // Unnamed: every row of a batch serializes positionally, which writes a
        // zero-length name and never reads `RpcParameter::name`. The @P{n} names
        // the declaration needs are applied by `execute_prepared_batch`, which
        // renames its own clone of the first row that builds.
        let built = match unsafe {
            build_named_params_for_row(
                self.bound_params,
                // Table-valued parameters are not supported inside a parameter
                // array (a TVP is one logical value, not a batch row), so no
                // captured columns are threaded through this path.
                &std::collections::BTreeMap::new(),
                &std::collections::BTreeMap::new(),
                1,
                self.marker_count,
                self.bind_offset,
                self.param_bind_type,
                row,
                false,
            )
        } {
            Ok(built) => built,
            Err(error) => {
                self.failures.push((row, error.diag()));
                return Some(Err(TdsError::UsageError(format!(
                    "Parameter-array row {} changed after validation: {}",
                    row + 1,
                    error.diag().text
                ))));
            }
        };
        if !built.dae_params.is_empty() {
            self.failures
                .push((row, ERR_OPTIONAL_FEATURE_NOT_IMPLEMENTED));
            return Some(Err(TdsError::UsageError(format!(
                "Parameter-array row {} changed to data-at-execution after validation",
                row + 1
            ))));
        }
        if built.fractional_truncated {
            self.truncated_rows.push(row);
        }
        Some(Ok((row, built.params)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.active_rows.size_hint()
    }
}

fn sql_execute_safe(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    let rc = sql_execute_operation(statement_handle, stmt);
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

fn sql_execute_operation(statement_handle: SqlHandle, stmt: &StmtHandle) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    let (staging, cancel_handle, sent_dimensions) = match stage_execution_with_dimensions(stmt) {
        Ok(s) => s,
        Err(rc) => return rc,
    };
    // Recorded after statement setup, immediately before sending.
    // msodbcsql records the dimensions only while declaring (`sqlccmd.cpp:7755`),
    // and a reused plan runs through `sp_execute` with no declaration, so the
    // IPD keeps its dimensions then. Asked of the claimed client, because a
    // reconnect or reset clears its handles and the execute re-declares
    // (parity registry entry 53).
    let record_dimensions = |client: crate::handles::wire::WireLease,
                             statement: &PreparedStatement| {
        // Only asked when there is something to record: the question may
        // poll the socket.
        let dimensions: &[(usize, u16)] =
            if sent_dimensions.is_empty() || client.reuses_prepared(statement) {
                &[]
            } else {
                &sent_dimensions
            };
        super::exec_common::record_sent_vector_dimensions(
            dbc,
            stmt,
            statement_handle,
            client,
            dimensions,
        )
    };

    #[cfg(test)]
    tests::after_execution_staging();

    match staging {
        ExecutionStaging::Ready(Execution {
            named_params,
            fractional_truncated,
            mut prepared,
            mut orphaned,
            query_timeout,
        }) => {
            let mut client = match claim_connection(dbc, stmt, statement_handle, "SQLExecute") {
                Ok(client) => client,
                Err(rc) => {
                    // Staging moved the prepared statement (and any pending orphan) out;
                    // a failed connection claim runs nothing, so put them back so the
                    // statement stays prepared and re-executable. `claim_connection`
                    // already cleared `EXEC_STARTED`.
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };
            let started = Instant::now();

            if let Err(e) = apply_statement_options(
                dbc,
                stmt,
                &mut client,
                "SQLExecute",
                query_timeout,
                started,
                &cancel_handle,
            ) {
                // Nothing ran, so put the staged statement (and any pending orphan)
                // back before reporting, exactly as the failed-claim path does.
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    stmt_state.prepared = Some(prepared);
                    stmt_state.pending_unprepare = orphaned;
                }
                return fail_with_tds(dbc, stmt, statement_handle, client, &e);
            }

            // `query_timeout` (SQL_ATTR_QUERY_TIMEOUT) bounds every wire operation
            // this call makes, not just the final execute — matching msodbcsql's
            // `CheckOptions`, which charges the implicit transaction begin above
            // against the same budget the statement itself gets. The elapsed cost
            // of that begin is deducted before `execute_prepared` runs; an
            // already-exhausted budget fails immediately with HYT00 instead of
            // sending the execute unbounded.
            let query_timeout = match deduct_query_timeout(query_timeout, started.elapsed()) {
                Ok(remaining) => remaining,
                Err(()) => {
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return fail_with_tds(
                        dbc,
                        stmt,
                        statement_handle,
                        client,
                        &query_timeout_expired_error(),
                    );
                }
            };

            let vector_dimensions = match record_dimensions(client, &prepared.stmt) {
                Ok((claimed, pending)) => {
                    client = claimed;
                    pending
                }
                Err(rc) => {
                    if let Ok(mut state) = stmt.inner.lock() {
                        state.prepared = Some(prepared);
                        state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };

            // `execute_prepared` owns the whole recovery sequence: reconnect once up
            // front (mirrors msodbcsql `GetBatchCtxOrRecover`), charge it against the
            // command timeout, then reuse the cached handle or transparently re-prepare
            // when it belongs to a superseded session (msodbcsql `FIsReprepareRequired`).
            // A still-live orphaned handle is released by piggyback on the re-prepare.
            //
            // `query_timeout` (already deducted above) bounds the whole call,
            // including any reconnect charged above; `0` means unlimited, matching
            // the ODBC default.
            let pending = super::ird::clear_for_send(stmt, &client);
            let exec_result = dbc.runtime.block_on(
                client.execute_prepared(
                    &mut prepared.stmt,
                    named_params,
                    &mut orphaned,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .cancel(&cancel_handle),
                ),
            );

            // Write the statement back along with any orphan that was not consumed
            // because execution failed before the prepexec send boundary. The fresh
            // handle's RETURNVALUE arrives after the result set and is captured later.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.prepared = Some(prepared);
                stmt_state.pending_unprepare = orphaned;
            }

            if let Err(e) = exec_result {
                error!(%e, "SQLExecute: prepared execution failed");
                pending.restore_if_unsent(stmt, &client);
                vector_dimensions.restore_if_unsent(stmt, &client);
                return fail_with_tds(dbc, stmt, statement_handle, client, &e);
            }

            // TDS already settles a protocol-only RPC tail. Advancing to rows
            // here would discard the counts/messages before a prepared batch's
            // first rowset instead of leaving them for SQLMoreResults.
            finish_execute_with_param_warning(
                dbc,
                stmt,
                statement_handle,
                client,
                "SQLExecute",
                fractional_truncated,
            )
        }

        ExecutionStaging::NeedData(DaeExecution {
            params,
            dae_params,
            tvp_row_counts,
            fractional_truncated,
            mut prepared,
            mut orphaned,
            query_timeout,
        }) => {
            let mut client = match claim_connection(dbc, stmt, statement_handle, "SQLExecute") {
                Ok(client) => client,
                Err(rc) => {
                    // Same restore-on-failure contract as the non-streaming arm:
                    // nothing ran, so the statement must stay prepared.
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };
            let started = Instant::now();

            if let Err(e) = apply_statement_options(
                dbc,
                stmt,
                &mut client,
                "SQLExecute",
                query_timeout,
                started,
                &cancel_handle,
            ) {
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    stmt_state.prepared = Some(prepared);
                    stmt_state.pending_unprepare = orphaned;
                }
                return fail_with_tds(dbc, stmt, statement_handle, client, &e);
            }

            // See the non-streaming arm above: the implicit transaction begin is
            // charged against the same `SQL_ATTR_QUERY_TIMEOUT` budget as the
            // streamed execute that follows.
            let query_timeout = match deduct_query_timeout(query_timeout, started.elapsed()) {
                Ok(remaining) => remaining,
                Err(()) => {
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return fail_with_tds(
                        dbc,
                        stmt,
                        statement_handle,
                        client,
                        &query_timeout_expired_error(),
                    );
                }
            };

            let vector_dimensions = match record_dimensions(client, &prepared.stmt) {
                Ok((claimed, pending)) => {
                    client = claimed;
                    pending
                }
                Err(rc) => {
                    if let Ok(mut state) = stmt.inner.lock() {
                        state.prepared = Some(prepared);
                        state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };

            // A buffered parameter's declaration is not known until its bytes
            // are all in, so the RPC cannot be opened yet: park the sequence
            // with no request in flight and run the execute from the last
            // `SQLParamData`, once every value can be built (AB#47590).
            if dae_params.iter().any(|param| param.is_buffered())
                && !super::exec_common::can_stream_before_buffered(&dae_params)
            {
                return park_deferred_dae(
                    stmt,
                    client,
                    Some(prepared),
                    orphaned,
                    dae_params,
                    tvp_row_counts,
                    params,
                    None,
                    query_timeout,
                    fractional_truncated,
                    vector_dimensions,
                    "SQLExecute",
                );
            }

            // Data-at-execution keeps the prepared path: `begin_execute_prepared`
            // streams the values into the same `sp_execute` / `sp_prepexec` RPC a
            // materialized execute would have used, so the statement stays
            // prepared and reuses its handle across executes (msodbcsql parity).
            // The orphan stays owned by DAE until SQLParamData completes the
            // send; cancellation restores it without creating another id.
            let begin_result = dbc.runtime.block_on(
                client.begin_execute_prepared(
                    &mut prepared.stmt,
                    params,
                    &mut orphaned,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .cancel(&cancel_handle),
                ),
            );

            match begin_result {
                Ok(StreamedParamStatus::Complete(result)) => {
                    // All params happened to be materialized (shouldn't happen
                    // because staging only produces NeedData when dae_params is
                    // non-empty, but handle it defensively).
                    error!(
                        dae_param_count = dae_params.len(),
                        "SQLExecute: begin_execute_prepared completed despite data-at-execution parameters"
                    );
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    let _ = result; // result handled by finish_execute below
                    finish_execute_with_param_warning(
                        dbc,
                        stmt,
                        statement_handle,
                        client,
                        "SQLExecute",
                        fractional_truncated,
                    )
                }
                Ok(StreamedParamStatus::NeedData { .. }) => park_dae_client(
                    stmt,
                    client,
                    Some(prepared),
                    orphaned,
                    dae_params,
                    tvp_row_counts,
                    fractional_truncated,
                    "SQLExecute",
                ),
                Err(e) => {
                    error!(%e, "SQLExecute: begin_execute_prepared failed");
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    vector_dimensions.restore_if_unsent(stmt, &client);
                    fail_with_tds(dbc, stmt, statement_handle, client, &e)
                }
            }
        }

        ExecutionStaging::Batch(BatchExecution {
            bound_params,
            active_rows,
            marker_count,
            bind_offset,
            param_bind_type,
            outputs,
            mut prepared,
            mut orphaned,
            query_timeout,
        }) => {
            if active_rows.is_empty() {
                // Nothing is sent, but msodbcsql still declares the parameters
                // of a plan it has not prepared yet.
                let dimensions: &[(usize, u16)] = if prepared.stmt.id().is_some() {
                    &[]
                } else {
                    &sent_dimensions
                };
                if super::exec_common::write_vector_dimensions(stmt, dimensions).is_err() {
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                        crate::error::diag::post_sql_error(
                            &mut stmt_state,
                            SQLSTATE_HY000,
                            0,
                            "Internal error recording parameter descriptors",
                        );
                    }
                    super::exec_common::clear_exec_started(stmt);
                    return SQL_ERROR;
                }
                unsafe {
                    write_params_processed(outputs.params_processed_ptr, outputs.paramset_size);
                }
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    stmt_state.prepared = Some(prepared);
                    stmt_state.pending_unprepare = orphaned;
                    // No set ran, so there is no count at all.
                    stmt_state.row_count = SQL_NO_ROWCOUNT_TOTAL;
                    stmt_state.clear_exhaustion_state();
                    stmt_state.clear_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN);
                    stmt_state.set_state(STMT_STATE_EXEC_CONTEXT);
                }
                return SQL_SUCCESS;
            }

            let mut client = match claim_connection(dbc, stmt, statement_handle, "SQLExecute") {
                Ok(client) => client,
                Err(rc) => {
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };
            let started = Instant::now();
            if let Err(e) = apply_statement_options(
                dbc,
                stmt,
                &mut client,
                "SQLExecute",
                query_timeout,
                started,
                &cancel_handle,
            ) {
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    stmt_state.prepared = Some(prepared);
                    stmt_state.pending_unprepare = orphaned;
                }
                return fail_with_tds(dbc, stmt, statement_handle, client, &e);
            }
            let query_timeout = match deduct_query_timeout(query_timeout, started.elapsed()) {
                Ok(remaining) => remaining,
                Err(()) => {
                    if let Ok(mut stmt_state) = stmt.inner.lock() {
                        stmt_state.prepared = Some(prepared);
                        stmt_state.pending_unprepare = orphaned;
                    }
                    return fail_with_tds(
                        dbc,
                        stmt,
                        statement_handle,
                        client,
                        &query_timeout_expired_error(),
                    );
                }
            };

            let vector_dimensions = match record_dimensions(client, &prepared.stmt) {
                Ok((claimed, pending)) => {
                    client = claimed;
                    pending
                }
                Err(rc) => {
                    if let Ok(mut state) = stmt.inner.lock() {
                        state.prepared = Some(prepared);
                        state.pending_unprepare = orphaned;
                    }
                    return rc;
                }
            };
            let mut rows = PreparedRows {
                bound_params: &bound_params,
                active_rows: active_rows.iter(),
                marker_count,
                bind_offset,
                param_bind_type,
                failures: Vec::new(),
                truncated_rows: Vec::new(),
            };
            let pending = super::ird::clear_for_send(stmt, &client);
            let batch_result = dbc.runtime.block_on(
                client.begin_execute_prepared_batch(
                    &mut prepared.stmt,
                    &mut rows,
                    &mut orphaned,
                    ExecuteOptions::new()
                        .timeout_secs(query_timeout)
                        .cancel(&cancel_handle),
                ),
            );
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.prepared = Some(prepared);
                stmt_state.pending_unprepare = orphaned;
            }
            // A row that fails to build is skipped by the writer rather than
            // aborting the batch: the request is serialized as it streams, so
            // the sets before the failure are already on the wire. msodbcsql
            // materializes first and sends nothing (measured: 0 rows written),
            // which is the one half of this divergence we keep - matching it
            // would mean giving up this streaming serializer and materializing
            // the whole batch upfront. stage_execution already walks every
            // (row, parameter) pair once to enforce the input-only and
            // data-at-execution refusals; what streaming avoids is the
            // second, expensive pass - converting and buffering every set
            // before any of it reaches the wire - not the walk itself.
            let failures = std::mem::take(&mut rows.failures);
            let truncated_rows = std::mem::take(&mut rows.truncated_rows);
            let all_rows_failed = failures.len() == active_rows.len();
            if !failures.is_empty() {
                unsafe {
                    for (row, _) in &failures {
                        write_param_status(outputs.param_status_ptr, *row, SQL_PARAM_ERROR);
                    }
                }
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    for (_, diag) in &failures {
                        post_diag(&mut stmt_state, *diag);
                    }
                }
            }
            if all_rows_failed {
                // No set reached the wire, so nothing ran and nothing was
                // written. Keep the declaration's dimensions, as msodbcsql
                // does even when every set fails conversion.
                unsafe {
                    write_params_processed(outputs.params_processed_ptr, outputs.paramset_size);
                }
                return_client_idle(dbc, statement_handle, client);
                #[cfg(test)]
                super::txn::test_hooks::after_unsent_array_release();
                if let Ok(mut stmt_state) = stmt.inner.lock() {
                    stmt_state.clear_exhaustion_state();
                    stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
                }
                pending.restore(stmt);
                return SQL_ERROR;
            }

            let result = match batch_result {
                Ok(result) => result,
                Err(error) => {
                    error!(%error, "SQLExecute: parameter-array execution failed");
                    pending.restore_if_unsent(stmt, &client);
                    vector_dimensions.restore_if_unsent(stmt, &client);
                    return fail_with_tds(dbc, stmt, statement_handle, client, &error);
                }
            };
            finish_parameter_array(
                dbc,
                stmt,
                statement_handle,
                client,
                result,
                BatchClientResults {
                    outputs,
                    client_side_failures: failures.len(),
                    truncated_rows,
                    rows_affected: None,
                    processed: 0,
                },
            )
        }
    }
}

/// # Safety
/// When non-null, `status_ptr` must point to an array containing `row`.
unsafe fn write_param_status(status_ptr: *mut SqlUSmallInt, row: usize, status: SqlUSmallInt) {
    if !status_ptr.is_null() {
        unsafe { status_ptr.wrapping_add(row).write_unaligned(status) };
    }
}

/// # Safety
/// When non-null, `processed_ptr` must point to one writable `SqlULen`.
unsafe fn write_params_processed(processed_ptr: *mut SqlULen, processed: SqlULen) {
    if !processed_ptr.is_null() {
        unsafe { processed_ptr.write_unaligned(processed) };
    }
}

/// Reports a finished parameter array.
///
/// `client_side_failures` counts sets that never reached the wire because they
/// could not be built. They are folded in with the sets the server rejected so
/// the return code is decided once, from one rule, rather than by the caller
/// second-guessing this function afterwards.
fn finish_parameter_array(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut client: WireLease,
    mut result: PreparedBatchResult,
    mut batch: BatchClientResults,
) -> SqlReturn {
    let metadata = super::col_attribute::result_metadata(&client);
    let data_classification = super::data_classification::capture(&client);
    // Like a scalar execute, wait for the first row or the end of an empty
    // first set. msodbcsql's SQLExecute reads an empty set through its DONE
    // (OnDone), reporting that set's status and any error now (measured on
    // 18.6.2.1); a row stays parked for the first fetch.
    let mut settled = None;
    if client.on_rows() {
        let read = dbc.runtime.block_on(async {
            if client.peek_past_current_row().await? || !client.has_prepared_batch() {
                return Ok(None);
            }
            client.complete_current_result().await.map(Some)
        });
        match read {
            Ok(done) => settled = done,
            Err(error) => {
                error!(%error, "SQLExecute: parameter-array execution failed");
                return fail_parameter_array(
                    dbc,
                    stmt,
                    statement_handle,
                    client,
                    result,
                    batch,
                    &error,
                );
            }
        }
        if let Some(more) = client.take_prepared_batch_results() {
            result.rows.extend(more.rows);
            result.complete = more.complete;
        }
    }
    let has_more = client.has_open_batch();
    let cursor_open = has_more || settled.is_some();
    let info_messages = client.take_info_messages();
    // Parameter arrays are serialized through the same `PacketWriter` as a
    // scalar execute (`execute_sp_execute_batch`), so an unmappable value in
    // any parameter set marks the message exactly as one in a single set does.
    // This path does not go through `finish_execute`, so it has to drain and
    // post the flag itself -- otherwise the warning the attribute advertises
    // would never fire for an array, and the undrained flag would leak into the
    // next statement's verdict. Drained before the STMT lock for the DBC-then-
    // STMT ordering reason `take_code_page_conversion_loss` documents.
    let warn_cp_loss = super::exec_common::take_code_page_conversion_loss(dbc, &mut client);
    let current_set = client.current_parameter_set();
    let lease_return = if has_more {
        LeaseReturn::KeepReservation
    } else {
        LeaseReturn::Release
    };
    if !dbc.return_lease(client, lease_return) {
        return SQL_ERROR;
    }
    let ird_ok = super::ird::populate_ird(stmt, &metadata, data_classification).is_ok();
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        return SQL_ERROR;
    };
    stmt_state.begin_batch(metadata);
    let server_failure = result.rows.iter().any(|row| !row.errors.is_empty());
    let mut rc = report_parameter_array(
        &mut stmt_state,
        result,
        &mut batch,
        current_set,
        has_more,
        None,
    );
    let posted_info = post_tds_info_messages(&mut stmt_state, &info_messages)
        | super::exec_common::post_code_page_conversion_loss(&mut stmt_state, warn_cp_loss);
    if posted_info && rc == SQL_SUCCESS {
        rc = SQL_SUCCESS_WITH_INFO;
    }
    stmt_state.clear_exhaustion_state();
    stmt_state.set_state(STMT_STATE_EXEC_CONTEXT);
    stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
    // msodbcsql presents an empty set reached by a navigation that reports a
    // server-side set failure, with no status array, as an error result with
    // no columns, whichever set failed (measured on 18.6.2.1). Client-side
    // conversion failures never reached the server and do not.
    let error_result = cursor_open && settled.is_some() && server_failure && rc == SQL_ERROR;
    if cursor_open {
        stmt_state.row_count = SQL_NO_ROWCOUNT_TOTAL;
        stmt_state.set_state(STMT_STATE_CURSOR_OPEN);
        stmt_state.result_set_exhausted = settled.is_some();
        stmt_state.batch_exhausted = !has_more;
        stmt_state.error_result = error_result;
        if error_result {
            stmt_state.clear_result_metadata();
        }
        if has_more {
            stmt_state.parameter_array = Some(batch);
        }
    } else {
        stmt_state.row_count = batch.rows_affected.unwrap_or(SQL_NO_ROWCOUNT_TOTAL);
        stmt_state.clear_state(STMT_STATE_CURSOR_OPEN);
    }
    if !ird_ok {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error refreshing result-set metadata",
        );
        rc = SQL_ERROR;
    }
    drop(stmt_state);
    if error_result && super::ird::populate_ird(stmt, &[], None).is_err() {
        return SQL_ERROR;
    }
    rc
}

/// Fails an executed array whose first-row read failed, still publishing the
/// sets the server completed before the failure, ahead of its diagnostic, in
/// the order their tokens were read.
fn fail_parameter_array(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    statement_handle: SqlHandle,
    mut client: WireLease,
    result: PreparedBatchResult,
    mut batch: BatchClientResults,
    error: &TdsError,
) -> SqlReturn {
    let info_messages = client.take_info_messages();
    super::exec_common::return_client_idle(dbc, statement_handle, client);
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        report_parameter_array(&mut stmt_state, result, &mut batch, None, false, None);
        post_tds_error(&mut stmt_state, error, SQLSTATE_HY000);
        post_tds_info_messages(&mut stmt_state, &info_messages);
    } else {
        error!("stmt mutex poisoned — could not post TDS error");
    }
    super::exec_common::clear_exec_started(stmt);
    SQL_ERROR
}

#[derive(Debug)]
pub(crate) struct ParameterArrayUpdate {
    has_more: bool,
    result: Option<PreparedBatchResult>,
    current_set: Option<usize>,
    /// A set whose failure is reported without failing the call.
    quiet_set: Option<usize>,
}

impl ParameterArrayUpdate {
    /// Whether a set this update completes reported a server error.
    pub(super) fn has_failed_set(&self) -> bool {
        self.result
            .as_ref()
            .is_some_and(|result| result.rows.iter().any(|row| !row.errors.is_empty()))
    }

    /// Reports `set`'s failure without counting it toward the return code, as
    /// msodbcsql does for the set `SQLMoreResults` navigates past.
    pub(super) fn quiet(mut self, set: Option<usize>) -> Self {
        self.quiet_set = set;
        self
    }
}

/// Publishes completions a read-ahead found before msodbcsql would, at the call
/// where msodbcsql's `OnDone` reads them. `Err` is an internal failure.
pub(super) fn publish_deferred_parameter_array(
    stmt: &StmtHandle,
    update: Option<Box<ParameterArrayUpdate>>,
) -> Result<SqlReturn, SqlReturn> {
    try_apply_parameter_array_update(stmt, update.map(|update| *update))
}

pub(super) fn take_parameter_array_update(
    stmt: &StmtHandle,
    client: &mut mssql_tds::connection::tds_client::TdsClient,
) -> Result<Option<ParameterArrayUpdate>, SqlReturn> {
    // Only a row-preserving batch has completions to report, so other
    // statements skip the STMT lock. The IPD pointers are read before the STMT
    // lock (never nested), and only when a batch is pending.
    if !client.has_prepared_batch() {
        return Ok(None);
    }
    let pending = match stmt.inner.lock() {
        Ok(stmt_state) => stmt_state.parameter_array.is_some(),
        Err(_) => return Err(SQL_ERROR),
    };
    if !pending {
        return Ok(None);
    }
    Ok(Some(ParameterArrayUpdate {
        has_more: client.has_open_batch(),
        result: client.take_prepared_batch_results(),
        current_set: client.current_parameter_set(),
        quiet_set: None,
    }))
}

pub(super) fn apply_parameter_array_update(
    stmt: &StmtHandle,
    update: Option<ParameterArrayUpdate>,
) -> SqlReturn {
    try_apply_parameter_array_update(stmt, update).unwrap_or_else(|rc| rc)
}

/// Like [`apply_parameter_array_update`], but an internal failure (a poisoned
/// lock) is `Err`, distinct from a parameter set's own `SQL_ERROR`, so callers
/// that otherwise downgrade a set's failure to a warning can still fail.
pub(super) fn try_apply_parameter_array_update(
    stmt: &StmtHandle,
    update: Option<ParameterArrayUpdate>,
) -> Result<SqlReturn, SqlReturn> {
    let Some(update) = update else {
        return Ok(SQL_SUCCESS);
    };
    let ipd = unsafe { handle_from_raw::<DescHandle>(stmt.ipd) };
    let (param_status_ptr, params_processed_ptr) = {
        let Ok(ipd_state) = ipd.inner.lock() else {
            error!("reporting parameter array: ipd mutex poisoned");
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HY000,
                    0,
                    "Internal error reading the parameter status pointers",
                );
            }
            return Err(SQL_ERROR);
        };
        (
            ipd_state.header.array_status_ptr.cast::<SqlUSmallInt>(),
            ipd_state.header.rows_processed_ptr.cast::<SqlULen>(),
        )
    };
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        return Err(SQL_ERROR);
    };
    let Some(mut batch) = stmt_state.parameter_array.take() else {
        return Ok(SQL_SUCCESS);
    };
    batch.outputs.param_status_ptr = param_status_ptr;
    batch.outputs.params_processed_ptr = params_processed_ptr;
    let rc = match update.result {
        Some(result) => report_parameter_array(
            &mut stmt_state,
            result,
            &mut batch,
            update.current_set,
            update.has_more,
            update.quiet_set,
        ),
        None => SQL_SUCCESS,
    };
    if update.has_more {
        stmt_state.parameter_array = Some(batch);
    }
    Ok(rc)
}

fn report_parameter_array(
    stmt_state: &mut crate::handles::stmt::StmtState,
    result: PreparedBatchResult,
    batch: &mut BatchClientResults,
    current_set: Option<usize>,
    has_more: bool,
    quiet_set: Option<usize>,
) -> SqlReturn {
    let mut failed_sets = std::mem::take(&mut batch.client_side_failures);
    let complete = result.complete;
    if let Some(count) = result.total_rows_affected() {
        batch.rows_affected = Some(batch.rows_affected.unwrap_or(0).saturating_add(count));
    }
    // msodbcsql reports the first reached set when it sends the batch, then
    // advances only as each set's DONE is read (OnDone), never to the set that
    // is merely producing results.
    let completed = params_processed(complete, batch.outputs.paramset_size, &result.rows);
    batch.processed = if batch.processed == 0 && completed == 0 {
        current_set.map_or(0, |index| index.saturating_add(1))
    } else {
        completed.max(batch.processed)
    };
    let processed = batch.processed;
    batch.truncated_rows.sort_unstable();
    let mut had_fractional_truncation = false;
    for row in result.rows {
        let row_truncated = batch.truncated_rows.binary_search(&row.row_index).is_ok();
        let status = if row.errors.is_empty() {
            if row.has_info || row_truncated {
                had_fractional_truncation |= row_truncated;
                SQL_PARAM_SUCCESS_WITH_INFO
            } else {
                SQL_PARAM_SUCCESS
            }
        } else {
            if quiet_set != Some(row.row_index) {
                failed_sets += 1;
            }
            post_tds_error(
                stmt_state,
                &TdsError::from_sql_errors(row.errors),
                SQLSTATE_HY000,
            );
            SQL_PARAM_ERROR
        };
        unsafe {
            write_param_status(batch.outputs.param_status_ptr, row.row_index, status);
        }
    }
    if !complete && !has_more {
        post_sql_error(
            stmt_state,
            SQLSTATE_01000,
            0,
            format!(
                "Batched RPC reported through parameter set {processed} of {}; later sets kept SQL_PARAM_UNUSED",
                batch.outputs.paramset_size
            ),
        );
    }
    if had_fractional_truncation {
        post_diag(stmt_state, WARN_FRACTIONAL_TRUNCATION);
    }

    unsafe {
        write_params_processed(batch.outputs.params_processed_ptr, processed);
    }

    // One rule, whether the set failed client-side before it reached the wire or
    // server-side after: a status array can carry the per-set detail, so the
    // call softens to SQL_SUCCESS_WITH_INFO; without one the caller cannot see
    // which set failed, so it stays SQL_ERROR (msodbcsql, sqlctokn.cpp:2341-2360).
    //
    // There is deliberately no all-failed special case here. Measured on
    // msodbcsql 18.6.2.1, a 3-set batch where every set violates a CHECK
    // constraint returns SQL_SUCCESS_WITH_INFO with a status array bound, not
    // SQL_ERROR - its downgrade has no such branch. Total *client-side* failure
    // is still SQL_ERROR, but that is decided by the caller, because nothing
    // reached the wire and no set ran.
    // A short batch is reported rather than rejected, so the sets the server did
    // report keep their statuses and count. msodbcsql returns SQL_SUCCESS here -
    // it never compares the reported count against SQL_ATTR_PARAMSET_SIZE
    // (sqlctokn.cpp OnDone) - and leaves the unreported statuses untouched
    // because it has no SQL_PARAM_UNUSED pre-fill. AB#47945.
    parameter_array_return_code(
        failed_sets,
        complete || has_more,
        had_fractional_truncation,
        !batch.outputs.param_status_ptr.is_null(),
    )
}

/// `SQL_ATTR_PARAMS_PROCESSED_PTR` for a finished batch. ODBC counts the sets
/// the call reached, not the sets the server spoke about, so an ignored set
/// still advances it and a short batch stops at the last set reported.
fn params_processed(
    complete: bool,
    paramset_size: SqlULen,
    rows: &[PreparedBatchRowResult],
) -> SqlULen {
    if complete {
        paramset_size
    } else {
        rows.last().map_or(0, |row| row.row_index.saturating_add(1))
    }
}

/// The one rule deciding a parameter array's return code. Split out because
/// [`finish_parameter_array`] needs a live `TdsClient` and cannot be unit
/// tested; every branch below is reachable only from here.
fn parameter_array_return_code(
    failed_sets: usize,
    complete: bool,
    had_diagnostic: bool,
    has_status_array: bool,
) -> SqlReturn {
    if failed_sets > 0 {
        if has_status_array {
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_ERROR
        }
    } else if !complete || had_diagnostic {
        SQL_SUCCESS_WITH_INFO
    } else {
        SQL_SUCCESS
    }
}

/// Validates statement state and builds the parameter list under the STMT lock,
/// setting `EXEC_STARTED` on success. Application value buffers are read here by
/// reference (no network I/O).
///
/// The sequencing checks and the `EXEC_STARTED` claim happen here, *before* the
/// APD is read, and the claim is held across the whole of
/// [`stage_execution_claimed`]. Staging reads the size and every array control
/// in one APD/IPD snapshot; the claim is what makes both spellings of those
/// setters refuse while the snapshotted pointers are in use.
///
/// Before AB#48943 the size lived on `StmtState` and was read in the same lock
/// acquisition as the controls, so the pair could not drift and no claim was
/// needed this early.
#[cfg(test)]
fn stage_execution(stmt: &StmtHandle) -> Result<(ExecutionStaging, CancelHandle), SqlReturn> {
    stage_execution_with_dimensions(stmt)
        .map(|(staging, cancel_handle, _)| (staging, cancel_handle))
}

/// Stages an execute and returns the vector dimensions it will declare, for the
/// caller to record once it holds the wire.
fn stage_execution_with_dimensions(
    stmt: &StmtHandle,
) -> Result<
    (
        ExecutionStaging,
        CancelHandle,
        super::exec_common::SentVectorDimensions,
    ),
    SqlReturn,
> {
    let cancel_handle = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLExecute: stmt mutex poisoned");
            return Err(SQL_ERROR);
        };
        free_errors(&mut stmt_state);

        // A statement awaiting data-at-execution input is in the ODBC "Need
        // Data" state, where every function other than
        // SQLPutData/SQLParamData/SQLCancel and the diagnostic calls is a
        // sequence error rather than a cursor error.
        //
        // Checked before the prepared-plan guard below: parking a DAE sequence
        // moves the plan into `DaeState`, so a statement in Need Data has
        // `prepared == None` and would otherwise be reported as never prepared.
        if stmt_state.needs_data() {
            error!("SQLExecute: statement is awaiting data-at-execution input");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return Err(SQL_ERROR);
        }

        // SQLExecute on an unprepared statement is HY010 — a DM-enforced
        // precondition (the spec marks it "(DM)"), so assert rather than post.
        // The release-path fallback still returns SQL_ERROR since we have no
        // SQL to run, but it can't be reached through a conforming Driver
        // Manager.
        debug_assert!(
            stmt_state.prepared.is_some(),
            "SQLExecute: statement not prepared — DM should have rejected this"
        );
        if stmt_state.prepared.is_none() {
            error!("SQLExecute: statement has not been prepared");
            return Err(SQL_ERROR);
        }

        if stmt_state.has_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN) {
            error!("SQLExecute: statement has an active execute or open cursor");
            post_diag(&mut stmt_state, ERR_INVALID_CURSOR_STATE);
            return Err(SQL_ERROR);
        }

        super::exec_common::validate_parameter_focus(&mut stmt_state, "SQLExecute")?;
        // Consume before snapshotting, not when the staged plan is restored:
        // that execution may still materialize the snapshot's old declaration.
        stmt_state.apply_parameter_definition_changes();
        let cancel_handle = stmt.new_execution_cancel()?;
        stmt_state.set_state(STMT_STATE_EXEC_STARTED);
        mssql_tds::trace_context::activate_execution();
        cancel_handle
    };

    let staged = stage_execution_claimed(stmt);
    match staged {
        Ok((staging, sent_dimensions)) => Ok((staging, cancel_handle, sent_dimensions)),
        Err(rc) => {
            // Released on every staging failure, in one place rather than at
            // each of the early returns below: a statement left claimed would
            // refuse its own parameter setters and every later execute.
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            Err(rc)
        }
    }
}

/// The most markers a prepared procedure call may carry. msodbcsql prepares a
/// `{call}` through `sp_prepexecrpc` only while `cparam` (every marker,
/// including a `{? = call}` status marker) is at most `MAXPROCPARAMS_SHILOH - 2`
/// (`sqlccmd.cpp:1983-1987`), leaving two of SQL Server's 2100 RPC parameters
/// for `@handle` and the procedure name.
const PROCEDURE_CALL_MAX_MARKERS: usize = 2098;

/// Whether a canonical call to `name` with `marker_count` markers can be
/// prepared as an RPC. Numbered procedures (`p;2`) and names longer than the
/// `nvarchar(4000)` argument keep the `EXEC` text.
fn procedure_call_eligible(name: &str, marker_count: usize) -> bool {
    marker_count <= PROCEDURE_CALL_MAX_MARKERS
        && !name.is_empty()
        && !name.contains(';')
        && name.encode_utf16().count() <= 4000
}

/// Makes the plan an RPC procedure call (`sp_prepexecrpc`) or `EXEC` text
/// (`sp_prepexec`) to match this execute, keeping its text. Switching orphans
/// the old handle, which the next prepare's `@handle` drops: SQL Server drops a
/// batch handle from `sp_prepexecrpc` and a procedure handle from `sp_prepexec`
/// alike.
fn select_prepared_route(stmt_state: &mut StmtState, procedure: bool) {
    let Some(plan) = stmt_state.prepared.as_ref() else {
        return;
    };
    if plan.stmt.procedure_name().is_some() == procedure {
        return;
    }
    stmt_state.orphan_prepared_handle();
    let Some(plan) = stmt_state.prepared.as_mut() else {
        return;
    };
    let sql = plan.stmt.sql().to_owned();
    let name = procedure
        .then(|| {
            plan.escape_translation
                .as_ref()
                .and_then(|translation| translation.procedure.clone())
        })
        .flatten();
    plan.stmt = match name {
        Some(name) => PreparedStatement::procedure(name, sql),
        None => PreparedStatement::new(sql),
    };
}

/// Brings the plan's text in line with this execute's escape-translation
/// inputs, translating only when they differ from those that produced it.
fn sync_escape_translation(stmt_state: &mut StmtState) -> Result<(), SqlReturn> {
    let Some(plan) = stmt_state.prepared.as_ref() else {
        return Ok(());
    };
    // Without `{`, translation ignores NOSCAN and output bindings, so the text
    // SQLPrepare already rewrote is what execution would produce again.
    if !plan.original_sql.as_bytes().contains(&b'{') {
        return Ok(());
    }
    let noscan = stmt_state.inert_attrs.noscan();
    let output_flags = || {
        stmt_state.bound_params.iter().map(|param| {
            param
                .as_ref()
                .is_some_and(|param| is_output_direction(param.param.input_output_type))
        })
    };
    // The text is a pure function of these inputs, so an unchanged key means
    // `stmt` already holds this execute's translation. msodbcsql substitutes
    // escapes only at SQLPrepare (`sqlccmd.cpp:600-617`) and never re-reads
    // NOSCAN; re-reading it here is a known gap (AB#52256).
    let cached = plan
        .escape_translation
        .as_ref()
        .filter(|key| key.noscan == noscan && key.output_flags.iter().copied().eq(output_flags()))
        .map(|key| key.returns_status);
    let (returns_status, translation) = match cached {
        Some(returns_status) => (returns_status, None),
        None => {
            let output_flags: Vec<bool> = output_flags().collect();
            let (sql, marker_count, call) = match super::escape::translate_for_execution(
                &plan.original_sql,
                noscan,
                &output_flags,
            ) {
                Ok(parts) => parts,
                Err(error) => {
                    post_sql_error(stmt_state, error.state(), 0, error.message());
                    return Err(SQL_ERROR);
                }
            };
            let returns_status = call.as_ref().is_some_and(|call| call.returns_status);
            let procedure = call
                .filter(super::escape::CallSite::is_rpc_eligible)
                .map(|call| call.proc_name);
            #[cfg(test)]
            tests::after_escape_translation();
            (
                returns_status,
                Some((sql, marker_count, output_flags, procedure)),
            )
        }
    };
    // A hit cannot fail this: the key is stored only after it passed, and an
    // equal key has the same first output flag. It stays so that a change to
    // the key cannot silently skip it.
    if returns_status {
        match stmt_state.bound_params.first().and_then(Option::as_ref) {
            None => {
                post_diag(stmt_state, ERR_UNBOUND_PARAMETER);
                return Err(SQL_ERROR);
            }
            Some(param) if !is_output_direction(param.param.input_output_type) => {
                post_diag(stmt_state, ERR_INVALID_PARAMETER_TYPE);
                return Err(SQL_ERROR);
            }
            Some(_) => {}
        }
    }
    let Some((sql, marker_count, output_flags, procedure)) = translation else {
        return Ok(());
    };
    let changed = sql != plan.stmt.sql();
    if changed {
        stmt_state.orphan_prepared_handle();
    }
    if let Some(plan) = stmt_state.prepared.as_mut() {
        if changed {
            plan.stmt = PreparedStatement::new(sql);
            plan.marker_count = marker_count;
        }
        plan.escape_translation = Some(Box::new(EscapeTranslation {
            noscan,
            output_flags,
            returns_status,
            procedure,
        }));
    }
    Ok(())
}

/// The staging body, run with `EXEC_STARTED` already claimed by
/// [`stage_execution_with_dimensions`], which also releases it if this returns
/// `Err`.
fn stage_execution_claimed(
    stmt: &StmtHandle,
) -> Result<(ExecutionStaging, super::exec_common::SentVectorDimensions), SqlReturn> {
    // Snapshotted before the STMT lock below is taken — this crate never
    // holds a STMT lock while acquiring a DESC lock (see bind_col.rs's
    // rationale). Not applied to `stmt_state.bound_params` until every
    // early-return check below has passed: a statement already mid-DAE-
    // sequence must keep that sequence's own frozen snapshot if this call
    // turns out to be a rejected re-entry rather than a real new execute.
    //
    // A snapshot failure (a poisoned mutex or an inaccessible descriptor
    // association) must still post a diagnostic —
    // mirroring `SQLExecDirectW`'s handling of the same failure — rather
    // than leave `SQLGetDiagRec` reporting `SQL_NO_DATA` or a stale record
    // from a previous call.
    let BoundParamSet {
        params: bound_params,
        header,
    } = match snapshot_bound_params(stmt) {
        Ok(snapshot) => snapshot,
        Err(rc) => {
            error!("SQLExecute: failed to snapshot parameter bindings");
            if let Ok(mut stmt_state) = stmt.inner.lock() {
                // `stage_execution` already cleared the diagnostics before it
                // claimed the statement, and nothing between there and here
                // posts one, so this `HY000` is record 1 without clearing
                // again.
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HY000,
                    0,
                    "Internal error reading parameter bindings",
                );
            }
            return Err(rc);
        }
    };

    #[cfg(test)]
    tests::after_parameter_snapshot();

    // SAFETY: execution requires the bound buffers to be readable.
    let mut sent_dimensions =
        unsafe { super::exec_common::sent_vector_dimensions(&bound_params, &header) };
    let block_cursor = super::exec_common::snapshot_block_cursor(stmt, "SQLExecute")?;

    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLExecute: stmt mutex poisoned");
        return Err(SQL_ERROR);
    };

    // All state-sequencing checks passed in `stage_execution` before the claim
    // was taken: this is a real new execute, so the fresh snapshot now becomes
    // the one `build_named_params` and any DAE sequence it opens will read for
    // the rest of this execute.
    stmt_state.bound_params = bound_params;
    stmt_state.call_returns_status = false;
    if stmt_state.prepared.is_none() {
        post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
        return Err(SQL_ERROR);
    }
    sync_escape_translation(&mut stmt_state)?;
    let Some(marker_count) = stmt_state.prepared.as_ref().map(|plan| plan.marker_count) else {
        post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
        return Err(SQL_ERROR);
    };
    // Only parameters the statement's markers declare reach the request.
    sent_dimensions.retain(|&(index, _)| index < marker_count);

    let mut untyped_vector_nulls = Vec::new();
    let mut vector_declaration_known = true;
    for index in 0..marker_count {
        let Some(param) = stmt_state
            .bound_params
            .get(index)
            .and_then(Option::as_ref)
            .map(|snapshot| snapshot.param)
        else {
            continue;
        };
        if param.sql_type != crate::api::odbc_types::SQL_SS_VECTOR
            || !param.parameter_value_ptr.is_null()
        {
            continue;
        }
        if header.array_size > 1 {
            // The first row that converts, not necessarily row 0, declares an array.
            vector_declaration_known = false;
            break;
        }
        let positioned = match param.for_row(0, unsafe { header.bind_offset() }, header.bind_type) {
            Ok(positioned) => positioned,
            Err(_) => {
                post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                return Err(SQL_ERROR);
            }
        };
        if unsafe { crate::conversion::param_convert::is_untyped_vector_null(&positioned) } {
            untyped_vector_nulls.push(index);
        }
    }
    let untyped_vector_nulls = vector_declaration_known.then_some(untyped_vector_nulls);
    if untyped_vector_nulls.is_none() || stmt_state.untyped_vector_nulls != untyped_vector_nulls {
        stmt_state.orphan_prepared_handle();
        stmt_state.untyped_vector_nulls = untyped_vector_nulls;
    }

    let paramset_size = header.array_size;
    if paramset_size > 1 {
        let row_count = paramset_size;
        let bind_offset = unsafe { header.bind_offset() };
        let param_bind_type = header.bind_type;
        let operation_ptr = header.operation_ptr;
        let param_status_ptr = header.status_ptr;
        let params_processed_ptr = header.processed_ptr;

        for parameter in 0..marker_count {
            let Some(Some(bound)) = stmt_state.bound_params.get(parameter) else {
                post_diag(&mut stmt_state, ERR_UNBOUND_PARAMETER);
                return Err(SQL_ERROR);
            };
            if bound.param.sql_type == crate::api::odbc_types::SQL_SS_TABLE {
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HYC00,
                    0,
                    "Table-valued parameters are not supported in parameter arrays",
                );
                return Err(SQL_ERROR);
            }
            if bound.param.input_output_type != SQL_PARAM_INPUT {
                post_sql_error(
                    &mut stmt_state,
                    SQLSTATE_HYC00,
                    0,
                    "Parameter arrays currently support input-only parameters",
                );
                return Err(SQL_ERROR);
            }
        }

        // Reserved before anything is written: `PARAMSET_SIZE` is any non-zero
        // SQLULEN, and an infallible `with_capacity` on an absurd one aborts
        // the host process instead of failing the call. Checked ahead of the
        // prefill so a size that cannot be serviced never walks the caller's
        // status array either.
        let mut active_rows = Vec::new();
        if active_rows.try_reserve(row_count).is_err() {
            error!("SQLExecute: failed to reserve {row_count} parameter sets (HY001)");
            post_diag(&mut stmt_state, ERR_MEMORY_ALLOCATION);
            return Err(SQL_ERROR);
        }

        unsafe {
            write_params_processed(params_processed_ptr, 0);
            if !param_status_ptr.is_null() {
                for row in 0..row_count {
                    write_param_status(param_status_ptr, row, SQL_PARAM_UNUSED);
                }
            }
        }

        for row in 0..row_count {
            let operation = if operation_ptr.is_null() {
                SQL_PARAM_PROCEED
            } else {
                unsafe { operation_ptr.wrapping_add(row).read_unaligned() }
            };
            // Only SQL_PARAM_IGNORE skips a set; every other value proceeds,
            // matching msodbcsql (sqlccmd.cpp:3218, :6605, sqlctokn.cpp:2396).
            if operation == SQL_PARAM_IGNORE {
                continue;
            }

            for parameter in 0..marker_count {
                // Only the `Copy` half is needed per row; cloning the snapshot
                // would reallocate the UDT identity for every row.
                let bound = stmt_state
                    .bound_params
                    .get(parameter)
                    .and_then(Option::as_ref)
                    .map(|snapshot| snapshot.param)
                    .ok_or_else(|| {
                        post_diag(&mut stmt_state, ERR_UNBOUND_PARAMETER);
                        SQL_ERROR
                    })?;
                let positioned = match bound.for_row(row, bind_offset, param_bind_type) {
                    Ok(positioned) => positioned,
                    Err(_) => {
                        unsafe {
                            write_param_status(param_status_ptr, row, SQL_PARAM_ERROR);
                            write_params_processed(params_processed_ptr, row + 1);
                        }
                        post_diag(&mut stmt_state, ERR_INVALID_STRING_OR_BUFFER_LENGTH);
                        return Err(SQL_ERROR);
                    }
                };
                let dae = !positioned.octet_length_ptr.is_null()
                    && is_data_at_exec_indicator(unsafe {
                        positioned.octet_length_ptr.read_unaligned()
                    });
                if dae {
                    unsafe {
                        write_param_status(param_status_ptr, row, SQL_PARAM_ERROR);
                        write_params_processed(params_processed_ptr, row + 1);
                    }
                    post_sql_error(
                        &mut stmt_state,
                        SQLSTATE_HYC00,
                        0,
                        "Data-at-execution parameters are not supported in parameter arrays",
                    );
                    return Err(SQL_ERROR);
                }
            }
            active_rows.push(row);
        }

        // Arrays run the EXEC text through `sp_prepare` + batched `sp_execute`;
        // msodbcsql turns its `sp_prepexecrpc` route off for them as well
        // (`sqlccmd.cpp:2026-2028`).
        select_prepared_route(&mut stmt_state, false);
        let Some(prepared) = stmt_state.prepared.take() else {
            error!("SQLExecute: prepared plan disappeared during array staging");
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return Err(SQL_ERROR);
        };
        let orphaned = stmt_state.pending_unprepare.take();
        let query_timeout = stmt_state.query_timeout;
        stmt_state.clear_state(STMT_STATE_EXEC_CONTEXT);
        stmt_state.clear_result_metadata();
        stmt_state.reset_row_stream();
        stmt_state.row_count = SQL_NO_ROWCOUNT_TOTAL;
        stmt_state.pending_row_counts.clear();
        stmt_state.set_state(STMT_STATE_EXEC_STARTED);
        return Ok((
            ExecutionStaging::Batch(BatchExecution {
                bound_params: std::mem::take(&mut stmt_state.bound_params),
                active_rows,
                marker_count,
                bind_offset,
                param_bind_type,
                outputs: ParamArrayOutputs {
                    paramset_size,
                    param_status_ptr,
                    params_processed_ptr,
                },
                prepared,
                orphaned,
                query_timeout,
            }),
            sent_dimensions,
        ));
    }

    // Scan for data-at-execution parameters.  If any are present, use the
    // streaming path; otherwise, go through the normal prepared-execute path.
    publish_scalar_processed(&header);
    let bind_offset = unsafe { header.bind_offset() };
    let translation = stmt_state
        .prepared
        .as_ref()
        .and_then(|plan| plan.escape_translation.as_ref());
    let returns_status = translation.is_some_and(|translation| translation.returns_status);
    let procedure_candidate = translation
        .and_then(|translation| translation.procedure.as_deref())
        .is_some_and(|name| procedure_call_eligible(name, marker_count))
        && !stmt_state.bound_params[..marker_count.min(stmt_state.bound_params.len())]
            .iter()
            .flatten()
            .any(|bound| bound.param.sql_type == crate::api::odbc_types::SQL_SS_TABLE);
    // A procedure call goes out by position, with the `{? = call}` status
    // binding left off: the RETURNSTATUS token carries it. Data-at-execution
    // keeps the EXEC text path, which streams; only the builder knows whether
    // a value is streamed, so it decides.
    // One expression yields the set so the common path destructures the
    // builder's result in place, with no intermediate `Option` to move through.
    let mut use_procedure = false;
    let ParamsWithDae {
        params,
        dae_params,
        tvp_row_counts,
        fractional_truncated,
    } = if procedure_candidate
        && let positional = unsafe {
            build_positional_params(
                &mut stmt_state,
                marker_count,
                usize::from(returns_status),
                true,
                bind_offset,
                "SQLExecute",
            )
        }?
        && positional.dae_params.is_empty()
    {
        use_procedure = true;
        positional
    } else {
        unsafe { build_named_params(&mut stmt_state, marker_count, bind_offset, "SQLExecute") }?
    };
    select_prepared_route(&mut stmt_state, use_procedure);
    stmt_state.call_returns_status = use_procedure && returns_status;

    // All fallible validation passed: move the prepared plan out (written
    // back after the execute) and take any orphaned handle for piggyback drop.
    let prepared = stmt_state
        .prepared
        .take()
        .expect("prepared checked non-None above");
    let orphaned = stmt_state.pending_unprepare.take();
    let query_timeout = stmt_state.query_timeout;
    stmt_state.clear_state(STMT_STATE_EXEC_CONTEXT);
    stmt_state.clear_result_metadata();
    stmt_state.execute_block_cursor = block_cursor && stmt_state.prepared_block_cursor;
    stmt_state.reset_row_stream();
    stmt_state.row_count = SQL_NO_ROWCOUNT_TOTAL;
    stmt_state.pending_row_counts.clear();
    stmt_state.set_state(STMT_STATE_EXEC_STARTED);

    let staging = if dae_params.is_empty() {
        ExecutionStaging::Ready(Execution {
            named_params: params,
            fractional_truncated,
            prepared,
            orphaned,
            query_timeout,
        })
    } else {
        ExecutionStaging::NeedData(DaeExecution {
            params,
            dae_params,
            tvp_row_counts,
            fractional_truncated,
            prepared,
            orphaned,
            query_timeout,
        })
    };
    Ok((staging, sent_dimensions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::bind_param::sql_bind_parameter;
    use crate::api::odbc_types::{
        SQL_ATTR_PARAM_BIND_TYPE, SQL_ATTR_PARAM_OPERATION_PTR, SQL_ATTR_PARAM_STATUS_PTR,
        SQL_ATTR_PARAMS_PROCESSED_PTR, SQL_BIND_BY_COLUMN, SQL_C_BINARY, SQL_C_CHAR, SQL_C_SLONG,
        SQL_DATA_AT_EXEC, SQL_DESC_ARRAY_SIZE, SQL_DESC_ARRAY_STATUS_PTR, SQL_DESC_BIND_OFFSET_PTR,
        SQL_DESC_BIND_TYPE, SQL_DESC_ROWS_PROCESSED_PTR, SQL_INTEGER, SQL_NULL_HANDLE,
        SQL_PARAM_ERROR, SQL_PARAM_IGNORE, SQL_PARAM_INPUT, SQL_PARAM_OUTPUT, SQL_PARAM_PROCEED,
        SQL_PARAM_UNUSED, SQL_SS_UDT, SQL_SUCCESS, SQL_VARCHAR, SqlInteger, SqlLen, SqlPointer,
        SqlSmallInt, SqlULen,
    };
    use crate::api::util::rewrite_param_markers;
    use crate::handles::DescHandle;
    use crate::test_support::TestHandles;
    use mssql_tds::connection::tds_client::{PreparedStatement, StatementId};

    std::thread_local! {
        static AFTER_PARAMETER_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_EXECUTION_STAGING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static ESCAPE_TRANSLATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn after_escape_translation() {
        ESCAPE_TRANSLATIONS.with(|count| count.set(count.get() + 1));
    }

    pub(super) fn after_parameter_snapshot() {
        let hook = AFTER_PARAMETER_SNAPSHOT.with(|hook| hook.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn after_execution_staging() {
        let hook = AFTER_EXECUTION_STAGING.with(|hook| hook.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Sets an attribute through `SQLSetStmtAttrW`, wherever the driver keeps it.
    fn set_param_attr(stmt: SqlHandle, attribute: SqlInteger, value: SqlULen) {
        assert_eq!(
            unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    stmt,
                    attribute,
                    value as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS,
            "set attribute {attribute}"
        );
    }

    /// A parameter array is serialized through the same `PacketWriter` as a
    /// scalar execute, but completes through `finish_parameter_array` rather
    /// than `finish_execute`, so it needs its own drain/post of the code-page
    /// loss flag. Without it the warning the attribute advertises never fires
    /// for an array, and the undrained flag leaks into the next statement's
    /// verdict (AB#47598).
    ///
    /// Asserted against the helpers `finish_parameter_array` calls, since the
    /// function itself needs a live batch result a unit test cannot build.
    #[test]
    fn parameter_array_completion_drains_and_posts_the_code_page_loss_flag() {
        use crate::api::exec_common::{
            post_code_page_conversion_loss, take_code_page_conversion_loss,
        };
        use crate::api::sqlstate::WARN_CODE_PAGE_CONVERSION_LOSS;
        use crate::handles::DbcHandle;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};

        for attribute_on in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.inner.lock().unwrap().warn_on_cp_error = attribute_on;

            let mut client = tds_client_from_tokens(vec![done_no_more()]);
            client.note_code_page_conversion_loss();

            let warn = take_code_page_conversion_loss(dbc, &mut client);
            assert_eq!(warn, attribute_on);
            assert!(
                !client.take_code_page_conversion_loss(),
                "the flag must be drained whatever the attribute says, or it \
                 leaks into the next statement"
            );

            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let mut stmt_state = stmt.inner.lock().unwrap();
            assert_eq!(
                post_code_page_conversion_loss(&mut stmt_state, warn),
                attribute_on
            );
            if attribute_on {
                assert_eq!(
                    stmt_state.diag_records[0].sql_state,
                    WARN_CODE_PAGE_CONVERSION_LOSS.state
                );
            }
        }
    }

    fn set_prepared(stmt_raw: SqlHandle, sql: &str) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_raw) };
        let (rewritten, marker_count) = rewrite_param_markers(sql);
        let mut state = stmt.inner.lock().unwrap();
        state.prepared = Some(PreparedPlan {
            escape_translation: None,
            stmt: PreparedStatement::new(rewritten),
            marker_count,
            original_sql: String::new(),
        });
    }

    fn bind_cached_test_value(raw: SqlHandle, value: &mut i32) {
        bind_int_param(raw, 1, SQL_PARAM_INPUT, value);
    }

    fn bind_int_param(raw: SqlHandle, ordinal: u16, direction: SqlSmallInt, value: &mut i32) {
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    raw,
                    ordinal,
                    direction,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    10,
                    0,
                    std::ptr::from_mut(value).cast(),
                    4,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
    }

    fn prepare_text(raw: SqlHandle, sql: &str) {
        let sql: Vec<u16> = sql.encode_utf16().collect();
        assert_eq!(
            unsafe { crate::api::SQLPrepareW(raw, sql.as_ptr(), sql.len().try_into().unwrap()) },
            SQL_SUCCESS
        );
    }

    fn set_noscan(raw: SqlHandle, value: SqlULen) {
        assert_eq!(
            unsafe {
                crate::api::SQLSetStmtAttrW(
                    raw,
                    crate::api::odbc_types::SQL_ATTR_NOSCAN,
                    value as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
    }

    fn plan_sql(raw: SqlHandle) -> String {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
        let state = stmt.inner.lock().unwrap();
        state.prepared.as_ref().unwrap().stmt.sql().to_owned()
    }

    /// Gives the current plan a server handle, as a completed execute would,
    /// and forgets any handle an earlier staging orphaned.
    fn materialize_current_plan(raw: SqlHandle, id: StatementId) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
        let mut state = stmt.inner.lock().unwrap();
        state.pending_unprepare = None;
        state
            .prepared
            .as_mut()
            .unwrap()
            .stmt
            .materialize_for_test(id);
    }

    fn stage_and_restore_plan(raw: SqlHandle) -> (Option<StatementId>, Option<StatementId>) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
        let (staging, _) = stage_execution(stmt).unwrap_or_else(|rc| {
            panic!(
                "staging returned {rc}: {:?}",
                stmt.inner.lock().unwrap().diag_records
            )
        });
        let (prepared, orphaned) = match staging {
            ExecutionStaging::Ready(execution) => (execution.prepared, execution.orphaned),
            ExecutionStaging::NeedData(execution) => (execution.prepared, execution.orphaned),
            ExecutionStaging::Batch(execution) => (execution.prepared, execution.orphaned),
        };
        let id = prepared.stmt.id();
        let mut state = stmt.inner.lock().unwrap();
        state.prepared = Some(prepared);
        state.pending_unprepare = orphaned;
        state.clear_state(STMT_STATE_EXEC_STARTED);
        (id, orphaned)
    }

    fn materialize_test_plan(raw: SqlHandle, id: StatementId) {
        prepare_text(raw, "SELECT ?");
        assert_eq!(stage_and_restore_plan(raw), (None, None));
        materialize_current_plan(raw, id);
    }

    fn set_cached_desc_field(raw: SqlHandle, field: SqlUSmallInt, value: isize) {
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescFieldW(
                    raw,
                    1,
                    field.try_into().unwrap(),
                    value as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
    }

    /// `SQL_DESC_ARRAY_SIZE` is a descriptor *header* field, so it is written at
    /// `RecNumber` 0 rather than through the record-oriented
    /// `set_cached_desc_field` above. This is the canonical storage behind
    /// `SQL_ATTR_PARAMSET_SIZE` (AB#48943), which is why the array tests below
    /// stage their paramset size here instead of on `StmtState`.
    fn set_array_size(raw: SqlHandle, value: isize) {
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescFieldW(
                    raw,
                    0,
                    SQL_DESC_ARRAY_SIZE.try_into().unwrap(),
                    value as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
    }

    /// `sp_execute` sends no declaration, so a re-execute through it leaves the
    /// IPD's vector dimension alone, as msodbcsql does. A plan whose handle the
    /// client no longer holds - after a reconnect or connection reset - is
    /// re-declared, so its dimension is recorded (parity registry entry 53).
    #[test]
    fn only_a_reused_plan_handle_keeps_the_ipd_vector_dimension() {
        use crate::api::odbc_types::{
            SQL_C_SS_VECTOR, SQL_CA_SS_VECTOR_DIMENSION, SQL_SS_VECTOR, SqlSmallInt,
            SqlSsVectorLayout,
        };
        use crate::conversion::vector::buffer_size;
        use mssql_tds::test_client_support::tds_client_from_tokens;
        // (plan materialized, client holds its handle, expected IPD dimension)
        for (materialized, held, expected) in [(false, false, 4), (true, true, 9), (true, false, 4)]
        {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            dbc.publish_vector_version(2);
            let mut values = [1.0f32; 4];
            let mut header = SqlSsVectorLayout {
                dimensions: 4,
                base_type: 0,
                data: values.as_mut_ptr(),
            };
            let mut indicator = buffer_size(4) as SqlLen;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_SS_VECTOR,
                        SQL_SS_VECTOR,
                        buffer_size(4) as SqlULen,
                        0,
                        (&raw mut header).cast(),
                        buffer_size(4) as SqlLen,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            let mut client = tds_client_from_tokens(Vec::new());
            let held_id = client.register_prepared_handle_for_test(7);
            if materialized {
                let id = if held {
                    held_id
                } else {
                    StatementId::from_raw_for_test(4242)
                };
                materialize_test_plan(h.stmt, id);
            } else {
                prepare_text(h.stmt, "SELECT ?");
            }
            dbc.inner.lock().unwrap().wire.put_client_for_test(client);
            assert_eq!(
                unsafe {
                    crate::api::SQLSetDescFieldW(
                        h.ipd(),
                        1,
                        SQL_CA_SS_VECTOR_DIMENSION as SqlSmallInt,
                        9usize as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
            // The empty mock fails the reply; recording happens before that.
            unsafe { crate::api::SQLExecute(h.stmt) };
            let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            assert_eq!(
                ipd.inner.lock().unwrap().records[0].vector_dimension,
                expected,
                "materialized={materialized} held={held}"
            );
        }
    }

    #[test]
    fn null_pointer_vector_indicator_changes_reprepare_without_rebinding() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_NULL_DATA, SQL_SS_VECTOR};
        use crate::conversion::vector::buffer_size;
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }.publish_vector_version(2);
        let mut indicator = SQL_NULL_DATA;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SS_VECTOR,
                    SQL_SS_VECTOR,
                    buffer_size(3),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &raw mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        indicator = SQL_DATA_AT_EXEC;
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
        assert_eq!(indicator, SQL_DATA_AT_EXEC);
        materialize_current_plan(h.stmt, id);
        indicator = SQL_NULL_DATA;
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
        assert_eq!(indicator, SQL_NULL_DATA);
    }

    #[test]
    fn null_pointer_vector_array_declarations_reprepare_before_reuse() {
        use crate::api::odbc_types::{
            SQL_C_SS_VECTOR, SQL_DEFAULT_PARAM, SQL_NULL_DATA, SQL_SS_VECTOR,
        };
        use crate::conversion::vector::buffer_size;
        use mssql_tds::test_client_support::rpc_parameter_declaration;

        for c_type in [SQL_C_SS_VECTOR, SQL_C_BINARY] {
            for first_operation in [SQL_PARAM_IGNORE, SQL_PARAM_PROCEED] {
                for (next_array_size, next_indicator) in [(1, SQL_DATA_AT_EXEC), (2, 0)] {
                    let h = TestHandles::with_env_dbc_stmt();
                    h.mark_dbc_connected();
                    unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                        .publish_vector_version(2);
                    let mut indicators = [
                        if first_operation == SQL_PARAM_IGNORE {
                            0
                        } else {
                            SQL_DEFAULT_PARAM
                        },
                        SQL_NULL_DATA,
                    ];
                    let mut operations = [first_operation, SQL_PARAM_PROCEED];
                    assert_eq!(
                        unsafe {
                            sql_bind_parameter(
                                h.stmt,
                                1,
                                SQL_PARAM_INPUT,
                                c_type,
                                SQL_SS_VECTOR,
                                buffer_size(3),
                                0,
                                std::ptr::null_mut(),
                                0,
                                indicators.as_mut_ptr(),
                            )
                        },
                        SQL_SUCCESS
                    );
                    set_array_size(h.apd(), 2);
                    set_param_attr(
                        h.stmt,
                        SQL_ATTR_PARAM_OPERATION_PTR,
                        operations.as_mut_ptr() as SqlULen,
                    );
                    prepare_text(h.stmt, "SELECT ?");
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    let (staging, _) = stage_execution(stmt).unwrap();
                    let ExecutionStaging::Batch(mut batch) = staging else {
                        panic!("expected array staging");
                    };
                    let mut rows = PreparedRows {
                        bound_params: &batch.bound_params,
                        active_rows: batch.active_rows.iter(),
                        marker_count: batch.marker_count,
                        bind_offset: batch.bind_offset,
                        param_bind_type: batch.param_bind_type,
                        failures: Vec::new(),
                        truncated_rows: Vec::new(),
                    };
                    if first_operation == SQL_PARAM_PROCEED {
                        assert!(rows.next().unwrap().is_err());
                    }
                    let (row, params) = rows.next().unwrap().unwrap();
                    assert_eq!(row, 1);
                    assert_eq!(
                        rpc_parameter_declaration(&params[0]).unwrap(),
                        "varchar(max)"
                    );
                    assert!(rows.next().is_none());
                    let id = StatementId::from_raw_for_test(42);
                    batch.prepared.stmt =
                        PreparedStatement::materialized_for_test(batch.prepared.stmt.sql(), id);
                    {
                        let mut state = stmt.inner.lock().unwrap();
                        state.prepared = Some(batch.prepared);
                        state.pending_unprepare = None;
                        state.clear_state(STMT_STATE_EXEC_STARTED);
                    }
                    set_array_size(h.apd(), next_array_size);
                    indicators.fill(next_indicator);
                    if next_array_size == 2 {
                        let snapshot = snapshot_bound_params(stmt).unwrap();
                        let binding = snapshot.params[0].as_ref().unwrap().param;
                        let (rpc, _) = unsafe {
                            crate::conversion::param_convert::bound_param_to_rpc(
                                "@P1".to_string(),
                                &binding,
                                None,
                                false,
                            )
                        }
                        .unwrap();
                        assert_eq!(rpc_parameter_declaration(&rpc).unwrap(), "vector(3)");
                    }
                    assert_eq!(
                        stage_and_restore_plan(h.stmt),
                        (None, Some(id)),
                        "c_type={c_type}, first_operation={first_operation}, next_array_size={next_array_size}"
                    );
                    assert_eq!(indicators[0], next_indicator);
                }
            }
        }
    }

    #[test]
    fn null_pointer_vector_separate_octet_length_changes_reprepare() {
        use crate::api::odbc_types::{
            SQL_C_SS_VECTOR, SQL_DESC_OCTET_LENGTH_PTR, SQL_LEN_DATA_AT_EXEC_OFFSET, SQL_NULL_DATA,
            SQL_SS_VECTOR,
        };
        use crate::conversion::vector::buffer_size;
        use mssql_tds::test_client_support::rpc_parameter_declaration;

        for c_type in [SQL_C_SS_VECTOR, SQL_C_BINARY] {
            for dae_length in [
                SQL_DATA_AT_EXEC,
                SQL_LEN_DATA_AT_EXEC_OFFSET - buffer_size(3) as SqlLen,
            ] {
                let h = TestHandles::with_env_dbc_stmt();
                h.mark_dbc_connected();
                unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                    .publish_vector_version(2);
                let mut indicator = SQL_NULL_DATA;
                let mut octet_length = 0;
                assert_eq!(
                    unsafe {
                        sql_bind_parameter(
                            h.stmt,
                            1,
                            SQL_PARAM_INPUT,
                            c_type,
                            SQL_SS_VECTOR,
                            buffer_size(3),
                            0,
                            std::ptr::null_mut(),
                            0,
                            &raw mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                set_cached_desc_field(
                    h.apd(),
                    SQL_DESC_OCTET_LENGTH_PTR,
                    (&raw mut octet_length) as isize,
                );
                let id = StatementId::from_raw_for_test(42);
                materialize_test_plan(h.stmt, id);
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                for (length, declaration, need_data) in
                    [(dae_length, "vector(3)", true), (0, "varchar(max)", false)]
                {
                    octet_length = length;
                    let (staging, _) = stage_execution(stmt).unwrap();
                    let (mut prepared, orphaned) = match staging {
                        ExecutionStaging::Ready(execution) => {
                            assert!(!need_data);
                            assert_eq!(
                                rpc_parameter_declaration(&execution.named_params[0]).unwrap(),
                                declaration
                            );
                            (execution.prepared, execution.orphaned)
                        }
                        ExecutionStaging::NeedData(execution) => {
                            assert!(need_data);
                            assert_eq!(execution.dae_params.len(), 1);
                            let dae = &execution.dae_params[0];
                            let template = unsafe {
                                crate::conversion::param_convert::buffered_dae_template(
                                    Some(super::super::exec_common::parameter_name(0)),
                                    &dae.binding,
                                    dae.udt_names.as_deref(),
                                    dae.long_as_max,
                                )
                            }
                            .unwrap();
                            assert_eq!(rpc_parameter_declaration(&template).unwrap(), declaration);
                            (execution.prepared, execution.orphaned)
                        }
                        ExecutionStaging::Batch(_) => panic!("expected scalar staging"),
                    };
                    assert_eq!(prepared.stmt.id(), None);
                    assert_eq!(orphaned, Some(id));
                    prepared.stmt =
                        PreparedStatement::materialized_for_test(prepared.stmt.sql(), id);
                    let mut state = stmt.inner.lock().unwrap();
                    state.prepared = Some(prepared);
                    state.pending_unprepare = None;
                    state.clear_state(STMT_STATE_EXEC_STARTED);
                    assert_eq!(indicator, SQL_NULL_DATA);
                    assert_eq!(octet_length, length);
                }
            }
        }
    }

    /// msodbcsql keeps a prepared vector declaration when only `ColumnSize` or
    /// `DecimalDigits` changes; this driver re-prepares, as for every other
    /// type (parity registry entry 53).
    #[test]
    fn a_vector_column_size_or_scale_rebind_invalidates_a_materialized_plan() {
        use crate::api::odbc_types::{SQL_C_SS_VECTOR, SQL_SS_VECTOR, SqlSsVectorLayout};
        use crate::conversion::vector::buffer_size;
        for (column_size, decimal_digits, invalidated) in [
            (buffer_size(3), 0, false),
            (buffer_size(4), 0, true),
            (buffer_size(3), 1, true),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                .publish_vector_version(2);
            let mut values = [1.0f32; 4];
            let mut header = SqlSsVectorLayout {
                dimensions: 3,
                base_type: 0,
                data: values.as_mut_ptr(),
            };
            let mut indicator = buffer_size(3) as SqlLen;
            let mut bind = |column_size: usize, decimal_digits: SqlSmallInt, header: SqlPointer| {
                assert_eq!(
                    unsafe {
                        sql_bind_parameter(
                            h.stmt,
                            1,
                            SQL_PARAM_INPUT,
                            SQL_C_SS_VECTOR,
                            SQL_SS_VECTOR,
                            column_size as SqlULen,
                            decimal_digits,
                            header,
                            buffer_size(3) as SqlLen,
                            &raw mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
            };
            let header_ptr: SqlPointer = (&raw mut header).cast();
            bind(buffer_size(3), 0, header_ptr);
            materialize_test_plan(h.stmt, StatementId::from_raw_for_test(42));
            bind(column_size, decimal_digits, header_ptr);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let id = stmt
                .inner
                .lock()
                .unwrap()
                .prepared
                .as_ref()
                .unwrap()
                .stmt
                .id();
            assert_eq!(
                id.is_none(),
                invalidated,
                "ColumnSize {column_size}, DecimalDigits {decimal_digits}"
            );
        }
    }

    #[test]
    fn changed_ipd_invalidates_materialized_plan() {
        use crate::api::odbc_types::{SQL_DESC_CONCISE_TYPE, SQL_SMALLINT};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);

        set_cached_desc_field(h.ipd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_SMALLINT));
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner
                .lock()
                .unwrap()
                .prepared
                .as_ref()
                .unwrap()
                .stmt
                .id(),
            None,
            "IPD mutation must invalidate before SQLExecute"
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
    }

    fn edit_ipd_record(
        raw: SqlHandle,
        record_number: SqlSmallInt,
        value: SqlPointer,
        indicator: *mut SqlLen,
    ) {
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescRec(
                    raw,
                    record_number,
                    crate::api::odbc_types::SQL_SMALLINT,
                    0,
                    2,
                    5,
                    0,
                    value,
                    indicator,
                    indicator,
                )
            },
            SQL_SUCCESS
        );
    }

    fn staged_plan(staging: ExecutionStaging) -> (PreparedPlan, Option<StatementId>) {
        match staging {
            ExecutionStaging::Ready(execution) => (execution.prepared, execution.orphaned),
            ExecutionStaging::Batch(execution) => (execution.prepared, execution.orphaned),
            ExecutionStaging::NeedData(_) => {
                panic!("materialized buffers must not enter Need Data")
            }
        }
    }

    #[test]
    fn ipd_edit_after_snapshot_survives_plan_restoration() {
        for array_size in [1, 2] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut values = [7i32, 8];
            let mut indicators = [4isize; 2];
            bind_cached_test_value(h.stmt, &mut values[0]);
            set_array_size(h.apd(), array_size);
            let old_id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, old_id);

            let ipd = h.ipd().addr();
            let value = values.as_mut_ptr().addr();
            let indicator = indicators.as_mut_ptr().addr();
            AFTER_PARAMETER_SNAPSHOT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    std::thread::spawn(move || {
                        edit_ipd_record(
                            ipd as SqlHandle,
                            1,
                            value as SqlPointer,
                            indicator as *mut SqlLen,
                        );
                    })
                    .join()
                    .unwrap();
                }));
            });
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let (staging, _) = stage_execution(stmt).unwrap();
            let (mut plan, orphaned) = staged_plan(staging);
            assert_eq!(plan.stmt.id(), None);
            assert_eq!(orphaned, Some(old_id));

            // The old snapshot can materialize a new server handle after the edit.
            let current_id = StatementId::from_raw_for_test(43);
            plan.stmt = PreparedStatement::materialized_for_test(plan.stmt.sql(), current_id);
            {
                let mut state = stmt.inner.lock().unwrap();
                state.prepared = Some(plan);
                state.pending_unprepare = None;
                state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                (None, Some(current_id)),
                "array size {array_size}: a stale snapshot must not repopulate the cache"
            );
        }
    }

    #[test]
    fn ipd_edit_while_plan_is_staged_survives_restoration() {
        for array_size in [1, 2] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut values = [7i32, 8];
            let mut indicators = [4isize; 2];
            bind_cached_test_value(h.stmt, &mut values[0]);
            set_array_size(h.apd(), array_size);
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);

            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let (staging, _) = stage_execution(stmt).unwrap();
            assert!(stmt.inner.lock().unwrap().prepared.is_none());
            edit_ipd_record(
                h.ipd(),
                1,
                values.as_mut_ptr().cast(),
                indicators.as_mut_ptr(),
            );
            // A later edit outside this SQL's markers must not hide ordinal 1.
            edit_ipd_record(
                h.ipd(),
                2,
                values.as_mut_ptr().cast(),
                indicators.as_mut_ptr(),
            );
            let (plan, orphaned) = staged_plan(staging);
            {
                let mut state = stmt.inner.lock().unwrap();
                state.prepared = Some(plan);
                state.pending_unprepare = orphaned;
                state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                (None, Some(id)),
                "array size {array_size}: restoring a staged plan must preserve invalidation"
            );
        }
    }

    #[test]
    fn exported_execute_preserves_concurrent_ipd_invalidation_on_success_and_failure() {
        use crate::api::odbc_types::{SQL_DECIMAL, SQL_SMALLINT};
        use mssql_tds::test_client_support::{
            done_proc_in_batch_more, done_proc_no_more, tds_client_from_tokens,
        };

        for array_size in [1, 2] {
            for connected in [false, true] {
                for (ordinal, sql_type, scale, changed) in [
                    (1, SQL_SMALLINT, 0, true),
                    (1, SQL_INTEGER, 0, false),
                    (2, SQL_SMALLINT, 0, false),
                    (1, SQL_DECIMAL, 3, true),
                ] {
                    let h = TestHandles::with_env_dbc_stmt();
                    h.mark_dbc_connected();
                    let mut values = [7i32, 8];
                    let mut text_values = [b'7', 0, b'8', 0];
                    if scale == 3 {
                        assert_eq!(
                            unsafe {
                                sql_bind_parameter(
                                    h.stmt,
                                    1,
                                    SQL_PARAM_INPUT,
                                    SQL_C_CHAR,
                                    SQL_INTEGER,
                                    10,
                                    0,
                                    text_values.as_mut_ptr().cast(),
                                    2,
                                    std::ptr::null_mut(),
                                )
                            },
                            SQL_SUCCESS
                        );
                    } else {
                        bind_cached_test_value(h.stmt, &mut values[0]);
                    }
                    set_array_size(h.apd(), array_size);
                    let tokens = if array_size == 1 {
                        vec![done_proc_no_more()]
                    } else {
                        vec![done_proc_in_batch_more(), done_proc_no_more()]
                    };
                    let mut client = tds_client_from_tokens(tokens);
                    let id = client.register_prepared_handle_for_test(42);
                    materialize_test_plan(h.stmt, id);
                    let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                    if connected {
                        stmt.parent_dbc()
                            .inner
                            .lock()
                            .unwrap()
                            .wire
                            .put_client_for_test(client);
                    }

                    let ipd = h.ipd().addr();
                    AFTER_EXECUTION_STAGING.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move || {
                            std::thread::spawn(move || {
                                let rc = unsafe {
                                    crate::api::SQLSetDescRec(
                                        ipd as SqlHandle,
                                        ordinal,
                                        sql_type,
                                        0,
                                        4,
                                        2,
                                        scale,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                    )
                                };
                                assert_eq!(rc, if scale == 3 { SQL_ERROR } else { SQL_SUCCESS });
                            })
                            .join()
                            .unwrap();
                        }));
                    });
                    assert_eq!(
                        unsafe { crate::api::SQLExecute(h.stmt) },
                        if connected { SQL_SUCCESS } else { SQL_ERROR },
                        "{:?}",
                        stmt.inner.lock().unwrap().diag_records
                    );
                    assert_eq!(
                        stage_and_restore_plan(h.stmt),
                        if changed {
                            (None, Some(id))
                        } else {
                            (Some(id), None)
                        },
                        "array={array_size}, connected={connected}, ordinal={ordinal}, type={sql_type}, scale={scale}"
                    );
                }
            }
        }
    }

    #[test]
    fn pointer_only_rebind_reuses_materialized_plan() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        let mut replacement = 9;
        bind_cached_test_value(h.stmt, &mut replacement);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
    }

    #[test]
    fn apd_length_edit_reuses_materialized_plan() {
        use crate::api::odbc_types::SQL_DESC_OCTET_LENGTH;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        set_cached_desc_field(h.apd(), SQL_DESC_OCTET_LENGTH, 8);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
    }

    fn escape_translations() -> usize {
        ESCAPE_TRANSLATIONS.with(std::cell::Cell::get)
    }

    #[test]
    fn escape_sql_reexecute_reuses_translation_and_plan() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        prepare_text(h.stmt, "{call p(?)}");
        let prepared_sql = plan_sql(h.stmt);
        let mut value = 7;
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut value);
        let before = escape_translations();
        assert_eq!(stage_and_restore_plan(h.stmt), (None, None));
        let id = StatementId::from_raw_for_test(42);
        materialize_current_plan(h.stmt, id);
        for _ in 0..2 {
            assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        }
        assert_eq!(escape_translations() - before, 1);
        assert_eq!(plan_sql(h.stmt), prepared_sql);
    }

    #[test]
    fn escape_sql_retranslates_when_output_bindings_change() {
        use crate::api::odbc_types::SQL_PARAM_INPUT_OUTPUT;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        prepare_text(h.stmt, "{call p(?)}");
        let (mut first, mut second) = (7, 8);
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut first);
        let before = escape_translations();
        stage_and_restore_plan(h.stmt);
        let id = StatementId::from_raw_for_test(42);
        materialize_current_plan(h.stmt, id);

        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT_OUTPUT, &mut first);
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
        assert!(plan_sql(h.stmt).contains("@P1 OUTPUT"));
        assert_eq!(escape_translations() - before, 2);

        // A binding beyond the call's markers changes the key, not the text.
        let id = StatementId::from_raw_for_test(43);
        materialize_current_plan(h.stmt, id);
        bind_int_param(h.stmt, 2, SQL_PARAM_INPUT, &mut second);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(escape_translations() - before, 3);

        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut first);
        stage_and_restore_plan(h.stmt);
        assert!(!plan_sql(h.stmt).contains("OUTPUT"));
        assert_eq!(escape_translations() - before, 4);
    }

    /// The key belongs to the plan's text: a new prepare must translate again
    /// even when every key input is unchanged.
    #[test]
    fn reprepare_does_not_reuse_the_previous_translation() {
        use crate::api::odbc_types::SQL_PARAM_INPUT_OUTPUT;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        prepare_text(h.stmt, "{call p(?)}");
        let mut value = 7;
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT_OUTPUT, &mut value);
        stage_and_restore_plan(h.stmt);
        prepare_text(h.stmt, "{call q(?)}");
        stage_and_restore_plan(h.stmt);
        let sql = plan_sql(h.stmt);
        assert!(sql.contains("EXEC q @P1 OUTPUT"), "{sql}");
    }

    /// A cache-key test, not a parity contract: msodbcsql ignores a NOSCAN
    /// change made after SQLPrepare (AB#52256).
    #[test]
    fn escape_translation_is_keyed_on_noscan() {
        use crate::api::odbc_types::{SQL_NOSCAN_OFF, SQL_NOSCAN_ON};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        prepare_text(h.stmt, "{call p(?)}");
        let mut value = -7;
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut value);
        let before = escape_translations();

        stage_and_restore_plan(h.stmt);
        let translated = plan_sql(h.stmt);
        assert!(!translated.contains('{'), "{translated}");
        // No binding changes: only the new text can drop the server plan.
        let id = StatementId::from_raw_for_test(42);
        materialize_current_plan(h.stmt, id);
        set_noscan(h.stmt, SQL_NOSCAN_ON);
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
        assert_eq!(plan_sql(h.stmt), "{call p(@P1)}");
        set_noscan(h.stmt, SQL_NOSCAN_OFF);
        stage_and_restore_plan(h.stmt);
        assert_eq!(plan_sql(h.stmt), translated);
        assert_eq!(escape_translations() - before, 3);
    }

    #[test]
    fn rejected_return_binding_keeps_the_plan_and_its_translation() {
        use crate::api::odbc_types::{SQL_NOSCAN_OFF, SQL_NOSCAN_ON};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        set_noscan(h.stmt, SQL_NOSCAN_ON);
        prepare_text(h.stmt, "{?=call p(?)}");
        let (mut status, mut input) = (0, 7);
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut status);
        bind_int_param(h.stmt, 2, SQL_PARAM_INPUT, &mut input);
        stage_and_restore_plan(h.stmt);
        let id = StatementId::from_raw_for_test(42);
        materialize_current_plan(h.stmt, id);
        let noscan_sql = plan_sql(h.stmt);
        let before = escape_translations();

        // Scanning turns the text into a return-status call whose status is bound as input.
        set_noscan(h.stmt, SQL_NOSCAN_OFF);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(matches!(stage_execution(stmt), Err(SQL_ERROR)));
        {
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY105);
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
            assert_eq!(state.prepared.as_ref().unwrap().stmt.id(), Some(id));
            assert_eq!(state.prepared.as_ref().unwrap().stmt.sql(), noscan_sql);
        }
        set_noscan(h.stmt, SQL_NOSCAN_ON);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(escape_translations() - before, 1);
    }

    /// The staged statement's route, its argument names, and whether the
    /// status binding is answered from RETURNSTATUS.
    fn staged_route(raw: SqlHandle) -> (Option<String>, Vec<String>, bool) {
        let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
        let (staging, _) = stage_execution(stmt).unwrap_or_else(|rc| {
            panic!(
                "staging returned {rc}: {:?}",
                stmt.inner.lock().unwrap().diag_records
            )
        });
        let ExecutionStaging::Ready(execution) = staging else {
            panic!("expected scalar staging");
        };
        let names = execution
            .named_params
            .iter()
            .map(|param| param.name_for_test().unwrap_or_default())
            .collect();
        let procedure = execution.prepared.stmt.procedure_name().map(str::to_owned);
        let mut state = stmt.inner.lock().unwrap();
        let returns_status = state.call_returns_status;
        state.prepared = Some(execution.prepared);
        state.pending_unprepare = execution.orphaned;
        state.clear_state(STMT_STATE_EXEC_STARTED);
        (procedure, names, returns_status)
    }

    /// A canonical call of plain markers prepares as an RPC (`sp_prepexecrpc`),
    /// msodbcsql's route for a prepared `{call}` (`sqlccmd.cpp:1980-2010`).
    /// The `{? = call}` status binding is not an argument: RETURNSTATUS answers
    /// it, and the arguments keep their ODBC ordinals as names so their
    /// returned outputs find their bindings.
    #[test]
    fn eligible_call_prepares_as_a_procedure_rpc() {
        use crate::api::odbc_types::SQL_PARAM_OUTPUT;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let (mut a, mut b) = (1, 2);
        prepare_text(h.stmt, "{call dbo.p(?, ?)}");
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut a);
        bind_int_param(h.stmt, 2, SQL_PARAM_OUTPUT, &mut b);
        assert_eq!(
            staged_route(h.stmt),
            (
                Some("dbo.p".to_string()),
                vec!["@P1".to_string(), "@P2".to_string()],
                false
            )
        );

        prepare_text(h.stmt, "{? = call p(?)}");
        bind_int_param(h.stmt, 1, SQL_PARAM_OUTPUT, &mut a);
        bind_int_param(h.stmt, 2, SQL_PARAM_INPUT, &mut b);
        assert_eq!(
            staged_route(h.stmt),
            (Some("p".to_string()), vec!["@P2".to_string()], true)
        );
    }

    /// Shapes that cannot travel as procedure arguments keep the EXEC text
    /// through `sp_prepexec`, with every binding named and sent.
    #[test]
    fn other_statements_keep_the_exec_text_route() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 1;
        for sql in [
            "{call p(@a = ?)}",
            "{call p(?, 1)}",
            "{call p(?, DEFAULT)}",
            "{call p;2(?)}",
            "{call p(?)}; SELECT 1",
            "SELECT ?",
        ] {
            prepare_text(h.stmt, sql);
            bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut value);
            let (procedure, names, returns_status) = staged_route(h.stmt);
            assert_eq!(procedure, None, "{sql}");
            assert_eq!(names, vec!["@P1".to_string()], "{sql}");
            assert!(!returns_status, "{sql}");
        }
    }

    #[test]
    fn procedure_calls_are_limited_like_msodbcsql() {
        assert!(procedure_call_eligible("p", PROCEDURE_CALL_MAX_MARKERS));
        assert!(!procedure_call_eligible(
            "p",
            PROCEDURE_CALL_MAX_MARKERS + 1
        ));
        assert!(procedure_call_eligible(&"p".repeat(4000), 0));
        assert!(!procedure_call_eligible(&"p".repeat(4001), 0));
        assert!(!procedure_call_eligible("", 0));
        assert!(!procedure_call_eligible("p;2", 0));
    }

    /// Data-at-execution streams, which only the EXEC text route does, so a
    /// DAE binding moves the plan there, orphaning the procedure handle, and a
    /// later materialized binding moves it back. Arrays run the EXEC text too.
    #[test]
    fn dae_and_arrays_move_a_procedure_plan_to_the_exec_text() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        prepare_text(h.stmt, "{call p(?)}");
        let mut values = [7, 8];
        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut values[0]);
        assert_eq!(staged_route(h.stmt).0.as_deref(), Some("p"));
        let id = StatementId::from_raw_for_test(42);
        materialize_current_plan(h.stmt, id);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));

        let mut indicator: SqlLen = SQL_DATA_AT_EXEC;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    SQL_VARCHAR,
                    10,
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let (staging, _) = stage_execution(stmt).unwrap_or_else(|rc| {
            panic!(
                "DAE staging {rc}: {:?}",
                stmt.inner.lock().unwrap().diag_records
            )
        });
        let ExecutionStaging::NeedData(execution) = staging else {
            panic!("expected NeedData staging");
        };
        assert_eq!(execution.prepared.stmt.procedure_name(), None);
        assert_eq!(
            execution.orphaned,
            Some(id),
            "the procedure handle is released"
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(execution.prepared);
            state.pending_unprepare = None;
            state.clear_state(STMT_STATE_EXEC_STARTED);
        }

        bind_int_param(h.stmt, 1, SQL_PARAM_INPUT, &mut values[0]);
        assert_eq!(staged_route(h.stmt).0.as_deref(), Some("p"));
        let id = StatementId::from_raw_for_test(43);
        materialize_current_plan(h.stmt, id);

        set_array_size(h.apd(), 2);
        let (staging, _) = stage_execution(stmt).expect("array staging");
        let ExecutionStaging::Batch(batch) = staging else {
            panic!("expected array staging");
        };
        assert_eq!(batch.prepared.stmt.procedure_name(), None);
        assert_eq!(batch.orphaned, Some(id));
    }

    fn bind_null_cached_value(
        raw: SqlHandle,
        sql_type: crate::api::odbc_types::SqlSmallInt,
        size: SqlULen,
        scale: crate::api::odbc_types::SqlSmallInt,
        direction: crate::api::odbc_types::SqlSmallInt,
        indicator: &mut SqlLen,
    ) {
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    raw,
                    1,
                    direction,
                    crate::api::odbc_types::SQL_C_DEFAULT,
                    sql_type,
                    size,
                    scale,
                    std::ptr::null_mut(),
                    0,
                    indicator,
                )
            },
            SQL_SUCCESS
        );
    }

    #[test]
    fn rebind_invalidates_only_changed_sql_definitions() {
        use crate::api::odbc_types::{
            SQL_BINARY, SQL_CHAR, SQL_DECIMAL, SQL_GUID, SQL_NULL_DATA, SQL_NUMERIC,
            SQL_PARAM_INPUT_OUTPUT, SQL_SMALLINT, SQL_SS_TIME2, SQL_SS_TIMESTAMPOFFSET,
            SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP, SQL_VARBINARY, SQL_WCHAR, SQL_WVARCHAR,
        };

        let cases = [
            (
                SQL_INTEGER,
                SQL_SMALLINT,
                10,
                5,
                0,
                0,
                SQL_PARAM_INPUT,
                true,
            ),
            (
                SQL_INTEGER,
                SQL_INTEGER,
                10,
                8,
                0,
                1,
                SQL_PARAM_INPUT,
                false,
            ),
            (
                SQL_INTEGER,
                SQL_INTEGER,
                10,
                10,
                0,
                0,
                SQL_PARAM_INPUT_OUTPUT,
                true,
            ),
            (SQL_CHAR, SQL_CHAR, 8, 16, 0, 0, SQL_PARAM_INPUT, true),
            (SQL_VARCHAR, SQL_VARCHAR, 8, 16, 0, 0, SQL_PARAM_INPUT, true),
            (SQL_WCHAR, SQL_WCHAR, 8, 16, 0, 0, SQL_PARAM_INPUT, true),
            (
                SQL_WVARCHAR,
                SQL_WVARCHAR,
                8,
                16,
                0,
                0,
                SQL_PARAM_INPUT,
                true,
            ),
            (SQL_BINARY, SQL_BINARY, 8, 16, 0, 0, SQL_PARAM_INPUT, true),
            (
                SQL_VARBINARY,
                SQL_VARBINARY,
                8,
                16,
                0,
                0,
                SQL_PARAM_INPUT,
                true,
            ),
            (
                SQL_DECIMAL,
                SQL_DECIMAL,
                12,
                13,
                2,
                2,
                SQL_PARAM_INPUT,
                true,
            ),
            (
                SQL_NUMERIC,
                SQL_NUMERIC,
                12,
                12,
                2,
                3,
                SQL_PARAM_INPUT,
                true,
            ),
            (
                SQL_DECIMAL,
                SQL_DECIMAL,
                12,
                12,
                2,
                2,
                SQL_PARAM_INPUT,
                false,
            ),
            (SQL_GUID, SQL_GUID, 0, 20, 0, 3, SQL_PARAM_INPUT, false),
            (
                SQL_TYPE_TIME,
                SQL_TYPE_TIME,
                16,
                16,
                2,
                3,
                SQL_PARAM_INPUT,
                false,
            ),
            (
                SQL_SS_TIME2,
                SQL_SS_TIME2,
                16,
                16,
                2,
                3,
                SQL_PARAM_INPUT,
                false,
            ),
            (
                SQL_TYPE_TIMESTAMP,
                SQL_TYPE_TIMESTAMP,
                27,
                27,
                2,
                3,
                SQL_PARAM_INPUT,
                false,
            ),
            (
                SQL_SS_TIMESTAMPOFFSET,
                SQL_SS_TIMESTAMPOFFSET,
                34,
                34,
                2,
                3,
                SQL_PARAM_INPUT,
                false,
            ),
        ];
        for (old_type, new_type, old_size, new_size, old_scale, new_scale, direction, changed) in
            cases
        {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut indicator = SQL_NULL_DATA;
            bind_null_cached_value(
                h.stmt,
                old_type,
                old_size,
                old_scale,
                SQL_PARAM_INPUT,
                &mut indicator,
            );
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);
            bind_null_cached_value(
                h.stmt,
                new_type,
                new_size,
                new_scale,
                direction,
                &mut indicator,
            );
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                ((!changed).then_some(id), changed.then_some(id)),
                "SQL type {old_type} -> {new_type}, size {old_size} -> {new_size}, scale {old_scale} -> {new_scale}, direction {direction}"
            );
        }
    }

    #[test]
    fn direct_ipd_fields_compare_sql_shape_and_ignore_noop_writes() {
        use crate::api::odbc_types::{
            SQL_DESC_LENGTH, SQL_DESC_OCTET_LENGTH, SQL_DESC_PARAMETER_TYPE, SQL_DESC_PRECISION,
            SQL_DESC_SCALE, SQL_NULL_DATA, SQL_NUMERIC, SQL_PARAM_INPUT_OUTPUT, SQL_TYPE_TIMESTAMP,
            SQL_VARBINARY, SQL_WVARCHAR,
        };

        for (sql_type, field, value, changed) in [
            (SQL_VARCHAR, SQL_DESC_LENGTH, 16, true),
            (SQL_WVARCHAR, SQL_DESC_LENGTH, 16, true),
            (SQL_VARBINARY, SQL_DESC_LENGTH, 16, true),
            (SQL_NUMERIC, SQL_DESC_PRECISION, 16, true),
            (SQL_NUMERIC, SQL_DESC_SCALE, 3, true),
            (SQL_NUMERIC, SQL_DESC_PRECISION, 12, false),
            (SQL_NUMERIC, SQL_DESC_LENGTH, 16, false),
            (SQL_VARCHAR, SQL_DESC_LENGTH, 12, false),
            (SQL_VARCHAR, SQL_DESC_PRECISION, 16, false),
            (SQL_VARCHAR, SQL_DESC_SCALE, 3, false),
            (SQL_INTEGER, SQL_DESC_PRECISION, 16, false),
            (SQL_INTEGER, SQL_DESC_OCTET_LENGTH, 8, false),
            (
                SQL_INTEGER,
                SQL_DESC_PARAMETER_TYPE,
                isize::from(SQL_PARAM_INPUT),
                false,
            ),
            (
                SQL_INTEGER,
                SQL_DESC_PARAMETER_TYPE,
                isize::from(SQL_PARAM_INPUT_OUTPUT),
                true,
            ),
            (SQL_TYPE_TIMESTAMP, SQL_DESC_SCALE, 3, false),
            (SQL_TYPE_TIMESTAMP, SQL_DESC_PRECISION, 3, false),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut indicator = SQL_NULL_DATA;
            bind_null_cached_value(h.stmt, sql_type, 12, 2, SQL_PARAM_INPUT, &mut indicator);
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);
            set_cached_desc_field(h.ipd(), field, value);
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                ((!changed).then_some(id), changed.then_some(id)),
                "SQL type {sql_type}, field {field}, value {value}"
            );
        }
    }

    #[test]
    fn edits_beyond_used_markers_reuse_but_ipd_truncation_invalidates() {
        use crate::api::odbc_types::{SQL_DESC_CONCISE_TYPE, SQL_DESC_COUNT, SQL_SMALLINT};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    2,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    10,
                    0,
                    (&raw mut value).cast(),
                    4,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescFieldW(
                    h.ipd(),
                    2,
                    SQL_DESC_CONCISE_TYPE.try_into().unwrap(),
                    isize::from(SQL_SMALLINT) as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescRec(
                    h.ipd(),
                    2,
                    SQL_INTEGER,
                    0,
                    4,
                    10,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        set_cached_desc_field(h.ipd(), SQL_DESC_COUNT, 1);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        set_cached_desc_field(h.ipd(), SQL_DESC_COUNT, 0);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.prepared.as_ref().unwrap().stmt.id(), None);
        assert_eq!(state.pending_unprepare, Some(id));
    }

    #[test]
    fn unchanged_ipd_record_reuses_and_repeated_changes_keep_original_orphan() {
        use crate::api::odbc_types::{SQL_DESC_CONCISE_TYPE, SQL_SMALLINT};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescRec(
                    h.ipd(),
                    1,
                    SQL_INTEGER,
                    0,
                    8,
                    12,
                    1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        set_cached_desc_field(h.ipd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_SMALLINT));
        set_cached_desc_field(h.ipd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_INTEGER));
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
    }

    #[test]
    fn direct_ipd_edit_invalidates_only_its_owning_statement() {
        use crate::api::odbc_types::{SQL_DESC_CONCISE_TYPE, SQL_SMALLINT};

        let mut h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let other = h.alloc_extra_stmt();
        let mut value = 7;
        let id = StatementId::from_raw_for_test(42);
        let other_id = StatementId::from_raw_for_test(43);
        for (raw, id) in [(h.stmt, id), (other, other_id)] {
            bind_cached_test_value(raw, &mut value);
            materialize_test_plan(raw, id);
        }
        let stmt = unsafe { handle_from_raw::<StmtHandle>(other) };
        set_cached_desc_field(stmt.ipd, SQL_DESC_CONCISE_TYPE, isize::from(SQL_SMALLINT));
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(stage_and_restore_plan(other), (None, Some(other_id)));
    }

    #[test]
    fn sql_definition_edits_before_materialization_need_no_orphan() {
        use crate::api::odbc_types::{SQL_DESC_CONCISE_TYPE, SQL_SMALLINT};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        set_prepared(h.stmt, "SELECT ?");
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        set_cached_desc_field(h.ipd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_SMALLINT));
        assert_eq!(stage_and_restore_plan(h.stmt), (None, None));
    }

    #[test]
    fn shared_apd_edit_reuses_each_materialized_plan() {
        use crate::api::odbc_types::{SQL_ATTR_APP_PARAM_DESC, SQL_DESC_OCTET_LENGTH};

        let mut h = TestHandles::with_env_dbc_stmt();
        let other = h.alloc_extra_stmt();
        let shared = h.alloc_explicit_desc();
        let mut value = 7;
        for raw in [h.stmt, other] {
            assert_eq!(
                unsafe { crate::api::SQLSetStmtAttrW(raw, SQL_ATTR_APP_PARAM_DESC, shared, 0) },
                SQL_SUCCESS
            );
            bind_cached_test_value(raw, &mut value);
        }
        let ids = [
            StatementId::from_raw_for_test(42),
            StatementId::from_raw_for_test(43),
        ];
        for (raw, id) in [h.stmt, other].into_iter().zip(ids) {
            materialize_test_plan(raw, id);
        }

        set_cached_desc_field(shared, SQL_DESC_OCTET_LENGTH, 8);
        for (raw, id) in [h.stmt, other].into_iter().zip(ids) {
            assert_eq!(stage_and_restore_plan(raw), (Some(id), None));
        }
    }

    #[test]
    fn unchanged_metadata_and_new_values_reuse_materialized_plan() {
        use crate::api::odbc_types::{SQL_ATTR_IMP_PARAM_DESC, SQL_DESC_DATA_PTR};
        use crate::handles::stmt::ParameterDescription;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.parameter_metadata = vec![ParameterDescription {
                data_type: SQL_INTEGER,
                parameter_size: 10,
                decimal_digits: 0,
                nullable: crate::api::odbc_types::SQL_NULLABLE,
            }];
        }
        assert_eq!(
            unsafe { crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_IMP_PARAM_DESC, h.ipd(), 0) },
            SQL_ERROR,
            "the IPD association is read-only"
        );
        assert_eq!(
            unsafe {
                crate::api::SQLDescribeParam(
                    h.stmt,
                    1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        value = 9;
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert_eq!(value, 9);

        let mut replacement = 11;
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescFieldW(
                    h.apd(),
                    1,
                    SQL_DESC_DATA_PTR.try_into().unwrap(),
                    (&raw mut replacement).cast(),
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
    }

    #[test]
    fn only_sql_definition_fields_invalidate_materialized_plans() {
        use crate::api::odbc_types::{
            SQL_C_SSHORT, SQL_DESC_CONCISE_TYPE, SQL_DESC_DATA_PTR, SQL_DESC_LENGTH,
            SQL_DESC_PARAMETER_TYPE, SQL_DESC_PRECISION, SQL_DESC_SCALE, SQL_PARAM_INPUT_OUTPUT,
        };

        for edit in 0..7 {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut value = 7;
            bind_cached_test_value(h.stmt, &mut value);
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);
            let (desc, field, scalar) = match edit {
                0 => (h.apd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_C_SSHORT)),
                1 => (h.apd(), SQL_DESC_PRECISION, 9),
                2 => (h.apd(), SQL_DESC_SCALE, 1),
                // Same numeric precision, but now explicitly chosen.
                3 => (h.apd(), SQL_DESC_PRECISION, 0),
                4 => (h.ipd(), SQL_DESC_LENGTH, 8),
                5 => (h.ipd(), SQL_DESC_SCALE, 1),
                _ => (
                    h.ipd(),
                    SQL_DESC_PARAMETER_TYPE,
                    isize::from(SQL_PARAM_INPUT_OUTPUT),
                ),
            };
            set_cached_desc_field(desc, field, scalar);
            if edit == 0 {
                // Retyping an APD unbinds its data pointer.
                assert_eq!(
                    unsafe {
                        crate::api::SQLSetDescFieldW(
                            h.apd(),
                            1,
                            SQL_DESC_DATA_PTR.try_into().unwrap(),
                            (&raw mut value).cast(),
                            0,
                        )
                    },
                    SQL_SUCCESS
                );
            }
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                if edit == 6 {
                    (None, Some(id))
                } else {
                    (Some(id), None)
                },
                "edit {edit}"
            );
        }
    }

    #[test]
    fn only_ipd_records_invalidate_materialized_plans_even_after_partial_failure() {
        use crate::api::odbc_types::{SQL_DECIMAL, SQL_DESC_PRECISION};

        for edit in 0..4 {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut value = *b"7\0";
            let mut length = 1;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        if edit == 3 { SQL_DECIMAL } else { SQL_VARCHAR },
                        8,
                        0,
                        value.as_mut_ptr().cast(),
                        2,
                        &mut length,
                    )
                },
                SQL_SUCCESS
            );
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);
            if edit == 3 {
                set_cached_desc_field(h.ipd(), SQL_DESC_PRECISION, 9);
            } else {
                let rc = unsafe {
                    crate::api::SQLSetDescRec(
                        if edit == 0 { h.apd() } else { h.ipd() },
                        1,
                        if edit == 0 { SQL_C_CHAR } else { SQL_DECIMAL },
                        0,
                        2,
                        2,
                        if edit == 2 { 3 } else { 0 },
                        value.as_mut_ptr().cast(),
                        &mut length,
                        &mut length,
                    )
                };
                assert_eq!(rc, if edit == 2 { SQL_ERROR } else { SQL_SUCCESS });
                if edit == 2 {
                    let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
                    let state = ipd.inner.lock().unwrap();
                    let record = state.record(1).unwrap();
                    assert_eq!(record.concise_type, SQL_DECIMAL);
                    assert_eq!(record.precision, 2);
                    assert_eq!(record.scale, 0, "failed scale write retains earlier edits");
                }
            }
            assert_eq!(
                stage_and_restore_plan(h.stmt),
                if edit == 0 {
                    (Some(id), None)
                } else {
                    (None, Some(id))
                },
                "edit {edit}"
            );
        }
    }

    #[test]
    fn shared_apd_rebind_reuses_other_materialized_plan() {
        use crate::api::odbc_types::{SQL_ATTR_APP_PARAM_DESC, SQL_C_SSHORT};

        let mut h = TestHandles::with_env_dbc_stmt();
        let other = h.alloc_extra_stmt();
        let shared = h.alloc_explicit_desc();
        let mut value = 7;
        for raw in [h.stmt, other] {
            assert_eq!(
                unsafe { crate::api::SQLSetStmtAttrW(raw, SQL_ATTR_APP_PARAM_DESC, shared, 0) },
                SQL_SUCCESS
            );
            bind_cached_test_value(raw, &mut value);
        }
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        let mut replacement: i16 = 9;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    other,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SSHORT,
                    SQL_INTEGER,
                    10,
                    0,
                    (&raw mut replacement).cast(),
                    2,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
    }

    #[test]
    fn apd_reassociation_and_free_reuse_sql_definition() {
        use crate::api::odbc_types::{SQL_ATTR_APP_PARAM_DESC, SQL_DESC_OCTET_LENGTH};

        for changed in [false, true] {
            for change in 0..3 {
                let mut h = TestHandles::with_env_dbc_stmt();
                h.mark_dbc_connected();
                let mut value = 7;
                bind_cached_test_value(h.stmt, &mut value);
                let original = h.alloc_explicit_desc();
                let replacement = h.alloc_explicit_desc();
                for desc in [replacement, original] {
                    assert_eq!(
                        unsafe {
                            crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_APP_PARAM_DESC, desc, 0)
                        },
                        SQL_SUCCESS
                    );
                    bind_cached_test_value(h.stmt, &mut value);
                }
                if changed {
                    set_cached_desc_field(original, SQL_DESC_OCTET_LENGTH, 8);
                }
                let id = StatementId::from_raw_for_test(42);
                materialize_test_plan(h.stmt, id);
                let rc = match change {
                    0 => unsafe {
                        crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_APP_PARAM_DESC, replacement, 0)
                    },
                    1 => unsafe {
                        crate::api::SQLSetStmtAttrW(
                            h.stmt,
                            SQL_ATTR_APP_PARAM_DESC,
                            SQL_NULL_HANDLE,
                            0,
                        )
                    },
                    _ => h.free_explicit_desc(original),
                };
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(
                    stage_and_restore_plan(h.stmt),
                    (Some(id), None),
                    "changed={changed}, change={change}"
                );
            }
        }
    }

    #[test]
    fn reset_params_invalidates_materialized_plan_before_rebinding() {
        use crate::api::odbc_types::SQL_RESET_PARAMS;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        assert_eq!(
            unsafe { crate::api::SQLFreeStmt(h.stmt, SQL_RESET_PARAMS) },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(matches!(stage_execution(stmt), Err(SQL_ERROR)));
        {
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.prepared.as_ref().unwrap().stmt.id(), None);
            assert_eq!(state.pending_unprepare, Some(id));
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_07002);
        }
        bind_cached_test_value(h.stmt, &mut value);
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
    }

    #[test]
    fn describe_refinement_invalidates_only_changed_effective_metadata() {
        use crate::handles::stmt::ParameterDescription;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut value = *b"7\0";
        let mut length = 1;
        assert_eq!(
            unsafe {
                crate::api::SQLSetDescRec(
                    h.apd(),
                    1,
                    SQL_C_CHAR,
                    0,
                    2,
                    0,
                    0,
                    value.as_mut_ptr().cast(),
                    &mut length,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        set_prepared(h.stmt, "SELECT ?");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let describe = |size| {
            stmt.inner.lock().unwrap().parameter_metadata = vec![ParameterDescription {
                data_type: SQL_VARCHAR,
                parameter_size: size,
                decimal_digits: 0,
                nullable: crate::api::odbc_types::SQL_NULLABLE,
            }];
            assert_eq!(
                unsafe {
                    crate::api::SQLDescribeParam(
                        h.stmt,
                        1,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
        };
        describe(8);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        describe(8);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        describe(16);
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
    }

    #[test]
    fn array_staging_preserves_selective_plan_invalidation() {
        use crate::api::odbc_types::{
            SQL_ATTR_PARAMSET_SIZE, SQL_DESC_CONCISE_TYPE, SQL_DESC_LENGTH, SQL_SMALLINT,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut values = [7_i32, 9];
        bind_cached_test_value(h.stmt, &mut values[0]);
        let id = StatementId::from_raw_for_test(42);
        materialize_test_plan(h.stmt, id);
        assert_eq!(
            unsafe {
                crate::api::SQLSetStmtAttrW(
                    h.stmt,
                    SQL_ATTR_PARAMSET_SIZE,
                    2_usize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        assert!(stmt.inner.lock().unwrap().bound_params.is_empty());
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        set_cached_desc_field(h.ipd(), SQL_DESC_LENGTH, 8);
        assert_eq!(stage_and_restore_plan(h.stmt), (Some(id), None));
        set_cached_desc_field(h.ipd(), SQL_DESC_CONCISE_TYPE, isize::from(SQL_SMALLINT));
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
    }

    #[test]
    fn dae_parking_preserves_selective_plan_invalidation() {
        use crate::api::odbc_types::{
            SQL_DECIMAL, SQL_DESC_LENGTH, SQL_DESC_PRECISION, SQL_NEED_DATA,
        };
        use mssql_tds::test_client_support::tds_client_from_tokens;

        for (deferred, changed) in [(false, false), (true, false), (false, true), (true, true)] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let mut token = 7_i32;
            let mut indicator = SQL_DATA_AT_EXEC;
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_CHAR,
                        if deferred { SQL_DECIMAL } else { SQL_VARCHAR },
                        8,
                        0,
                        (&raw mut token).cast(),
                        4,
                        &mut indicator,
                    )
                },
                SQL_SUCCESS
            );
            let id = StatementId::from_raw_for_test(42);
            materialize_test_plan(h.stmt, id);
            let field = if deferred {
                SQL_DESC_PRECISION
            } else {
                SQL_DESC_LENGTH
            };
            if changed {
                set_cached_desc_field(h.ipd(), field, 16);
            }
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let (ExecutionStaging::NeedData(execution), _) = stage_execution(stmt).unwrap() else {
                panic!("expected DAE staging");
            };
            let expected = ((!changed).then_some(id), changed.then_some(id));
            assert_eq!((execution.prepared.stmt.id(), execution.orphaned), expected);
            assert_eq!(
                execution.dae_params.iter().any(|param| param.is_buffered()),
                deferred
            );
            let client = WireLease::detached_for_test(tds_client_from_tokens(Vec::new()), h.stmt);
            let rc = if deferred {
                park_deferred_dae(
                    stmt,
                    client,
                    Some(execution.prepared),
                    execution.orphaned,
                    execution.dae_params,
                    execution.tvp_row_counts,
                    execution.params,
                    None,
                    0,
                    false,
                    Default::default(),
                    "test",
                )
            } else {
                park_dae_client(
                    stmt,
                    client,
                    Some(execution.prepared),
                    execution.orphaned,
                    execution.dae_params,
                    execution.tvp_row_counts,
                    false,
                    "test",
                )
            };
            assert_eq!(rc, SQL_NEED_DATA);
            {
                let mut state = stmt.inner.lock().unwrap();
                assert!(state.prepared.is_none());
                if deferred {
                    let dae = state.dae.as_mut().unwrap();
                    let plan = dae.take_prepared();
                    let orphan = dae.take_orphaned();
                    dae.restore_plan(plan, orphan);
                }
                // The same restoration used on DAE completion/cancellation.
                drop(state.take_dae());
                state.clear_state(STMT_STATE_EXEC_STARTED);
            }
            assert_eq!(stage_and_restore_plan(h.stmt), expected);
            set_cached_desc_field(h.ipd(), field, 24);
            assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(id)));
        }
    }

    #[test]
    fn streamed_cancel_rebind_and_failed_response_preserve_ownership() {
        use crate::api::odbc_types::{SQL_DESC_LENGTH, SQL_NEED_DATA, SQL_NULL_DATA};
        use crate::api::param_data::sql_param_data;
        use crate::api::put_data::sql_put_data;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut token = 7_i32;
        let mut indicator = SQL_DATA_AT_EXEC;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    SQL_VARCHAR,
                    8,
                    0,
                    (&raw mut token).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let mut client = tds_client_from_tokens(Vec::new());
        let id = client.register_prepared_handle_for_test(77);
        materialize_test_plan(h.stmt, id);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        dbc.inner.lock().unwrap().wire.put_client_for_test(client);

        for length in [16, 24, 32] {
            set_cached_desc_field(h.ipd(), SQL_DESC_LENGTH, length);
            assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_NEED_DATA);
            assert_eq!(
                unsafe { crate::api::cancel::sql_cancel(h.stmt) },
                SQL_SUCCESS
            );
            let state = stmt.inner.lock().unwrap();
            assert!(!state.needs_data());
            assert!(state.prepared.as_ref().unwrap().stmt.id().is_none());
            assert_eq!(state.pending_unprepare, Some(id));
            drop(state);
            assert_eq!(
                dbc.inner
                    .lock()
                    .unwrap()
                    .wire
                    .client()
                    .unwrap()
                    .prepared_handle_for_test(id),
                Some(77)
            );
        }

        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_NEED_DATA);
        let mut value_ptr = std::ptr::null_mut();
        assert_eq!(
            unsafe { sql_param_data(h.stmt, &mut value_ptr) },
            SQL_NEED_DATA
        );
        assert_eq!(
            unsafe { sql_put_data(h.stmt, std::ptr::null_mut(), SQL_NULL_DATA) },
            SQL_SUCCESS
        );
        // The token double returns EOF after the complete request is sent.
        assert_eq!(unsafe { sql_param_data(h.stmt, &mut value_ptr) }, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert!(!state.needs_data());
        assert!(state.pending_unprepare.is_none());
        let new_id = state.prepared.as_ref().unwrap().stmt.id().unwrap();
        assert_ne!(new_id, id);
        drop(state);
        set_cached_desc_field(h.ipd(), SQL_DESC_LENGTH, 40);
        assert_eq!(stage_and_restore_plan(h.stmt), (None, Some(new_id)));
    }

    #[test]
    fn a_re_execute_awaiting_data_hides_the_ended_batch_description() {
        use crate::api::num_result_cols::sql_num_result_cols;
        use crate::api::odbc_types::{SQL_NEED_DATA, SqlSmallInt};
        use mssql_tds::test_client_support::{int_columns, tds_client_from_tokens};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut token = 7_i32;
        let mut indicator = SQL_DATA_AT_EXEC;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    SQL_VARCHAR,
                    8,
                    0,
                    (&raw mut token).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let mut client = tds_client_from_tokens(Vec::new());
        let id = client.register_prepared_handle_for_test(77);
        materialize_test_plan(h.stmt, id);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.parent_dbc()
            .inner
            .lock()
            .unwrap()
            .wire
            .put_client_for_test(client);
        stmt.inner.lock().unwrap().ended_batch_description = Some(int_columns(3));

        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_NEED_DATA);
        let mut columns: SqlSmallInt = -1;
        assert_eq!(
            unsafe { sql_num_result_cols(h.stmt, &mut columns) },
            SQL_ERROR
        );
        assert_eq!(columns, -1);
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"HY010"
        );
    }

    #[test]
    fn streamed_udt_without_a_type_name_fails_on_execute_before_need_data() {
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        set_prepared(h.stmt, "SELECT CAST(? AS hierarchyid)");
        let mut token = 0_u8;
        let mut indicator = SQL_DATA_AT_EXEC;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_BINARY,
                    SQL_SS_UDT,
                    0,
                    0,
                    (&raw mut token).cast(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );

        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_MISSING_UDT_TYPE_NAME.state
        );
        assert!(
            state.diag_records[0]
                .message
                .ends_with(ERR_MISSING_UDT_TYPE_NAME.text)
        );
        assert!(!state.needs_data());
    }

    #[test]
    fn data_at_execution_parking_keeps_collation_seq_answerable() {
        use crate::api::get_info::sql_get_info_w;
        use crate::api::odbc_types::{SQL_COLLATION_SEQ, SQL_NEED_DATA, SqlSmallInt};
        use mssql_tds::test_client_support::tds_client_from_tokens;
        use mssql_tds::token::tokens::SqlCollation;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let mut token = 7_i32;
        let mut indicator = SQL_DATA_AT_EXEC;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    SQL_VARCHAR,
                    8,
                    0,
                    (&raw mut token).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        let mut client = tds_client_from_tokens(Vec::new());
        // Windows Latin1 (LCID 0x0409) resolves to code page 1252 -> "ISO 8859-1".
        client.set_database_collation_for_test(SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 0,
        });
        let id = client.register_prepared_handle_for_test(77);
        materialize_test_plan(h.stmt, id);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let dbc = stmt.parent_dbc();
        dbc.inner.lock().unwrap().wire.put_client_for_test(client);

        // The application path: `sql_execute` parks the client on the statement,
        // which is the only moment `claim_connection` snapshots the collation.
        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_NEED_DATA);
        {
            let state = dbc.inner.lock().unwrap();
            assert!(state.wire.client().is_none(), "client is parked for DAE");
            assert_eq!(state.last_collation_code_page, Some(1252));
        }

        let mut buf = [0u16; 64];
        let mut len: SqlSmallInt = -1;
        let rc = unsafe {
            sql_get_info_w(
                h.dbc,
                SQL_COLLATION_SEQ,
                buf.as_mut_ptr().cast(),
                (buf.len() * std::mem::size_of::<u16>()) as SqlSmallInt,
                &mut len,
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        let n = (len as usize) / 2;
        assert_eq!(String::from_utf16_lossy(&buf[..n]), "ISO 8859-1");

        // Unwind the parked sequence so the handles drop cleanly.
        assert_eq!(
            unsafe { crate::api::cancel::sql_cancel(h.stmt) },
            SQL_SUCCESS
        );
    }

    /// Panics while holding the APD lock, leaving the mutex poisoned —
    /// mirrors `bind_param.rs`'s own `poison_apd` test helper.
    fn poison_apd(apd: SqlHandle) {
        let handle = unsafe { handle_from_raw::<DescHandle>(apd) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = handle.inner.lock().unwrap();
            panic!("poison the apd lock");
        }));
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let ret = unsafe { sql_execute(SQL_NULL_HANDLE) };
        assert_eq!(ret, SQL_INVALID_HANDLE);
    }

    #[test]
    fn unbound_parameter_marker_returns_07002() {
        let h = TestHandles::with_env_dbc_stmt();
        // Prepared SQL has one marker but no parameter is bound.
        set_prepared(h.stmt, "SELECT * FROM t WHERE id = ?");
        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_07002);
        // EXEC_STARTED must not leak on this pre-I/O failure.
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    fn assert_return_status_binding_error(bind_return: bool, expected_state: [u8; 5]) {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::odbc_types::{SQL_C_SLONG, SQL_INTEGER, SQL_NTS, SQL_PARAM_INPUT};
        use crate::api::prepare::sql_prepare_w;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let sql: Vec<u16> = "{?=call #return_binding(?)}"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
            SQL_SUCCESS
        );
        let mut input = 7_i32;
        let mut input_ind = 0;
        let mut status = -1_i32;
        let mut status_ind = 0;
        for (ordinal, value, indicator) in [
            (2, &raw mut input, &raw mut input_ind),
            (1, &raw mut status, &raw mut status_ind),
        ] {
            if ordinal == 1 && !bind_return {
                continue;
            }
            assert_eq!(
                unsafe {
                    sql_bind_parameter(
                        h.stmt,
                        ordinal,
                        SQL_PARAM_INPUT,
                        SQL_C_SLONG,
                        SQL_INTEGER,
                        0,
                        0,
                        value.cast(),
                        0,
                        indicator,
                    )
                },
                SQL_SUCCESS
            );
        }
        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].sql_state, expected_state);
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        assert_eq!(status, -1);
        assert_eq!(status_ind, 0);
    }

    #[test]
    fn return_status_bound_as_input_returns_hy105() {
        assert_return_status_binding_error(true, SQLSTATE_HY105);
    }

    #[test]
    fn unbound_return_status_returns_07002() {
        assert_return_status_binding_error(false, SQLSTATE_07002);
    }

    /// A staging snapshot failure (a poisoned APD, or a poisoned ARD read for
    /// the block-cursor request) must still post an HY000 diagnostic, and post
    /// it as record 1 — not leave `SQLGetDiagRec` reporting `SQL_NO_DATA`, and
    /// not append after a stale record a previous call left behind
    /// (`free_errors` must run first).
    #[test]
    fn snapshot_failure_posts_hy000_as_the_first_diagnostic_record() {
        for poison_ard in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            set_prepared(h.stmt, "SELECT 1");
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner
                .lock()
                .unwrap()
                .diag_records
                .push(crate::error::DiagRecord::new(SQLSTATE_07002, 0, "stale"));
            poison_apd(if poison_ard { h.ard() } else { h.apd() });

            let ret = unsafe { sql_execute(h.stmt) };
            assert_eq!(ret, SQL_ERROR);

            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records.len(), 1, "stale record must be cleared");
            assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
            assert!(state.diag_records[0].message.contains(if poison_ard {
                "Internal error reading the row descriptor"
            } else {
                "Internal error reading parameter bindings"
            }));
            assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        }
    }

    #[test]
    fn prepared_execution_keeps_dml_counts_before_the_first_rowset() {
        use crate::api::bind_param::sql_bind_parameter;
        use crate::api::more_results::sql_more_results;
        use crate::api::odbc_types::{
            SQL_C_CHAR, SQL_DATA_AT_EXEC, SQL_INTEGER, SQL_NEED_DATA, SQL_NO_DATA, SQL_PARAM_INPUT,
            SQL_VARCHAR,
        };
        use crate::api::param_data::sql_param_data;
        use crate::api::put_data::sql_put_data;
        use mssql_tds::test_client_support::{
            col_metadata, done_more_with_count, done_no_more, int_columns, tds_client_from_tokens,
        };

        for dae_sql_type in [None, Some(SQL_VARCHAR), Some(SQL_INTEGER)] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            set_prepared(
                h.stmt,
                if dae_sql_type.is_some() {
                    "UPDATE t SET v=?; UPDATE t SET v=2; SELECT v FROM t"
                } else {
                    "UPDATE t SET v=1; UPDATE t SET v=2; SELECT v FROM t"
                },
            );
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![
                    done_more_with_count(2),
                    done_more_with_count(1),
                    col_metadata(int_columns(1)),
                    done_no_more(),
                ]));

            let mut input = b'1';
            let mut indicator = SQL_DATA_AT_EXEC;
            if let Some(sql_type) = dae_sql_type {
                assert_eq!(
                    unsafe {
                        sql_bind_parameter(
                            h.stmt,
                            1,
                            SQL_PARAM_INPUT,
                            SQL_C_CHAR,
                            sql_type,
                            10,
                            0,
                            (&raw mut input).cast(),
                            1,
                            &raw mut indicator,
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_NEED_DATA);
                let mut token = std::ptr::null_mut();
                assert_eq!(
                    unsafe { sql_param_data(h.stmt, &raw mut token) },
                    SQL_NEED_DATA
                );
                assert_eq!(token, (&raw mut input).cast());
                assert_eq!(unsafe { sql_put_data(h.stmt, token, 1) }, SQL_SUCCESS);
                assert_eq!(
                    unsafe { sql_param_data(h.stmt, &raw mut token) },
                    SQL_SUCCESS
                );
            } else {
                assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_SUCCESS);
            }
            for (index, expected_count) in [2, 1].into_iter().enumerate() {
                if index != 0 {
                    assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
                }
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.row_count, expected_count);
                assert!(state.column_metadata.is_empty());
                assert!(state.has_state(STMT_STATE_CURSOR_OPEN));
            }
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_SUCCESS);
            assert_eq!(stmt.inner.lock().unwrap().column_metadata.len(), 1);
            assert_eq!(stmt.inner.lock().unwrap().row_count, -1);
            assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        }
    }

    /// A prepared execute defers its outputs to the terminal `SQLMoreResults`
    /// only when a rowset above one row (`SQL_ATTR_ROW_ARRAY_SIZE` or
    /// `SQL_ROWSET_SIZE`) was set before both `SQLPrepare` and `SQLExecute`
    /// (msodbcsql 18.07.0001). The execute's half is the value staged with it:
    /// a setter on another thread while the execute runs does not change it.
    #[test]
    fn block_cursor_request_is_snapshotted_at_staging() {
        use crate::api::odbc_types::{SQL_ATTR_ROW_ARRAY_SIZE, SQL_ROWSET_SIZE, SqlInteger};
        use crate::api::prepare::sql_prepare_w;
        use crate::api::set_stmt_attr::sql_set_stmt_attr_w;
        use mssql_tds::test_client_support::{
            col_metadata, done_no_more, int_columns, tds_client_from_tokens,
        };

        let set = |stmt: SqlHandle, attribute: SqlInteger, value: usize| {
            assert_eq!(
                unsafe { sql_set_stmt_attr_w(stmt, attribute, value as SqlPointer, 0) },
                SQL_SUCCESS
            );
        };
        for (attribute, at_prepare, at_execute, concurrent, deferred) in [
            (SQL_ATTR_ROW_ARRAY_SIZE, 2, 2, Some(1), true),
            (SQL_ATTR_ROW_ARRAY_SIZE, 2, 1, Some(2), false),
            (SQL_ATTR_ROW_ARRAY_SIZE, 1, 2, None, false),
            (SQL_ROWSET_SIZE, 2, 2, Some(1), true),
            (SQL_ROWSET_SIZE, 1, 2, None, false),
            (SQL_ROWSET_SIZE, 2, 1, None, false),
        ] {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            set(h.stmt, attribute, at_prepare);
            let sql: Vec<u16> = "SELECT 1 WHERE 1 = 0".encode_utf16().collect();
            assert_eq!(
                unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), sql.len() as SqlInteger) },
                SQL_SUCCESS
            );
            set(h.stmt, attribute, at_execute);
            let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(vec![
                    col_metadata(int_columns(1)),
                    done_no_more(),
                ]));
            if let Some(concurrent) = concurrent {
                let raw = h.stmt.addr();
                AFTER_EXECUTION_STAGING.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        std::thread::spawn(move || set(raw as SqlHandle, attribute, concurrent))
                            .join()
                            .unwrap();
                    }));
                });
            }
            assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_SUCCESS);
            assert!(AFTER_EXECUTION_STAGING.with(|hook| hook.borrow().is_none()));
            assert_eq!(
                stmt.inner.lock().unwrap().outputs_await_more_results,
                deferred,
                "attribute={attribute}, prepare={at_prepare}, execute={at_execute}, concurrent={concurrent:?}"
            );
        }
    }

    #[test]
    fn prepared_but_disconnected_returns_error() {
        let h = TestHandles::with_env_dbc_stmt();
        // No parameter markers, so gathering succeeds and we reach the
        // connection claim, which fails because the DBC is not connected.
        set_prepared(h.stmt, "SELECT 1");
        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_CONNECTION_DOES_NOT_EXIST.state
        );
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    #[test]
    fn open_cursor_returns_invalid_cursor_state() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().set_state(STMT_STATE_CURSOR_OPEN);
        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_INVALID_CURSOR_STATE.state
        );
        // The pre-I/O guard must not set EXEC_STARTED.
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    #[test]
    fn execute_while_awaiting_data_returns_function_sequence_error() {
        // In the Need Data state the spec requires HY010, not the 24000 that a
        // merely-busy statement gets.
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            // Exactly what `park_dae_client` leaves behind: the prepared plan
            // moves into `DaeState`, so the statement is Need Data *and*
            // `prepared == None`.
            let mut state = stmt.inner.lock().unwrap();
            state.set_state(STMT_STATE_EXEC_STARTED);
            state.dae = Some(crate::handles::stmt::DaeState::for_test(Vec::new(), None));
            assert!(state.prepared.is_none());
        }
        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, ERR_FUNCTION_SEQUENCE.state);
    }

    #[test]
    fn data_at_exec_disconnected_returns_connection_error() {
        // A DAE parameter is now supported: staging succeeds (produces
        // NeedData staging), connection is claimed, but the DBC is
        // disconnected so claim_connection fails with 08003.
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT ?");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        let mut ind: SqlLen = SQL_DATA_AT_EXEC;
        let bind_ret = unsafe {
            sql_bind_parameter(
                h.stmt,
                1,
                SQL_PARAM_INPUT,
                SQL_C_CHAR,
                SQL_VARCHAR,
                0,
                0,
                std::ptr::null_mut(),
                0,
                &mut ind,
            )
        };
        assert_eq!(bind_ret, SQL_SUCCESS);

        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);
        let state = stmt.inner.lock().unwrap();
        // Connection is not connected → 08003, not HYC00.
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_CONNECTION_DOES_NOT_EXIST.state
        );
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        // The prepared plan must be restored so SQLExecute remains retryable.
        assert!(state.prepared.is_some());
    }

    #[test]
    fn stage_execution_moves_prepared_out_and_threads_orphaned_handle() {
        // A handle orphaned by a prior rebind / re-prepare lives in
        // `pending_unprepare`. Staging must move the prepared statement out and
        // hand the orphan to `orphaned` for a piggyback drop, consuming it so it
        // can't be released twice.
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let orphan = StatementId::from_raw_for_test(42);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().pending_unprepare = Some(orphan);

        let (staging, _) = stage_execution(stmt).expect("staging should succeed");
        let (exec_prepared_sql, exec_orphaned) = match staging {
            ExecutionStaging::Ready(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
            ExecutionStaging::NeedData(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
            ExecutionStaging::Batch(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
        };
        assert_eq!(exec_orphaned, Some(orphan));
        assert_eq!(exec_prepared_sql, "SELECT 1");

        let state = stmt.inner.lock().unwrap();
        assert!(state.prepared.is_none(), "prepared moved out of state");
        assert!(state.pending_unprepare.is_none(), "orphan consumed");
        assert!(state.has_state(STMT_STATE_EXEC_STARTED));
    }

    #[test]
    fn stage_execution_without_pending_has_no_orphaned_handle() {
        // Nothing pending: staging threads no orphan, so the execute won't
        // piggyback a drop.
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        let (staging, _) = stage_execution(stmt).expect("staging should succeed");
        let (exec_prepared_sql, exec_orphaned) = match staging {
            ExecutionStaging::Ready(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
            ExecutionStaging::NeedData(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
            ExecutionStaging::Batch(e) => (e.prepared.stmt.sql().to_string(), e.orphaned),
        };
        assert_eq!(exec_orphaned, None);
        assert_eq!(exec_prepared_sql, "SELECT 1");
        assert!(stmt.inner.lock().unwrap().prepared.is_none());
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` (`StmtState::query_timeout`) must be captured
    /// during staging so the execute call can bound the wait for a response —
    /// see mssql-rs#439: a statement blocked server-side has no client-side
    /// escape hatch when the timeout is silently dropped on the floor.
    #[test]
    fn stage_execution_captures_configured_query_timeout() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().query_timeout = 42;

        let (staging, _) = stage_execution(stmt).expect("staging should succeed");
        let query_timeout = match staging {
            ExecutionStaging::Ready(e) => e.query_timeout,
            ExecutionStaging::NeedData(e) => e.query_timeout,
            ExecutionStaging::Batch(e) => e.query_timeout,
        };
        assert_eq!(query_timeout, 42);
    }

    /// The ODBC default (`0`, "no timeout") must still stage as `0`, which
    /// `ExecuteOptions::timeout_secs` treats as unlimited — the common case
    /// must stay behaviorally unchanged by wiring the timeout through.
    #[test]
    fn stage_execution_default_query_timeout_is_zero() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        let (staging, _) = stage_execution(stmt).expect("staging should succeed");
        let query_timeout = match staging {
            ExecutionStaging::Ready(e) => e.query_timeout,
            ExecutionStaging::NeedData(e) => e.query_timeout,
            ExecutionStaging::Batch(e) => e.query_timeout,
        };
        assert_eq!(query_timeout, 0);
    }

    #[test]
    fn stage_parameter_array_preserves_original_indices_and_ignore_rows() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut values = [10i32, 20, 30];
        let mut indicators = [size_of::<i32>() as SqlLen; 3];
        let mut operations = [SQL_PARAM_PROCEED, SQL_PARAM_IGNORE, SQL_PARAM_PROCEED];
        let mut statuses = [99 as SqlUSmallInt; 3];
        let mut processed: SqlULen = 99;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    values.as_mut_ptr().cast(),
                    size_of::<i32>() as SqlLen,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(h.stmt, SQL_ATTR_PARAM_BIND_TYPE, SQL_BIND_BY_COLUMN);
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_OPERATION_PTR,
            operations.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut processed) as SqlULen,
        );
        set_array_size(h.apd(), 3);

        let (ExecutionStaging::Batch(batch), _) =
            stage_execution(stmt).expect("array staging should succeed")
        else {
            panic!("expected array staging");
        };
        assert_eq!(batch.active_rows, vec![0, 2]);
        assert_eq!(statuses, [SQL_PARAM_UNUSED; 3]);
        assert_eq!(processed, 0);

        let rows = PreparedRows {
            bound_params: &batch.bound_params,
            active_rows: batch.active_rows.iter(),
            marker_count: batch.marker_count,
            bind_offset: batch.bind_offset,
            param_bind_type: batch.param_bind_type,
            failures: Vec::new(),
            truncated_rows: Vec::new(),
        }
        .collect::<Result<Vec<_>, _>>()
        .expect("validated parameter rows should build again");
        assert_eq!(
            rows.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            vec![0, 2]
        );
    }

    /// Every parameter-array control set only through its APD/IPD descriptor
    /// field must reach staging.
    #[test]
    fn descriptor_spellings_drive_parameter_array_staging() {
        #[repr(C)]
        struct Row {
            value: i32,
            indicator: SqlLen,
        }
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        // Row 0 is slack the offset skips over; rows 1..=3 are the batch.
        let mut rows = [10, 20, 30, 40].map(|value| Row {
            value,
            indicator: size_of::<i32>() as SqlLen,
        });
        let mut offset: SqlLen = size_of::<Row>() as SqlLen;
        let mut operations = [SQL_PARAM_PROCEED, SQL_PARAM_IGNORE, SQL_PARAM_PROCEED];
        let mut statuses = [99 as SqlUSmallInt; 3];
        let mut processed: SqlULen = 99;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    (&raw mut rows[0].value).cast(),
                    size_of::<i32>() as SqlLen,
                    &raw mut rows[0].indicator,
                )
            },
            SQL_SUCCESS
        );
        let set_field = |desc: SqlHandle, field: SqlUSmallInt, value: SqlPointer| {
            assert_eq!(
                unsafe {
                    crate::api::set_desc_field::sql_set_desc_field_w(
                        desc,
                        0,
                        field as SqlSmallInt,
                        value,
                        0,
                    )
                },
                SQL_SUCCESS,
                "set descriptor field {field}"
            );
        };
        set_field(h.apd(), SQL_DESC_ARRAY_SIZE, 3 as SqlPointer);
        set_field(h.apd(), SQL_DESC_BIND_TYPE, size_of::<Row>() as SqlPointer);
        set_field(h.apd(), SQL_DESC_BIND_OFFSET_PTR, (&raw mut offset).cast());
        set_field(
            h.apd(),
            SQL_DESC_ARRAY_STATUS_PTR,
            operations.as_mut_ptr().cast(),
        );
        set_field(
            h.ipd(),
            SQL_DESC_ARRAY_STATUS_PTR,
            statuses.as_mut_ptr().cast(),
        );
        set_field(
            h.ipd(),
            SQL_DESC_ROWS_PROCESSED_PTR,
            (&raw mut processed).cast(),
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let (ExecutionStaging::Batch(batch), _) =
            stage_execution(stmt).expect("array staging should succeed")
        else {
            panic!("expected array staging");
        };
        assert_eq!(
            batch.active_rows,
            vec![0, 2],
            "APD operations skipped set 1"
        );
        assert_eq!(
            statuses, [SQL_PARAM_UNUSED; 3],
            "IPD status array prefilled"
        );
        assert_eq!(processed, 0, "IPD processed count reset");
        assert_eq!(batch.param_bind_type, size_of::<Row>(), "APD bind type");
        assert_eq!(
            batch.bind_offset,
            size_of::<Row>() as isize,
            "APD bind offset"
        );
        assert_eq!(batch.outputs.paramset_size, 3);
        assert_eq!(batch.outputs.param_status_ptr, statuses.as_mut_ptr());
        assert_eq!(batch.outputs.params_processed_ptr, &raw mut processed);
    }

    /// **Found in review**: the all-`SQL_PARAM_IGNORE` batch early return
    /// (`active_rows.is_empty()`) was the only successful `SQLExecute` path
    /// that returned without calling `clear_exhaustion_state()`. Every other
    /// successful execute reaches `finish_execute` or `finish_parameter_array`,
    /// which do clear it. Left stale, a reused statement handle would surface
    /// the previous query's `batch_exhausted`/`pending_fetch_error` against
    /// this brand new (all-ignored) execution — the same class of bug fixed
    /// for the pure-DML branch in
    /// `exec_direct_pure_dml_clears_stale_exhausted_and_pending_error`.
    #[test]
    fn all_ignored_array_clears_stale_exhausted_and_pending_error() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut values = [10i32, 20, 30];
        let mut indicators = [size_of::<i32>() as SqlLen; 3];
        let mut operations = [SQL_PARAM_IGNORE; 3];
        let mut statuses = [99 as SqlUSmallInt; 3];
        let mut processed: SqlULen = 99;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    values.as_mut_ptr().cast(),
                    size_of::<i32>() as SqlLen,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(h.stmt, SQL_ATTR_PARAM_BIND_TYPE, SQL_BIND_BY_COLUMN);
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_OPERATION_PTR,
            operations.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut processed) as SqlULen,
        );
        {
            let mut state = stmt.inner.lock().unwrap();
            // As if a previous query's read-ahead exhausted the whole batch
            // and left a deferred error on the reused handle.
            state.result_set_exhausted = true;
            state.batch_exhausted = true;
            state.pending_fetch_error = Some(TdsError::ProtocolError("stale".to_string()));
        }
        set_array_size(h.apd(), 3);

        let ret = sql_execute_safe(h.stmt, stmt);

        assert_eq!(ret, SQL_SUCCESS);
        let state = stmt.inner.lock().unwrap();
        assert!(
            !state.batch_exhausted,
            "SQLMoreResults must not fast-path to SQL_NO_DATA on the previous query's flag"
        );
        assert!(!state.result_set_exhausted);
        assert!(state.pending_fetch_error.is_none());
    }

    /// msodbcsql still declares the parameters of an all-ignored array, so its
    /// IPD reports the first set's vector dimension even though nothing runs.
    #[test]
    fn all_ignored_vector_array_records_the_declared_dimension() {
        use crate::api::odbc_types::{
            SQL_C_SS_VECTOR, SQL_CA_SS_VECTOR_DIMENSION, SQL_SS_VECTOR, SqlSsVectorLayout,
        };
        use crate::conversion::vector::buffer_size;
        use crate::handles::DescHandle;
        for poison in [false, true] {
            let h = TestHandles::with_env_dbc_stmt();
            unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) }
                .publish_vector_version(2);
            set_prepared(h.stmt, "SELECT ?");
            let mut values = [1.0f32; 8];
            let mut headers = [SqlSsVectorLayout {
                dimensions: 4,
                base_type: 0,
                data: values.as_mut_ptr(),
            }; 2];
            let mut indicators = [buffer_size(4) as SqlLen; 2];
            let mut operations = [SQL_PARAM_IGNORE; 2];
            let rc = unsafe {
                crate::api::SQLBindParameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SS_VECTOR,
                    SQL_SS_VECTOR,
                    buffer_size(4) as SqlULen,
                    0,
                    headers.as_mut_ptr().cast(),
                    buffer_size(4) as SqlLen,
                    indicators.as_mut_ptr(),
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
            set_param_attr(
                h.stmt,
                SQL_ATTR_PARAM_OPERATION_PTR,
                operations.as_mut_ptr() as SqlULen,
            );
            set_array_size(h.apd(), 2);
            let rc = unsafe {
                crate::api::SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_CA_SS_VECTOR_DIMENSION as SqlSmallInt,
                    9usize as SqlPointer,
                    0,
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
            let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            if poison {
                let _ = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let _guard = ipd.inner.lock().unwrap();
                            panic!("poison the IPD");
                        })
                        .join()
                });
            }

            let rc = unsafe { crate::api::SQLExecute(h.stmt) };

            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            if poison {
                assert_eq!(rc, SQL_ERROR);
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HY000);
                assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
                assert!(state.prepared.is_some(), "the plan stays executable");
            } else {
                assert_eq!(rc, SQL_SUCCESS);
                assert_eq!(ipd.inner.lock().unwrap().records[0].vector_dimension, 4);
            }
        }
    }

    /// Stages four good rows, then invalidates some the way an application can
    /// between validation and execution - the only way a row still fails once
    /// the batch is under way.
    fn stage_three_rows(
        h: &TestHandles,
        values: &mut [i32; 4],
        indicators: &mut [SqlLen; 4],
        statuses: &mut [SqlUSmallInt; 4],
        processed: &mut SqlULen,
    ) -> BatchExecution {
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    values.as_mut_ptr().cast(),
                    size_of::<i32>() as SqlLen,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(h.stmt, SQL_ATTR_PARAM_BIND_TYPE, SQL_BIND_BY_COLUMN);
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut *processed) as SqlULen,
        );
        set_array_size(h.apd(), 4);
        let (ExecutionStaging::Batch(batch), _) =
            stage_execution(stmt).expect("array staging should succeed")
        else {
            panic!("expected array staging");
        };
        batch
    }

    #[test]
    fn prepared_rows_skips_a_failing_row_and_keeps_building_the_rest() {
        let h = TestHandles::with_env_dbc_stmt();
        let mut values = [10i32, 20, 30, 40];
        let mut indicators = [size_of::<i32>() as SqlLen; 4];
        let mut statuses = [99 as SqlUSmallInt; 4];
        let mut processed: SqlULen = 99;
        let batch = stage_three_rows(
            &h,
            &mut values,
            &mut indicators,
            &mut statuses,
            &mut processed,
        );

        // Written through the pointer the binding captured, which is how the
        // driver reads it back.
        unsafe { indicators.as_mut_ptr().add(1).write(SQL_DATA_AT_EXEC) };
        unsafe { indicators.as_mut_ptr().add(3).write(SQL_DATA_AT_EXEC) };

        let mut rows = PreparedRows {
            bound_params: &batch.bound_params,
            active_rows: batch.active_rows.iter(),
            marker_count: batch.marker_count,
            bind_offset: batch.bind_offset,
            param_bind_type: batch.param_bind_type,
            failures: Vec::new(),
            truncated_rows: Vec::new(),
        };
        let built = rows.by_ref().collect::<Vec<_>>();

        assert_eq!(built.len(), 4);
        assert!(built[0].is_ok());
        assert!(built[1].is_err());
        assert!(
            built[2].is_ok(),
            "a row that fails to build must not stop the rows after it"
        );
        assert!(built[3].is_err());
        assert_eq!(
            rows.failures
                .iter()
                .map(|(row, _)| *row)
                .collect::<Vec<_>>(),
            vec![1, 3],
            "every failing row has to be reportable, not just one of them"
        );
    }

    #[test]
    fn stage_parameter_array_rejects_data_at_execution_before_io() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut token = 0u8;
        let mut indicators = [SQL_DATA_AT_EXEC; 2];
        let mut statuses = [SQL_PARAM_UNUSED; 2];
        let mut processed: SqlULen = 0;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_CHAR,
                    SQL_VARCHAR,
                    0,
                    0,
                    (&raw mut token).cast(),
                    0,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut processed) as SqlULen,
        );
        set_array_size(h.apd(), 2);

        assert!(stage_execution(stmt).is_err());
        assert_eq!(statuses[0], SQL_PARAM_ERROR);
        assert_eq!(statuses[1], SQL_PARAM_UNUSED);
        assert_eq!(processed, 1);
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HYC00
        );
    }

    /// Output parameters bind fine now that `{call ...}` needs them, so the
    /// array path's input-only guard is genuinely reachable: one output buffer
    /// cannot receive a value per parameter set. Pins that it refuses with
    /// HYC00 rather than silently writing one set's value (AB#47945).
    #[test]
    fn output_parameters_are_refused_before_the_array_path_sees_them() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut values = [1i32, 2];
        let mut indicators = [size_of::<i32>() as SqlLen; 2];
        let rc = unsafe {
            sql_bind_parameter(
                h.stmt,
                1,
                SQL_PARAM_OUTPUT,
                SQL_C_SLONG,
                SQL_INTEGER,
                0,
                0,
                values.as_mut_ptr().cast(),
                size_of::<i32>() as SqlLen,
                indicators.as_mut_ptr(),
            )
        };

        assert_eq!(rc, SQL_SUCCESS, "binding an output parameter must succeed");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_array_size(h.apd(), 2);
        assert!(stage_execution(stmt).is_err());
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HYC00
        );
    }

    /// Only `SQL_PARAM_IGNORE` skips a set. msodbcsql tests for that one value
    /// and lets every other bit pattern proceed (`sqlccmd.cpp:3218`); measured
    /// against msodbcsql 18, an operation value of 7 inserts all three sets.
    #[test]
    fn stage_parameter_array_proceeds_on_an_unknown_operation_value() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut values = [1i32, 2, 3];
        let mut indicators = [size_of::<i32>() as SqlLen; 3];
        let mut operations = [SQL_PARAM_PROCEED, 42 as SqlUSmallInt, SQL_PARAM_PROCEED];
        let mut statuses = [0xFFFF as SqlUSmallInt; 3];
        let mut processed: SqlULen = 0xDEAD;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    values.as_mut_ptr().cast(),
                    size_of::<i32>() as SqlLen,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_OPERATION_PTR,
            operations.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut processed) as SqlULen,
        );
        set_array_size(h.apd(), 3);

        let (ExecutionStaging::Batch(batch), _) =
            stage_execution(stmt).expect("an unknown operation value must not fail")
        else {
            panic!("expected array staging");
        };
        assert_eq!(
            batch.active_rows,
            vec![0, 1, 2],
            "7 is not SQL_PARAM_IGNORE, so every set runs"
        );
        assert_eq!(
            statuses, [SQL_PARAM_UNUSED; 3],
            "staging prefills the status array and must not mark the set in error"
        );
        assert_eq!(processed, 0, "nothing has run yet");
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    /// The unknown-value acceptance above sits in the same loop as the
    /// `SQL_PARAM_IGNORE` skip. Pins that only the validation was removed and
    /// the skip still applies when both appear in one operation array.
    #[test]
    fn stage_parameter_array_still_skips_ignore_beside_an_unknown_value() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let mut values = [1i32, 2, 3];
        let mut indicators = [size_of::<i32>() as SqlLen; 3];
        let mut operations = [SQL_PARAM_IGNORE, 7 as SqlUSmallInt, SQL_PARAM_PROCEED];
        let mut statuses = [0xFFFF as SqlUSmallInt; 3];
        let mut processed: SqlULen = 0xDEAD;
        assert_eq!(
            unsafe {
                sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    0,
                    0,
                    values.as_mut_ptr().cast(),
                    size_of::<i32>() as SqlLen,
                    indicators.as_mut_ptr(),
                )
            },
            SQL_SUCCESS
        );
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_OPERATION_PTR,
            operations.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAM_STATUS_PTR,
            statuses.as_mut_ptr() as SqlULen,
        );
        set_param_attr(
            h.stmt,
            SQL_ATTR_PARAMS_PROCESSED_PTR,
            (&raw mut processed) as SqlULen,
        );
        set_array_size(h.apd(), 3);

        let (ExecutionStaging::Batch(batch), _) =
            stage_execution(stmt).expect("array staging should succeed")
        else {
            panic!("expected array staging");
        };
        assert_eq!(
            batch.active_rows,
            vec![1, 2],
            "only SQL_PARAM_IGNORE skips; the unknown value runs"
        );
        assert_eq!(
            statuses, [SQL_PARAM_UNUSED; 3],
            "staging prefills the status array and marks nothing in error"
        );
        assert_eq!(processed, 0, "nothing has run yet");
        assert!(stmt.inner.lock().unwrap().diag_records.is_empty());
    }

    /// Staging reads the parameter-set size from the APD under the DESC lock
    /// but the array controls from `inert_attrs` under a later STMT lock, and
    /// the crate's locking rule forbids holding both at once — so only the
    /// `EXEC_STARTED` claim keeps the pair consistent. Shrinking the size and
    /// rebinding shorter control arrays between those two reads would leave
    /// execution walking the stale, larger count over the new, shorter arrays.
    ///
    /// The helper holds the APD lock, which parks staging inside the window
    /// rather than racing it: the claim is taken before the APD is read, so
    /// the setter must already be refused by the time staging blocks there.
    /// Before AB#48943 the size was statement-local and read in the same
    /// acquisition as the controls, so this could not drift.
    #[test]
    fn parameter_set_size_cannot_be_resized_during_staging() {
        use std::sync::mpsc;

        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        set_array_size(h.apd(), 4);

        let stmt_addr = h.stmt as usize;
        let apd_addr = h.apd() as usize;
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let (rc_tx, rc_rx) = mpsc::channel::<SqlReturn>();

        let helper = std::thread::spawn(move || {
            let apd = unsafe { handle_from_raw::<DescHandle>(apd_addr as SqlHandle) };
            let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_addr as SqlHandle) };
            let guard = apd.inner.lock().unwrap();
            ready_tx.send(()).unwrap();

            let mut claimed = false;
            for _ in 0..100_000 {
                if stmt
                    .inner
                    .lock()
                    .map(|s| s.has_state(STMT_STATE_EXEC_STARTED))
                    .unwrap_or(false)
                {
                    claimed = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(claimed, "staging must claim before it reads the APD");

            let rc = unsafe {
                crate::api::set_stmt_attr::sql_set_stmt_attr_w(
                    stmt_addr as SqlHandle,
                    crate::api::odbc_types::SQL_ATTR_PARAMSET_SIZE,
                    2 as SqlPointer,
                    0,
                )
            };
            rc_tx.send(rc).unwrap();
            drop(guard);
        });

        ready_rx.recv().unwrap();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        // Fails on the unbound marker, well after the window under test.
        let _ = stage_execution(stmt);
        helper.join().unwrap();

        assert_eq!(
            rc_rx.recv().unwrap(),
            SQL_ERROR,
            "resizing the parameter set mid-staging must be refused"
        );
        let apd = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
        assert_eq!(
            apd.inner.lock().unwrap().header.array_size,
            4,
            "the size staging read must still be the stored one"
        );
        assert!(
            !stmt
                .inner
                .lock()
                .unwrap()
                .has_state(STMT_STATE_EXEC_STARTED),
            "a failed staging must release the claim"
        );
    }

    /// A marker with no binding is 07002 on the array path too, and must be
    /// caught before any set is sent.
    #[test]
    fn stage_parameter_array_rejects_an_unbound_marker() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        set_array_size(h.apd(), 2);

        assert!(stage_execution(stmt).is_err());
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_07002);
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    #[test]
    fn stage_parameter_array_rejects_tvp_before_batch_construction() {
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "EXEC dbo.p ?");
        set_array_size(h.apd(), 2);
        let mut indicator: SqlLen = 0;
        assert_eq!(
            unsafe {
                crate::api::bind_param::sql_bind_parameter(
                    h.stmt,
                    1,
                    SQL_PARAM_INPUT,
                    crate::api::odbc_types::SQL_C_BINARY,
                    crate::api::odbc_types::SQL_SS_TABLE,
                    0,
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert!(stage_execution(stmt).is_err());
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_HYC00);
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
    }

    fn reported_row(row_index: usize) -> PreparedBatchRowResult {
        PreparedBatchRowResult {
            row_index,
            rows_affected: Some(1),
            errors: Vec::new(),
            has_result_set: false,
            has_info: false,
        }
    }

    #[test]
    fn parameter_array_prior_info_does_not_warn_without_a_new_diagnostic() {
        for truncated in [false, true] {
            let handles = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
            let mut state = stmt.inner.lock().unwrap();
            let mut status = SQL_PARAM_UNUSED;
            let mut processed = 0;
            let mut batch = BatchClientResults {
                outputs: ParamArrayOutputs {
                    paramset_size: 1,
                    param_status_ptr: &mut status,
                    params_processed_ptr: &mut processed,
                },
                client_side_failures: 0,
                truncated_rows: if truncated { vec![0] } else { Vec::new() },
                rows_affected: None,
                processed: 0,
            };
            let mut row = reported_row(0);
            row.has_info = true;
            row.has_result_set = true;
            let rc = report_parameter_array(
                &mut state,
                PreparedBatchResult {
                    rows: vec![row],
                    complete: true,
                },
                &mut batch,
                None,
                false,
                None,
            );
            assert_eq!(status, SQL_PARAM_SUCCESS_WITH_INFO);
            assert_eq!(processed, 1);
            if truncated {
                assert_eq!(rc, SQL_SUCCESS_WITH_INFO);
                assert_eq!(state.diag_records.len(), 1);
                assert_eq!(
                    state.diag_records[0].sql_state,
                    WARN_FRACTIONAL_TRUNCATION.state
                );
            } else {
                assert_eq!(rc, SQL_SUCCESS);
                assert!(state.diag_records.is_empty());
            }
        }
    }

    /// Set 1's unmapped error is posted first and must stay first once the
    /// records sort: msodbcsql orders a parameter array's diagnostics by set,
    /// then priority, then arrival (18.07.0001). Set 2's mapped warning has the
    /// priority of its mapped error and arrived before it, so it stays ahead
    /// although the error is posted first.
    #[test]
    fn parameter_array_diagnostics_keep_their_set_order() {
        use crate::error::sort_diagnostics;
        use mssql_tds::error::{SqlErrorInfo, SqlInfoMessage};

        let handles = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(handles.stmt) };
        let mut state = stmt.inner.lock().unwrap();
        let mut statuses = [SQL_PARAM_UNUSED; 2];
        let mut processed = 0;
        let mut batch = BatchClientResults {
            outputs: ParamArrayOutputs {
                paramset_size: 2,
                param_status_ptr: statuses.as_mut_ptr(),
                params_processed_ptr: &mut processed,
            },
            client_side_failures: 0,
            truncated_rows: Vec::new(),
            rows_affected: None,
            processed: 0,
        };
        let failed_row = |row_index: usize, number, ordinal| {
            let mut row = reported_row(row_index);
            row.errors.push(SqlErrorInfo {
                diagnostic_ordinal: ordinal,
                parameter_set: Some(row_index),
                message: "failed".into(),
                state: 1,
                class: 16,
                number,
                server_name: None,
                proc_name: None,
                line_number: Some(1),
            });
            row
        };
        let message = |number, class, ordinal| SqlInfoMessage {
            diagnostic_ordinal: ordinal,
            parameter_set: Some(1),
            message: "message".into(),
            state: 1,
            class,
            number,
            server_name: None,
            proc_name: None,
            line_number: Some(1),
        };

        report_parameter_array(
            &mut state,
            PreparedBatchResult {
                rows: vec![failed_row(0, 50000, 0), failed_row(1, 2627, 2)],
                complete: true,
            },
            &mut batch,
            None,
            false,
            None,
        );
        post_tds_info_messages(&mut state, &[message(8153, 10, 1), message(3621, 0, 3)]);
        sort_diagnostics(&mut state);

        let natives: Vec<_> = state
            .diag_records
            .iter()
            .map(|record| record.native_error)
            .collect();
        assert_eq!(natives, [50000, 8153, 2627, 3621]);
        assert_eq!(statuses, [SQL_PARAM_ERROR; 2]);
    }

    #[test]
    fn finish_parameter_array_publishes_nothing_from_a_stale_lease() {
        use crate::handles::DbcHandle;
        use crate::test_support::lease_for_test;
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let client = lease_for_test(dbc, h.stmt, tds_client_from_tokens(Vec::new()));
        {
            let mut state = dbc.inner.lock().unwrap();
            drop(state.wire.uninstall());
            state.wire.install(tds_client_from_tokens(Vec::new()));
        }
        let mut status = 77;
        let mut processed = 88;

        assert_eq!(
            finish_parameter_array(
                dbc,
                stmt,
                h.stmt,
                client,
                PreparedBatchResult {
                    rows: vec![reported_row(0)],
                    complete: true,
                },
                BatchClientResults {
                    outputs: ParamArrayOutputs {
                        paramset_size: 1,
                        param_status_ptr: &mut status,
                        params_processed_ptr: &mut processed,
                    },
                    client_side_failures: 0,
                    truncated_rows: Vec::new(),
                    rows_affected: None,
                    processed: 0,
                },
            ),
            SQL_ERROR
        );

        assert_eq!(status, 77);
        assert_eq!(processed, 88);
        let state = stmt.inner.lock().unwrap();
        assert!(!state.has_state(STMT_STATE_EXEC_CONTEXT | STMT_STATE_CURSOR_OPEN));
    }

    /// A complete batch reports the whole array regardless of what the server
    /// said per set, and a short one stops at the last set reported.
    #[test]
    fn params_processed_counts_through_the_last_reported_set() {
        assert_eq!(params_processed(true, 5, &[reported_row(0)]), 5);
        assert_eq!(
            params_processed(false, 5, &[reported_row(0), reported_row(1)]),
            2
        );
        assert_eq!(params_processed(false, 5, &[]), 0);
    }

    /// Sets skipped by `SQL_PARAM_IGNORE` never reach the wire, so they are
    /// absent from `rows` while still counting towards the processed total.
    #[test]
    fn params_processed_counts_ignored_sets_it_never_saw() {
        // PARAMSET_SIZE 5, sets 0 and 1 ignored, only set 2 reported.
        assert_eq!(
            params_processed(false, 5, &[reported_row(2)]),
            3,
            "runs through set index 2, rather than counting the one set reported"
        );
    }

    /// The whole return-code rule, including the short-batch arm that no E2E
    /// test can reach: no server behaviour is known to shorten a batch without
    /// an error explaining it.
    #[test]
    fn parameter_array_return_code_covers_every_arm() {
        assert_eq!(
            parameter_array_return_code(0, true, false, true),
            SQL_SUCCESS,
            "clean batch"
        );
        assert_eq!(
            parameter_array_return_code(0, true, true, true),
            SQL_SUCCESS_WITH_INFO,
            "a diagnostic alone downgrades"
        );
        assert_eq!(
            parameter_array_return_code(0, false, false, true),
            SQL_SUCCESS_WITH_INFO,
            "a short batch downgrades even with no failure and no diagnostic"
        );
        assert_eq!(
            parameter_array_return_code(0, false, false, false),
            SQL_SUCCESS_WITH_INFO,
            "a short batch does not need a status array to downgrade"
        );
        assert_eq!(
            parameter_array_return_code(1, true, false, true),
            SQL_SUCCESS_WITH_INFO,
            "a status array carries the per-set detail"
        );
        assert_eq!(
            parameter_array_return_code(1, true, false, false),
            SQL_ERROR,
            "without one the caller cannot see which set failed"
        );
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` must actually bound the wait for a response,
    /// not just reach `ExecuteOptions` — see mssql-rs#439, where the timeout
    /// was silently dropped on the floor instead of bounding a statement
    /// blocked server-side (e.g. behind another session's row lock).
    ///
    /// Drives the real `SQLExecute` code path (`stage_execution`,
    /// `apply_statement_options`, the elapsed-time deduction, and
    /// `execute_prepared`'s `sp_prepexec` RPC) against a real `TdsClient`
    /// connected to a mock TDS server that holds its response for
    /// `RESPONSE_DELAY` — far longer than the statement's configured timeout.
    /// Reverting the timeout wiring back to `ExecuteOptions::default()` would
    /// make this test take the full `RESPONSE_DELAY` and return
    /// `SQL_SUCCESS`/`1222` instead of the prompt `HYT00` asserted here, so it
    /// fails if the plumbing regresses.
    #[test]
    fn execute_query_timeout_bounds_a_longer_server_delay() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::{QueryResponse, TerminalError};
        use std::time::{Duration, Instant};

        const RESPONSE_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        // Comfortably above STMT_TIMEOUT_SECS plus connection/RTT overhead,
        // comfortably below RESPONSE_DELAY — the gap is what proves the
        // statement timeout, not the server delay, ended the wait.
        const BOUND: Duration = Duration::from_secs(5);
        // All-uppercase: `get_by_contained_utf16_text` compares against the
        // registry's case-insensitive (upper-cased) key.
        const SELECT_SQL: &str = "SELECT * FROM T WHERE ID = 1";

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let _mock_server = crate::test_support::connect_mock_server(
            dbc,
            SELECT_SQL,
            QueryResponse::error_only(TerminalError::new(
                1222,
                16,
                "Lock request time out period exceeded.",
            ))
            .with_delay(RESPONSE_DELAY),
        );

        set_prepared(h.stmt, SELECT_SQL);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().query_timeout = STMT_TIMEOUT_SECS;

        let started = Instant::now();
        let ret = unsafe { sql_execute(h.stmt) };
        let elapsed = started.elapsed();

        assert_eq!(ret, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLExecute took {elapsed:?} — a {STMT_TIMEOUT_SECS}s SQL_ATTR_QUERY_TIMEOUT must \
             bound the wait well below the server's {RESPONSE_DELAY:?} delay"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "a query-timeout expiry must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
    }

    /// A poisoned IPD fails parameter-array reporting with a diagnostic, not a
    /// bare `SQL_ERROR`.
    #[test]
    fn update_parameter_array_posts_hy000_on_a_poisoned_ipd() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().parameter_array = Some(BatchClientResults {
            outputs: ParamArrayOutputs {
                paramset_size: 2,
                param_status_ptr: std::ptr::null_mut(),
                params_processed_ptr: std::ptr::null_mut(),
            },
            client_side_failures: 0,
            truncated_rows: Vec::new(),
            rows_affected: None,
            processed: 0,
        });
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ipd.inner.lock().unwrap();
            panic!("poison the ipd lock");
        }));

        let update = ParameterArrayUpdate {
            has_more: false,
            result: None,
            current_set: None,
            quiet_set: None,
        };
        assert_eq!(apply_parameter_array_update(stmt, Some(update)), SQL_ERROR);
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY000
        );
    }

    /// Statements without a row-preserving batch have no completions to
    /// publish, so reporting skips the statement lock even if stale array
    /// state is present.
    #[test]
    fn update_parameter_array_ignores_a_client_without_a_prepared_batch() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        stmt.inner.lock().unwrap().parameter_array = Some(BatchClientResults {
            outputs: ParamArrayOutputs {
                paramset_size: 2,
                param_status_ptr: std::ptr::null_mut(),
                params_processed_ptr: std::ptr::null_mut(),
            },
            client_side_failures: 0,
            truncated_rows: Vec::new(),
            rows_affected: None,
            processed: 0,
        });
        let mut client = mssql_tds::test_client_support::tds_client_from_tokens(Vec::new());
        assert!(matches!(
            take_parameter_array_update(stmt, &mut client),
            Ok(None)
        ));
    }

    #[test]
    fn failed_connection_claim_restores_prepared_statement() {
        // Staging moves the prepared statement (and any pending orphan) out
        // before the connection is claimed. When the claim fails (here: the DBC
        // is not connected) the statement must be restored so a retried
        // SQLExecute still sees it as prepared and re-executable, rather than
        // silently unprepared.
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "SELECT 1");
        let orphan = StatementId::from_raw_for_test(42);
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.pending_unprepare = Some(orphan);
            state.set_state(crate::handles::stmt::STMT_STATE_PREPARED);
            state.ended_batch_description = Some(mssql_tds::test_client_support::int_columns(1));
        }

        let ret = unsafe { sql_execute(h.stmt) };
        assert_eq!(ret, SQL_ERROR);

        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state,
            ERR_CONNECTION_DOES_NOT_EXIST.state
        );
        assert_eq!(
            state.prepared.as_ref().map(|p| p.stmt.sql()),
            Some("SELECT 1"),
            "the prepared statement must be restored after a failed connection claim"
        );
        assert_eq!(
            state.pending_unprepare,
            Some(orphan),
            "the pending orphan must be restored so its drop is not lost"
        );
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        assert_eq!(
            state.described_columns().map(<[_]>::len),
            Some(1),
            "a rejected execute keeps the ended batch's description"
        );
        drop(state);

        // An admitted execute that the server fails keeps it too: msodbcsql
        // 18.07.0001 still answers SQLNumResultCols from the prepared row set
        // after a re-execute fails with 42000.
        use crate::api::more_results::sql_more_results;
        use crate::api::num_result_cols::sql_num_result_cols;
        use crate::api::odbc_types::SQL_NO_DATA;
        use crate::api::prepare::sql_prepare_w;
        use mssql_tds::test_client_support::{
            col_metadata, done_no_more, int_columns, sql_error, tds_client_from_tokens,
        };
        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let sql: Vec<u16> = "SELECT 1 AS a, 2 AS b".encode_utf16().collect();
        assert_eq!(
            unsafe { sql_prepare_w(h.stmt, sql.as_ptr(), sql.len() as SqlInteger) },
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
        let put = |tokens| {
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(tokens))
        };
        put(vec![col_metadata(int_columns(2)), done_no_more()]);
        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_SUCCESS);
        assert_eq!(unsafe { sql_more_results(h.stmt) }, SQL_NO_DATA);
        put(vec![sql_error(50000, 16, "boom"), done_no_more()]);
        assert_eq!(unsafe { sql_execute(h.stmt) }, SQL_ERROR);
        let mut columns = -1;
        assert_eq!(
            unsafe { sql_num_result_cols(h.stmt, &mut columns) },
            SQL_SUCCESS
        );
        assert_eq!(
            columns, 2,
            "an admitted, failed execute keeps the description"
        );
    }

    #[test]
    fn dae_param_staging_produces_need_data_variant() {
        // A bound parameter with SQL_DATA_AT_EXEC indicator must produce
        // NeedData staging, not the Ready variant.
        let h = TestHandles::with_env_dbc_stmt();
        set_prepared(h.stmt, "INSERT INTO t VALUES (?)");
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        let mut ind: SqlLen = SQL_DATA_AT_EXEC;
        let bind_ret = unsafe {
            sql_bind_parameter(
                h.stmt,
                1,
                SQL_PARAM_INPUT,
                SQL_C_CHAR,
                SQL_VARCHAR,
                0,
                0,
                std::ptr::null_mut(),
                0,
                &mut ind,
            )
        };
        assert_eq!(bind_ret, SQL_SUCCESS);

        let (staging, _) = stage_execution(stmt).expect("staging should succeed");
        match staging {
            ExecutionStaging::NeedData(dae) => {
                // The single param is DAE: its index is in dae_indices.
                assert_eq!(dae.dae_params.len(), 1);
                assert_eq!(dae.dae_params[0].bound_index, 0);
                assert_eq!(dae.dae_params[0].expected_len, None);
                assert_eq!(dae.params.len(), 1, "one param in list");
            }
            ExecutionStaging::Ready(_) | ExecutionStaging::Batch(_) => {
                panic!("expected NeedData staging for DAE param")
            }
        }
    }

    /// msodbcsql sends `sp_prepexec` and `sp_execute` user values unnamed
    /// (`AddRPCUserParameters`); the declaration keeps `@P1`.
    #[test]
    fn execute_sends_prepexec_and_execute_values_unnamed() {
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            done_no_more, int_columns, return_value, tds_client_from_tokens_capturing,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        const UNNAMED_INT_7: [u8; 9] = [0x00, 0x00, 0x26, 0x04, 0x04, 7, 0, 0, 0];
        const NAMED_P: [u8; 5] = [0x03, b'@', 0, b'P', 0];
        let contains =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let (client, sent) = tds_client_from_tokens_capturing(vec![
            return_value(ReturnValue {
                param_ordinal: 0,
                param_name: String::new(),
                value: ColumnValues::Int(55),
                column_metadata: Box::new(int_columns(1).remove(0)),
                status: ReturnValueStatus::OutputParam,
            }),
            done_no_more(),
            done_no_more(),
        ]);
        let dbc = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }.parent_dbc();
        dbc.inner.lock().unwrap().wire.put_client_for_test(client);
        set_prepared(h.stmt, "SELECT ?");
        let mut value = 7;
        bind_cached_test_value(h.stmt, &mut value);

        for proc_id in [13u8, 12] {
            assert_eq!(
                unsafe { sql_execute(h.stmt) },
                SQL_SUCCESS,
                "proc {proc_id}"
            );
            let bytes = std::mem::take(&mut *sent.lock().unwrap());
            assert!(
                contains(&bytes, &[0xFF, 0xFF, proc_id, 0]),
                "proc {proc_id}"
            );
            assert!(contains(&bytes, &UNNAMED_INT_7), "proc {proc_id}");
            assert!(!contains(&bytes, &NAMED_P), "proc {proc_id}");
        }
    }

    /// Generated `@Pn` names reach the `@params` declaration verbatim, and the
    /// values stay unnamed and in order on `sp_prepexec` and on the reused
    /// `sp_execute`.
    #[test]
    fn numbered_parameter_names_declare_in_order_and_send_values_unnamed() {
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            done_no_more, int_columns, return_value, tds_client_from_tokens_capturing,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        let contains =
            |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);
        let declaration: Vec<u8> = "@P1 int,@P2 int,@P3 int"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        const NAMED_P: [u8; 5] = [0x03, b'@', 0, b'P', 0];
        let unnamed_values: Vec<u8> = [7u8, 8, 9]
            .into_iter()
            .flat_map(|value| [0x00, 0x00, 0x26, 0x04, 0x04, value, 0, 0, 0])
            .collect();

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let (client, sent) = tds_client_from_tokens_capturing(vec![
            return_value(ReturnValue {
                param_ordinal: 0,
                param_name: String::new(),
                value: ColumnValues::Int(55),
                column_metadata: Box::new(int_columns(1).remove(0)),
                status: ReturnValueStatus::OutputParam,
            }),
            done_no_more(),
            done_no_more(),
        ]);
        let dbc = unsafe { handle_from_raw::<StmtHandle>(h.stmt) }.parent_dbc();
        dbc.inner.lock().unwrap().wire.put_client_for_test(client);
        set_prepared(h.stmt, "SELECT ?, ?, ?");
        let mut values = [7i32, 8, 9];
        for (ordinal, value) in (1..).zip(values.iter_mut()) {
            let rc = unsafe {
                sql_bind_parameter(
                    h.stmt,
                    ordinal,
                    SQL_PARAM_INPUT,
                    SQL_C_SLONG,
                    SQL_INTEGER,
                    10,
                    0,
                    std::ptr::from_mut(value).cast(),
                    4,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, SQL_SUCCESS);
        }

        for (proc_id, declares) in [(13u8, true), (12, false)] {
            assert_eq!(
                unsafe { sql_execute(h.stmt) },
                SQL_SUCCESS,
                "proc {proc_id}"
            );
            let bytes = std::mem::take(&mut *sent.lock().unwrap());
            assert!(
                contains(&bytes, &[0xFF, 0xFF, proc_id, 0]),
                "proc {proc_id}"
            );
            assert_eq!(contains(&bytes, &declaration), declares, "proc {proc_id}");
            assert!(contains(&bytes, &unnamed_values), "proc {proc_id}");
            assert!(!contains(&bytes, &NAMED_P), "proc {proc_id}");
        }
    }
}
