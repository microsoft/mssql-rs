// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Implementation of SQLDescribeParam.

use std::time::Instant;

use tracing::{debug, error};

use crate::api::escape::describe_text;

use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::sql_string::SqlString;
use mssql_tds::datatypes::sqldatatypes::TdsDataType;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

use super::exec_common::{
    claim_connection, deduct_query_timeout, fail_with_tds, flush_pending_unprepare,
    query_timeout_expired_error,
};
use super::odbc_types::*;
use super::sqlstate::*;
use super::txn::begin_transaction_if_manual;
use super::util::write_if_some;
use crate::api::type_rules::parameter_size_is_precision;
use crate::error::{free_errors, post_sql_error};
use crate::handles::desc::{DescRecord, UdtNameClaims, UdtNames};
use crate::handles::stmt::{
    ParameterDescription, STMT_STATE_CURSOR_OPEN, STMT_STATE_EXEC_STARTED, StmtState,
};
use crate::handles::{DescHandle, HandleType, StmtHandle, handle_from_raw};
use std::sync::{Arc, MutexGuard};

use super::set_desc_field::datetime_interval_code_for;
use crate::handles::wire::{LeaseReturn, WireLease};

const DESCRIBE_PARAMETERS_PROC: &str = "sp_describe_undeclared_parameters";

const PARAMETER_ORDINAL: usize = 0;
const SUGGESTED_PRECISION: usize = 5;
const SUGGESTED_SCALE: usize = 6;
// The three-part CLR type name, which only a UDT parameter carries. msodbcsql
// reads the same columns in `AutoFillIPD` (`sqlcdesc.cpp:10040`); the ordinals
// are `E_Col_sp_describe_undeclared_parameters` (`clntcomn.h`) minus one.
const SUGGESTED_USER_TYPE_DATABASE: usize = 8;
const SUGGESTED_USER_TYPE_SCHEMA: usize = 9;
const SUGGESTED_USER_TYPE_NAME: usize = 10;
const SUGGESTED_TDS_TYPE_ID: usize = 22;
const SUGGESTED_TDS_LENGTH: usize = 23;

/// The description msodbcsql reports for the return-status parameter of
/// `{? = call ...}`: a nullable `SQL_INTEGER` of precision 10, scale 0.
/// Measured against msodbcsql 18.6.2.1.
const RETURN_STATUS_DESCRIPTION: ParameterDescription = ParameterDescription {
    data_type: SQL_INTEGER,
    parameter_size: 10,
    decimal_digits: 0,
    nullable: SQL_NULLABLE,
};

/// Describes a prepared statement parameter.
///
/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`. Every output
/// pointer, when non-null, must be writable for one value of its pointed-to
/// type.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn sql_describe_param(
    statement_handle: SqlHandle,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    crate::ffi_entry!(
        "SQLDescribeParam",
        statement_handle,
        debug!(
            ?statement_handle,
            parameter_number,
            ?data_type_ptr,
            ?parameter_size_ptr,
            ?decimal_digits_ptr,
            ?nullable_ptr,
            "SQLDescribeParam called",
        ),
        unsafe {
            sql_describe_param_impl(
                statement_handle,
                parameter_number,
                data_type_ptr,
                parameter_size_ptr,
                decimal_digits_ptr,
                nullable_ptr,
            )
        }
    )
}

/// # Safety
/// `statement_handle` must be null or point to a live `StmtHandle`. Every output
/// pointer, when non-null, must be writable for one value of its pointed-to
/// type.
#[allow(clippy::too_many_arguments)]
unsafe fn sql_describe_param_impl(
    statement_handle: SqlHandle,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    if statement_handle.is_null() {
        error!("SQLDescribeParam: statement_handle is null");
        return SQL_INVALID_HANDLE;
    }

    let stmt = unsafe { handle_from_raw::<StmtHandle>(statement_handle) };
    debug_assert_eq!(
        stmt.object_type,
        HandleType::Stmt,
        "SQLDescribeParam: handle is not a STMT"
    );

    sql_describe_param_safe(
        statement_handle,
        stmt,
        parameter_number,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    )
}

enum Cached {
    Answered(SqlReturn),
    Missing,
}

/// Validates the marker and answers from cached metadata when available.
fn describe_from_cache(
    stmt: &StmtHandle,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> Cached {
    let Ok(mut stmt_state) = stmt.inner.lock() else {
        error!("SQLDescribeParam: stmt mutex poisoned");
        return Cached::Answered(SQL_ERROR);
    };
    free_errors(&mut stmt_state);
    let Some(plan) = stmt_state.prepared.as_ref() else {
        post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
        return Cached::Answered(SQL_ERROR);
    };
    let marker_count = plan.marker_count;
    if parameter_number == 0 || usize::from(parameter_number) > marker_count {
        post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
        return Cached::Answered(SQL_ERROR);
    }
    if stmt_state.parameter_metadata.len() != marker_count {
        return Cached::Missing;
    }
    Cached::Answered(serve_cached(
        stmt,
        stmt_state,
        parameter_number,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    ))
}

/// Serving from the cache needs no connection, so it stays available while a
/// cursor is open - matching msodbcsql, which also answers `SQLDescribeParam`
/// from cached parameter metadata.
fn serve_cached(
    stmt: &StmtHandle,
    mut stmt_state: MutexGuard<'_, StmtState>,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    let Some(description) = stmt_state
        .parameter_metadata
        .get(usize::from(parameter_number) - 1)
        .copied()
    else {
        post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
        return SQL_ERROR;
    };
    // Called on every cache-served answer, not just the first:
    // `refine_ipd` itself only ever fills in a marker that has never
    // been explicitly bound (see its doc comment), so repeating this
    // call is idempotent for an already-bound marker and still picks
    // up one that was unbound (or never bound) since the last call.
    let cached = stmt_state.parameter_metadata.clone();
    // Replayed, not dropped: `SQLFreeStmt(SQL_RESET_PARAMS)` truncates
    // the IPD while leaving this cache intact, so a second
    // reset-then-describe cycle has to rebuild the UDT identity from
    // here or the execute fails with no type name. mssql-python runs
    // exactly that cycle on every execution (microsoft/mssql-python#818).
    let cached_udt_names = stmt_state.parameter_udt_names.clone();
    drop(stmt_state);
    if refine_ipd(stmt, &cached, &cached_udt_names) != SQL_SUCCESS {
        return post_refine_failure(stmt);
    }
    write_description(
        description,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    );
    SQL_SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn sql_describe_param_safe(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    // A cache-served answer runs no request, so it must not own cancellation:
    // a concurrent SQLCancel would otherwise latch an open cursor's token.
    match describe_from_cache(
        stmt,
        parameter_number,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    ) {
        Cached::Answered(rc) => return rc,
        Cached::Missing => {}
    }
    let operation = match stmt.begin_operation() {
        Ok(operation) => operation,
        Err(rc) => return rc,
    };
    // A cursor opened concurrently still owns the token this call registered
    // against, so a signal must be settled here rather than reach its fetch.
    let rc = describe_param_operation(
        statement_handle,
        stmt,
        parameter_number,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    );
    super::exec_common::finish_operation(operation, stmt, statement_handle, rc)
}

#[allow(clippy::too_many_arguments)]
fn describe_param_operation(
    statement_handle: SqlHandle,
    stmt: &StmtHandle,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    let dbc = stmt.parent_dbc();

    let (sql, marker_count, return_status, query_timeout, cancel_handle) = {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLDescribeParam: stmt mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut stmt_state);

        let Some(plan) = stmt_state.prepared.as_ref() else {
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        };
        let marker_count = plan.marker_count;

        if parameter_number == 0 || usize::from(parameter_number) > marker_count {
            post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            return SQL_ERROR;
        }

        // Filled by a concurrent call since the check above.
        if stmt_state.parameter_metadata.len() == marker_count {
            return serve_cached(
                stmt,
                stmt_state,
                parameter_number,
                data_type_ptr,
                parameter_size_ptr,
                decimal_digits_ptr,
                nullable_ptr,
            );
        }

        if stmt_state.has_state(STMT_STATE_EXEC_STARTED | STMT_STATE_CURSOR_OPEN) {
            post_diag(&mut stmt_state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }

        // Described from the text the application supplied, re-translated
        // here rather than reused from the prepared plan: the metadata RPC
        // cannot parse `{call ...}`, so describe must translate even when
        // SQL_ATTR_NOSCAN suppressed it at prepare time.
        let (sql, return_status) = match describe_text(&plan.original_sql) {
            Ok(parts) => parts,
            Err(e) => {
                error!(error = %e, "SQLDescribeParam: escape translation failed");
                post_sql_error(&mut stmt_state, e.state(), 0, e.message());
                return SQL_ERROR;
            }
        };
        let cancel_handle = match stmt.new_execution_cancel() {
            Ok(handle) => handle,
            Err(rc) => return rc,
        };
        stmt_state.set_state(STMT_STATE_EXEC_STARTED);
        mssql_tds::trace_context::activate_execution();
        (
            sql,
            marker_count,
            return_status,
            stmt_state.query_timeout,
            cancel_handle,
        )
    };

    let budget = query_timeout;
    let started = Instant::now();
    let (mut client, query_timeout) = match claim_connection(
        dbc,
        stmt,
        statement_handle,
        "SQLDescribeParam",
        budget,
        started,
        &cancel_handle,
    ) {
        Ok(claimed) => claimed,
        Err(rc) => return rc,
    };

    // `sp_describe_undeclared_parameters` is a real server round trip, so
    // `SQL_ATTR_QUERY_TIMEOUT` bounds it. The ODBC reference page for
    // SQLDescribeParam does not list `HYT00`, but msodbcsql bounds this path
    // regardless — `SQLDescribeParam` reaches `AutoFillIPD`, which reads
    // `GetQueryTimeOut(lpstmt)` (`sqlcdesc.cpp:9379`) — so matching it is a
    // parity requirement, not a discretionary extra. `0` stays unlimited.
    if let Err(e) = flush_pending_unprepare(
        dbc,
        stmt,
        &mut client,
        "SQLDescribeParam",
        query_timeout,
        &cancel_handle,
    ) {
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    let query_timeout = match deduct_query_timeout(budget, started.elapsed()) {
        Ok(remaining) => remaining,
        Err(()) => {
            return fail_with_tds(
                dbc,
                stmt,
                statement_handle,
                client,
                &query_timeout_expired_error(),
            );
        }
    };

    if let Err(e) = begin_transaction_if_manual(
        dbc,
        &mut client,
        "SQLDescribeParam",
        query_timeout,
        &cancel_handle,
    ) {
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    let query_timeout = match deduct_query_timeout(budget, started.elapsed()) {
        Ok(remaining) => remaining,
        Err(()) => {
            return fail_with_tds(
                dbc,
                stmt,
                statement_handle,
                client,
                &query_timeout_expired_error(),
            );
        }
    };

    let command = RpcParameter::new(None, StatusFlags::NONE, metadata_request_value(sql));
    let execute_result = dbc.runtime.block_on(
        client.execute_stored_procedure(
            DESCRIBE_PARAMETERS_PROC.to_string(),
            Some(vec![command]),
            None,
            ExecuteOptions::new()
                .timeout_secs(query_timeout)
                .cancel(&cancel_handle),
        ),
    );
    if let Err(e) = execute_result {
        error!(%e, "SQLDescribeParam: metadata RPC failed");
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    if !client.on_rows() && client.has_open_batch() {
        match dbc.runtime.block_on(client.advance_to_rows()) {
            Ok(true) => {}
            Ok(false) => {
                return fail_metadata_response(
                    dbc,
                    stmt,
                    client,
                    "metadata RPC returned no result set",
                );
            }
            Err(e) => return fail_with_tds(dbc, stmt, statement_handle, client, &e),
        }
    }

    let described_count = marker_count - usize::from(return_status);
    let mut collector = DescriptionCollector::new(described_count);
    // Sparse, because only a `udt` marker has a name: `(index, identity)` keyed
    // by the same ordinal the collector uses.
    let mut udt_names: Vec<(usize, Arc<UdtNames>)> = Vec::new();
    // INVARIANT: a row that cannot be mapped must not leave this loop early.
    // The result set has to be drained and `close_query()` called below, or the
    // connection is left mid-result and every later operation on it fails. That
    // is why the mapping error is carried out in `parse_result` and inspected
    // *after* the drain, rather than propagated with `?` or an early `return`.
    let parse_result = loop {
        match dbc.runtime.block_on(client.next_row()) {
            Ok(Some(row)) => match parse_parameter_row(&row, described_count) {
                Ok((index, description, names)) => {
                    if let Some(names) = names {
                        udt_names.push((index, names));
                    }
                    if let Err(e) = collector.accept(index, description) {
                        break Err(e);
                    }
                }
                Err(e) => break Err(e),
            },
            Ok(None) => break Ok(()),
            Err(e) => return fail_with_tds(dbc, stmt, statement_handle, client, &e),
        }
    };

    if let Err(e) = dbc.runtime.block_on(client.close_query()) {
        return fail_with_tds(dbc, stmt, statement_handle, client, &e);
    }

    let mut descriptions = match parse_result.and_then(|()| collector.finish()) {
        Ok(descriptions) => descriptions,
        Err(e) => {
            return fail_metadata_response(dbc, stmt, client, &e);
        }
    };

    // `{? = call ...}` puts the procedure's return status in parameter 1. The
    // server never describes it — it is not an argument — so it is prepended
    // here as the integer msodbcsql reports for it (measured: SQL_INTEGER,
    // precision 10, scale 0, nullable).
    if return_status {
        descriptions.insert(0, RETURN_STATUS_DESCRIPTION);
        // The insert shifts every described marker one ordinal to the right.
        for (index, _) in &mut udt_names {
            *index += 1;
        }
    }

    // Sorted once here so `refine_ipd` can binary-search instead of scanning:
    // it replays this list for every cached answer, so a describe-all pass
    // over N markers would otherwise cost O(N^3) ordinal comparisons - 62.6M
    // at 500 UDT placeholders. `sp_describe_undeclared_parameters` rows are
    // not promised in ordinal order, so this cannot assume the push order.
    udt_names.sort_unstable_by_key(|(index, _)| *index);

    finish_describe_param(
        dbc,
        stmt,
        client,
        descriptions,
        udt_names,
        parameter_number,
        data_type_ptr,
        parameter_size_ptr,
        decimal_digits_ptr,
        nullable_ptr,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_describe_param(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    mut client: WireLease,
    descriptions: Vec<ParameterDescription>,
    udt_names: Vec<(usize, Arc<UdtNames>)>,
    parameter_number: SqlUSmallInt,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) -> SqlReturn {
    let info_messages = client.take_info_messages();
    dbc.return_lease_and_publish(client, LeaseReturn::Release, |_| {
        let Ok(mut stmt_state) = stmt.inner.lock() else {
            error!("SQLDescribeParam: stmt mutex poisoned storing metadata");
            return SQL_ERROR;
        };
        stmt_state.parameter_metadata = descriptions.clone();
        stmt_state.parameter_udt_names = udt_names.clone();
        stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
        let has_info = post_tds_info_messages(&mut stmt_state, &info_messages);

        let Some(description) = stmt_state
            .parameter_metadata
            .get(usize::from(parameter_number) - 1)
            .copied()
        else {
            post_diag(&mut stmt_state, ERR_INVALID_DESCRIPTOR_INDEX);
            return SQL_ERROR;
        };
        // Dropped before refine_ipd locks the IPD: this crate never holds a
        // STMT lock while acquiring a DESC lock (see bind_col.rs's rationale).
        drop(stmt_state);
        if refine_ipd(stmt, &descriptions, &udt_names) != SQL_SUCCESS {
            return post_refine_failure(stmt);
        }
        write_description(
            description,
            data_type_ptr,
            parameter_size_ptr,
            decimal_digits_ptr,
            nullable_ptr,
        );

        if has_info {
            SQL_SUCCESS_WITH_INFO
        } else {
            SQL_SUCCESS
        }
    })
    .unwrap_or_else(|| fail_lost_describe_session(stmt))
}

fn fail_lost_describe_session(stmt: &StmtHandle) -> SqlReturn {
    error!("SQLDescribeParam: the session ended before parameter metadata was recorded");
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
        post_diag(&mut stmt_state, ERR_CONNECTION_DOES_NOT_EXIST);
    }
    SQL_ERROR
}

/// Refines `stmt`'s IPD records from server-described `descriptions` — one
/// per marker ordinal, in order — filling in whatever `SQLBindParameter`
/// has not already set: `sp_describe_undeclared_parameters` is informational
/// (ODBC's `SQLDescribeParam` never mutates bind behavior), so a marker the
/// application has explicitly bound is left untouched rather than
/// overridden. Refining an already-bound marker would both silently change
/// what `SQLExecute` sends for a type the application explicitly chose, and
/// bypass the `is_supported_conversion` gate `SQLBindParameter` enforces at
/// bind time.
///
/// Guarded by `DescRecord::explicitly_bound`, not `concise_type != 0`: this
/// function's own write below leaves `concise_type` non-zero too, so the
/// concise type alone can't tell "the application chose this" apart from "a
/// previous `SQLDescribeParam` filled this in" — and a re-`SQLPrepare` only
/// resets `parameter_metadata`/the prepared handle, never the IPD's records,
/// so a marker this function refined on an earlier prepare must still be
/// refreshable on the next one. Grows the IPD to cover every described
/// marker but never shrinks it, so an application that grew the IPD further
/// itself (`SQLSetDescField(IPD, 0, SQL_DESC_COUNT, ...)`) keeps that choice.
///
/// `ParameterDescription` carries no parameter direction or name — the
/// server doesn't determine either from `sp_describe_undeclared_parameters`
/// — so `SQL_DESC_PARAMETER_TYPE` and `SQL_DESC_NAME` are left exactly as
/// `SQLBindParameter` (or the record's un-bound default) set them.
///
/// Call only after the STMT lock has been dropped (see `bind_col.rs`'s
/// locking-order rationale). Failure is reported, not swallowed: the UDT
/// identity this writes is the only source of `SQL_CA_SS_UDT_TYPE_NAME` on the
/// describe-before-bind route, so answering `SQL_SUCCESS` after it failed would
/// surface later as a misleading missing-name error at execute, or reuse a
/// stale prepared declaration. Both call sites route a failure through
/// `post_refine_failure` and skip `write_description`. Matches
/// `clear_auto_filled_udt_names`, which propagates its own poisoned-mutex
/// failure for the same reason.
///
/// INVARIANT: `udt_names` is sorted by ordinal. This function is replayed for
/// every cached answer, so it binary-searches rather than scanning - a linear
/// scan made a describe-all pass over N markers cost O(N^3) comparisons.
/// `sql_describe_param_safe` sorts once before caching; the `debug_assert`
/// below catches any future caller that forgets.
fn refine_ipd(
    stmt: &StmtHandle,
    descriptions: &[ParameterDescription],
    udt_names: &[(usize, Arc<UdtNames>)],
) -> SqlReturn {
    debug_assert!(
        udt_names.windows(2).all(|w| w[0].0 <= w[1].0),
        "refine_ipd requires udt_names sorted by ordinal for binary search"
    );
    let desc = unsafe { handle_from_raw::<DescHandle>(stmt.ipd) };
    let Ok(mut desc_state) = desc.inner.lock() else {
        error!("SQLDescribeParam: ipd mutex poisoned; parameter metadata left unrefined");
        return SQL_ERROR;
    };
    let target_count = desc_state.records.len().max(descriptions.len());
    desc_state.set_record_count(target_count, desc.kind);
    let mut first_changed = None;
    for (i, description) in descriptions.iter().enumerate() {
        let record_number = SqlSmallInt::try_from(i + 1).unwrap_or(SqlSmallInt::MAX);
        let Some(record) = desc_state.record_mut(record_number) else {
            continue;
        };
        if record.explicitly_bound {
            // Bound by SQLBindParameter or SQLSetDescField/SQLSetDescRec —
            // informational metadata must not override an application's
            // explicit choice.
            continue;
        }
        let previous = record.parameter_definition();
        record.concise_type = description.data_type;
        record.datetime_interval_code = datetime_interval_code_for(description.data_type);
        record.scale = description.decimal_digits;
        record.nullable = description.nullable;
        if parameter_size_is_precision(description.data_type) {
            record.precision =
                SqlSmallInt::try_from(description.parameter_size).unwrap_or(SqlSmallInt::MAX);
            record.length = 0;
        } else if record.datetime_interval_code != 0 {
            // Per ODBC's "Decimal Digits" appendix ("All datetime types" ->
            // PRECISION): see `BoundParam::write_to_records`'s identical fix
            // for the same split.
            record.precision = description.decimal_digits;
            record.length = description.parameter_size;
        } else {
            record.length = description.parameter_size;
            record.precision = 0;
        }
        // The server is the only source for a UDT's name when the application
        // has not supplied one, matching msodbcsql's `AutoFillIPD`. The merge
        // is per part, because provenance is: a part the application set wins,
        // the same way an explicit bind does above; an unclaimed one is
        // replaced, since a re-`SQLPrepare` keeps IPD records and the previous
        // name may belong to a different statement's marker.
        let described = udt_names
            .binary_search_by_key(&i, |(index, _)| *index)
            .ok()
            .map(|position| &udt_names[position].1);
        // Nothing described and nothing stored: the overwhelmingly common
        // case, every marker on a statement with no UDT in it. Skipping is
        // behaviour-preserving - the merge below would copy empty into empty
        // and the cleanup would undo it - but the merge allocates an
        // `Arc<UdtNames>` to do it, and `refine_ipd` is replayed for every
        // cache-served describe answer (`:189`), so not skipping costs ~N^2
        // allocations across a describe-all pass over N non-UDT markers.
        //
        // A claim always accompanies a stored identity (`set_user_type_name`
        // creates the record before claiming; both clears drop the record only
        // when nothing is claimed), so this cannot skip a record with live claims.
        debug_assert!(
            record.udt_names.is_some() || record.udt_name_claimed == UdtNameClaims::default(),
            "a claimed UDT name part must have a record to live on"
        );
        if described.is_some() || record.udt_names.is_some() {
            merge_udt_identity(record, described);
        }
        if previous != record.parameter_definition() {
            first_changed.get_or_insert(i + 1);
        }
    }
    drop(desc_state);
    if let Some(first_changed) = first_changed
        && stmt.invalidate_parameter_definition(first_changed).is_err()
    {
        error!("SQLDescribeParam: failed invalidating refined parameter definition");
        return SQL_ERROR;
    }
    SQL_SUCCESS
}

/// Merges a described UDT or TVP identity into one IPD record, per field.
///
/// A part the application claimed through `SQLSetDescField` wins; an unclaimed
/// one takes the describe's value, or is emptied when the describe reports no
/// user-defined type at this ordinal. Only the caller's guard decides whether
/// there is anything to merge at all - see the allocation note there.
fn merge_udt_identity(record: &mut DescRecord, described: Option<&Arc<UdtNames>>) {
    let empty = UdtNames::default();
    // A describe reporting no UDT here clears the unclaimed parts rather than
    // discarding the record: it may still carry claimed parts, or the
    // echo-only assembly name, which no describe restores.
    let fresh = described.map_or(&empty, |names| &**names);
    let claims = record.udt_name_claimed;
    // Steady state: a replay after the first call finds the record already
    // holding exactly this identity, so there is nothing to write. Comparing
    // the stored identity fields costs no allocation, where rebuilding them cost one
    // owned copy per marker per cache-served answer - O(N^2) across a
    // describe-all pass.
    let merged = |part: fn(&UdtNames) -> &String, claimed: bool| -> &str {
        if claimed {
            record.udt_names.as_deref().map_or("", |n| part(n))
        } else {
            part(fresh)
        }
    };
    let unchanged = record.udt_names.as_ref().is_some_and(|current| {
        current.catalog == merged(|n| &n.catalog, claims.catalog)
            && current.schema == merged(|n| &n.schema, claims.schema)
            && current.type_name == merged(|n| &n.type_name, claims.type_name)
            && current.tvp_type_name == merged(|n| &n.tvp_type_name, claims.tvp_type_name)
    });
    if !unchanged {
        // Nothing of the application's to preserve: share the describe's
        // identity rather than copying its strings per marker.
        if let Some(described) = described
            && claims.none()
            && record
                .udt_names
                .as_ref()
                .is_none_or(|n| n.assembly_type_name.is_empty())
            && record
                .udt_names
                .as_ref()
                .is_none_or(|n| n.tvp_type_name.is_empty())
        {
            record.udt_names = Some(Arc::clone(described));
        } else {
            let names = Arc::make_mut(record.udt_names.get_or_insert_with(Default::default));
            // This driver does not read the assembly-qualified column (see
            // `read_user_type_names`), so an application's survives the refresh
            // of the parts around it.
            if !claims.catalog {
                names.catalog.clone_from(&fresh.catalog);
            }
            if !claims.schema {
                names.schema.clone_from(&fresh.schema);
            }
            if !claims.type_name {
                names.type_name.clone_from(&fresh.type_name);
            }
            if !claims.tvp_type_name {
                names.tvp_type_name.clone_from(&fresh.tvp_type_name);
            }
        }
    }
    // Nothing left worth carrying: no claimed part, nothing described, no
    // assembly name to echo.
    if record.udt_names.as_ref().is_some_and(|n| {
        claims.none()
            && n.assembly_type_name.is_empty()
            && n.catalog.is_empty()
            && n.schema.is_empty()
            && n.type_name.is_empty()
            && n.tvp_type_name.is_empty()
    }) {
        record.udt_names = None;
    }
}

/// Posts the diagnostic for a failed `refine_ipd` and returns `SQL_ERROR`.
///
/// The STMT lock is taken here rather than passed in: `refine_ipd` runs with it
/// released, since this crate never holds a STMT lock while acquiring a DESC
/// lock. Same shape as `SQLPrepareW`'s poisoned-IPD exit.
fn post_refine_failure(stmt: &StmtHandle) -> SqlReturn {
    if let Ok(mut stmt_state) = stmt.inner.lock() {
        post_sql_error(
            &mut stmt_state,
            SQLSTATE_HY000,
            0,
            "Internal error refining parameter metadata",
        );
    }
    SQL_ERROR
}

fn fail_metadata_response(
    dbc: &crate::handles::DbcHandle,
    stmt: &StmtHandle,
    mut client: WireLease,
    message: &str,
) -> SqlReturn {
    let info_messages = client.take_info_messages();
    dbc.return_lease_and_publish(client, LeaseReturn::Release, |_| {
        if let Ok(mut stmt_state) = stmt.inner.lock() {
            post_sql_error(
                &mut stmt_state,
                SQLSTATE_HY000,
                0,
                format!("Invalid parameter metadata returned by SQL Server: {message}"),
            );
            post_tds_info_messages(&mut stmt_state, &info_messages);
            stmt_state.clear_state(STMT_STATE_EXEC_STARTED);
        }
        SQL_ERROR
    })
    .unwrap_or_else(|| fail_lost_describe_session(stmt))
}

/// The `@tsql` argument of `sp_describe_undeclared_parameters`, which is
/// declared `nvarchar(max)` — a sized `nvarchar` would truncate a long
/// statement.
fn metadata_request_value(sql: String) -> SqlType {
    SqlType::NVarcharMax(Some(SqlString::from_utf8_string(sql)))
}

fn write_description(
    description: ParameterDescription,
    data_type_ptr: *mut SqlSmallInt,
    parameter_size_ptr: *mut SqlULen,
    decimal_digits_ptr: *mut SqlSmallInt,
    nullable_ptr: *mut SqlSmallInt,
) {
    unsafe { write_if_some(data_type_ptr, description.data_type) };
    unsafe { write_if_some(parameter_size_ptr, description.parameter_size) };
    unsafe { write_if_some(decimal_digits_ptr, description.decimal_digits) };
    unsafe { write_if_some(nullable_ptr, description.nullable) };
}

fn parse_parameter_row(
    row: &[ColumnValues],
    marker_count: usize,
) -> Result<(usize, ParameterDescription, Option<Arc<UdtNames>>), String> {
    let ordinal = read_i32(row, PARAMETER_ORDINAL, "parameter_ordinal")?;
    let index = usize::try_from(ordinal)
        .ok()
        .and_then(|value| value.checked_sub(1))
        .filter(|index| *index < marker_count)
        .ok_or_else(|| format!("invalid parameter ordinal {ordinal}"))?;

    let type_id = read_i32(row, SUGGESTED_TDS_TYPE_ID, "suggested_tds_type_id")?;
    let type_id = u8::try_from(type_id).map_err(|_| format!("invalid TDS type id {type_id}"))?;
    let data_type =
        TdsDataType::try_from(type_id).map_err(|_| format!("unknown TDS type id {type_id:#x}"))?;
    let length = read_i32(row, SUGGESTED_TDS_LENGTH, "suggested_tds_length")?;
    let precision = read_optional_u8(row, SUGGESTED_PRECISION, "suggested_precision")?;
    let scale = read_optional_u8(row, SUGGESTED_SCALE, "suggested_scale")?;

    let description = describe_tds_type(data_type, length, precision, scale)?;
    let user_type_names = read_user_type_names(row, description.data_type);
    Ok((index, description, user_type_names))
}

fn describe_tds_type(
    data_type: TdsDataType,
    length: i32,
    precision: Option<u8>,
    scale: Option<u8>,
) -> Result<ParameterDescription, String> {
    let (data_type, parameter_size, decimal_digits) = match data_type {
        TdsDataType::Bit | TdsDataType::BitN => (SQL_BIT, 1, 0),
        TdsDataType::Int1 => (SQL_TINYINT, 3, 0),
        TdsDataType::Int2 => (SQL_SMALLINT, 5, 0),
        TdsDataType::Int4 => (SQL_INTEGER, 10, 0),
        TdsDataType::Int8 => (SQL_BIGINT, 19, 0),
        TdsDataType::IntN => match length {
            1 => (SQL_TINYINT, 3, 0),
            2 => (SQL_SMALLINT, 5, 0),
            4 => (SQL_INTEGER, 10, 0),
            8 => (SQL_BIGINT, 19, 0),
            _ => return Err(format!("invalid INTN length {length}")),
        },
        TdsDataType::Flt4 => (SQL_REAL, float_precision(SQL_REAL), 0),
        TdsDataType::Flt8 => (SQL_FLOAT, float_precision(SQL_FLOAT), 0),
        TdsDataType::FltN => match length {
            4 => (SQL_REAL, float_precision(SQL_REAL), 0),
            8 => (SQL_FLOAT, float_precision(SQL_FLOAT), 0),
            _ => return Err(format!("invalid FLTN length {length}")),
        },
        TdsDataType::Decimal | TdsDataType::DecimalN => {
            let (precision, scale) = required_precision_scale(precision, scale)?;
            (
                SQL_DECIMAL,
                SqlULen::from(precision),
                SqlSmallInt::from(scale),
            )
        }
        TdsDataType::Numeric | TdsDataType::NumericN => {
            let (precision, scale) = required_precision_scale(precision, scale)?;
            (
                SQL_NUMERIC,
                SqlULen::from(precision),
                SqlSmallInt::from(scale),
            )
        }
        TdsDataType::Money | TdsDataType::MoneyN if length == 8 => (SQL_DECIMAL, 19, 4),
        TdsDataType::Money4 | TdsDataType::MoneyN if length == 4 => (SQL_DECIMAL, 10, 4),
        TdsDataType::Money | TdsDataType::Money4 | TdsDataType::MoneyN => {
            return Err(format!("invalid money length {length}"));
        }
        TdsDataType::DateN => (SQL_TYPE_DATE, 10, 0),
        TdsDataType::TimeN => {
            let scale = required_temporal_scale(scale)?;
            let size = if scale == 0 {
                8
            } else {
                9 + SqlULen::from(scale)
            };
            (SQL_SS_TIME2, size, SqlSmallInt::from(scale))
        }
        // datetime and smalldatetime both surface as `SQL_TYPE_TIMESTAMP` with
        // the fixed precision/scale msodbcsql reports
        // (`Sql/Ntdbms/sqlncli/sqlctokn.cpp`). Neither driver records the
        // original server type name, so re-binding this description declares
        // `datetime2(3)`/`datetime2(0)` rather than the legacy type.
        TdsDataType::DateTime => (SQL_TYPE_TIMESTAMP, 23, 3),
        TdsDataType::DateTim4 => (SQL_TYPE_TIMESTAMP, 16, 0),
        TdsDataType::DateTimeN => match length {
            8 => (SQL_TYPE_TIMESTAMP, 23, 3),
            4 => (SQL_TYPE_TIMESTAMP, 16, 0),
            _ => return Err(format!("invalid DATETIMN length {length}")),
        },
        TdsDataType::DateTime2N => {
            let scale = required_temporal_scale(scale)?;
            let size = if scale == 0 {
                19
            } else {
                20 + SqlULen::from(scale)
            };
            (SQL_TYPE_TIMESTAMP, size, SqlSmallInt::from(scale))
        }
        TdsDataType::DateTimeOffsetN => {
            let scale = required_temporal_scale(scale)?;
            let size = if scale == 0 {
                26
            } else {
                27 + SqlULen::from(scale)
            };
            (SQL_SS_TIMESTAMPOFFSET, size, SqlSmallInt::from(scale))
        }
        TdsDataType::Guid => (SQL_GUID, 36, 0),
        TdsDataType::Char | TdsDataType::BigChar => (SQL_CHAR, parameter_length(length, false)?, 0),
        TdsDataType::VarChar | TdsDataType::BigVarChar => {
            (SQL_VARCHAR, parameter_length(length, false)?, 0)
        }
        TdsDataType::Text => (SQL_LONGVARCHAR, parameter_length(length, false)?, 0),
        TdsDataType::NChar => (SQL_WCHAR, parameter_length(length, true)?, 0),
        TdsDataType::NVarChar => (SQL_WVARCHAR, parameter_length(length, true)?, 0),
        TdsDataType::NText => (SQL_WLONGVARCHAR, parameter_length(length, true)?, 0),
        TdsDataType::Binary | TdsDataType::BigBinary => {
            (SQL_BINARY, parameter_length(length, false)?, 0)
        }
        TdsDataType::VarBinary | TdsDataType::BigVarBinary => {
            (SQL_VARBINARY, parameter_length(length, false)?, 0)
        }
        TdsDataType::Image => (SQL_LONGVARBINARY, parameter_length(length, false)?, 0),
        TdsDataType::SsVariant => (SQL_SS_VARIANT, 8000, 0),
        // Although `suggested_tds_length` carries CLR MAX_BYTE_SIZE, retail
        // msodbcsql 18.6.2.1 reports ParameterSize 0 for bounded and unbounded
        // UDT parameters. Result columns report the bounded size.
        TdsDataType::Udt => (SQL_SS_UDT, 0, 0),
        // XML is unbounded; a table type has no meaningful column size at all.
        TdsDataType::Xml => (SQL_SS_XML, 0, 0),
        TdsDataType::SqlTable => (SQL_SS_TABLE, 0, 0),
        // Neither of the next two arms fires against a shipping server. On SQL
        // Server 2025 RTM-CU1 (17.0.4006) `sp_describe_undeclared_parameters`
        // reports both `json` and `vector(n)` as `varchar(max)` (TDS id 167),
        // whether inferred from a column or from an explicit `CAST`; only `xml`
        // comes back as its own id (241). These arms are forward-looking, which
        // is also why there is no e2e case for either -- and it means the
        // `ColumnSize` <-> dimension round trip between `vector_user_size` here
        // and `vector_metadata` in `conversion::param_convert` has not been
        // checked against real server output. Do not "fix" the mapping against
        // an assumption about what the server emits.
        //
        // msodbcsql has no dedicated `json` ODBC type, so `json` surfaces as an
        // unbounded wide character type, matching how the value is exchanged.
        TdsDataType::Json => (SQL_WLONGVARCHAR, 0, 0),
        TdsDataType::Vector => {
            let base_type = scale.ok_or("suggested_scale is NULL for a vector")?;
            (
                SQL_SS_VECTOR,
                vector_user_size(length, base_type)?,
                SqlSmallInt::from(base_type),
            )
        }
        TdsDataType::Void | TdsDataType::None => {
            return Err(format!("unsupported inferred TDS type {data_type:?}"));
        }
    };

    Ok(ParameterDescription {
        data_type,
        parameter_size,
        decimal_digits,
        // `sp_describe_undeclared_parameters` never reports an inferred
        // parameter as NOT NULL, and msodbcsql hard-codes `SQL_NULLABLE` for
        // every row it processes (`Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp`,
        // `CImpODBCIObtainParameterMetadata::ProcessRow`).
        nullable: SQL_NULLABLE,
    })
}

/// ODBC 3.x reports binary precision for the approximate numeric types.
fn float_precision(data_type: SqlSmallInt) -> SqlULen {
    match data_type {
        SQL_REAL => 24,
        SQL_FLOAT => 53,
        _ => {
            debug_assert!(false, "float_precision called with {data_type}");
            53
        }
    }
}

/// A decimal always carries a precision and scale; a NULL in either column means
/// the row does not describe the type it claims to, which must not silently
/// become `decimal(0,0)`.
fn required_precision_scale(precision: Option<u8>, scale: Option<u8>) -> Result<(u8, u8), String> {
    let precision = precision.ok_or("suggested_precision is NULL for a decimal")?;
    let scale = scale.ok_or("suggested_scale is NULL for a decimal")?;
    if !(1..=38).contains(&precision) || scale > precision {
        return Err(format!("invalid precision/scale {precision},{scale}"));
    }
    Ok((precision, scale))
}

/// Likewise, a scale-bearing temporal type without a scale would silently
/// report `time(0)`/`datetime2(0)` and the wrong parameter size.
fn required_temporal_scale(scale: Option<u8>) -> Result<u8, String> {
    let scale = scale.ok_or("suggested_scale is NULL for a temporal type")?;
    if scale > 7 {
        return Err(format!("invalid temporal scale {scale}"));
    }
    Ok(scale)
}

/// Converts a TDS wire length into the ODBC `ParameterSize`.
///
/// A PLP length (`0xFFFF`, or `-1` once widened) means `*(max)`, which is
/// reported as 0 -- matching msodbcsql, whose unbounded sentinel
/// `SQL_PREC_UNLIMITED` *is* 0 (`Sql/Ntdbms/sqlncli/tds/tds.h`), as is the
/// public `SQL_SS_LENGTH_UNLIMITED` (`msodbcsql.h`). Verified against msodbcsql
/// 18.6.2.1 in the e2e parity run. This matches `describe_col::column_size`.
/// `unicode` lengths are byte counts, so they halve into characters.
fn parameter_length(length: i32, unicode: bool) -> Result<SqlULen, String> {
    if length == -1 || length == i32::from(u16::MAX) {
        return Ok(0);
    }
    let length = SqlULen::try_from(length).map_err(|_| format!("invalid TDS length {length}"))?;
    Ok(if unicode { length / 2 } else { length })
}

/// Converts a vector's TDS payload length into the client buffer size ODBC
/// reports: a [`SqlSsVectorLayout`] header plus one
/// [`SQL_SS_VECTOR_ELEMENT_SIZE`] element per dimension.
///
/// The TDS element width follows the server-side base type (4 bytes for
/// float32, 2 for float16) while the client always exchanges 4-byte floats, so
/// the two widths are deliberately different.
fn vector_user_size(length: i32, base_type: u8) -> Result<SqlULen, String> {
    const VECTOR_HEADER_SIZE: SqlULen = 8;
    let tds_element_size = match base_type {
        0 => 4,
        1 => 2,
        _ => return Err(format!("unsupported vector base type {base_type}")),
    };
    let length =
        SqlULen::try_from(length).map_err(|_| format!("invalid vector length {length}"))?;
    let payload = length
        .checked_sub(VECTOR_HEADER_SIZE)
        .ok_or_else(|| format!("invalid vector length {length}"))?;
    Ok((payload / tds_element_size) * SQL_SS_VECTOR_ELEMENT_SIZE
        + std::mem::size_of::<SqlSsVectorLayout>())
}

fn read_i32(row: &[ColumnValues], index: usize, name: &str) -> Result<i32, String> {
    match row.get(index) {
        Some(ColumnValues::TinyInt(value)) => Ok(i32::from(*value)),
        Some(ColumnValues::SmallInt(value)) => Ok(i32::from(*value)),
        Some(ColumnValues::Int(value)) => Ok(*value),
        Some(ColumnValues::BigInt(value)) => {
            i32::try_from(*value).map_err(|_| format!("{name} is out of range"))
        }
        other => Err(format!("{name} must be an integer, got {other:?}")),
    }
}

/// Reads a precision/scale column.
///
/// `sp_describe_undeclared_parameters` returns NULL for types that have no
/// precision or scale, so the NULL is preserved rather than flattened to `0`:
/// the arms that genuinely need one reject a missing value instead of
/// reporting a plausible-looking `decimal(0,0)` or `time(0)`.
fn read_optional_u8(row: &[ColumnValues], index: usize, name: &str) -> Result<Option<u8>, String> {
    match row.get(index) {
        Some(ColumnValues::Null) => Ok(None),
        _ => u8::try_from(read_i32(row, index, name)?)
            .map(Some)
            .map_err(|_| format!("{name} is out of range")),
    }
}

/// Reads an optional character column, flattening SQL NULL and the empty
/// string to `None` so an absent name part is never sent as a zero-length one.
fn read_optional_string(row: &[ColumnValues], index: usize) -> Option<String> {
    match row.get(index) {
        Some(ColumnValues::String(value)) => {
            let text = value.to_utf8_string();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// The server-side type identity for a described `udt` or table-valued
/// (`SQL_SS_TABLE`) parameter, or `None` for every other type. Both carry a
/// three-part (catalog / schema / type) name in the same
/// `suggested_user_type_*` columns; catalog and schema share IPD storage, while
/// their type-name fields remain distinct as in msodbcsql. A TVP has no
/// assembly-qualified name, which is left empty exactly as it is for a UDT.
fn read_user_type_names(row: &[ColumnValues], data_type: SqlSmallInt) -> Option<Arc<UdtNames>> {
    if !matches!(data_type, SQL_SS_UDT | SQL_SS_TABLE) {
        return None;
    }
    let type_name = read_optional_string(row, SUGGESTED_USER_TYPE_NAME)?;
    let (udt_type_name, tvp_type_name) = if data_type == SQL_SS_TABLE {
        (String::new(), type_name)
    } else {
        (type_name, String::new())
    };
    Some(Arc::new(UdtNames {
        catalog: read_optional_string(row, SUGGESTED_USER_TYPE_DATABASE).unwrap_or_default(),
        schema: read_optional_string(row, SUGGESTED_USER_TYPE_SCHEMA).unwrap_or_default(),
        type_name: udt_type_name,
        tvp_type_name,
        // Left empty by choice, not because the server is silent:
        // `sp_describe_undeclared_parameters` does return
        // `suggested_assembly_qualified_type_name` (0-based column 11), and
        // msodbcsql even reads it (`sqlcdesc.cpp:9155-9162`). But it reads it
        // into a scratch `FRS_Format` field and never adds it to the IPD name
        // pool the way it does the catalog/schema/type parts, so the field
        // reads back empty there too. Since the parameter `TYPE_INFO` has no
        // slot for an assembly name either, reading the column would buy
        // nothing and would overwrite whatever the application set.
        assembly_type_name: String::new(),
    }))
}

/// Places parsed metadata rows into their ordinal slots.
///
/// `sp_describe_undeclared_parameters` is expected to return exactly one row per
/// marker; a missing, duplicated, or out-of-range ordinal means the result set
/// does not describe the statement that was prepared, which must fail rather
/// than leave a parameter silently undescribed.
struct DescriptionCollector {
    slots: Vec<Option<ParameterDescription>>,
}

impl DescriptionCollector {
    fn new(marker_count: usize) -> Self {
        Self {
            slots: vec![None; marker_count],
        }
    }

    fn accept(&mut self, index: usize, description: ParameterDescription) -> Result<(), String> {
        // Unreachable in production: `parse_parameter_row` already filters on
        // the same `marker_count` this collector was built with. Kept so
        // `accept` is total rather than panicking if that filter ever moves.
        let Some(slot) = self.slots.get_mut(index) else {
            return Err(format!("parameter ordinal {} is out of range", index + 1));
        };
        if slot.replace(description).is_some() {
            return Err(format!("duplicate parameter ordinal {}", index + 1));
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<ParameterDescription>, String> {
        self.slots
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                value.ok_or_else(|| format!("missing metadata for parameter {}", index + 1))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handles::desc::UdtNameClaims;

    /// `SQLSetDescField` for one `SQL_CA_SS_UDT_*` name on record 1, so tests
    /// exercise `set_user_type_name`'s provenance claim rather than reaching past it.
    fn set_udt_name_field(ipd: SqlHandle, field: SqlUSmallInt, value: &str) {
        let mut wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            crate::api::set_desc_field::sql_set_desc_field_w(
                ipd,
                1,
                field as SqlSmallInt,
                wide.as_mut_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        };
        assert_eq!(ret, SQL_SUCCESS);
    }
    use crate::test_support::TestHandles;
    use mssql_tds::connection::tds_client::PreparedStatement;

    fn row(
        ordinal: i32,
        data_type: TdsDataType,
        length: i32,
        precision: u8,
        scale: u8,
    ) -> Vec<ColumnValues> {
        let mut row = vec![ColumnValues::Null; 24];
        row[PARAMETER_ORDINAL] = ColumnValues::Int(ordinal);
        row[SUGGESTED_PRECISION] = ColumnValues::TinyInt(precision);
        row[SUGGESTED_SCALE] = ColumnValues::TinyInt(scale);
        row[SUGGESTED_TDS_TYPE_ID] = ColumnValues::Int(i32::from(data_type as u8));
        row[SUGGESTED_TDS_LENGTH] = ColumnValues::Int(length);
        row
    }

    #[test]
    fn null_handle_returns_invalid_handle() {
        let rc = unsafe {
            sql_describe_param(
                SQL_NULL_HANDLE,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_INVALID_HANDLE);
    }

    #[test]
    fn unprepared_statement_returns_hy010() {
        let h = TestHandles::with_env_dbc_stmt();
        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_ERROR);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_HY010
        );
    }

    /// `SQL_ATTR_QUERY_TIMEOUT` must bound `SQLDescribeParam`'s
    /// `sp_describe_undeclared_parameters` round trip.
    ///
    /// The ODBC reference page for `SQLDescribeParam` does not list `HYT00`,
    /// but msodbcsql bounds this path anyway — `SQLDescribeParam` reaches
    /// `AutoFillIPD`, which reads `GetQueryTimeOut(lpstmt)`
    /// (`sqlcdesc.cpp:9379`) — so matching it is a parity requirement, not a
    /// discretionary extra. Delays the RPC response itself (via
    /// `RPC_DELAY_KEY`), so this fails if the timeout stops reaching the RPC's
    /// own `ExecuteOptions` (mssql-rs#466).
    #[test]
    fn describe_param_query_timeout_bounds_a_longer_server_delay() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        const RESPONSE_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        // Comfortably above STMT_TIMEOUT_SECS plus connection/RTT overhead,
        // comfortably below RESPONSE_DELAY — the gap is what proves the
        // statement timeout, not the server delay, ended the wait.
        const BOUND: Duration = Duration::from_secs(5);

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mock_server =
            crate::test_support::connect_mock_server(dbc, "SELECT 1", QueryResponse::select_one());
        mock_server.set_rpc_delay(RESPONSE_DELAY);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                original_sql: "SELECT ?".to_string(),
                marker_count: 1,
            });
            state.query_timeout = STMT_TIMEOUT_SECS;
        }

        let started = Instant::now();
        let rc = sql_describe_param_safe(
            h.stmt,
            stmt,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let elapsed = started.elapsed();

        assert_eq!(rc, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLDescribeParam took {elapsed:?} — a {STMT_TIMEOUT_SECS}s SQL_ATTR_QUERY_TIMEOUT \
             must bound the wait well below the server's {RESPONSE_DELAY:?} delay"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "a query-timeout expiry must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
    }

    /// The AC2 counterpart to the test above: `SQL_ATTR_QUERY_TIMEOUT` must
    /// also bound the implicit transaction begin that precedes the metadata
    /// RPC. The sibling only delays the RPC response, so reverting the
    /// pre-execute arguments to `0` left it green; this delays only the Begin
    /// request.
    #[test]
    fn describe_param_query_timeout_bounds_a_delayed_implicit_transaction_begin() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        const BEGIN_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        const BOUND: Duration = Duration::from_secs(5);

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mock_server =
            crate::test_support::connect_mock_server(dbc, "SELECT 1", QueryResponse::select_one());
        mock_server.set_tm_begin_delay(BEGIN_DELAY);
        dbc.inner.lock().unwrap().autocommit = false;

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                original_sql: "SELECT ?".to_string(),
                marker_count: 1,
            });
            state.query_timeout = STMT_TIMEOUT_SECS;
        }

        let started = Instant::now();
        let rc = sql_describe_param_safe(
            h.stmt,
            stmt,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let elapsed = started.elapsed();

        assert_eq!(rc, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLDescribeParam took {elapsed:?} — a {STMT_TIMEOUT_SECS}s SQL_ATTR_QUERY_TIMEOUT \
             must bound the implicit transaction begin well below the server's \
             {BEGIN_DELAY:?} delay"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "a query-timeout expiry must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
    }

    /// The `SQLDescribeParam` counterpart to `catalog.rs`'s
    /// `catalog_query_timeout_exhausted_by_unprepare_fails_before_sending`:
    /// a swallowed best-effort unprepare timeout must leave the budget
    /// exhausted and stop the call before the metadata RPC is sent.
    #[test]
    fn describe_param_query_timeout_exhausted_by_unprepare_fails_before_sending() {
        use crate::handles::dbc::DbcHandle;
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        const RESPONSE_DELAY: Duration = Duration::from_secs(8);
        const STMT_TIMEOUT_SECS: u32 = 1;
        // A sanity bound, not the discriminator: the call must finish far
        // inside the server's delay. What this test actually pins down is the
        // budget-exhausted arm itself — a bypassed deduction also fails fast
        // here, so that would not show up as a timing difference.
        const BOUND: Duration = Duration::from_secs(5);

        let h = TestHandles::with_env_dbc_stmt();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mock_server =
            crate::test_support::connect_mock_server(dbc, "SELECT 1", QueryResponse::select_one());
        mock_server.set_rpc_delay(RESPONSE_DELAY);

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        crate::test_support::arm_pending_unprepare(dbc, stmt);
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                original_sql: "SELECT ?".to_string(),
                marker_count: 1,
            });
            state.query_timeout = STMT_TIMEOUT_SECS;
        }

        let started = Instant::now();
        let rc = sql_describe_param_safe(
            h.stmt,
            stmt,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let elapsed = started.elapsed();

        assert_eq!(rc, SQL_ERROR);
        assert!(
            elapsed < BOUND,
            "SQLDescribeParam took {elapsed:?} — the {STMT_TIMEOUT_SECS}s budget was already \
             spent by the unprepare, so the metadata RPC must not have been sent at all"
        );
        let state = stmt.inner.lock().unwrap();
        assert_eq!(
            state.diag_records[0].sql_state, *b"HYT00",
            "an exhausted budget must report HYT00, got {:?}",
            state.diag_records[0].sql_state
        );
        // This is what makes the test mutation-resistant: the two paths carry
        // different text. Reaching the RPC and timing out there yields
        // "Elapsed: deadline has elapsed", so only the pre-send budget check
        // produces this message.
        assert!(
            state.diag_records[0]
                .message
                .contains("expired before the statement could be sent"),
            "the budget must be found exhausted before the RPC is sent, not by the RPC's own \
             timeout: {}",
            state.diag_records[0].message
        );
    }

    #[test]
    fn invalid_ordinal_returns_07009_without_io() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
        }

        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                2,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_ERROR);
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            SQLSTATE_07009
        );
    }

    #[test]
    fn cached_description_allows_null_output_pointers() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
            state.parameter_metadata.push(ParameterDescription {
                data_type: SQL_INTEGER,
                parameter_size: 10,
                decimal_digits: 0,
                nullable: SQL_NULLABLE,
            });
        }

        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
    }

    /// A cached answer runs no request, so it must not take part in
    /// cancellation; otherwise SQLCancel would latch an open cursor's token.
    #[test]
    fn cached_description_does_not_register_a_cancellable_operation() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
            state.parameter_metadata.push(ParameterDescription {
                data_type: SQL_INTEGER,
                parameter_size: 10,
                decimal_digits: 0,
                nullable: SQL_NULLABLE,
            });
            state.set_state(STMT_STATE_CURSOR_OPEN);
        }
        // An active operation would make a registering describe wait here.
        let _cursor_call = stmt.begin_operation().unwrap();
        let raw = h.stmt as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut data_type = 0;
            let rc = unsafe {
                sql_describe_param(
                    raw as SqlHandle,
                    1,
                    &mut data_type,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            tx.send((rc, data_type)).unwrap();
        });
        let (rc, data_type) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("cached describe waited for the active operation");
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(data_type, SQL_INTEGER);
    }

    /// The cache can fill, and a cursor open, while a describe that missed
    /// it waits to register. A signal then reaches the cursor's token, so the
    /// describe must settle it rather than leave it for the next fetch.
    #[test]
    fn registered_describe_settles_cancellation_over_a_concurrent_cursor() {
        use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
        use std::time::{Duration, Instant};

        for cache_filled in [true, false] {
            let h = TestHandles::with_env_dbc_stmt();
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            let dbc = stmt.parent_dbc();
            let rows = (1..=3)
                .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                .collect();
            let _server = crate::test_support::connect_mock_server(
                dbc,
                "SELECT 1",
                QueryResponse::new(vec![ColumnDefinition::new("", SqlDataType::Int)], rows),
            );
            let sql: Vec<u16> = "SELECT 1".encode_utf16().collect();
            let exec = || unsafe {
                crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), i32::try_from(sql.len()).unwrap())
            };
            assert_eq!(SQL_SUCCESS, exec());
            assert_eq!(
                dbc.inner.lock().unwrap().wire.statement_owner(),
                Some(h.stmt)
            );
            {
                let mut state = stmt.inner.lock().unwrap();
                state.prepared = Some(crate::handles::stmt::PreparedPlan {
                    stmt: PreparedStatement::new("SELECT @P1".to_string()),
                    marker_count: 1,
                    original_sql: String::new(),
                });
                state.parameter_metadata.clear();
                state.diag_records.push(crate::error::DiagRecord::new(
                    *b"01000",
                    0,
                    "first lookup",
                ));
            }

            let raw = h.stmt as usize;
            std::thread::scope(|scope| {
                let deadline = Instant::now() + Duration::from_secs(2);
                let guard = stmt.begin_operation().unwrap();
                let describe = scope.spawn(move || {
                    let mut data_type = 0;
                    unsafe {
                        sql_describe_param(
                            raw as SqlHandle,
                            1,
                            &mut data_type,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        )
                    }
                });
                // The first lookup clears diagnostics before missing.
                while !stmt.inner.lock().unwrap().diag_records.is_empty() {
                    assert!(Instant::now() < deadline, "first lookup did not run");
                    std::thread::yield_now();
                }
                let mut state = stmt.inner.lock().unwrap();
                if cache_filled {
                    state.parameter_metadata.push(ParameterDescription {
                        data_type: SQL_INTEGER,
                        parameter_size: 10,
                        decimal_digits: 0,
                        nullable: SQL_NULLABLE,
                    });
                }
                drop(guard);
                while !stmt.cancellation_state_for_test().0 {
                    assert!(Instant::now() < deadline, "describe did not register");
                    std::thread::yield_now();
                }
                let cancel =
                    scope.spawn(move || unsafe { crate::api::SQLCancel(raw as SqlHandle) });
                while !stmt.cancellation_state_for_test().1 {
                    assert!(Instant::now() < deadline, "cancel did not signal");
                    std::thread::yield_now();
                }
                drop(state);
                assert_eq!(
                    SQL_ERROR,
                    describe.join().unwrap(),
                    "cache_filled={cache_filled}"
                );
                assert_eq!(SQL_SUCCESS, cancel.join().unwrap());
            });

            {
                let state = stmt.inner.lock().unwrap();
                assert!(!state.has_state(STMT_STATE_CURSOR_OPEN));
                let states: Vec<_> = state.diag_records.iter().map(|d| d.sql_state).collect();
                let expected: &[[u8; 5]] = if cache_filled {
                    &[*b"HY008"]
                } else {
                    &[*b"HY010", *b"HY008"]
                };
                assert_eq!(states, expected);
            }
            {
                let state = dbc.inner.lock().unwrap();
                assert!(state.wire.owner().is_none());
                assert!(!state.wire.client().unwrap().is_connection_dead());
            }
            assert_eq!(SQL_SUCCESS, exec());
            for _ in 0..3 {
                assert_eq!(SQL_SUCCESS, unsafe { crate::api::SQLFetch(h.stmt) });
            }
            assert_eq!(SQL_NO_DATA, unsafe { crate::api::SQLFetch(h.stmt) });
        }
    }

    /// A metadata result set that carries no rows exercises the whole error
    /// tail against a scripted server: `advance_to_rows`, the drain loop,
    /// `close_query()`, `collector.finish()` reporting the absent marker, and
    /// `fail_metadata_response`. The connection assertions matter most - a
    /// regression that skips the drain or the client hand-back strands the
    /// connection mid-result and wedges every later operation on it, rather
    /// than merely returning a wrong answer for this call.
    #[test]
    fn empty_metadata_result_set_reports_hy000_and_returns_connection() {
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, info, tds_client_from_tokens,
        };

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let client = tds_client_from_tokens(vec![
            info(50000, 0, "a server message"),
            col_metadata_empty(),
            done_no_more(),
        ]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
        }

        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_ERROR);

        let ss = stmt.inner.lock().unwrap();
        assert_eq!(ss.diag_records[0].sql_state, SQLSTATE_HY000);
        assert!(
            ss.diag_records[0]
                .message
                .contains("missing metadata for parameter 1")
        );
        assert!(
            ss.diag_records
                .iter()
                .any(|d| d.message.contains("a server message"))
        );
        assert!(!ss.has_state(STMT_STATE_EXEC_STARTED));
        drop(ss);

        let ds = dbc.inner.lock().unwrap();
        assert!(ds.wire.client().is_some());
        assert_eq!(ds.wire.statement_owner(), None);
    }

    // Pins the branch `ATempTableParameterCannotBeDescribedButStillBinds` can
    // only observe by outcome: a server error token reaching `fail_with_tds`,
    // and the connection coming back unclaimed so the next call can use it.
    #[test]
    fn a_server_error_during_describe_returns_the_connection_for_reuse() {
        use crate::handles::dbc::DbcHandle;
        use mssql_tds::test_client_support::{done_no_more, sql_error, tds_client_from_tokens};

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        // A server error with no `SERVER_ERROR_TO_SQL_STATE_MAP` entry, so the
        // state comes from the severity tier alone. The live temp-table case
        // measures as 208 (`42S02`, a mapped entry) followed by 11501
        // (`42000`, this fallback); 11529 stands in for the unmapped half
        // here because the mock drives one error token at a time.
        let client = tds_client_from_tokens(vec![
            sql_error(11529, 16, "no metadata could be determined"),
            done_no_more(),
        ]);
        {
            let mut ds = dbc.inner.lock().unwrap();
            ds.wire.put_client_for_test(client);
        }

        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
        }

        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_ERROR);

        let ss = stmt.inner.lock().unwrap();
        // 11529 has no entry in SERVER_ERROR_TO_SQL_STATE_MAP, so the state
        // comes from severity 16 alone. Asserted because mssql-python
        // classifies its exception types off the SQLSTATE.
        assert_eq!(ss.diag_records[0].sql_state, SQLSTATE_42000);
        assert_eq!(ss.diag_records[0].native_error, 11529);
        assert!(
            ss.diag_records
                .iter()
                .any(|d| d.message.contains("no metadata could be determined"))
        );
        assert!(!ss.has_state(STMT_STATE_EXEC_STARTED));
        drop(ss);

        let ds = dbc.inner.lock().unwrap();
        assert!(
            ds.wire.client().is_some(),
            "the client must come back for reuse"
        );
        assert_eq!(ds.wire.statement_owner(), None);
    }

    #[test]
    fn stale_describe_lease_publishes_no_metadata_or_outputs() {
        use crate::handles::dbc::DbcHandle;
        use crate::handles::wire::{ClaimPolicy, WireOwner};
        use mssql_tds::test_client_support::tds_client_from_tokens;

        let h = TestHandles::with_env_dbc_stmt();
        h.mark_dbc_connected();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let old_description = param_description(SQL_VARCHAR, 32, 0, SQL_NULLABLE);
        let new_description = param_description(SQL_INTEGER, 10, 0, SQL_NO_NULLS);

        assert_eq!(refine_ipd(stmt, &[old_description], &[]), SQL_SUCCESS);
        {
            let mut state = stmt.inner.lock().unwrap();
            state.parameter_metadata = vec![old_description];
            state.parameter_udt_names = Vec::new();
            state.set_state(STMT_STATE_EXEC_STARTED);
        }

        let lease = {
            let mut state = dbc.inner.lock().unwrap();
            state
                .wire
                .put_client_for_test(tds_client_from_tokens(Vec::new()));
            state
                .wire
                .claim(WireOwner::Statement(h.stmt), ClaimPolicy::IdleOnly)
                .unwrap()
        };
        {
            let mut state = dbc.inner.lock().unwrap();
            drop(state.wire.uninstall());
            state.wire.install(tds_client_from_tokens(Vec::new()));
        }

        let mut data_type = SQL_UNKNOWN_TYPE;
        let mut parameter_size = 99;
        let mut decimal_digits = 99;
        let mut nullable = 99;
        assert_eq!(
            finish_describe_param(
                dbc,
                stmt,
                lease,
                vec![new_description],
                Vec::new(),
                1,
                &mut data_type,
                &mut parameter_size,
                &mut decimal_digits,
                &mut nullable,
            ),
            SQL_ERROR
        );

        assert_eq!(data_type, SQL_UNKNOWN_TYPE);
        assert_eq!(parameter_size, 99);
        assert_eq!(decimal_digits, 99);
        assert_eq!(nullable, 99);
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.parameter_metadata, vec![old_description]);
        assert!(state.parameter_udt_names.is_empty());
        assert!(!state.has_state(STMT_STATE_EXEC_STARTED));
        assert_eq!(state.diag_records[0].sql_state, SQLSTATE_08003);
        drop(state);
        assert_eq!(ipd_records(&h)[0].concise_type, SQL_VARCHAR);

        let state = dbc.inner.lock().unwrap();
        assert!(state.wire.client().is_some());
        assert_eq!(state.wire.statement_owner(), None);
    }

    #[test]
    fn parses_mssql_python_integer_metadata() {
        let (_, description, _) =
            parse_parameter_row(&row(1, TdsDataType::IntN, 4, 10, 0), 1).unwrap();
        assert_eq!(
            description,
            ParameterDescription {
                data_type: SQL_INTEGER,
                parameter_size: 10,
                decimal_digits: 0,
                nullable: SQL_NULLABLE,
            }
        );
    }

    #[test]
    fn maps_unicode_numeric_temporal_and_max_metadata() {
        let cases = [
            (
                row(1, TdsDataType::NVarChar, 80, 0, 0),
                ParameterDescription {
                    data_type: SQL_WVARCHAR,
                    parameter_size: 40,
                    decimal_digits: 0,
                    nullable: SQL_NULLABLE,
                },
            ),
            (
                row(1, TdsDataType::DecimalN, 17, 28, 6),
                ParameterDescription {
                    data_type: SQL_DECIMAL,
                    parameter_size: 28,
                    decimal_digits: 6,
                    nullable: SQL_NULLABLE,
                },
            ),
            (
                row(1, TdsDataType::DateTimeOffsetN, 10, 0, 7),
                ParameterDescription {
                    data_type: SQL_SS_TIMESTAMPOFFSET,
                    parameter_size: 34,
                    decimal_digits: 7,
                    nullable: SQL_NULLABLE,
                },
            ),
            (
                row(1, TdsDataType::BigVarBinary, -1, 0, 0),
                ParameterDescription {
                    data_type: SQL_VARBINARY,
                    // `varbinary(max)`: unbounded reports 0, matching msodbcsql.
                    parameter_size: 0,
                    decimal_digits: 0,
                    nullable: SQL_NULLABLE,
                },
            ),
        ];

        for (row, expected) in cases {
            assert_eq!(parse_parameter_row(&row, 1).unwrap().1, expected);
        }
    }

    #[test]
    fn udt_parameter_size_matches_msodbcsql() {
        for length in [892, -1, i32::from(u16::MAX)] {
            let (_, description, _) =
                parse_parameter_row(&row(1, TdsDataType::Udt, length, 0, 0), 1).unwrap();

            assert_eq!(
                description,
                ParameterDescription {
                    data_type: SQL_SS_UDT,
                    parameter_size: 0,
                    decimal_digits: 0,
                    nullable: SQL_NULLABLE,
                }
            );
        }
    }

    fn utf8(text: &str) -> mssql_tds::datatypes::sql_string::SqlString {
        mssql_tds::datatypes::sql_string::SqlString::new(
            text.as_bytes().to_vec(),
            mssql_tds::datatypes::sql_string::EncodingType::Utf8,
        )
    }

    /// The server is the only source for a UDT's name when the application has
    /// not supplied one, matching msodbcsql's `AutoFillIPD`
    /// (`sqlcdesc.cpp:9358`), which fills the corresponding IPD fields from
    /// the `suggested_user_type_*` columns.
    #[test]
    fn udt_names_come_from_the_server_describe_columns() {
        let mut r = row(1, TdsDataType::Udt, 892, 0, 0);
        r[SUGGESTED_USER_TYPE_DATABASE] = ColumnValues::String(utf8("mydb"));
        r[SUGGESTED_USER_TYPE_SCHEMA] = ColumnValues::String(utf8("dbo"));
        r[SUGGESTED_USER_TYPE_NAME] = ColumnValues::String(utf8("Point"));

        let names = parse_parameter_row(&r, 1).unwrap().2.expect("udt names");
        assert_eq!(names.catalog, "mydb");
        assert_eq!(names.schema, "dbo");
        assert_eq!(names.type_name, "Point");
        // Never sent for a parameter, so never read from the describe row.
        assert_eq!(names.assembly_type_name, "");
    }

    /// An unqualified name is the common case: the server resolves it against
    /// the current database and default schema, so the optional parts stay
    /// empty rather than becoming a literal empty name.
    #[test]
    fn udt_names_tolerate_absent_catalog_and_schema() {
        let mut r = row(1, TdsDataType::Udt, 892, 0, 0);
        r[SUGGESTED_USER_TYPE_NAME] = ColumnValues::String(utf8("hierarchyid"));

        let names = parse_parameter_row(&r, 1).unwrap().2.expect("udt names");
        assert_eq!(names.catalog, "");
        assert_eq!(names.schema, "");
        assert_eq!(names.type_name, "hierarchyid");
    }

    /// A table-valued parameter carries its three-part type name in the same
    /// `suggested_user_type_*` columns as a UDT, so describe surfaces the TVP's
    /// identity the same way - this is what lets the execute path name the
    /// table type without the application restating it.
    #[test]
    fn table_names_come_from_the_server_describe_columns() {
        let mut r = row(1, TdsDataType::SqlTable, 0, 0, 0);
        r[SUGGESTED_USER_TYPE_DATABASE] = ColumnValues::String(utf8("mydb"));
        r[SUGGESTED_USER_TYPE_SCHEMA] = ColumnValues::String(utf8("sales"));
        r[SUGGESTED_USER_TYPE_NAME] = ColumnValues::String(utf8("OrderList"));

        let names = parse_parameter_row(&r, 1)
            .unwrap()
            .2
            .expect("table type names");
        assert_eq!(names.catalog, "mydb");
        assert_eq!(names.schema, "sales");
        assert_eq!(names.tvp_type_name, "OrderList");
        // A table type has no assembly-qualified name.
        assert_eq!(names.assembly_type_name, "");
    }

    /// Only a `udt` row carries an identity; every other type leaves the IPD's
    /// UDT fields alone.
    #[test]
    fn non_udt_rows_carry_no_udt_names() {
        let mut r = row(1, TdsDataType::IntN, 4, 0, 0);
        r[SUGGESTED_USER_TYPE_NAME] = ColumnValues::String(utf8("Point"));
        assert!(parse_parameter_row(&r, 1).unwrap().2.is_none());
    }

    /// A `udt` row with no name is unusable - the wire format requires one -
    /// so it must not produce an identity the execute path would then trust.
    #[test]
    fn a_udt_row_without_a_name_yields_no_identity() {
        let r = row(1, TdsDataType::Udt, 892, 0, 0);
        assert!(parse_parameter_row(&r, 1).unwrap().2.is_none());
    }

    #[test]
    fn rejects_invalid_server_metadata() {
        assert!(parse_parameter_row(&row(2, TdsDataType::IntN, 4, 10, 0), 1).is_err());
        assert!(parse_parameter_row(&row(1, TdsDataType::DecimalN, 17, 0, 0), 1).is_err());
        assert!(parse_parameter_row(&row(1, TdsDataType::TimeN, 5, 0, 8), 1).is_err());
    }

    /// A scale-bearing type whose scale column is NULL describes something other
    /// than what its type id claims; reporting `time(0)` would hide that.
    #[test]
    fn rejects_missing_scale_for_scale_bearing_types() {
        let mut time_row = row(1, TdsDataType::TimeN, 5, 0, 3);
        time_row[SUGGESTED_SCALE] = ColumnValues::Null;
        assert!(parse_parameter_row(&time_row, 1).is_err());

        let mut decimal_row = row(1, TdsDataType::DecimalN, 17, 12, 3);
        decimal_row[SUGGESTED_PRECISION] = ColumnValues::Null;
        assert!(parse_parameter_row(&decimal_row, 1).is_err());

        // A type with no scale is unaffected by the NULL its row already carries.
        assert!(parse_parameter_row(&row(1, TdsDataType::Int4, 4, 0, 0), 1).is_ok());
    }

    /// The metadata RPC must send the statement text as `nvarchar(max)`:
    /// `sp_describe_undeclared_parameters`' `@tsql` argument is `nvarchar(max)`,
    /// and a sized `nvarchar` would silently truncate a long statement.
    #[test]
    fn request_uses_nvarchar_max() {
        let sql = "SELECT @P1".to_string();
        match metadata_request_value(sql.clone()) {
            SqlType::NVarcharMax(Some(text)) => assert_eq!(text.to_utf8_string(), sql),
            other => panic!("expected NVarcharMax(Some), got {other:?}"),
        }
    }

    #[test]
    fn approximate_numeric_precision_matches_msodbcsql_odbc3() {
        for (tds_type, length, expected_type, expected_precision) in [
            (TdsDataType::Flt4, 4, SQL_REAL, 24),
            (TdsDataType::Flt8, 8, SQL_FLOAT, 53),
            (TdsDataType::FltN, 4, SQL_REAL, 24),
            (TdsDataType::FltN, 8, SQL_FLOAT, 53),
        ] {
            let description = describe_tds_type(tds_type, length, None, None).unwrap();
            assert_eq!(description.data_type, expected_type, "{tds_type:?}");
            assert_eq!(
                description.parameter_size, expected_precision,
                "{tds_type:?}({length})"
            );
            assert_eq!(description.decimal_digits, 0, "{tds_type:?}");
            assert_eq!(description.nullable, SQL_NULLABLE, "{tds_type:?}");
        }
    }

    #[test]
    fn collector_requires_one_row_per_marker() {
        let description = describe_tds_type(TdsDataType::Int4, 4, None, None).unwrap();

        let mut collector = DescriptionCollector::new(2);
        collector.accept(0, description).unwrap();
        assert_eq!(
            collector.finish().unwrap_err(),
            "missing metadata for parameter 2"
        );

        let mut collector = DescriptionCollector::new(2);
        collector.accept(0, description).unwrap();
        assert_eq!(
            collector.accept(0, description).unwrap_err(),
            "duplicate parameter ordinal 1"
        );

        let mut collector = DescriptionCollector::new(1);
        assert_eq!(
            collector.accept(5, description).unwrap_err(),
            "parameter ordinal 6 is out of range"
        );

        let mut collector = DescriptionCollector::new(2);
        collector.accept(1, description).unwrap();
        collector.accept(0, description).unwrap();
        assert_eq!(collector.finish().unwrap().len(), 2);
    }

    fn ipd_records(h: &TestHandles) -> Vec<crate::handles::desc::DescRecord> {
        let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
        desc.inner.lock().unwrap().records.clone()
    }

    fn param_description(
        data_type: SqlSmallInt,
        parameter_size: SqlULen,
        decimal_digits: SqlSmallInt,
        nullable: SqlSmallInt,
    ) -> ParameterDescription {
        ParameterDescription {
            data_type,
            parameter_size,
            decimal_digits,
            nullable,
        }
    }

    #[test]
    fn refine_ipd_writes_type_scale_and_nullable() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let descriptions = vec![param_description(SQL_VARCHAR, 50, 0, SQL_NULLABLE)];
        refine_ipd(stmt, &descriptions, &[]);

        let records = ipd_records(&h);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].concise_type, SQL_VARCHAR);
        assert_eq!(records[0].length, 50);
        assert_eq!(records[0].precision, 0);
        assert_eq!(records[0].scale, 0);
        assert_eq!(records[0].nullable, SQL_NULLABLE);
    }

    /// `SQL_DESC_PRECISION` and `SQL_DESC_LENGTH` are independent fields in
    /// this driver's model (`get_desc_field.rs` reads each directly), so
    /// exactly one must carry the server's `ColumnSize` per type: precision
    /// for the exact numerics, length for everything else.
    #[test]
    fn refine_ipd_splits_precision_and_length_by_type() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let descriptions = vec![
            param_description(SQL_DECIMAL, 12, 3, SQL_NULLABLE),
            param_description(SQL_VARCHAR, 80, 0, SQL_NO_NULLS),
        ];
        refine_ipd(stmt, &descriptions, &[]);

        let records = ipd_records(&h);
        assert_eq!(records[0].precision, 12);
        assert_eq!(
            records[0].length, 0,
            "decimal reports precision, not length"
        );
        assert_eq!(records[0].scale, 3);

        assert_eq!(records[1].length, 80);
        assert_eq!(
            records[1].precision, 0,
            "varchar reports length, not precision"
        );
    }

    /// Per ODBC's "Decimal Digits" appendix, the whole datetime family
    /// reports `DecimalDigits` (fractional-seconds precision) from
    /// `SQL_DESC_PRECISION`, matching `BoundParam::write_to_records`'s
    /// identical fix and `api::ird::ird_record_from_metadata`'s existing
    /// redirection for the equivalent result column.
    #[test]
    fn refine_ipd_puts_datetime_decimal_digits_in_precision() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        refine_ipd(
            stmt,
            &[param_description(SQL_TYPE_TIMESTAMP, 27, 7, SQL_NULLABLE)],
            &[],
        );

        let record = &ipd_records(&h)[0];
        assert_eq!(
            record.precision, 7,
            "fractional-seconds precision must land on SQL_DESC_PRECISION"
        );
        assert_eq!(record.scale, 7);
        assert_eq!(record.length, 27, "ColumnSize still lands on length");
    }

    /// An application that grew the IPD itself (`SQLSetDescField(IPD, 0,
    /// SQL_DESC_COUNT, ...)`) before ever calling `SQLDescribeParam` keeps
    /// that sizing; describing fewer markers than that must not shrink it.
    #[test]
    fn refine_ipd_never_shrinks_an_already_larger_ipd() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            state.set_record_count(3, desc.kind);
        }
        refine_ipd(
            stmt,
            &[param_description(SQL_INTEGER, 0, 0, SQL_NULLABLE)],
            &[],
        );
        assert_eq!(
            ipd_records(&h).len(),
            3,
            "refining fewer markers must not shrink the IPD"
        );
    }

    /// `ParameterDescription` carries no parameter direction; `SQLBindParameter`
    /// is the only API that knows it, so refining must leave it alone.
    #[test]
    fn refine_ipd_leaves_parameter_type_untouched() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            state.set_record_count(1, desc.kind);
            state.record_mut(1).unwrap().parameter_type = SQL_PARAM_INPUT;
        }
        refine_ipd(
            stmt,
            &[param_description(SQL_INTEGER, 0, 0, SQL_NULLABLE)],
            &[],
        );
        assert_eq!(ipd_records(&h)[0].parameter_type, SQL_PARAM_INPUT);
    }

    /// `SQLDescribeParam` is informational (ODBC 3.8): a marker the
    /// application has already bound via `SQLBindParameter` must keep the
    /// application's explicit type, size and scale rather than being
    /// silently overwritten by the server's description — otherwise
    /// `SQLExecute` would send a different SQL type than the one the caller
    /// asked for and validated against at bind time.
    #[test]
    fn refine_ipd_leaves_an_already_bound_marker_untouched() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            state.set_record_count(1, desc.kind);
            let record = state.record_mut(1).unwrap();
            record.concise_type = SQL_VARCHAR;
            record.length = 50;
            record.scale = 7;
            record.explicitly_bound = true;
        }
        refine_ipd(
            stmt,
            &[param_description(SQL_INTEGER, 4, 0, SQL_NO_NULLS)],
            &[],
        );

        let record = &ipd_records(&h)[0];
        assert_eq!(
            record.concise_type, SQL_VARCHAR,
            "an explicit SQLBindParameter type must survive SQLDescribeParam"
        );
        assert_eq!(record.length, 50);
        assert_eq!(record.scale, 7);
    }

    /// `concise_type != 0` alone can't distinguish an application bind from
    /// `refine_ipd`'s own earlier fill-in, since this function's write leaves
    /// it non-zero too — the exact ambiguity `explicitly_bound` exists to
    /// resolve. A marker `refine_ipd` filled in on one `SQLDescribeParam`
    /// call must still be refreshable on a later one for the same marker
    /// (e.g. after a re-`SQLPrepare`, which resets `parameter_metadata` but
    /// never touches the IPD's own records), as long as no real
    /// `SQLBindParameter`/`SQLSetDescField` ever ran in between.
    #[test]
    fn refine_ipd_refreshes_a_marker_it_previously_auto_filled_itself() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        refine_ipd(
            stmt,
            &[param_description(SQL_INTEGER, 0, 0, SQL_NULLABLE)],
            &[],
        );
        assert_eq!(ipd_records(&h)[0].concise_type, SQL_INTEGER);

        // Simulates a re-SQLPrepare landing a different query with a
        // differently-typed marker 1, without any application bind ever
        // touching this IPD record in between.
        refine_ipd(
            stmt,
            &[param_description(SQL_VARCHAR, 80, 0, SQL_NO_NULLS)],
            &[],
        );

        let record = &ipd_records(&h)[0];
        assert_eq!(
            record.concise_type, SQL_VARCHAR,
            "a record refine_ipd filled in itself must stay refreshable"
        );
        assert_eq!(record.length, 80);
    }

    fn udt_identity(type_name: &str) -> Arc<UdtNames> {
        Arc::new(UdtNames {
            catalog: String::new(),
            schema: String::new(),
            type_name: type_name.to_string(),
            tvp_type_name: String::new(),
            assembly_type_name: String::new(),
        })
    }

    fn tvp_identity(type_name: &str) -> Arc<UdtNames> {
        Arc::new(UdtNames {
            tvp_type_name: type_name.to_string(),
            ..Default::default()
        })
    }

    /// The same ambiguity `explicitly_bound` resolves for the type, applied to
    /// the UDT identity: `udt_names.is_some()` cannot tell an application's
    /// `SQLSetDescField` apart from a name this function auto-filled for an
    /// earlier statement. A re-`SQLPrepare` keeps IPD records, so a stale
    /// auto-filled name must be replaced - while an explicit one is kept.
    #[test]
    fn refine_ipd_replaces_a_udt_name_it_auto_filled_but_keeps_an_explicit_one() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let described = [param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)];

        refine_ipd(stmt, &described, &[(0, udt_identity("hierarchyid"))]);
        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().type_name,
            "hierarchyid"
        );

        // A second prepare describing a different UDT at the same ordinal.
        refine_ipd(stmt, &described, &[(0, udt_identity("geography"))]);
        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().type_name,
            "geography",
            "a stale auto-filled identity must not outlive its statement"
        );

        // Now the application claims the identity; the server must not win.
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            let record = state.record_mut(1).unwrap();
            record.udt_names = Some(Arc::new(UdtNames::clone(&udt_identity("Point"))));
            record.udt_name_claimed = UdtNameClaims {
                catalog: true,
                schema: true,
                type_name: true,
                tvp_type_name: false,
            };
        }
        refine_ipd(stmt, &described, &[(0, udt_identity("geography"))]);
        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().type_name,
            "Point",
            "an application-supplied identity outranks the server's suggestion"
        );
    }

    #[test]
    fn refine_ipd_merges_tvp_and_udt_type_names_independently() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let described = [param_description(SQL_SS_TABLE, 8000, 0, SQL_NULLABLE)];

        refine_ipd(stmt, &described, &[(0, tvp_identity("OrderList"))]);
        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().tvp_type_name,
            "OrderList"
        );

        // A UDT spelling is a separate field and cannot block the server's
        // table-type name from refreshing.
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            let record = state.record_mut(1).unwrap();
            let names = Arc::make_mut(record.udt_names.as_mut().unwrap());
            names.type_name = "Point".to_string();
            record.udt_name_claimed.type_name = true;
        }
        refine_ipd(stmt, &described, &[(0, tvp_identity("Rows"))]);
        let names = ipd_records(&h)[0].udt_names.clone().unwrap();
        assert_eq!(names.type_name, "Point");
        assert_eq!(names.tvp_type_name, "Rows");

        // The TVP spelling claims only its own type-name field.
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            let mut state = desc.inner.lock().unwrap();
            let record = state.record_mut(1).unwrap();
            Arc::make_mut(record.udt_names.as_mut().unwrap()).tvp_type_name =
                "ChosenRows".to_string();
            record.udt_name_claimed.tvp_type_name = true;
        }
        refine_ipd(stmt, &described, &[(0, tvp_identity("ServerRows"))]);
        let names = ipd_records(&h)[0].udt_names.clone().unwrap();
        assert_eq!(names.type_name, "Point");
        assert_eq!(names.tvp_type_name, "ChosenRows");
    }

    /// Steps 1-4 of the sequence `clear_auto_filled_udt_names` sits in the
    /// middle of: describe, write an assembly name, re-prepare, describe again.
    /// The assembly name is echo-only and never a claim on the wire identity,
    /// so the record it leaves behind must stay refreshable - clearing the
    /// provenance flag while keeping the record stranded the parameter with an
    /// empty `type_name` that no later describe could refill, failing the
    /// execute with `ERR_MISSING_UDT_TYPE_NAME`.
    #[test]
    fn an_assembly_name_does_not_strand_a_record_the_server_must_still_name() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let described = [param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)];
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };

        refine_ipd(stmt, &described, &[(0, udt_identity("hierarchyid"))]);

        // SQLSetDescField(SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME): echo-only state,
        // deliberately not a claim on the wire identity.
        {
            let mut state = ipd.inner.lock().unwrap();
            let record = state.record_mut(1).unwrap();
            record
                .udt_names
                .as_mut()
                .map(Arc::make_mut)
                .unwrap()
                .assembly_type_name = "MyAsm".to_string();
        }

        // SQLPrepare with new SQL supersedes the described identity.
        assert_eq!(ipd.clear_auto_filled_udt_names(), SQL_SUCCESS);

        // The describe for the new SQL must still be able to name the type.
        refine_ipd(stmt, &described, &[(0, udt_identity("geography"))]);

        let record = &ipd_records(&h)[0];
        let names = record.udt_names.as_ref().expect("record must survive");
        assert_eq!(
            names.type_name, "geography",
            "a record kept only for its assembly name must stay refreshable"
        );
        assert_eq!(
            names.assembly_type_name, "MyAsm",
            "the application's assembly name survives the refresh around it"
        );
    }

    /// The three wire parts are independently writable, so provenance is
    /// per field. Both writes go through `SQLSetDescField` so the test guards
    /// `set_user_type_name`'s claim as well as the merge. Two orders prove one
    /// flag cannot express it:
    ///
    /// 1. Server fills the identity, then the application overrides only the
    ///    schema. A single flag marks the whole identity application-owned,
    ///    so `clear_auto_filled_udt_names` preserves the *server's* stale type
    ///    name across a re-`SQLPrepare` instead of letting the next describe
    ///    refresh it.
    /// 2. The application writes only the catalog, then describes. A gate
    ///    keyed off `type_name` alone lets the describe overwrite a part the
    ///    application did set.
    #[test]
    fn per_field_udt_provenance_survives_both_orders() {
        let described = [param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)];

        // Order 1: server-filled, then an application schema override.
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ipd_ptr = h.ipd();
        let ipd = unsafe { handle_from_raw::<DescHandle>(ipd_ptr) };

        refine_ipd(stmt, &described, &[(0, udt_identity("hierarchyid"))]);
        set_udt_name_field(ipd_ptr, SQL_CA_SS_UDT_SCHEMA_NAME, "dbo");
        assert_eq!(ipd.clear_auto_filled_udt_names(), SQL_SUCCESS);
        refine_ipd(stmt, &described, &[(0, udt_identity("geography"))]);

        let names = ipd_records(&h)[0].udt_names.as_ref().unwrap().clone();
        assert_eq!(
            names.schema, "dbo",
            "the application's schema write must survive"
        );
        assert_eq!(
            names.type_name, "geography",
            "the server's stale type name must not outlive its statement"
        );

        // Order 2: application writes the catalog only, then describes.
        let h2 = TestHandles::with_env_dbc_stmt();
        let stmt2 = unsafe { handle_from_raw::<StmtHandle>(h2.stmt) };
        let ipd2_ptr = h2.ipd();
        {
            let ipd2 = unsafe { handle_from_raw::<DescHandle>(ipd2_ptr) };
            let mut state = ipd2.inner.lock().unwrap();
            state.set_record_count(1, ipd2.kind);
        }
        set_udt_name_field(ipd2_ptr, SQL_CA_SS_UDT_CATALOG_NAME, "mydb");
        refine_ipd(stmt2, &described, &[(0, udt_identity("hierarchyid"))]);

        let names2 = ipd_records(&h2)[0].udt_names.as_ref().unwrap().clone();
        assert_eq!(
            names2.catalog, "mydb",
            "an application catalog write must not be overwritten by a describe"
        );
        assert_eq!(
            names2.type_name, "hierarchyid",
            "the unclaimed type name is still the server's to supply"
        );
    }

    /// The other half of the same rule: when a later describe reports no UDT
    /// at this ordinal, the record may still exist only to carry the
    /// application's echo-only assembly name. Dropping it outright would
    /// discard state no describe can ever restore.
    #[test]
    fn a_describe_without_a_udt_keeps_an_application_assembly_name() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
        refine_ipd(
            stmt,
            &[param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)],
            &[(0, udt_identity("hierarchyid"))],
        );
        {
            let mut state = ipd.inner.lock().unwrap();
            let record = state.record_mut(1).unwrap();
            record
                .udt_names
                .as_mut()
                .map(Arc::make_mut)
                .unwrap()
                .assembly_type_name = "MyAsm".to_string();
        }

        // The new SQL's marker 1 is an ordinary scalar: no UDT is described.
        refine_ipd(
            stmt,
            &[param_description(SQL_INTEGER, 10, 0, SQL_NULLABLE)],
            &[],
        );

        let record = &ipd_records(&h)[0];
        let names = record
            .udt_names
            .as_ref()
            .expect("a record carrying an assembly name must survive");
        assert_eq!(names.assembly_type_name, "MyAsm");
        assert!(
            names.type_name.is_empty(),
            "no describe supplied a wire identity, so it stays empty"
        );
    }

    /// The set-then-describe route into the same stranded state, reached
    /// without any clear: writing only the echo-only assembly name on a
    /// never-described record leaves `Some(..)` with an empty `type_name`.
    /// Gating on the provenance bit alone skipped it, so route (b) -
    /// describe-before-execute supplying the identity - silently failed with
    /// `ERR_MISSING_UDT_TYPE_NAME` for an application that knew its assembly
    /// but relied on the server for the type name.
    #[test]
    fn an_assembly_name_alone_does_not_block_the_server_from_naming_the_type() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };

        // Exactly what `set_user_type_name` does for the assembly field on a
        // fresh record: it claims no wire part.
        {
            let mut state = ipd.inner.lock().unwrap();
            state.set_record_count(1, ipd.kind);
            let record = state.record_mut(1).unwrap();
            record.udt_names = Some(Arc::new(UdtNames {
                assembly_type_name: "MyAsm".to_string(),
                ..Default::default()
            }));
        }

        refine_ipd(
            stmt,
            &[param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)],
            &[(0, udt_identity("hierarchyid"))],
        );

        let names = ipd_records(&h)[0]
            .udt_names
            .as_ref()
            .expect("record must survive")
            .clone();
        assert_eq!(
            names.type_name, "hierarchyid",
            "an assembly name alone claims no wire identity, so the server still names the type"
        );
        assert_eq!(
            names.assembly_type_name, "MyAsm",
            "the application's assembly name survives the refresh around it"
        );
    }

    /// The other side of the same gate: a `type_name` the application actually
    /// wrote is a claim, and no describe may replace it.
    #[test]
    fn an_application_type_name_still_outranks_the_server() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let ipd = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };

        {
            let mut state = ipd.inner.lock().unwrap();
            state.set_record_count(1, ipd.kind);
            let record = state.record_mut(1).unwrap();
            record.udt_names = Some(Arc::new(UdtNames::clone(&udt_identity("Point"))));
            record.udt_name_claimed = UdtNameClaims {
                catalog: true,
                schema: true,
                type_name: true,
                tvp_type_name: false,
            };
        }

        refine_ipd(
            stmt,
            &[param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE)],
            &[(0, udt_identity("hierarchyid"))],
        );

        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().type_name,
            "Point",
            "an application-supplied type name is a claim the server cannot override"
        );
    }

    /// `refine_ipd` binary-searches `udt_names`, so every marker must still
    /// resolve to its own identity rather than a neighbour's. Pins the
    /// ordering contract the search depends on: `sp_describe_undeclared_
    /// parameters` does not promise ordinal order, so the sort in
    /// `sql_describe_param_safe` is what makes this hold.
    #[test]
    fn each_marker_resolves_its_own_identity_across_a_sorted_list() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };

        // Three UDT markers with a non-UDT gap at ordinal 2, sorted as the
        // caching path leaves them.
        let described = [
            param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE),
            param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE),
            param_description(SQL_INTEGER, 10, 0, SQL_NULLABLE),
            param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE),
        ];
        let names = [
            (0, udt_identity("hierarchyid")),
            (1, udt_identity("geometry")),
            (3, udt_identity("geography")),
        ];

        refine_ipd(stmt, &described, &names);

        let records = ipd_records(&h);
        assert_eq!(
            records[0].udt_names.as_ref().unwrap().type_name,
            "hierarchyid"
        );
        assert_eq!(records[1].udt_names.as_ref().unwrap().type_name, "geometry");
        assert!(
            records[2].udt_names.is_none(),
            "the gap ordinal has no identity to take"
        );
        assert_eq!(
            records[3].udt_names.as_ref().unwrap().type_name,
            "geography"
        );
    }

    /// `SQLFreeStmt(SQL_RESET_PARAMS)` truncates the IPD but leaves the
    /// parameter-metadata cache intact, so the next `SQLDescribeParam` is
    /// served from the cache and has to rebuild the UDT identity from there.
    /// Dropping it left the record with no type name and failed the execute.
    /// mssql-python runs this reset-then-describe cycle on every execution
    /// (microsoft/mssql-python#818), so the second cycle is the common path.
    #[test]
    fn a_cached_describe_still_supplies_the_udt_identity_after_a_parameter_reset() {
        let h = TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.prepared = Some(crate::handles::stmt::PreparedPlan {
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: String::new(),
            });
            state
                .parameter_metadata
                .push(param_description(SQL_SS_UDT, 8000, 0, SQL_NULLABLE));
            state.parameter_udt_names = vec![(0, udt_identity("hierarchyid"))];
        }
        // What SQL_RESET_PARAMS leaves behind: no IPD records, cache intact.
        {
            let desc = unsafe { handle_from_raw::<DescHandle>(h.ipd()) };
            desc.inner.lock().unwrap().records.clear();
        }

        let rc = unsafe {
            sql_describe_param(
                h.stmt,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, SQL_SUCCESS);
        assert_eq!(
            ipd_records(&h)[0].udt_names.as_ref().unwrap().type_name,
            "hierarchyid",
            "the cache-served describe must restore the identity it first found"
        );
    }
}
