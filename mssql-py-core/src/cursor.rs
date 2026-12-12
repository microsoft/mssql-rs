// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_tds::connection::bulk_copy::{
    BulkCopy, ColumnMapping as TdsColumnMapping, ColumnMappingSource,
};
use mssql_tds::connection::tds_client::{
    ExecuteOptions, ResultSet, StatementResult, TdsClient, TdsRequest,
};
use mssql_tds::core::TdsResult;
use mssql_tds::datatypes::bulk_copy_metadata::{SqlDbType, VectorBulkInput};
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::decoder::DECIMAL_STR_LEN;
use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator, PyList, PyTuple};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{error, info};

use crate::arrow_bulkcopy::{
    ArrowBatchRowAdapter, ColumnPlan, ColumnPlanKind, build_column_plans, validate_batch_schema,
    validate_batch_vector_metadata,
};
use crate::async_handle::renew_if_revoked;
use crate::bulkcopy::{PythonBulkRow, PythonRowAdapter, vector_bulk_input_for};
use crate::python_logger_adapter::scoped_tracing_bridge;
use crate::row_writer::PyRowWriter;
use crate::utils::convert_tds_error;
use arrow::array::{RecordBatch, StructArray};
use arrow::datatypes::{Schema, SchemaRef};
use arrow::ffi::{FFI_ArrowArray, FFI_ArrowSchema, from_ffi};

/// Rows scanned for a vector column's first non-NULL value when choosing its bulk input type.
const VECTOR_BULK_INPUT_LOOKAHEAD_ROWS: usize = 1000;

fn mars_bulk_copy_start_error(error: mssql_tds::error::Error) -> PyErr {
    error!("bulkcopy: Failed to open MARS bulk copy session: {}", error);
    bulk_copy_failure(true, error, Some("Failed to start MARS bulk copy"))
}

/// A MARS bulk copy's timeout, whether it cuts a request (`Error::TimeoutError`)
/// or is found spent before one (`BulkCopyError::Timeout`), raises `TimeoutError`
/// at every step: admission, the metadata lookup, resolving the column mappings
/// and the writes. Without MARS
/// the existing mapping stands: `context` prefixes the step's `RuntimeError`, and
/// with none `convert_tds_error` applies, whose catch-all raises other timeouts
/// as `RuntimeError` (User Story 47181).
fn bulk_copy_failure(mars: bool, error: mssql_tds::error::Error, context: Option<&str>) -> PyErr {
    use mssql_tds::error::{BulkCopyError, Error};
    let message = || match context {
        Some(context) => format!("{context}: {error}"),
        None => error.to_string(),
    };
    let timed_out = matches!(
        error,
        Error::TimeoutError(_) | Error::BulkCopyError(BulkCopyError::Timeout(_))
    );
    if mars && timed_out {
        pyo3::exceptions::PyTimeoutError::new_err(message())
    } else if context.is_some() {
        pyo3::exceptions::PyRuntimeError::new_err(message())
    } else {
        convert_tds_error(error)
    }
}

/// Gives back the session a MARS bulk copy was admitted on. The copy runs on
/// the request's session client, past the request's own release points, so the
/// admission would otherwise outlive it and keep the connection from being
/// idle, as a sibling's internal-transaction bulk copy and idle recovery need.
fn release_mars_session(py: Python<'_>, runtime_handle: &Handle, request: &Arc<Mutex<TdsRequest>>) {
    let released =
        py.detach(|| runtime_handle.block_on(async { request.lock().await.close_query().await }));
    if let Err(error) = released {
        error!("bulkcopy: could not give the MARS session back: {}", error);
    }
}

/// Locks a sync cursor's MARS request for its next command, renewed if a
/// sibling's recovery revoked it (see [`renew_if_revoked`]). Only an idle,
/// revoked request takes the client lock, which a primary command or bulk
/// copy can hold throughout, and it releases the request lock first, since
/// `commit` and `rollback` take them in the other order.
async fn lock_renewed(
    tds_client: &Mutex<TdsClient>,
    request: &Arc<Mutex<TdsRequest>>,
) -> OwnedMutexGuard<TdsRequest> {
    let current = Arc::clone(request).lock_owned().await;
    if current.has_open_batch() || current.is_generation_current() {
        return current;
    }
    drop(current);
    let fresh = tds_client.lock().await.create_request().ok();
    let mut current = Arc::clone(request).lock_owned().await;
    renew_if_revoked(&mut current, fresh);
    current
}

/// Locks a MARS bulk copy's request and admits it within what is left of the
/// copy's `timeout_sec`, which runs from `started` (C2, mssql-tds.instructions
/// "Errors, Async & Performance"): another call on the cursor can hold the
/// request, and renewing it takes the client lock. Admission gets the rest in
/// whole seconds rounded up, as the copy's metadata query does, and a timeout
/// spent before it raises `TimeoutError`.
async fn admit_mars_bulk_copy(
    tds_client: &Mutex<TdsClient>,
    request: &Arc<Mutex<TdsRequest>>,
    started: Instant,
    timeout_sec: u32,
) -> PyResult<OwnedMutexGuard<TdsRequest>> {
    let deadline = (timeout_sec != 0)
        .then(|| started.checked_add(Duration::from_secs(u64::from(timeout_sec))))
        .flatten();
    let spent = || {
        mars_bulk_copy_start_error(mssql_tds::error::Error::TimeoutError(
            mssql_tds::error::TimeoutErrorType::String(format!(
                "the bulk copy's {timeout_sec}-second timeout expired before a MARS session was admitted"
            )),
        ))
    };
    let (mut guard, admission_timeout) = match deadline {
        Some(deadline) => {
            let guard = tokio::time::timeout_at(deadline.into(), lock_renewed(tds_client, request))
                .await
                .map_err(|_| spent())?;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(spent());
            }
            let seconds = u32::try_from(left.as_millis().div_ceil(1000)).unwrap_or(u32::MAX);
            (guard, seconds.max(1))
        }
        None => (lock_renewed(tds_client, request).await, timeout_sec),
    };
    guard
        .acquire_session_mut(true, Some(admission_timeout), None)
        .await
        .map_err(mars_bulk_copy_start_error)?;
    Ok(guard)
}

/// The calls the cursor makes on the connection's own client or on its MARS
/// request's session, so both run one body per method.
trait CursorTarget {
    fn has_open_batch(&self) -> bool;
    fn close_query(&mut self) -> impl Future<Output = TdsResult<()>>;
    fn execute(
        &mut self,
        query: String,
        options: ExecuteOptions<'static>,
    ) -> impl Future<Output = TdsResult<StatementResult>>;
    fn advance_to_rows(&mut self) -> impl Future<Output = TdsResult<bool>>;
    fn on_rows(&self) -> bool;
    fn column_count(&self) -> usize;
    fn next_row_into(&mut self, writer: &mut PyRowWriter) -> impl Future<Output = TdsResult<bool>>;
}

// Both receivers have these methods inherently, with the same signatures. The
// inherent methods take precedence over this trait's in the paths below, and
// `next_row_into` stays statically dispatched to the writer.
macro_rules! impl_cursor_target {
    ($receiver:ty) => {
        impl CursorTarget for $receiver {
            fn has_open_batch(&self) -> bool {
                <$receiver>::has_open_batch(self)
            }

            fn close_query(&mut self) -> impl Future<Output = TdsResult<()>> {
                <$receiver>::close_query(self)
            }

            fn execute(
                &mut self,
                query: String,
                options: ExecuteOptions<'static>,
            ) -> impl Future<Output = TdsResult<StatementResult>> {
                <$receiver>::execute(self, query, options)
            }

            fn advance_to_rows(&mut self) -> impl Future<Output = TdsResult<bool>> {
                <$receiver>::advance_to_rows(self)
            }

            fn on_rows(&self) -> bool {
                <$receiver>::on_rows(self)
            }

            fn column_count(&self) -> usize {
                ResultSet::get_metadata(self).len()
            }

            fn next_row_into(
                &mut self,
                writer: &mut PyRowWriter,
            ) -> impl Future<Output = TdsResult<bool>> {
                <$receiver>::next_row_into(self, writer)
            }
        }
    };
}

impl_cursor_target!(TdsClient);
impl_cursor_target!(TdsRequest);

async fn execute_on(target: &mut impl CursorTarget, query: String) -> PyResult<()> {
    if target.has_open_batch() {
        info!("execute: Closing previous result set before new query");
        target.close_query().await.map_err(|e| {
            error!("execute: Failed to close previous result set: {}", e);
            pyo3::exceptions::PyRuntimeError::new_err(format!(
                "Failed to close previous result set: {e}"
            ))
        })?;
    }

    let options = ExecuteOptions {
        timeout: Some(30),
        ..Default::default()
    };
    let first = target.execute(query, options).await.map_err(|e| {
        error!("execute: Failed to execute query: {}", e);
        pyo3::exceptions::PyRuntimeError::new_err(format!("Query execution failed: {e}"))
    })?;

    // The unified execute stops on the first statement boundary,
    // which may be a no-row statement (e.g. a leading DDL/DML in a
    // multi-statement batch). This cursor exposes the first
    // row-returning result set, so collapse forward to it — matching
    // the pre-statement-wise behavior fetchone/fetchall expect.
    if !matches!(first, StatementResult::Rows) {
        target.advance_to_rows().await.map_err(|e| {
            error!("execute: Failed to advance to first result set: {}", e);
            pyo3::exceptions::PyRuntimeError::new_err(format!("Query execution failed: {e}"))
        })?;
    }

    info!("execute: Query executed successfully");
    Ok(())
}

async fn fetch_one_on(target: &mut impl CursorTarget) -> PyResult<Option<PyRowWriter>> {
    if target.on_rows() {
        info!("fetchone: Got resultset, fetching next row");
        let col_count = target.column_count();
        let mut writer = PyRowWriter::new(col_count);
        let has_row = target.next_row_into(&mut writer).await.map_err(|e| {
            error!("fetchone: Failed to fetch row: {}", e);
            pyo3::exceptions::PyRuntimeError::new_err(format!("Failed to fetch row: {e}"))
        })?;
        if has_row {
            info!("fetchone: Got row with {} columns", col_count);
            return Ok(Some(writer));
        }
        info!("No more rows, closing result set");
        target.close_query().await.map_err(|e| {
            error!("fetchone: Failed to close result set: {}", e);
            pyo3::exceptions::PyRuntimeError::new_err(format!("Failed to close result set: {e}"))
        })?;
        info!("Result set closed successfully");
    }

    info!("fetchone: No more rows");
    Ok(None)
}

/// Python Cursor class for Core TDS backend
#[pyclass]
pub struct PyCoreCursor {
    tds_client: Arc<Mutex<TdsClient>>,
    mars_request: Option<Arc<Mutex<TdsRequest>>>,
    runtime_handle: Handle,
    has_resultset: bool,
}

#[pymethods]
impl PyCoreCursor {
    #[pyo3(signature = (query, params=None))]
    #[allow(unused_variables)]
    fn execute(
        &mut self,
        py: Python,
        query: String,
        params: Option<Vec<Py<PyAny>>>,
    ) -> PyResult<()> {
        info!("execute: Executing query: {}", query);

        let tds_client = self.tds_client.clone();
        let mars_request = self.mars_request.clone();
        let runtime_handle = self.runtime_handle.clone();

        // Execute query asynchronously with GIL released.
        py.detach(|| {
            runtime_handle.block_on(async {
                match mars_request {
                    Some(request) => {
                        execute_on(&mut *lock_renewed(&tds_client, &request).await, query).await
                    }
                    None => execute_on(&mut *tds_client.lock().await, query).await,
                }
            })
        })?;

        self.has_resultset = true;
        Ok(())
    }

    fn fetchone(&mut self, py: Python) -> PyResult<Option<Py<PyAny>>> {
        if !self.has_resultset {
            return Ok(None);
        }

        info!("fetchone: Fetching one row");

        let tds_client = self.tds_client.clone();
        let mars_request = self.mars_request.clone();
        let runtime_handle = self.runtime_handle.clone();

        // Fetch one row via next_row_into → PyRowWriter (bypasses RowToken)
        let result = py.detach(|| {
            runtime_handle.block_on(async {
                match mars_request {
                    Some(request) => fetch_one_on(&mut *request.lock().await).await,
                    None => fetch_one_on(&mut *tds_client.lock().await).await,
                }
            })
        })?;

        // Convert row to Python tuple (GIL re-acquired)
        if let Some(writer) = result {
            Python::attach(|py| {
                let py_tuple = writer.to_py_tuple(py)?;
                Ok(Some(py_tuple.into()))
            })
        } else {
            self.has_resultset = false;
            Ok(None)
        }
    }

    fn fetchall(&mut self, py: Python) -> PyResult<Vec<Py<PyAny>>> {
        if !self.has_resultset {
            return Ok(vec![]);
        }

        info!("fetchall: Fetching all rows");

        let mut results = Vec::new();
        while let Some(row) = self.fetchone(py)? {
            results.push(row);
        }

        info!("fetchall: Fetched {} rows", results.len());
        Ok(results)
    }

    fn fetchmany(&mut self, py: Python, size: Option<usize>) -> PyResult<Vec<Py<PyAny>>> {
        let fetch_size = size.unwrap_or(1);
        let mut results = Vec::new();

        for _ in 0..fetch_size {
            if let Some(row) = self.fetchone(py)? {
                results.push(row);
            } else {
                break;
            }
        }

        Ok(results)
    }

    fn close(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(req_arc) = self.mars_request.clone() {
            let handle = self.runtime_handle.clone();
            py.detach(|| {
                handle.block_on(async {
                    let mut req = req_arc.lock().await;
                    if req.has_open_batch() {
                        let _ = req.close_query().await;
                    }
                })
            });
        }
        self.has_resultset = false;
        Ok(())
    }

    /// Perform bulk copy operation to insert data into a SQL Server table.
    ///
    /// # Arguments
    ///
    /// * `table_name` - Name of the destination table (can include schema: "schema.table")
    /// * `data_source` - Python iterator yielding tuples of data to insert
    /// * `batch_size` - Number of rows per batch. Default: 0.
    ///   - When 0: All rows are sent in a single batch
    ///   - When N > 0: Rows are sent in batches of N rows each
    ///   - Each batch sends a DONE token to the server, enabling partial commit behavior
    /// * `timeout` - Timeout in seconds (default: 30). On a MARS connection the waits for the
    ///   cursor's request, which another call on the cursor can hold, and for a session, which can
    ///   last as long as another cursor's reset or recovery, count toward it, and running out of it
    ///   raises `TimeoutError` at any step.
    /// * `column_mappings` - Optional list for column mapping. Can be:
    ///   - List of column names: `['id', 'name', 'email']` - maps by ordinal position
    ///   - List of (ordinal, name) tuples: `[(0, 'id'), (1, 'name')]` - explicit mapping
    ///   If not provided, automatic ordinal-based mapping is used (0→0, 1→1, etc.).
    /// * `keep_identity` - Preserve source identity values. When False, identity values are assigned by the destination.
    /// * `check_constraints` - Check constraints while data is being inserted. By default, constraints are not checked.
    /// * `table_lock` - Obtain a bulk update lock for the duration of the bulk copy operation. When False, row locks are used.
    /// * `keep_nulls` - Preserve null values in the destination table regardless of the settings for default values.
    /// * `fire_triggers` - When True, cause the server to fire the insert triggers for the rows being inserted into the database.
    /// * `use_internal_transaction` - When True, wraps each batch in its own transaction. Default: False.
    ///
    ///   **When True:**
    ///   - BEGIN TRANSACTION before each batch
    ///   - COMMIT TRANSACTION after successful batch completion
    ///   - ROLLBACK TRANSACTION on batch failure
    ///   - Enables partial failure recovery: if batch 3 fails, batches 1-2 remain committed
    ///
    ///   **When False (default):**
    ///   - SQL Server autocommit mode applies
    ///   - Each batch is implicitly committed after DONE packet acknowledgment
    ///   - Similar partial recovery, but server-controlled
    ///
    ///   **Note:** This setting only applies when detecting an active transaction on the same connection.
    ///   In mssql-python, BulkCopy operations use a separate connection, so external transactions
    ///   from the parent connection do not affect BulkCopy behavior. On a MARS connection the
    ///   transaction is shared by every cursor, so a True value fails while another cursor has an
    ///   active request, and other cursors' requests fail while a batch runs.
    ///
    /// # Returns
    ///
    /// Dictionary containing:
    /// - `rows_copied` (int): Number of rows serialized to the wire by the
    ///   client, matching `Microsoft.Data.SqlClient`'s `SqlBulkCopy.RowsCopied`.
    ///   This is a client-side count, not a guarantee of the number of rows
    ///   inserted on the server (server-side triggers, for example, can change
    ///   the row count). It is also unaffected by distributed engines that
    ///   acknowledge one load with multiple DONE_COUNT tokens (issue #209).
    /// - `batch_count` (int): Number of batches sent
    /// - `elapsed_time` (float): Time taken in seconds
    /// - `rows_per_second` (float): Throughput in rows per second
    ///
    /// # Examples
    ///
    /// ```python
    /// cursor = connection.cursor()
    ///
    /// # Basic usage - all rows in single batch
    /// data = [(1, 'Alice'), (2, 'Bob')]
    /// result = cursor.bulkcopy('Users', iter(data))
    ///
    /// # With batch size for large datasets
    /// result = cursor.bulkcopy('Users', iter(large_data), batch_size=1000)
    ///
    /// # Partial failure recovery with internal transactions
    /// # If error at row 2500: rows 1-2000 committed, 2001-2500 rolled back
    /// result = cursor.bulkcopy(
    ///     'Users',
    ///     iter(large_data),
    ///     batch_size=1000,
    ///     use_internal_transaction=True
    /// )
    ///
    /// # With column mappings
    /// result = cursor.bulkcopy('Users', iter(data), column_mappings=['id', 'name'])
    /// print(f"Copied {result['rows_copied']} rows in {result['batch_count']} batches")
    /// ```
    #[pyo3(signature = (table_name, data_source, batch_size=0, timeout=30, column_mappings=None, keep_identity=false, check_constraints=false, table_lock=false, keep_nulls=false, fire_triggers=false, use_internal_transaction=false, python_logger=None))]
    #[allow(clippy::too_many_arguments)]
    fn bulkcopy(
        &mut self,
        py: Python,
        table_name: String,
        data_source: &Bound<'_, PyIterator>,
        batch_size: usize,
        timeout: u64,
        column_mappings: Option<&Bound<'_, PyAny>>,
        keep_identity: bool,
        check_constraints: bool,
        table_lock: bool,
        keep_nulls: bool,
        fire_triggers: bool,
        use_internal_transaction: bool,
        python_logger: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyDict>> {
        // Set up tracing bridge if logger provided
        let _guard = python_logger
            .map(|logger| scoped_tracing_bridge(Arc::new(logger.clone().unbind()), file!()));

        info!("bulkcopy: Starting bulkcopy to table: {}", table_name);

        // Build options from explicit parameters (defaults handled by PyO3 signature)
        let options = BulkCopyOptions {
            batch_size,
            timeout: Duration::from_secs(timeout),
            column_mappings: Self::parse_column_mappings(column_mappings)?,
            keep_identity,
            check_constraints,
            table_lock,
            keep_nulls,
            fire_triggers,
            use_internal_transaction,
        };
        info!(
            "bulkcopy: Parsed options - batch_size={}, timeout={:?}",
            options.batch_size, options.timeout
        );

        // Clone the TdsClient / MARS request handles for async execution
        let tds_client = self.tds_client.clone();
        let mars_request = self.mars_request.clone();

        // Track whether we need to auto-generate mappings
        let auto_generate_mappings = options.column_mappings.is_empty();
        if auto_generate_mappings {
            info!(
                "bulkcopy: No column mappings provided, will auto-generate from first row during streaming"
            );
        }

        // Waiting for a MARS session can last as long as another thread's reset
        // or recovery, so it runs without the GIL. Streaming from the Python
        // iterator below holds the GIL.
        let runtime_handle = self.runtime_handle.clone();
        let session_timeout = u32::try_from(timeout).unwrap_or(u32::MAX);
        // A MARS bulk copy's timeout runs from before it locks its request, so
        // that wait and the wait for a session count toward it.
        let mars_started = mars_request.is_some().then(Instant::now);
        let mut mars_guard = match (mars_request, mars_started) {
            (Some(req_arc), Some(started)) => Some(py.detach(|| {
                runtime_handle.block_on(admit_mars_bulk_copy(
                    &tds_client,
                    &req_arc,
                    started,
                    session_timeout,
                ))
            })?),
            _ => None,
        };

        info!("bulkcopy: Starting async execution with GIL held");
        let result = runtime_handle.block_on(async {
            info!("bulkcopy: Inside async block, acquiring TDS session");
            let mut single_guard;
            let base_bulk_copy = if let Some(guard) = mars_guard.as_mut() {
                // The session admitted above, without waiting again.
                let client = guard
                    .acquire_session_mut(true, Some(session_timeout), None)
                    .await
                    .map_err(mars_bulk_copy_start_error)?;
                BulkCopy::new(client, table_name)
            } else {
                single_guard = tds_client.lock().await;
                BulkCopy::new(&mut single_guard, table_name)
            };

            // Create BulkCopy instance
            info!("bulkcopy: Creating BulkCopy instance");
            let mut bulk_copy = base_bulk_copy
                .batch_size(options.batch_size)
                .timeout(options.timeout)
                .check_constraints(options.check_constraints)
                .fire_triggers(options.fire_triggers)
                .keep_identity(options.keep_identity)
                .keep_nulls(options.keep_nulls)
                .table_lock(options.table_lock)
                .use_internal_transaction(options.use_internal_transaction);
            if let Some(started) = mars_started {
                bulk_copy.start_timeout_at(started);
            }
            info!("bulkcopy: BulkCopy instance created");

            // Always retrieve destination metadata for type coercion
            // This is needed even when explicit mappings are provided, because we need
            // to know the target column types for proper value conversion
            info!("bulkcopy: Retrieving destination metadata for type coercion");
            let destination_metadata =
                bulk_copy
                    .retrieve_destination_metadata()
                    .await
                    .map_err(|e| {
                        error!("bulkcopy: Failed to retrieve destination metadata: {}", e);
                        bulk_copy_failure(
                            mars_started.is_some(),
                            e,
                            Some("Failed to retrieve destination metadata"),
                        )
                    })?;

            // Peek at first row from Python iterator to determine source column count for auto-mapping
            // This enables true streaming without collecting all rows upfront
            let mut py_iter = data_source.into_iter();
            // A MARS copy's clock already runs from before its admission.
            let first_read_started = mars_started.unwrap_or_else(Instant::now);
            let first_row_result = py_iter.next().transpose()?;

            // Capture first row's column count for row consistency validation
            let first_row_col_count = match &first_row_result {
                Some(first_tuple) => first_tuple.cast::<PyTuple>().map(|t| t.len()).ok(),
                _ => None,
            };

            let column_mappings = if auto_generate_mappings {
                if first_row_result.is_some() {
                    let src_col_count = first_row_col_count.unwrap_or(0);

                    info!(
                        "bulkcopy: First row has {} columns, destination has {} columns",
                        src_col_count,
                        destination_metadata.len()
                    );

                    // Auto-generate ordinal mappings for min(source_columns, destination_columns)
                    let mapping_count = std::cmp::min(src_col_count, destination_metadata.len());
                    let mut mappings = Vec::with_capacity(mapping_count);
                    for (i, col_meta) in destination_metadata.iter().enumerate().take(mapping_count)
                    {
                        mappings.push(ColumnMapping::ByOrdinal {
                            source: i,
                            destination: col_meta.column_name.clone(),
                        });
                    }
                    info!("bulkcopy: Auto-generated {} column mappings", mapping_count);
                    mappings
                } else {
                    info!("bulkcopy: Empty data source, no rows to copy");
                    Vec::new()
                }
            } else {
                options.column_mappings
            };

            // Add column mappings
            info!("bulkcopy: Adding {} column mappings", column_mappings.len());
            for mapping in column_mappings {
                let tds_mapping = match mapping {
                    ColumnMapping::ByName {
                        source,
                        destination,
                    } => TdsColumnMapping {
                        source: ColumnMappingSource::Name(source),
                        destination,
                    },
                    ColumnMapping::ByOrdinal {
                        source,
                        destination,
                    } => TdsColumnMapping {
                        source: ColumnMappingSource::Ordinal(source),
                        destination,
                    },
                };
                bulk_copy = bulk_copy.add_column_mapping(tds_mapping);
            }
            info!("bulkcopy: Column mappings added");

            // Get resolved column mappings for the row adapter
            info!("bulkcopy: Resolving column mappings");
            let resolved_mappings = bulk_copy.get_resolved_mappings().await.map_err(|e| {
                error!("bulkcopy: Failed to resolve column mappings: {}", e);
                bulk_copy_failure(
                    mars_started.is_some(),
                    e,
                    Some("Failed to resolve column mappings"),
                )
            })?;
            info!(
                "bulkcopy: Resolved {} column mappings",
                resolved_mappings.len()
            );
            let resolved_mappings_arc = Arc::new(resolved_mappings);

            // Create true streaming iterator from Python data source
            // Chain buffered look-ahead rows back with remaining rows for zero-copy streaming
            info!("bulkcopy: Creating streaming PythonRowAdapter iterator");
            // Declare each vector column's incoming representation from its first non-NULL
            // value, as Microsoft.Data.SqlClient does for untyped sources; SQL Server converts
            // it to the destination column. Rows are streamed, so look ahead a bounded number
            // of rows and replay them; all-NULL prefixes keep the destination representation.
            let mut incoming_metadata = destination_metadata;
            let mut first_row = first_row_result;
            // Look-ahead rows are converted as soon as they are inspected, before the iterator
            // advances, so a source that reuses mutable objects cannot rewrite buffered rows.
            let mut buffered_rows: Vec<PyResult<PythonBulkRow>> = Vec::new();
            let mut metadata_snapshot = Arc::new(incoming_metadata.clone());
            let mut snapshot_stale = false;
            let mut pending: Vec<usize> = resolved_mappings_arc
                .iter()
                .enumerate()
                .filter(|(_, mapping)| {
                    let destination = &incoming_metadata[mapping.destination_index];
                    destination.sql_type == SqlDbType::Vector && !destination.is_encrypted
                })
                .map(|(index, _)| index)
                .collect();
            if !pending.is_empty() {
                bulk_copy.start_timeout_at(first_read_started);
                bulk_copy.check_timeout().map_err(convert_tds_error)?;
            }
            while !pending.is_empty() && buffered_rows.len() < VECTOR_BULK_INPUT_LOOKAHEAD_ROWS {
                let next = first_row.take().map(Ok).or_else(|| py_iter.next());
                // Check before branching on EOF, so a slow end of input also times out here,
                // before any INSERT BULK is active.
                bulk_copy.check_timeout().map_err(convert_tds_error)?;
                let Some(row) = next else {
                    break;
                };
                let row = row?;
                if let Ok(tuple) = row.cast::<PyTuple>() {
                    let mut still_pending = Vec::with_capacity(pending.len());
                    for mapping_index in pending {
                        let mapping = &resolved_mappings_arc[mapping_index];
                        let Ok(sample) = tuple.get_item(mapping.source_index) else {
                            continue;
                        };
                        if sample.is_none() {
                            still_pending.push(mapping_index);
                            continue;
                        }
                        let destination = &incoming_metadata[mapping.destination_index];
                        let Some(input) = vector_bulk_input_for(&sample, destination)
                            .map_err(convert_tds_error)?
                        else {
                            continue;
                        };
                        let incoming = destination
                            .with_vector_bulk_input(input)
                            .map_err(convert_tds_error)?;
                        bulk_copy
                            .set_vector_bulk_input(&incoming.column_name, input)
                            .map_err(convert_tds_error)?;
                        incoming_metadata[mapping.destination_index] = incoming;
                        snapshot_stale = true;
                    }
                    pending = still_pending;
                }
                // Columns still pending are NULL in this row, so its conversion does not
                // depend on representations chosen for later rows.
                if snapshot_stale {
                    metadata_snapshot = Arc::new(incoming_metadata.clone());
                    snapshot_stale = false;
                }
                let adapter = PythonRowAdapter::with_metadata(
                    row.clone().unbind(),
                    Arc::clone(&metadata_snapshot),
                    Some(Arc::clone(&resolved_mappings_arc)),
                    first_row_col_count,
                );
                buffered_rows.push(Ok(PythonBulkRow::converted(&adapter, data_source.py())));
            }
            let metadata_arc = Arc::new(incoming_metadata);

            let live_rows = first_row.into_iter().map(Ok).chain(py_iter).map(|row| {
                row.map(|row| {
                    PythonBulkRow::Live(PythonRowAdapter::with_metadata(
                        row.unbind(),
                        Arc::clone(&metadata_arc),
                        Some(Arc::clone(&resolved_mappings_arc)),
                        first_row_col_count,
                    ))
                })
            });
            let mut source_error = None;
            let row_adapters = buffered_rows
                .into_iter()
                .chain(live_rows)
                .map(|row| capture_source_error(row, &mut source_error));

            // Execute bulk copy with zero-copy streaming
            info!("bulkcopy: Calling write_to_server_zerocopy");
            let bulk_result = bulk_copy
                .try_write_to_server_zerocopy(row_adapters)
                .await
                .map_err(|e| {
                    error!("bulkcopy: write_to_server_zerocopy failed: {}", e);
                    source_error
                        .take()
                        .unwrap_or_else(|| bulk_copy_failure(mars_started.is_some(), e, None))
                })?;
            info!(
                "bulkcopy: write_to_server_zerocopy completed successfully, rows_affected={}",
                bulk_result.rows_affected
            );

            Ok::<_, PyErr>(bulk_result)
        });
        drop(mars_guard);
        if let Some(request) = &self.mars_request {
            release_mars_session(py, &runtime_handle, request);
        }
        let result = result?;

        // Convert result to Python dict
        let py_result = PyDict::new(py);
        py_result.set_item("rows_copied", result.rows_affected)?;

        // Calculate batch count
        let batch_count = if options.batch_size > 0 {
            result.rows_affected.div_ceil(options.batch_size as u64)
        } else {
            1
        };
        py_result.set_item("batch_count", batch_count)?;

        py_result.set_item("elapsed_time", result.elapsed.as_secs_f64())?;

        let rows_per_second = if result.elapsed.as_secs_f64() > 0.0 {
            result.rows_affected as f64 / result.elapsed.as_secs_f64()
        } else {
            0.0
        };
        py_result.set_item("rows_per_second", rows_per_second)?;

        Ok(py_result.into())
    }

    /// Arrow-input bulk copy. Accepts any of:
    ///   * `pyarrow.Table` / `pyarrow.RecordBatch` / `pyarrow.RecordBatchReader`
    ///   * an iterable of `pyarrow.RecordBatch`
    ///   * any object exposing the Arrow PyCapsule stream interface
    ///     (`__arrow_c_stream__`).
    ///
    /// Returns the same `dict` shape as `bulkcopy`. Errors mirror `bulkcopy`'s.
    #[pyo3(signature = (table_name, source, batch_size=0, timeout=30, column_mappings=None, keep_identity=false, check_constraints=false, table_lock=false, keep_nulls=false, fire_triggers=false, use_internal_transaction=false, python_logger=None))]
    #[allow(clippy::too_many_arguments)]
    fn bulkcopy_arrow(
        &mut self,
        py: Python,
        table_name: String,
        source: &Bound<'_, PyAny>,
        batch_size: usize,
        timeout: u64,
        column_mappings: Option<&Bound<'_, PyAny>>,
        keep_identity: bool,
        check_constraints: bool,
        table_lock: bool,
        keep_nulls: bool,
        fire_triggers: bool,
        use_internal_transaction: bool,
        python_logger: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyDict>> {
        let _guard = python_logger
            .map(|logger| scoped_tracing_bridge(Arc::new(logger.clone().unbind()), file!()));

        info!(
            "bulkcopy_arrow: Starting Arrow bulkcopy to table: {}",
            table_name
        );

        let options = BulkCopyOptions {
            batch_size,
            timeout: Duration::from_secs(timeout),
            column_mappings: Self::parse_column_mappings(column_mappings)?,
            keep_identity,
            check_constraints,
            table_lock,
            keep_nulls,
            fire_triggers,
            use_internal_transaction,
        };

        let reader = Self::resolve_arrow_reader(source)?;
        let schema = read_schema_from_capsule(&reader)?;
        let auto_generate_mappings = options.column_mappings.is_empty();

        let tds_client = self.tds_client.clone();
        let mars_request = self.mars_request.clone();
        let runtime_handle = self.runtime_handle.clone();
        let session_timeout = u32::try_from(timeout).unwrap_or(u32::MAX);

        // D2: release the GIL while the Tokio runtime drives the bulk-copy
        // network I/O. `ArrowRowIter` re-acquires the GIL via `Python::attach`
        // only when it needs to pump the next Arrow batch, so releasing it here
        // lets other Python threads run during the (potentially long) transfer.
        let mut admitted = false;
        let result = py.detach(|| {
            runtime_handle.block_on(async {
                let mut mars_guard;
                let mut single_guard;
                // As in `bulkcopy`, a MARS copy's timeout covers its wait for
                // the request and its admission.
                let mars_started = mars_request.is_some().then(Instant::now);
                let base_bulk_copy =
                    if let (Some(req_arc), Some(started)) = (&mars_request, mars_started) {
                        mars_guard =
                            admit_mars_bulk_copy(&tds_client, req_arc, started, session_timeout)
                                .await?;
                        admitted = true;
                        // The session admitted above, without waiting again.
                        let client = mars_guard
                            .acquire_session_mut(true, Some(session_timeout), None)
                            .await
                            .map_err(mars_bulk_copy_start_error)?;
                        BulkCopy::new(client, table_name)
                    } else {
                        single_guard = tds_client.lock().await;
                        BulkCopy::new(&mut single_guard, table_name)
                    };

                let mut bulk_copy = base_bulk_copy
                    .batch_size(options.batch_size)
                    .timeout(options.timeout)
                    .check_constraints(options.check_constraints)
                    .fire_triggers(options.fire_triggers)
                    .keep_identity(options.keep_identity)
                    .keep_nulls(options.keep_nulls)
                    .table_lock(options.table_lock)
                    .use_internal_transaction(options.use_internal_transaction);
                if let Some(started) = mars_started {
                    bulk_copy.start_timeout_at(started);
                }

                let destination_metadata = bulk_copy
                    .retrieve_destination_metadata()
                    .await
                    .map_err(|e| {
                        error!(
                            "bulkcopy_arrow: Failed to retrieve destination metadata: {}",
                            e
                        );
                        bulk_copy_failure(
                            mars_started.is_some(),
                            e,
                            Some("Failed to retrieve destination metadata"),
                        )
                    })?;

                let mappings = if auto_generate_mappings {
                    let n = std::cmp::min(schema.fields().len(), destination_metadata.len());
                    (0..n)
                        .map(|i| ColumnMapping::ByOrdinal {
                            source: i,
                            destination: destination_metadata[i].column_name.clone(),
                        })
                        .collect()
                } else {
                    options.column_mappings
                };

                // Arrow tables carry named columns, so a by-name source mapping
                // is natural. Resolve each Arrow field name to its ordinal here
                // (where the schema is known) so the position-only bulk-load
                // engine only ever sees ordinals; unknown names fail fast with a
                // clear message instead of deep inside resolution.
                for mapping in mappings {
                    let tds_mapping = match mapping {
                        ColumnMapping::ByName {
                            source,
                            destination,
                        } => {
                            let source_index = schema
                                .fields()
                                .iter()
                                .position(|f| f.name().as_str() == source.as_str())
                                .ok_or_else(|| {
                                    let available = schema
                                        .fields()
                                        .iter()
                                        .map(|f| f.name().as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    pyo3::exceptions::PyValueError::new_err(format!(
                                        "Arrow source column '{source}' not found in schema \
                                         (available: {available})"
                                    ))
                                })?;
                            TdsColumnMapping {
                                source: ColumnMappingSource::Ordinal(source_index),
                                destination,
                            }
                        }
                        ColumnMapping::ByOrdinal {
                            source,
                            destination,
                        } => TdsColumnMapping {
                            source: ColumnMappingSource::Ordinal(source),
                            destination,
                        },
                    };
                    bulk_copy = bulk_copy.add_column_mapping(tds_mapping);
                }

                let resolved_mappings = bulk_copy.get_resolved_mappings().await.map_err(|e| {
                    bulk_copy_failure(
                        mars_started.is_some(),
                        e,
                        Some("Failed to resolve column mappings"),
                    )
                })?;

                let plans = build_column_plans(&schema, &destination_metadata, &resolved_mappings)
                    .map_err(convert_tds_error)?;
                // Arrow vectors are sent with their source base type and SQL Server
                // converts them, as Microsoft.Data.SqlClient does for typed vectors.
                let mut destination_metadata = destination_metadata;
                for plan in &plans {
                    let ColumnPlanKind::Vector { base_type } = plan.kind else {
                        continue;
                    };
                    let destination = &destination_metadata[plan.destination_index];
                    if VectorBaseType::try_from(destination.scale).map_err(convert_tds_error)?
                        == base_type
                    {
                        continue;
                    }
                    let input = VectorBulkInput::Native(base_type);
                    let incoming = destination
                        .with_vector_bulk_input(input)
                        .map_err(convert_tds_error)?;
                    bulk_copy
                        .set_vector_bulk_input(&incoming.column_name, input)
                        .map_err(convert_tds_error)?;
                    destination_metadata[plan.destination_index] = incoming;
                }
                let plans_arc = Arc::new(plans);
                let dest_arc = Arc::new(destination_metadata);

                let mut source_error = None;
                let row_iter = ArrowRowIter::new(reader, plans_arc, dest_arc, schema)
                    .map(|row| capture_source_error(row, &mut source_error));

                let bulk_result = bulk_copy
                    .try_write_to_server_zerocopy(row_iter)
                    .await
                    .map_err(|e| {
                        error!("bulkcopy_arrow: write_to_server_zerocopy failed: {}", e);
                        source_error
                            .take()
                            .unwrap_or_else(|| bulk_copy_failure(mars_started.is_some(), e, None))
                    })?;

                Ok::<_, PyErr>(bulk_result)
            })
        });
        // A copy refused before its admission holds no session, and the
        // request it gave up waiting for may still be held.
        if let Some(request) = mars_request.as_ref().filter(|_| admitted) {
            release_mars_session(py, &runtime_handle, request);
        }
        let result = result?;

        let py_result = PyDict::new(py);
        py_result.set_item("rows_copied", result.rows_affected)?;
        let batch_count = if options.batch_size > 0 {
            result.rows_affected.div_ceil(options.batch_size as u64)
        } else {
            1
        };
        py_result.set_item("batch_count", batch_count)?;
        py_result.set_item("elapsed_time", result.elapsed.as_secs_f64())?;
        let rows_per_second = if result.elapsed.as_secs_f64() > 0.0 {
            result.rows_affected as f64 / result.elapsed.as_secs_f64()
        } else {
            0.0
        };
        py_result.set_item("rows_per_second", rows_per_second)?;
        Ok(py_result.into())
    }
}

impl PyCoreCursor {
    /// Convert a TDS ColumnValue to a Python object
    pub(crate) fn column_value_to_python<'py>(
        py: Python<'py>,
        col_val: &ColumnValues,
    ) -> PyResult<Bound<'py, PyAny>> {
        use pyo3::types::{PyBytes, PyList, PyModule};

        Ok(match col_val {
            ColumnValues::Null => py.None().into_bound(py),
            ColumnValues::Bit(b) => (*b).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::TinyInt(i) => (*i).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::SmallInt(i) => (*i).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::Int(i) => (*i).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::BigInt(i) => (*i).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::Float(f) => (*f).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::Real(f) => (*f as f64).into_pyobject(py).unwrap().to_owned().into_any(),
            ColumnValues::String(s) => crate::row_writer::decode_string(s)
                .map_err(|error| {
                    crate::async_errors::map_tds_error("Failed to decode string", error, Vec::new())
                })?
                .into_pyobject(py)?
                .into_any(),
            ColumnValues::Uuid(u) => {
                // Convert Rust UUID to Python UUID object
                // Import uuid module and create UUID from bytes
                if let Ok(uuid_module) = PyModule::import(py, "uuid")
                    && let Ok(uuid_class) = uuid_module.getattr("UUID")
                {
                    // Convert UUID to bytes (16 bytes in RFC 4122 format)
                    let uuid_bytes = u.as_bytes();
                    let py_bytes = PyBytes::new(py, uuid_bytes);
                    // Call UUID(bytes=...) - use keyword argument
                    let kwargs = pyo3::types::PyDict::new(py);
                    if kwargs.set_item("bytes", py_bytes).is_ok()
                        && let Ok(uuid_obj) = uuid_class.call((), Some(&kwargs))
                    {
                        return Ok(uuid_obj.into_any());
                    }
                }
                // Fallback to string if UUID conversion fails
                u.to_string()
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::Bytes(b) => PyBytes::new(py, b).into_any(),
            ColumnValues::Vector(v) => {
                // Return Python list of floats for vectors
                // Float16 elements are held widened to f32, so both base types convert the same way
                match v.base_type() {
                    VectorBaseType::Float32 | VectorBaseType::Float16 => {
                        if let Some(vals) = v.as_f32() {
                            let list = PyList::new(py, vals.iter().map(|f| *f as f64)).unwrap();
                            return Ok(list.into_any());
                        }
                    }
                }
                // Fallback to string if conversion fails
                format!("{:?}", v)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::Numeric(n) | ColumnValues::Decimal(n) => {
                // Convert DecimalParts to Python Decimal object
                let mut decimal_buf = [0u8; DECIMAL_STR_LEN];
                let decimal_str = n.format_into(&mut decimal_buf);
                if let Ok(decimal_module) = PyModule::import(py, "decimal")
                    && let Ok(decimal_class) = decimal_module.getattr("Decimal")
                    && let Ok(decimal_obj) = decimal_class.call1((decimal_str,))
                {
                    return Ok(decimal_obj.into_any());
                }
                // Fallback to string if Decimal conversion fails
                decimal_str.into_pyobject(py).unwrap().to_owned().into_any()
            }
            ColumnValues::DateTime(dt) => {
                // Convert SqlDateTime to Python datetime.datetime object
                // SqlDateTime: days since 1900-01-01 (signed i32), time in 1/300th seconds (u32)
                if let Ok(datetime_module) = PyModule::import(py, "datetime")
                    && let Ok(date_class) = datetime_module.getattr("date")
                    && let Ok(datetime_class) = datetime_module.getattr("datetime")
                {
                    // Calculate the date by adding days to 1900-01-01
                    // 1900-01-01 has ordinal 693596 (days since 0001-01-01)
                    let base_ordinal: i32 = 693596;
                    let target_ordinal = base_ordinal + dt.days;

                    // Get the date from ordinal
                    if let Ok(date_obj) = date_class.call_method1("fromordinal", (target_ordinal,))
                    {
                        // Extract year, month, day from the date
                        if let (Ok(year), Ok(month), Ok(day)) = (
                            date_obj.getattr("year").and_then(|v| v.extract::<i32>()),
                            date_obj.getattr("month").and_then(|v| v.extract::<u8>()),
                            date_obj.getattr("day").and_then(|v| v.extract::<u8>()),
                        ) {
                            // Convert time ticks (1/300th seconds) to time components
                            let (hour, minute, second, microsecond) =
                                crate::types::ticks_to_time_components(dt.time);

                            if let Ok(datetime_obj) = datetime_class.call1((
                                year,
                                month,
                                day,
                                hour,
                                minute,
                                second,
                                microsecond,
                            )) {
                                return Ok(datetime_obj.into_any());
                            }
                        }
                    }
                }
                // Fallback to string if datetime conversion fails
                format!("{:?}", dt)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::SmallDateTime(dt) => {
                // Convert SqlSmallDateTime to Python datetime.datetime object
                // SqlSmallDateTime: days since 1900-01-01 (unsigned u16), time in minutes (u16)
                if let Ok(datetime_module) = PyModule::import(py, "datetime")
                    && let Ok(date_class) = datetime_module.getattr("date")
                    && let Ok(datetime_class) = datetime_module.getattr("datetime")
                {
                    // Calculate the date by adding days to 1900-01-01
                    // 1900-01-01 has ordinal 693596 (days since 0001-01-01)
                    let base_ordinal: i32 = 693596;
                    let target_ordinal = base_ordinal + (dt.days as i32);

                    // Get the date from ordinal
                    if let Ok(date_obj) = date_class.call_method1("fromordinal", (target_ordinal,))
                    {
                        // Extract year, month, day from the date
                        if let (Ok(year), Ok(month), Ok(day)) = (
                            date_obj.getattr("year").and_then(|v| v.extract::<i32>()),
                            date_obj.getattr("month").and_then(|v| v.extract::<u8>()),
                            date_obj.getattr("day").and_then(|v| v.extract::<u8>()),
                        ) {
                            // Convert time in minutes to time components
                            let total_minutes = dt.time as u32;

                            let hour = (total_minutes / 60) as u8;
                            let minute = (total_minutes % 60) as u8;

                            if let Ok(datetime_obj) =
                                datetime_class.call1((year, month, day, hour, minute, 0, 0))
                            {
                                return Ok(datetime_obj.into_any());
                            }
                        }
                    }
                }
                // Fallback to string if datetime conversion fails
                format!("{:?}", dt)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::Money(m) => {
                // Convert SqlMoney to Python Decimal object
                // Money values are stored as 8-byte integers representing units of 1/10000
                let lsb_in_i64 = (m.lsb_part as i64) & 0x00000000FFFFFFFF;
                let money_val = lsb_in_i64 | ((m.msb_part as i64) << 32);

                // Format as decimal string with 4 decimal places
                let sign = if money_val < 0 { "-" } else { "" };
                let magnitude = money_val.unsigned_abs();
                let decimal_str = format!("{sign}{}.{:04}", magnitude / 10000, magnitude % 10000);

                if let Ok(decimal_module) = PyModule::import(py, "decimal")
                    && let Ok(decimal_class) = decimal_module.getattr("Decimal")
                    && let Ok(decimal_obj) = decimal_class.call1((decimal_str.as_str(),))
                {
                    return Ok(decimal_obj.into_any());
                }
                // Fallback to string if Decimal conversion fails
                decimal_str.into_pyobject(py).unwrap().to_owned().into_any()
            }
            ColumnValues::SmallMoney(m) => {
                // Convert SqlSmallMoney to Python Decimal object
                // SmallMoney values are stored as 4-byte integers representing units of 1/10000
                let money_val = m.int_val as i64;

                // Format as decimal string with 4 decimal places
                let sign = if money_val < 0 { "-" } else { "" };
                let magnitude = money_val.unsigned_abs();
                let decimal_str = format!("{sign}{}.{:04}", magnitude / 10000, magnitude % 10000);

                if let Ok(decimal_module) = PyModule::import(py, "decimal")
                    && let Ok(decimal_class) = decimal_module.getattr("Decimal")
                    && let Ok(decimal_obj) = decimal_class.call1((decimal_str.as_str(),))
                {
                    return Ok(decimal_obj.into_any());
                }
                // Fallback to string if Decimal conversion fails
                decimal_str.into_pyobject(py).unwrap().to_owned().into_any()
            }
            ColumnValues::Date(sql_date) => {
                // Convert SqlDate to Python datetime.date object
                // SqlDate stores 0-based days since 0001-01-01 (date(1,1,1) = day 0)
                // Python's fromordinal() expects 1-based ordinals (date(1,1,1) = ordinal 1)
                // So we need to add 1 to convert back
                if let Ok(datetime_module) = PyModule::import(py, "datetime")
                    && let Ok(date_class) = datetime_module.getattr("date")
                {
                    // Add 1 to convert from 0-based days to 1-based ordinal
                    let ordinal = sql_date.get_days() + 1;
                    if let Ok(date_obj) = date_class.call_method1("fromordinal", (ordinal,)) {
                        return Ok(date_obj.into_any());
                    }
                }
                // Fallback to string if date conversion fails
                format!("{:?}", col_val)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::Time(sql_time) => {
                // Convert SqlTime to Python datetime.time object
                // SqlTime stores time as 100-nanosecond units since midnight
                // We need to extract hours, minutes, seconds, and microseconds
                if let Ok(datetime_module) = PyModule::import(py, "datetime")
                    && let Ok(time_class) = datetime_module.getattr("time")
                {
                    let time_100ns = sql_time.time_nanoseconds;

                    // Convert 100-nanosecond units to components
                    // 1 hour = 36,000,000,000 units (100ns)
                    // 1 minute = 600,000,000 units (100ns)
                    // 1 second = 10,000,000 units (100ns)
                    // 1 microsecond = 10 units (100ns)

                    let hour = (time_100ns / 36_000_000_000) as u8;
                    let remainder = time_100ns % 36_000_000_000;

                    let minute = (remainder / 600_000_000) as u8;
                    let remainder = remainder % 600_000_000;

                    let second = (remainder / 10_000_000) as u8;
                    let remainder = remainder % 10_000_000;

                    let microsecond = (remainder / 10) as u32;

                    if let Ok(time_obj) = time_class.call1((hour, minute, second, microsecond)) {
                        return Ok(time_obj.into_any());
                    }
                }
                // Fallback to string if time conversion fails
                format!("{:?}", col_val)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::DateTime2(dt2) => {
                // Convert SqlDateTime2 to Python datetime.datetime object
                // SqlDateTime2: days since 0001-01-01 (0-based, u32), time as SqlTime (100ns units)
                if let Ok(datetime_module) = PyModule::import(py, "datetime")
                    && let Ok(date_class) = datetime_module.getattr("date")
                    && let Ok(datetime_class) = datetime_module.getattr("datetime")
                {
                    // Calculate ordinal: SqlDateTime2.days is 0-based from 0001-01-01
                    // Python's fromordinal is 1-based (date(1,1,1) = ordinal 1)
                    // So we need to add 1
                    let ordinal = dt2.days + 1;

                    // Get the date from ordinal
                    if let Ok(date_obj) = date_class.call_method1("fromordinal", (ordinal,)) {
                        // Extract year, month, day from the date
                        if let (Ok(year), Ok(month), Ok(day)) = (
                            date_obj.getattr("year").and_then(|v| v.extract::<i32>()),
                            date_obj.getattr("month").and_then(|v| v.extract::<u8>()),
                            date_obj.getattr("day").and_then(|v| v.extract::<u8>()),
                        ) {
                            // Convert time from 100-nanosecond units to time components
                            // SqlTime.time_nanoseconds is already in 100ns units
                            let time_100ns = dt2.time.time_nanoseconds;

                            let hour = (time_100ns / 36_000_000_000) as u8;
                            let remainder = time_100ns % 36_000_000_000;

                            let minute = (remainder / 600_000_000) as u8;
                            let remainder = remainder % 600_000_000;

                            let second = (remainder / 10_000_000) as u8;
                            let remainder = remainder % 10_000_000;

                            let microsecond = (remainder / 10) as u32;

                            if let Ok(datetime_obj) = datetime_class.call1((
                                year,
                                month,
                                day,
                                hour,
                                minute,
                                second,
                                microsecond,
                            )) {
                                return Ok(datetime_obj.into_any());
                            }
                        }
                    }
                }
                // Fallback to string if datetime2 conversion fails
                format!("{:?}", dt2)
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
            ColumnValues::DateTimeOffset(dto) => {
                let datetime_module = PyModule::import(py, "datetime")?;
                let date_class = datetime_module.getattr("date")?;
                let datetime_class = datetime_module.getattr("datetime")?;
                let timezone_class = datetime_module.getattr("timezone")?;
                let timedelta_class = datetime_module.getattr("timedelta")?;
                let ordinal = dto.datetime2.days.checked_add(1).ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err("DATETIMEOFFSET date is out of range")
                })?;
                let date_obj = date_class.call_method1("fromordinal", (ordinal,))?;
                let year = date_obj.getattr("year")?.extract::<i32>()?;
                let month = date_obj.getattr("month")?.extract::<u8>()?;
                let day = date_obj.getattr("day")?.extract::<u8>()?;
                let time_100ns = dto.datetime2.time.time_nanoseconds;
                let hour = (time_100ns / 36_000_000_000) as u8;
                let remainder = time_100ns % 36_000_000_000;
                let minute = (remainder / 600_000_000) as u8;
                let remainder = remainder % 600_000_000;
                let second = (remainder / 10_000_000) as u8;
                let microsecond = ((remainder % 10_000_000) / 10) as u32;
                let offset = timedelta_class.call1((0, dto.offset as i32 * 60, 0))?;
                let timezone = timezone_class.call1((offset,))?;
                let utc = timezone_class.getattr("utc")?;
                let utc_datetime = datetime_class.call1((
                    year,
                    month,
                    day,
                    hour,
                    minute,
                    second,
                    microsecond,
                    utc,
                ))?;
                utc_datetime
                    .call_method1("astimezone", (timezone,))?
                    .into_any()
            }
            ColumnValues::Json(json) => crate::row_writer::decode_utf8(&json.bytes)
                .map_err(|error| {
                    crate::async_errors::map_tds_error("Failed to decode JSON", error, Vec::new())
                })?
                .into_pyobject(py)?
                .into_any(),
            ColumnValues::Xml(xml) => {
                // Return XML as a plain string (convert from UTF-16LE bytes to UTF-8 string)
                xml.as_string()
                    .into_pyobject(py)
                    .unwrap()
                    .to_owned()
                    .into_any()
            }
        })
    }

    /// Parse column mappings from Python list.
    ///
    /// Supports two formats:
    /// - `List[str]`: `['col1', 'col2']` — list index = source ordinal
    /// - `List[Tuple[int|str, str]]`: `[(0, 'col1'), ('src', 'dst')]` — explicit mapping
    fn parse_column_mappings(
        mappings_obj: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Vec<ColumnMapping>> {
        use pyo3::exceptions::PyTypeError;

        let Some(mappings) = mappings_obj else {
            return Ok(Vec::new());
        };
        if !mappings.is_instance_of::<PyList>() {
            return Err(PyTypeError::new_err("column_mappings must be a list"));
        }

        let list: &Bound<'_, PyList> = mappings.cast()?;
        if list.is_empty() {
            return Ok(Vec::new());
        }

        let first = list.get_item(0)?;
        if first.is_instance_of::<PyTuple>() {
            Self::parse_tuple_mappings(list)
        } else if first.extract::<String>().is_ok() {
            Self::parse_string_mappings(list)
        } else {
            Err(PyTypeError::new_err(
                "column_mappings elements must be str or (int|str, str) tuples",
            ))
        }
    }

    /// `['colA', 'colB']` → `[(0, colA), (1, colB)]`
    fn parse_string_mappings(list: &Bound<'_, PyList>) -> PyResult<Vec<ColumnMapping>> {
        use pyo3::exceptions::PyTypeError;

        list.iter()
            .enumerate()
            .map(|(i, item)| {
                let destination: String = item.extract().map_err(|_| {
                    PyTypeError::new_err(format!(
                        "Not all items in column mapping are the same type. column_mappings[{i}]: expected str, got {}",
                        item.get_type()
                    ))
                })?;
                Ok(ColumnMapping::ByOrdinal {
                    source: i,
                    destination,
                })
            })
            .collect()
    }

    /// `[(0, 'colA'), ('src', 'dst')]`
    fn parse_tuple_mappings(list: &Bound<'_, PyList>) -> PyResult<Vec<ColumnMapping>> {
        list.iter()
            .enumerate()
            .map(|(i, item)| Self::parse_one_tuple(i, &item))
            .collect()
    }

    fn parse_one_tuple(i: usize, item: &Bound<'_, PyAny>) -> PyResult<ColumnMapping> {
        use pyo3::exceptions::PyTypeError;

        if !item.is_instance_of::<PyTuple>() {
            return Err(PyTypeError::new_err(format!(
                "Not all items in column mapping are the same type. column_mappings[{i}]: expected tuple, got {}",
                item.get_type()
            )));
        }
        if item.len()? != 2 {
            return Err(PyTypeError::new_err(
                "Each mapping tuple must have exactly 2 elements: (source, destination)",
            ));
        }

        let source = item.get_item(0)?;
        let destination = item.get_item(1)?.extract::<String>()?;

        if let Ok(name) = source.extract::<String>() {
            Ok(ColumnMapping::ByName {
                source: name,
                destination,
            })
        } else if let Ok(ordinal) = source.extract::<usize>() {
            Ok(ColumnMapping::ByOrdinal {
                source: ordinal,
                destination,
            })
        } else {
            Err(PyTypeError::new_err(
                "Tuple source must be str (name) or int (ordinal)",
            ))
        }
    }

    fn __repr__(&self) -> String {
        "PyCoreCursor()".to_string()
    }
}

impl PyCoreCursor {
    pub fn new(tds_client: Arc<Mutex<TdsClient>>, runtime_handle: Handle) -> Self {
        Self {
            tds_client,
            mars_request: None,
            runtime_handle,
            has_resultset: false,
        }
    }

    pub fn new_mars(
        tds_client: Arc<Mutex<TdsClient>>,
        mars_request: TdsRequest,
        runtime_handle: Handle,
    ) -> Self {
        Self {
            tds_client,
            mars_request: Some(Arc::new(Mutex::new(mars_request))),
            runtime_handle,
            has_resultset: false,
        }
    }

    /// The request this cursor runs on under MARS, which its connection drains
    /// before COMMIT or ROLLBACK.
    pub(crate) fn mars_request(&self) -> Option<&Arc<Mutex<TdsRequest>>> {
        self.mars_request.as_ref()
    }

    /// Coerce a Python source object into a `pyarrow.RecordBatchReader`.
    ///
    /// Accepted shapes (in priority order):
    ///   * an object exposing `__arrow_c_stream__` — wrapped via
    ///     `pyarrow.RecordBatchReader.from_stream` (pyarrow ≥ 14).
    ///   * `pyarrow.RecordBatchReader` — used as-is.
    ///   * `pyarrow.Table` — wrapped via `Table.to_reader()`.
    ///   * `pyarrow.RecordBatch` — wrapped as a single-batch reader.
    ///   * an iterable yielding `pyarrow.RecordBatch` — stitched through
    ///     `RecordBatchReader.from_batches(schema, iter)` after peeking the
    ///     first batch for schema.
    fn resolve_arrow_reader(source: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        use pyo3::exceptions::{PyImportError, PyTypeError};
        let py = source.py();

        let pyarrow = py.import("pyarrow").map_err(|e| {
            PyImportError::new_err(format!("pyarrow is required for bulkcopy_arrow: {}", e))
        })?;
        let rbr_cls = pyarrow.getattr("RecordBatchReader")?;

        // Re-exporting a reader as a C stream replaces each batch's schema with
        // the stream schema, hiding later field annotations from validation.
        if source.is_instance(&rbr_cls)? {
            return Ok(source.clone().unbind());
        }

        if source.hasattr("__arrow_c_stream__")? && rbr_cls.hasattr("from_stream")? {
            // Covers pyarrow.Table, pandas.DataFrame (≥2.2), polars.DataFrame,
            // duckdb results, and anything else implementing the C-stream PCI.
            let reader = rbr_cls.call_method1("from_stream", (source,))?;
            return Ok(reader.unbind());
        }

        let table_cls = pyarrow.getattr("Table")?;
        if source.is_instance(&table_cls)? {
            let reader = source.call_method0("to_reader")?;
            return Ok(reader.unbind());
        }

        let batch_cls = pyarrow.getattr("RecordBatch")?;
        if source.is_instance(&batch_cls)? {
            let schema = source.getattr("schema")?;
            let batches = pyo3::types::PyList::new(py, [source])?;
            let reader = rbr_cls.call_method1("from_batches", (schema, batches))?;
            return Ok(reader.unbind());
        }

        // B1: single-batch producers exposing the Arrow PyCapsule *array*
        // interface (`__arrow_c_array__`) but not the stream interface. Import
        // the one batch via the C data interface and wrap it as a single-batch
        // reader. Stream producers were already handled above and take priority.
        if source.hasattr("__arrow_c_array__")? {
            let capsules = source.call_method0("__arrow_c_array__")?;
            let schema_capsule = capsules.get_item(0)?;
            let array_capsule = capsules.get_item(1)?;
            let batch = batch_cls
                .call_method1("_import_from_c_capsule", (schema_capsule, array_capsule))?;
            let schema = batch.getattr("schema")?;
            let batches = pyo3::types::PyList::new(py, [batch])?;
            let reader = rbr_cls.call_method1("from_batches", (schema, batches))?;
            return Ok(reader.unbind());
        }

        // Last-resort: arbitrary iterable. Peek the first batch to learn the
        // schema, then chain it back with the rest via from_batches.
        if let Ok(iter) = source.try_iter() {
            let mut iter = iter;
            let peeked = if let Some(item) = iter.by_ref().next() {
                let item = item?;
                if !item.is_instance(&batch_cls)? {
                    return Err(PyTypeError::new_err(
                        "iterable must yield pyarrow.RecordBatch instances",
                    ));
                }
                Some(item.unbind())
            } else {
                None
            };
            let Some(first) = peeked else {
                return Err(PyTypeError::new_err(
                    "Arrow source iterable is empty; cannot infer schema",
                ));
            };
            let first_bound = first.bind(py);
            let schema = first_bound.getattr("schema")?;

            // Stitch first batch back in front of the remaining iterator
            // using `itertools.chain` from Python (no intermediate list).
            let itertools = py.import("itertools")?;
            let chain = itertools.getattr("chain")?;
            let one_list = pyo3::types::PyList::new(py, [first_bound])?;
            let chained = chain.call1((one_list, iter))?;
            let reader = rbr_cls.call_method1("from_batches", (schema, chained))?;
            return Ok(reader.unbind());
        }

        Err(PyTypeError::new_err(
            "source must be a pyarrow.Table / RecordBatch / RecordBatchReader, an \
             iterable of RecordBatch, or implement __arrow_c_stream__",
        ))
    }
}

/// Read the Arrow schema from a `pyarrow.RecordBatchReader` via the C data
/// interface. We pre-allocate an empty `FFI_ArrowSchema` and let pyarrow
/// fill it with `Schema._export_to_c`.
fn read_schema_from_capsule(reader: &Py<PyAny>) -> PyResult<SchemaRef> {
    Python::attach(|py| {
        let bound = reader.bind(py);
        let schema_obj = bound.getattr("schema")?;
        let mut ffi_schema = FFI_ArrowSchema::empty();
        let ptr_int = (&mut ffi_schema as *mut FFI_ArrowSchema) as usize;
        schema_obj.call_method1("_export_to_c", (ptr_int,))?;
        let schema = Schema::try_from(&ffi_schema).map_err(|e| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "Failed to import Arrow schema via C data interface: {e}"
            ))
        })?;
        Ok(Arc::new(schema))
    })
}

fn capture_source_error<T>(
    result: PyResult<T>,
    source_error: &mut Option<PyErr>,
) -> mssql_tds::core::TdsResult<T> {
    result.map_err(|error| {
        *source_error = Some(error);
        mssql_tds::error::Error::UsageError("Bulk copy source failed".into())
    })
}

/// Iterator over the Arrow source, yielding one [`ArrowBatchRowAdapter`] per
/// row. Pulls a fresh `RecordBatch` from the Python reader whenever the
/// current batch is exhausted; the per-batch import is the only Python touch
/// inside the write loop.
struct ArrowRowIter {
    reader: Py<PyAny>,
    /// Schema the plans were built from; later batches must agree on vector metadata.
    schema: SchemaRef,
    plans: Arc<Vec<ColumnPlan>>,
    dest_metadata: Arc<Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata>>,
    current: Option<Arc<RecordBatch>>,
    row_idx: usize,
    finished: bool,
}

impl ArrowRowIter {
    fn new(
        reader: Py<PyAny>,
        plans: Arc<Vec<ColumnPlan>>,
        dest_metadata: Arc<Vec<mssql_tds::datatypes::bulk_copy_metadata::BulkCopyColumnMetadata>>,
        schema: SchemaRef,
    ) -> Self {
        Self {
            reader,
            schema,
            plans,
            dest_metadata,
            current: None,
            row_idx: 0,
            finished: false,
        }
    }

    /// Pull the next non-empty `RecordBatch` from the Python reader. Returns
    /// `Ok(false)` when the reader is exhausted.
    fn pump_next_batch(&mut self) -> PyResult<bool> {
        loop {
            if self.finished {
                return Ok(false);
            }
            let next = Python::attach(|py| -> PyResult<Option<Arc<RecordBatch>>> {
                let bound = self.reader.bind(py);
                let res = bound.call_method0("read_next_batch");
                match res {
                    Ok(batch_obj) => Ok(Some(import_record_batch_from_pyarrow(&batch_obj)?)),
                    Err(e) if e.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => Ok(None),
                    Err(e) => Err(e),
                }
            })?;

            match next {
                None => {
                    self.finished = true;
                    return Ok(false);
                }
                Some(batch) => {
                    validate_batch_schema(
                        &self.schema,
                        batch.schema().as_ref(),
                        &self.plans,
                        &self.dest_metadata,
                    )
                    .map_err(convert_tds_error)?;
                    validate_batch_vector_metadata(
                        &self.schema,
                        batch.schema().as_ref(),
                        &self.plans,
                    )
                    .map_err(convert_tds_error)?;
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    self.current = Some(batch);
                    self.row_idx = 0;
                    return Ok(true);
                }
            }
        }
    }
}

impl Iterator for ArrowRowIter {
    type Item = PyResult<ArrowBatchRowAdapter>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(batch) = self.current.as_ref()
                && self.row_idx < batch.num_rows()
            {
                let adapter = ArrowBatchRowAdapter {
                    batch: Arc::clone(batch),
                    row_idx: self.row_idx,
                    plans: Arc::clone(&self.plans),
                    dest_metadata: Arc::clone(&self.dest_metadata),
                };
                self.row_idx += 1;
                return Some(Ok(adapter));
            }
            match self.pump_next_batch() {
                Ok(true) => continue,
                Ok(false) => return None,
                Err(e) => {
                    self.finished = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Import a single `pyarrow.RecordBatch` into an arrow-rs `RecordBatch` via
/// the C data interface. Avoids any Python-side serialization.
fn import_record_batch_from_pyarrow(batch_obj: &Bound<'_, PyAny>) -> PyResult<Arc<RecordBatch>> {
    let mut ffi_array = FFI_ArrowArray::empty();
    let mut ffi_schema = FFI_ArrowSchema::empty();
    let array_ptr_int = (&mut ffi_array as *mut FFI_ArrowArray) as usize;
    let schema_ptr_int = (&mut ffi_schema as *mut FFI_ArrowSchema) as usize;
    batch_obj.call_method1("_export_to_c", (array_ptr_int, schema_ptr_int))?;

    let data = unsafe { from_ffi(ffi_array, &ffi_schema) }
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("{e}")))?;
    let struct_array = StructArray::from(data);
    Ok(Arc::new(RecordBatch::from(struct_array)))
}

/// Bulk copy options parsed from Python kwargs
#[derive(Debug, Clone)]
#[allow(dead_code)] // Will be used when implementing actual bulk copy
struct BulkCopyOptions {
    // Performance settings
    batch_size: usize,
    timeout: Duration,

    // Column mappings
    column_mappings: Vec<ColumnMapping>,

    // Bulk copy options
    keep_identity: bool,
    check_constraints: bool,
    table_lock: bool,
    keep_nulls: bool,
    fire_triggers: bool,
    use_internal_transaction: bool,
}

impl Default for BulkCopyOptions {
    fn default() -> Self {
        Self {
            batch_size: 0,
            timeout: Duration::from_secs(30),
            column_mappings: Vec::new(),
            keep_identity: false,
            check_constraints: false,
            table_lock: false,
            keep_nulls: false,
            fire_triggers: false,
            use_internal_transaction: false,
        }
    }
}

/// Column mapping from source to destination
#[derive(Debug, Clone)]
enum ColumnMapping {
    /// Map by column name
    ByName { source: String, destination: String },
    /// Map by column ordinal (0-based)
    ByOrdinal { source: usize, destination: String },
}

/// A MARS client connected to `mssql-mock-tds` on a runtime of its own, as the
/// sync cursor and connection drive it, with `setup` filling the registry.
#[cfg(test)]
pub(crate) struct SyncMarsMock {
    pub(crate) runtime: tokio::runtime::Runtime,
    pub(crate) client: Arc<Mutex<TdsClient>>,
    pub(crate) store: Arc<Mutex<mssql_mock_tds::ConnectionStore>>,
    pub(crate) shutdown: tokio::sync::oneshot::Sender<()>,
}

#[cfg(test)]
impl SyncMarsMock {
    pub(crate) fn start(setup: impl FnOnce(&mut mssql_mock_tds::QueryRegistry)) -> Self {
        Self::connect(setup, false, true)
    }

    /// As [`Self::start`], with session recovery negotiated, so a connection
    /// that breaks while idle reconnects on its next command.
    pub(crate) fn start_recoverable(
        setup: impl FnOnce(&mut mssql_mock_tds::QueryRegistry),
    ) -> Self {
        Self::connect(setup, true, true)
    }

    /// As [`Self::start`], with MARS off, for the paths MARS must leave as
    /// they were.
    pub(crate) fn start_without_mars(
        setup: impl FnOnce(&mut mssql_mock_tds::QueryRegistry),
    ) -> Self {
        Self::connect(setup, false, false)
    }

    fn connect(
        setup: impl FnOnce(&mut mssql_mock_tds::QueryRegistry),
        recoverable: bool,
        mars: bool,
    ) -> Self {
        use mssql_mock_tds::{MockTdsServer, SmpMockConfig};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (client, store, shutdown) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("bind mock server")
                .with_smp_config(SmpMockConfig::default());
            let addr = server.local_addr();
            {
                let registry = server.query_registry();
                let mut registry = registry.lock().await;
                setup(&mut registry);
                if recoverable {
                    registry.set_session_recovery(true);
                }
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
            ctx.mars_enabled = mars;
            if recoverable {
                ctx.connect_retry_count = 1;
                ctx.connect_retry_interval = 0;
            }
            let datasource = format!("tcp:{},{}", addr.ip(), addr.port());
            let client = TdsConnectionProvider {}
                .create_client(ctx, &datasource, None)
                .await
                .expect("MARS connect");
            (client, store, shutdown)
        });
        Self {
            runtime,
            client: Arc::new(Mutex::new(client)),
            store,
            shutdown,
        }
    }

    pub(crate) fn cursor(&self) -> PyCoreCursor {
        let request = self
            .runtime
            .block_on(async { self.client.lock().await.create_request() })
            .unwrap();
        PyCoreCursor::new_mars(
            Arc::clone(&self.client),
            request,
            self.runtime.handle().clone(),
        )
    }

    pub(crate) fn active_requests(&self) -> usize {
        self.runtime
            .block_on(async { self.client.lock().await.active_mars_request_count() })
    }

    pub(crate) fn finish(self) {
        drop(self.client);
        self.runtime
            .block_on(crate::async_handle::assert_no_protocol_violations(
                &self.store,
            ));
        let _ = self.shutdown.send(());
    }
}

/// A one-column `INT` result for [`SyncMarsMock`]'s registry.
#[cfg(test)]
pub(crate) fn mock_int_rows(column: &str, values: &[i32]) -> mssql_mock_tds::QueryResponse {
    use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
    QueryResponse::new(
        vec![ColumnDefinition::new(column, SqlDataType::Int)],
        values
            .iter()
            .map(|&v| Row::new(vec![ColumnValue::Int(v)]))
            .collect(),
    )
}

/// A MARS request dropped with unread results inside a transaction retires the
/// connection, so a cursor collected without `close()` drains its request
/// first, off the collecting thread, as the async cursor's finalizer does.
impl Drop for PyCoreCursor {
    fn drop(&mut self) {
        if let Some(request) = self.mars_request.take() {
            self.runtime_handle.spawn(async move {
                if let Err(error) = request.lock().await.close_query().await {
                    error!("cursor drop: could not drain the MARS request: {}", error);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use mssql_tds::datatypes::column_values::{
        ColumnValues, SqlDateTime2, SqlDateTimeOffset, SqlTime,
    };
    use pyo3::exceptions::PyOverflowError;
    use pyo3::prelude::*;

    use super::PyCoreCursor;

    fn json_arrow_rows(reader: Py<PyAny>) -> super::ArrowRowIter {
        use mssql_tds::connection::bulk_copy::ResolvedColumnMapping;
        use mssql_tds::datatypes::bulk_copy_metadata::{BulkCopyColumnMetadata, SqlDbType};
        let schema = super::read_schema_from_capsule(&reader).unwrap();
        let dest = std::sync::Arc::new(vec![
            BulkCopyColumnMetadata::new("doc", SqlDbType::Json, SqlDbType::Json.to_tds_type())
                .with_nullable(true),
        ]);
        let mappings = [ResolvedColumnMapping {
            source_index: 0,
            destination_index: 0,
            destination_name: "doc".into(),
            destination_type: SqlDbType::Json,
        }];
        let plans =
            std::sync::Arc::new(super::build_column_plans(&schema, &dest, &mappings).unwrap());
        super::ArrowRowIter::new(reader, plans, dest, schema)
    }

    #[test]
    fn json_arrow_real_importers_preserve_slices_nulls_and_text() {
        Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            globals
                .set_item("pa", py.import("pyarrow").unwrap())
                .unwrap();
            for ty in [
                "pa.string()",
                "pa.large_string()",
                "pa.string_view()",
                "pa.json_(pa.string())",
                "pa.json_(pa.large_string())",
                "pa.json_(pa.string_view())",
            ] {
                let code = std::ffi::CString::new(format!(
                    "pa.record_batch([pa.array(['discard', ' {{\"x\":1,\"x\":2}} ', None, '123', 'true', 'null', 'not JSON'], type={ty}).slice(1)], names=['doc'])"
                )).unwrap();
                let batch = py.eval(&code, Some(&globals), None).unwrap();
                globals.set_item("batch", &batch).unwrap();
                for producer in [
                    "batch",
                    "pa.Table.from_batches([batch])",
                    "pa.RecordBatchReader.from_batches(batch.schema, [batch])",
                    "[batch]",
                    "type('ArraySource', (), {'__arrow_c_array__': lambda self, requested_schema=None: batch.__arrow_c_array__()})()",
                    "type('StreamSource', (), {'__arrow_c_stream__': lambda self, requested_schema=None: pa.RecordBatchReader.from_batches(batch.schema, [batch]).__arrow_c_stream__()})()",
                ] {
                    let source = py
                        .eval(
                            &std::ffi::CString::new(producer).unwrap(),
                            Some(&globals),
                            None,
                        )
                        .unwrap();
                    let reader = PyCoreCursor::resolve_arrow_reader(&source).unwrap();
                    let mut rows = json_arrow_rows(reader);
                    for expected in [
                        ColumnValues::Json(mssql_tds::datatypes::sql_json::SqlJson::from(
                            " {\"x\":1,\"x\":2} ".to_string(),
                        )),
                        ColumnValues::Null,
                        ColumnValues::Json(mssql_tds::datatypes::sql_json::SqlJson::from(
                            "123".to_string(),
                        )),
                        ColumnValues::Json(mssql_tds::datatypes::sql_json::SqlJson::from(
                            "true".to_string(),
                        )),
                        ColumnValues::Json(mssql_tds::datatypes::sql_json::SqlJson::from(
                            "null".to_string(),
                        )),
                        ColumnValues::Json(mssql_tds::datatypes::sql_json::SqlJson::from(
                            "not JSON".to_string(),
                        )),
                    ] {
                        let row = rows.next().unwrap().unwrap();
                        assert_eq!(
                            row.plans[0]
                                .extract_value(
                                    row.batch.column(0).as_ref(),
                                    row.row_idx,
                                    &row.dest_metadata[0]
                                )
                                .unwrap(),
                            expected
                        );
                    }
                    assert!(rows.next().is_none());
                }
            }
        });
    }

    #[test]
    fn json_arrow_reader_keeps_later_logical_annotations() {
        Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            globals
                .set_item("pa", py.import("pyarrow").unwrap())
                .unwrap();
            py.run(
                pyo3::ffi::c_str!(
                    "schema = pa.schema([('doc', pa.string())])\n\
                     first = pa.record_batch([pa.array(['{}'])], schema=schema)\n\
                     tagged_schema = pa.schema([pa.field('doc', pa.string(), metadata={'ARROW:extension:name':'unknown.extension'})])\n\
                     tagged = pa.record_batch([pa.array([], type=pa.string())], schema=tagged_schema)\n\
                     reader = pa.RecordBatchReader.from_batches(schema, [first, tagged])\n"
                ),
                Some(&globals), None,
            ).unwrap();
            let source = globals.get_item("reader").unwrap().unwrap();
            let reader = PyCoreCursor::resolve_arrow_reader(&source).unwrap();
            let mut rows = json_arrow_rows(reader);
            assert!(rows.next().unwrap().is_ok());
            assert!(
                rows.next().is_some_and(|row| row.is_err()),
                "later annotations were erased"
            );
        });
    }

    #[test]
    fn json_arrow_import_validates_empty_batch_annotations_and_physical_drift() {
        Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            globals
                .set_item("pa", py.import("pyarrow").unwrap())
                .unwrap();
            py.run(
                pyo3::ffi::c_str!(
                    "schema = pa.schema([('doc', pa.string())])\n\
                 first = pa.record_batch([pa.array(['{}'])], schema=schema)\n"
                ),
                Some(&globals),
                None,
            )
            .unwrap();
            for fields in [
                "[pa.field('doc', pa.string(), metadata={'ARROW:extension:name': 'unknown.extension'})]",
                "[pa.field('doc', pa.string(), metadata={'ARROW:extension:metadata': 'bad'})]",
                "[pa.field('doc', pa.int32())]",
                "[pa.field('renamed', pa.string())]",
                "[]",
            ] {
                let code = std::ffi::CString::new(format!(
                    "later_schema = pa.schema({fields})\n\
                     later = pa.record_batch([pa.array([], type=f.type) for f in later_schema], schema=later_schema)\n\
                     batches = iter([first, later])\n\
                     reader = type('Reader', (), {{'schema': schema, 'read_next_batch': lambda self: next(batches)}})()\n"
                )).unwrap();
                py.run(&code, Some(&globals), None).unwrap();
                let reader = globals.get_item("reader").unwrap().unwrap().unbind();
                let mut rows = json_arrow_rows(reader);
                assert!(rows.next().unwrap().is_ok());
                assert!(rows.next().unwrap().is_err(), "{fields}");
                assert!(rows.next().is_none());
            }
        });
    }

    #[test]
    fn arrow_batch_import_error_is_not_eof() {
        Python::attach(|py| {
            let reader = py
                .eval(
                    pyo3::ffi::c_str!(
                        "type('Reader', (), {'read_next_batch': lambda self: type('BadBatch', (), {'_export_to_c': lambda *args: (_ for _ in ()).throw(ValueError('batch import failed'))})()})()"
                    ),
                    None,
                    None,
                )
                .unwrap()
                .unbind();
            let mut rows = super::ArrowRowIter::new(
                reader,
                std::sync::Arc::new(Vec::new()),
                std::sync::Arc::new(Vec::new()),
                std::sync::Arc::new(arrow::datatypes::Schema::empty()),
            );
            let error = rows
                .next()
                .expect("import error was treated as EOF")
                .err()
                .unwrap();
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            assert!(error.to_string().contains("batch import failed"));
            assert!(rows.next().is_none());
        });
    }

    #[test]
    fn arrow_source_error_is_not_eof() {
        Python::attach(|py| {
            let reader = py.eval(
                pyo3::ffi::c_str!("type('Reader', (), {'read_next_batch': lambda self: (_ for _ in ()).throw(ValueError('producer failed'))})()"),
                None, None,
            ).unwrap().unbind();
            let mut rows = super::ArrowRowIter::new(
                reader,
                std::sync::Arc::new(Vec::new()),
                std::sync::Arc::new(Vec::new()),
                std::sync::Arc::new(arrow::datatypes::Schema::empty()),
            );
            let error = rows
                .next()
                .expect("producer error was treated as EOF")
                .err()
                .unwrap();
            assert!(error.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            assert!(error.to_string().contains("producer failed"));
            assert!(rows.next().is_none());
        });
    }

    #[test]
    fn column_json_conversion_rejects_malformed_utf8() {
        use mssql_tds::datatypes::sql_json::SqlJson;

        let value = ColumnValues::Json(SqlJson::new(b"{\"value\":\"\x80\"}".to_vec()));
        Python::attach(|py| {
            let error = PyCoreCursor::column_value_to_python(py, &value).unwrap_err();
            assert!(error.is_instance_of::<crate::async_errors::DataError>(py));
            assert!(error.to_string().contains("Invalid UTF-8"));
        });
    }

    #[test]
    fn column_string_conversion_rejects_malformed_utf8() {
        use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
        use mssql_tds::token::tokens::SqlCollation;

        for encoding in [
            EncodingType::Utf8,
            EncodingType::LcidBased(SqlCollation {
                info: 0x0409,
                lcid_language_id: 0x0409,
                col_flags: 0x40,
                sort_id: 0,
            }),
        ] {
            for bytes in [
                vec![0x80],
                vec![0xc0, 0xaf],
                vec![0xe2, 0x82],
                vec![0xf0, 0x28, 0x8c, 0xbc],
            ] {
                let value = ColumnValues::String(SqlString::new(bytes, encoding));
                Python::attach(|py| {
                    let error = PyCoreCursor::column_value_to_python(py, &value).unwrap_err();
                    assert!(error.is_instance_of::<crate::async_errors::DataError>(py));
                    assert!(error.to_string().contains("Invalid UTF-8"));
                });
            }
        }
    }

    #[test]
    fn column_string_conversion_preserves_valid_text_and_non_utf8_replacement() {
        use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
        use mssql_tds::token::tokens::SqlCollation;

        for (bytes, encoding, expected) in [
            (
                "valid:\u{6f22}\u{1f600}\0e\u{301}".as_bytes().to_vec(),
                EncodingType::Utf8,
                "valid:\u{6f22}\u{1f600}\0e\u{301}",
            ),
            (b"A\0\0\xd8".to_vec(), EncodingType::Utf16, "A\u{fffd}"),
            (
                vec![0x82],
                EncodingType::LcidBased(SqlCollation {
                    info: 0x0411,
                    lcid_language_id: 0x0411,
                    col_flags: 0,
                    sort_id: 0,
                }),
                "\u{fffd}",
            ),
        ] {
            let value = ColumnValues::String(SqlString::new(bytes, encoding));
            Python::attach(|py| {
                assert_eq!(
                    PyCoreCursor::column_value_to_python(py, &value)
                        .unwrap()
                        .extract::<String>()
                        .unwrap(),
                    expected
                );
            });
        }
    }

    #[test]
    fn datetimeoffset_lower_bound_overflow_is_reported() {
        let value = ColumnValues::DateTimeOffset(SqlDateTimeOffset {
            datetime2: SqlDateTime2 {
                days: 0,
                time: SqlTime {
                    time_nanoseconds: 0,
                    scale: 7,
                },
            },
            offset: -840,
        });

        Python::attach(|py| {
            let error = PyCoreCursor::column_value_to_python(py, &value).unwrap_err();
            assert!(error.is_instance_of::<PyOverflowError>(py));
        });
    }

    #[test]
    fn datetimeoffset_upper_bound_overflow_is_reported() {
        let value = ColumnValues::DateTimeOffset(SqlDateTimeOffset {
            datetime2: SqlDateTime2 {
                days: 3_652_058,
                time: SqlTime {
                    time_nanoseconds: 863_999_999_990,
                    scale: 7,
                },
            },
            offset: 840,
        });

        Python::attach(|py| {
            let error = PyCoreCursor::column_value_to_python(py, &value).unwrap_err();
            assert!(error.is_instance_of::<PyOverflowError>(py));
        });
    }

    /// Waiting for a MARS session behind another cursor's connection reset ends
    /// with the bulk copy's timeout and does not hold the GIL, so other Python
    /// threads run meanwhile.
    #[test]
    fn mars_bulkcopy_waits_for_its_session_without_the_gil_and_within_its_timeout() {
        use mssql_mock_tds::{MockTdsServer, QueryResponse, SmpMockConfig};
        use mssql_tds::connection::client_context::ClientContext;
        use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
        use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
        use pyo3::types::PyList;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        const RESET_ANSWERED_AFTER: Duration = Duration::from_secs(3);

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (client, carrier, store, shutdown) = runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .unwrap()
                .with_smp_config(SmpMockConfig::default());
            let addr = server.local_addr();
            server.query_registry().lock().await.register(
                "SELECT SLOW",
                QueryResponse::select_one().with_delay(RESET_ANSWERED_AFTER),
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
            let mut client = TdsConnectionProvider {}
                .create_client(ctx, &datasource, None)
                .await
                .unwrap();
            client.try_prepare_reset_connection(false).unwrap();
            let mut request = client.create_request().unwrap();
            let carrier = tokio::spawn(async move {
                request.execute("SELECT SLOW".to_string(), ()).await?;
                request.close_query().await
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let store = store.lock().await;
                let resets: u64 = store
                    .all()
                    .keys()
                    .filter_map(|&id| store.smp_details(id))
                    .map(|smp| smp.reset_connection_count)
                    .sum();
                if resets > 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "the reset was not sent");
                drop(store);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            (client, carrier, store, shutdown)
        });
        let client = Arc::new(tokio::sync::Mutex::new(client));
        let request = runtime
            .block_on(async { client.lock().await.create_request() })
            .unwrap();
        let mut cursor =
            PyCoreCursor::new_mars(Arc::clone(&client), request, runtime.handle().clone());

        let gil_taken_at = std::sync::Mutex::new(None);
        let (result, started, returned_at) = std::thread::scope(|scope| {
            Python::attach(|py| {
                // This thread holds the GIL, so the helper gets it only when
                // the bulk copy lets it go.
                scope.spawn(|| {
                    Python::attach(|_| *gil_taken_at.lock().unwrap() = Some(Instant::now()));
                });
                let rows = PyList::new(py, [(1,)]).unwrap();
                let rows = rows.as_any().try_iter().unwrap();
                let started = Instant::now();
                let result = cursor.bulkcopy(
                    py,
                    "T".to_string(),
                    &rows,
                    0,
                    1,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                );
                // Before anything runs Python code, which would hand the GIL over.
                let returned_at = Instant::now();
                let result = result.map(|_| ()).map_err(|error| error.to_string());
                (result, started, returned_at)
            })
        });

        let elapsed = returned_at - started;
        assert!(
            matches!(&result, Err(message) if message.starts_with("TimeoutError: Failed to start MARS bulk copy")),
            "{result:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "{elapsed:?}");
        let gil_taken_at = gil_taken_at.into_inner().unwrap().expect("helper ran");
        assert!(gil_taken_at < returned_at);

        runtime.block_on(async {
            carrier.await.unwrap().unwrap();
            drop(cursor);
            client.lock().await.close_connection().await.unwrap();
            drop(client);
            crate::async_handle::assert_no_protocol_violations(&store).await;
        });
        let _ = shutdown.send(());
    }

    /// `[dbo].[t]`'s destination metadata batch, as `mssql-tds` builds it
    /// (`metadata_retriever.rs`, `build_table_metadata_query`).
    const DBO_T_METADATA_QUERY: &str = r#"SELECT @@TRANCOUNT;

DECLARE @Column_Names NVARCHAR(MAX) = NULL;
DECLARE @object_id INT = OBJECT_ID(N'[dbo].[t]');
DECLARE @sql NVARCHAR(MAX);
SET @sql = N'SELECT @CN = COALESCE(@CN + N'', '', N'''') + QUOTENAME([name]) FROM sys.all_columns WHERE [object_id] = @ObjId';
IF EXISTS (SELECT TOP 1 * FROM sys.all_columns WHERE [object_id] = OBJECT_ID('sys.all_columns') AND [name] = 'graph_type')
    SET @sql = @sql + N' AND COALESCE([graph_type], 0) NOT IN (1, 3, 4, 6, 7)';
SET @sql = @sql + N' ORDER BY [column_id] ASC';
EXEC sp_executesql @sql, N'@CN NVARCHAR(MAX) OUTPUT, @ObjId INT', @CN = @Column_Names OUTPUT, @ObjId = @object_id;

SELECT @Column_Names = COALESCE(@Column_Names, '*');

SET FMTONLY ON;
EXEC(N'SELECT ' + @Column_Names + N' FROM [dbo].[t]');
SET FMTONLY OFF;

EXEC sp_tablecollations_100 N'[dbo].[t]';"#;

    /// Answers `dbo.t`'s metadata lookup: `@@TRANCOUNT` 0, then one `INT`
    /// column `id`, which has no collation.
    fn register_dbo_t(registry: &mut mssql_mock_tds::QueryRegistry) {
        register_dbo_t_after(registry, None);
    }

    /// [`register_dbo_t`], answered after `delay`.
    fn register_dbo_t_after(
        registry: &mut mssql_mock_tds::QueryRegistry,
        delay: Option<std::time::Duration>,
    ) {
        use mssql_mock_tds::ResultSetResponse;
        let trancount = super::mock_int_rows("", &[0]);
        let trancount = match delay {
            Some(delay) => trancount.with_delay(delay),
            None => trancount,
        };
        registry.register_result_sets(
            DBO_T_METADATA_QUERY,
            vec![
                ResultSetResponse::new(trancount, Vec::new()),
                ResultSetResponse::new(super::mock_int_rows("id", &[]), Vec::new()),
                ResultSetResponse::new(super::mock_int_rows("colid", &[]), Vec::new()),
            ],
        );
    }

    /// Bulk copies one `id` row into `table` through `bulkcopy_arrow` or
    /// `bulkcopy`.
    fn copy_one_row(
        py: Python<'_>,
        cursor: &mut PyCoreCursor,
        table: &str,
        arrow: bool,
    ) -> Result<(), String> {
        OneRowSource::new(arrow).copy(py, cursor, table, 1)
    }

    /// One `id` row for `bulkcopy_arrow`, as a pyarrow table, or for
    /// `bulkcopy`, as an iterator of tuples. Tests that time a copy build it
    /// before their clock and their delays start: the first pyarrow import in
    /// a test process takes a few hundred milliseconds, which would shift
    /// their windows.
    enum OneRowSource {
        Arrow(Py<PyAny>),
        Rows(Py<pyo3::types::PyIterator>),
    }

    impl OneRowSource {
        fn new(arrow: bool) -> Self {
            Python::attach(|py| {
                if arrow {
                    let globals = pyo3::types::PyDict::new(py);
                    globals
                        .set_item("pa", py.import("pyarrow").unwrap())
                        .unwrap();
                    let source = py
                        .eval(
                            c"pa.table({'id': pa.array([1], pa.int32())})",
                            Some(&globals),
                            None,
                        )
                        .unwrap();
                    Self::Arrow(source.unbind())
                } else {
                    let rows = pyo3::types::PyList::new(py, [(1,)]).unwrap();
                    Self::Rows(rows.as_any().try_iter().unwrap().unbind())
                }
            })
        }

        /// Bulk copies the row into `table` with a `timeout` in seconds.
        fn copy(
            self,
            py: Python<'_>,
            cursor: &mut PyCoreCursor,
            table: &str,
            timeout: u64,
        ) -> Result<(), String> {
            let copied = match self {
                Self::Arrow(source) => cursor.bulkcopy_arrow(
                    py,
                    table.to_string(),
                    source.bind(py),
                    0,
                    timeout,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                ),
                Self::Rows(rows) => cursor.bulkcopy(
                    py,
                    table.to_string(),
                    rows.bind(py),
                    0,
                    timeout,
                    None,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                ),
            };
            copied.map(drop).map_err(|error| error.to_string())
        }
    }

    /// `[dbo].[t]`'s `INSERT BULK` preamble for its one `INT` column, as
    /// `mssql-tds` builds it (`message/bulk_load.rs`, `build_insert_bulk_command`).
    const DBO_T_INSERT_BULK: &str = "INSERT BULK [dbo].[t] ([id] int)";

    /// How a test delays a MARS bulk copy of one row into `dbo.t`: another
    /// thread holds the cursor's request for `request_held`, the copy waits
    /// for a session behind another request's connection reset that ends after
    /// `reset_ends`, and the server answers its metadata lookup after
    /// `metadata` and its `INSERT BULK` after `preamble`.
    #[derive(Default)]
    struct CopyDelays {
        request_held: Option<std::time::Duration>,
        reset_ends: Option<std::time::Duration>,
        metadata: Option<std::time::Duration>,
        preamble: Option<std::time::Duration>,
    }

    /// Copies one row into `dbo.t` on a MARS cursor with a `timeout` in
    /// seconds, delayed as `delays` says. Returns the outcome and how long the
    /// call took, once the cursor's session was given back and the cursor ran
    /// its next command, whatever the copy ended with.
    fn copy_delayed(
        arrow: bool,
        timeout: u64,
        delays: CopyDelays,
    ) -> (Result<(), String>, std::time::Duration) {
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        let source = OneRowSource::new(arrow);
        let mock = super::SyncMarsMock::start(|registry| {
            register_dbo_t_after(registry, delays.metadata);
            registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
            if let Some(delay) = delays.reset_ends {
                registry.register("SELECT SLOW", QueryResponse::select_one().with_delay(delay));
            }
            if let Some(delay) = delays.preamble {
                registry.register(
                    DBO_T_INSERT_BULK,
                    QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
                );
                registry.set_update_count(DBO_T_INSERT_BULK, 0);
            }
        });
        let carrier = delays.reset_ends.map(|_| {
            let mut request = mock.runtime.block_on(async {
                let mut client = mock.client.lock().await;
                client.try_prepare_reset_connection(false).unwrap();
                client.create_request().unwrap()
            });
            let carrier = mock.runtime.spawn(async move {
                request.execute("SELECT SLOW".to_string(), ()).await?;
                request.close_query().await
            });
            mock.runtime.block_on(async {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let store = mock.store.lock().await;
                    let resets: u64 = store
                        .all()
                        .keys()
                        .filter_map(|&id| store.smp_details(id))
                        .map(|smp| smp.reset_connection_count)
                        .sum();
                    if resets > 0 {
                        break;
                    }
                    assert!(Instant::now() < deadline, "the reset was not sent");
                    drop(store);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            carrier
        });
        let mut cursor = mock.cursor();
        let releaser = delays.request_held.map(|held| {
            let request = std::sync::Arc::clone(cursor.mars_request.as_ref().unwrap());
            let lock = mock.runtime.block_on(request.lock_owned());
            std::thread::spawn(move || {
                std::thread::sleep(held);
                drop(lock);
            })
        });
        let (result, elapsed) = Python::attach(|py| {
            let started = Instant::now();
            let result = source.copy(py, &mut cursor, "dbo.t", timeout);
            (result, started.elapsed())
        });
        if let Some(releaser) = releaser {
            releaser.join().unwrap();
        }
        if let Some(carrier) = carrier {
            mock.runtime
                .block_on(async { carrier.await.unwrap().unwrap() });
        }
        settles_and_runs_next(&mock, &mut cursor, &format!("arrow {arrow}: {result:?}"));
        drop(cursor);
        mock.finish();
        (result, elapsed)
    }

    /// Whatever a MARS cursor's last call ended with, every session settles and
    /// is given back, and the cursor runs its next command.
    fn settles_and_runs_next(mock: &super::SyncMarsMock, cursor: &mut PyCoreCursor, context: &str) {
        use std::time::{Duration, Instant};
        let settled = Instant::now() + Duration::from_secs(5);
        while mock.active_requests() > 0 {
            assert!(
                Instant::now() < settled,
                "{context}: a session was never given back"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let next = Python::attach(|py| {
            cursor
                .execute(py, "SELECT 1".to_string(), None)
                .and_then(|_| cursor.fetchone(py))
                .map(|row| row.is_some())
                .map_err(|error| error.to_string())
        });
        assert_eq!(next, Ok(true), "{context}: the next command");
    }

    /// Copies one row into `dbo.t`, with a 3-second timeout, on a MARS cursor
    /// admitted about 1.5 seconds late, behind another request's connection
    /// reset; the server answers the copy's metadata lookup after
    /// `metadata_delay` and its `INSERT BULK` after `preamble_delay`. Returns
    /// the outcome and how long the call took.
    fn copy_admitted_late(
        arrow: bool,
        metadata_delay: Option<std::time::Duration>,
        preamble_delay: Option<std::time::Duration>,
    ) -> (Result<(), String>, std::time::Duration) {
        copy_delayed(
            arrow,
            3,
            CopyDelays {
                reset_ends: Some(std::time::Duration::from_millis(1500)),
                metadata: metadata_delay,
                preamble: preamble_delay,
                ..CopyDelays::default()
            },
        )
    }

    /// A MARS bulk copy's timeout covers its wait for a session: admitted after
    /// half of its 3 seconds, a copy whose `INSERT BULK` the server answers
    /// 2.5 seconds later fails with the timeout at 3 seconds instead of running
    /// a timeout of its own, through both entry points.
    #[test]
    fn mars_bulkcopy_charges_its_admission_to_its_timeout() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) =
                copy_admitted_late(arrow, None, Some(Duration::from_millis(2500)));
            // The deadline ends the wait for the INSERT BULK's answer.
            assert!(
                matches!(&result, Err(message) if message.starts_with("TimeoutError: ")
                    && message.contains("deadline has elapsed")),
                "arrow {arrow}: {result:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(2900) && elapsed < Duration::from_millis(3750),
                "arrow {arrow}: {elapsed:?}"
            );
        }
    }

    /// Admitted late, a MARS bulk copy that fits the rest of its timeout copies
    /// its row, through both entry points.
    #[test]
    fn mars_bulkcopy_admitted_late_copies_a_row_that_fits_its_timeout() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) = copy_admitted_late(arrow, None, None);
            assert_eq!(result, Ok(()), "arrow {arrow}");
            assert!(
                elapsed >= Duration::from_millis(1400),
                "arrow {arrow}: admitted before the reset ended, {elapsed:?}"
            );
        }
    }

    /// The metadata lookup of a MARS bulk copy admitted late gets only the rest
    /// of the copy's timeout, rounded up to whole seconds, and its timeout is
    /// the copy's: admitted after half of 3 seconds, a lookup the server answers
    /// 4 seconds later fails with `TimeoutError` at about 3.5 seconds, through
    /// both entry points.
    #[test]
    fn mars_bulkcopy_metadata_lookup_ends_with_the_copys_timeout() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) =
                copy_admitted_late(arrow, Some(Duration::from_millis(4000)), None);
            assert!(
                matches!(&result, Err(message)
                    if message.starts_with("TimeoutError: Failed to retrieve destination metadata")),
                "arrow {arrow}: {result:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(3400) && elapsed < Duration::from_millis(4250),
                "arrow {arrow}: {elapsed:?}"
            );
        }
    }

    /// A MARS bulk copy whose timeout ran out before its metadata lookup fails
    /// that lookup with `TimeoutError` before sending it, through both entry
    /// points. Its admission takes the rest of the timeout in whole seconds
    /// rounded up, so it can end after the deadline: with the cursor's request
    /// held for 0.9 of 2 seconds, it gets 2 seconds, and the reset it waits
    /// behind ends at about 2.4.
    #[test]
    fn mars_bulkcopy_spent_before_its_metadata_lookup_raises_timeout_error() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) = copy_delayed(
                arrow,
                2,
                CopyDelays {
                    request_held: Some(Duration::from_millis(900)),
                    reset_ends: Some(Duration::from_millis(2400)),
                    ..CopyDelays::default()
                },
            );
            assert!(
                matches!(&result, Err(message)
                    if message.starts_with("TimeoutError: Failed to retrieve destination metadata")),
                "arrow {arrow}: {result:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(2200) && elapsed < Duration::from_millis(2900),
                "arrow {arrow}: {elapsed:?}"
            );
        }
    }

    /// A MARS bulk copy's metadata lookup runs within what is left of its
    /// timeout rounded up to whole seconds, so its answer can arrive after the
    /// deadline. The next step, resolving the column mappings, then finds the
    /// deadline spent and raises `TimeoutError`, through both entry points.
    #[test]
    fn mars_bulkcopy_spent_during_its_metadata_lookup_raises_timeout_error() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) = copy_delayed(
                arrow,
                2,
                CopyDelays {
                    request_held: Some(Duration::from_millis(500)),
                    metadata: Some(Duration::from_millis(1750)),
                    ..CopyDelays::default()
                },
            );
            assert!(
                matches!(&result, Err(message)
                    if message.starts_with("TimeoutError: Failed to resolve column mappings")),
                "arrow {arrow}: {result:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(2150) && elapsed < Duration::from_millis(2500),
                "arrow {arrow}: {elapsed:?}"
            );
        }
    }

    /// A MARS bulk copy's timeout covers its wait for the cursor's request,
    /// which another call on the cursor can hold: held for 3 seconds, a copy
    /// with 1 fails with `TimeoutError` when its timeout runs out, before
    /// asking for a session; held for 0.5 of 2, it copies its row. Through
    /// both entry points.
    #[test]
    fn mars_bulkcopy_charges_its_request_lock_wait_to_its_timeout() {
        use std::time::Duration;
        for arrow in [false, true] {
            for (held, timeout, fits) in [
                (Duration::from_secs(3), 1, false),
                (Duration::from_millis(500), 2, true),
            ] {
                let (result, elapsed) = copy_delayed(
                    arrow,
                    timeout,
                    CopyDelays {
                        request_held: Some(held),
                        ..CopyDelays::default()
                    },
                );
                if fits {
                    assert_eq!(result, Ok(()), "arrow {arrow}");
                    assert!(
                        elapsed >= Duration::from_millis(450),
                        "arrow {arrow}: {elapsed:?}"
                    );
                } else {
                    assert!(
                        matches!(&result, Err(message)
                            if message.starts_with("TimeoutError: Failed to start MARS bulk copy")),
                        "arrow {arrow}: {result:?}"
                    );
                    assert!(
                        elapsed >= Duration::from_millis(900)
                            && elapsed < Duration::from_millis(1500),
                        "arrow {arrow}: {elapsed:?}"
                    );
                }
            }
        }
    }

    /// A MARS bulk copy's wait for a session gets what its wait for the
    /// cursor's request left of its timeout, in whole seconds rounded up: with
    /// the request held for 1.2 of 3 seconds and a reset that outlasts the
    /// timeout, admission gets 2 seconds and fails with `TimeoutError` at
    /// about 3.2, not 4.2. Through both entry points.
    #[test]
    fn mars_bulkcopy_admission_gets_what_its_request_lock_wait_left() {
        use std::time::Duration;
        for arrow in [false, true] {
            let (result, elapsed) = copy_delayed(
                arrow,
                3,
                CopyDelays {
                    request_held: Some(Duration::from_millis(1200)),
                    reset_ends: Some(Duration::from_secs(5)),
                    ..CopyDelays::default()
                },
            );
            assert!(
                matches!(&result, Err(message)
                    if message.starts_with("TimeoutError: Failed to start MARS bulk copy")),
                "arrow {arrow}: {result:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(2900) && elapsed < Duration::from_millis(3750),
                "arrow {arrow}: {elapsed:?}"
            );
        }
    }

    /// Without MARS a bulk copy keeps `convert_tds_error`'s mapping, which raises
    /// a timeout inside a request as `RuntimeError` (User Story 47181); only a
    /// MARS copy's deadline raises `TimeoutError`. Through both entry points.
    #[test]
    fn bulkcopy_without_mars_keeps_its_timeout_mapping() {
        use mssql_mock_tds::QueryResponse;
        use std::time::Duration;
        for arrow in [false, true] {
            let mock = super::SyncMarsMock::start_without_mars(|registry| {
                register_dbo_t(registry);
                registry.register(
                    DBO_T_INSERT_BULK,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_delay(Duration::from_millis(2500)),
                );
                registry.set_update_count(DBO_T_INSERT_BULK, 0);
            });
            let mut cursor = PyCoreCursor::new(
                std::sync::Arc::clone(&mock.client),
                mock.runtime.handle().clone(),
            );
            let result =
                Python::attach(|py| OneRowSource::new(arrow).copy(py, &mut cursor, "dbo.t", 1));
            assert!(
                matches!(&result, Err(message) if message.starts_with("RuntimeError: ")
                    && message.contains("deadline has elapsed")),
                "arrow {arrow}: {result:?}"
            );
            drop(cursor);
            mock.finish();
        }
    }

    /// A MARS bulk copy gives back the session it was admitted on, whether it
    /// copies its rows or fails after admission, through both entry points, and
    /// its cursor runs its next command. A held session keeps a sibling's
    /// internal-transaction bulk copy out and turns an idle failure
    /// unrecoverable.
    #[test]
    fn mars_bulkcopy_gives_its_session_back_whether_it_copies_or_fails() {
        let mock = super::SyncMarsMock::start(|registry| {
            register_dbo_t(registry);
            registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
        });
        for arrow in [false, true] {
            for (table, copies) in [("dbo.t", true), ("T", false)] {
                let mut cursor = mock.cursor();
                let result = Python::attach(|py| copy_one_row(py, &mut cursor, table, arrow));
                assert_eq!(result.is_ok(), copies, "arrow {arrow}, {table}: {result:?}");
                assert_eq!(
                    mock.active_requests(),
                    0,
                    "arrow {arrow}, {table}: {result:?}"
                );
                settles_and_runs_next(
                    &mock,
                    &mut cursor,
                    &format!("arrow {arrow}, {table}: {result:?}"),
                );
            }
        }
        mock.finish();
    }

    /// A cursor collected with unread rows inside a transaction drains its MARS
    /// request instead of dropping it, which would retire the connection under
    /// its sibling cursors.
    #[test]
    fn mars_cursor_dropped_with_unread_rows_in_a_transaction_keeps_the_connection() {
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        let big: Vec<i32> = (0..100_000).collect();
        let mock = super::SyncMarsMock::start(|registry| {
            registry.register("SELECT BIG", super::mock_int_rows("n", &big));
            registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
        });
        mock.runtime.block_on(async {
            mock.client
                .lock()
                .await
                .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                .await
                .expect("BEGIN")
        });
        let mut dropped = mock.cursor();
        let mut sibling = mock.cursor();
        Python::attach(|py| {
            dropped.execute(py, "SELECT BIG".to_string(), None).unwrap();
            assert!(dropped.fetchone(py).unwrap().is_some());
        });
        drop(dropped);

        let ran = Python::attach(|py| sibling.execute(py, "SELECT 1".to_string(), None))
            .map_err(|error| error.to_string());
        assert!(ran.is_ok(), "{ran:?}");
        assert!(
            !mock
                .runtime
                .block_on(async { mock.client.lock().await.is_connection_dead() })
        );
        drop(sibling);
        mock.finish();
    }

    fn generation(mock: &super::SyncMarsMock, cursor: &PyCoreCursor) -> u64 {
        let request = cursor.mars_request().expect("MARS cursor");
        mock.runtime
            .block_on(async { request.lock().await.checkout_generation() })
    }

    fn recoveries(mock: &super::SyncMarsMock) -> u32 {
        mock.runtime
            .block_on(async { mock.client.lock().await.connection_recovery_count() })
    }

    /// A connection that broke while idle is recovered by the first cursor to
    /// run a command, and the driver revokes every other cursor's request. Idle
    /// cursors then run on new requests through each entry point instead of
    /// failing, on the one recovered connection.
    #[test]
    fn mars_idle_cursors_take_new_requests_after_a_siblings_recovery() {
        let mock = super::SyncMarsMock::start_recoverable(|registry| {
            register_dbo_t(registry);
            registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
        });
        let mut cursors: Vec<PyCoreCursor> = (0..4).map(|_| mock.cursor()).collect();
        Python::attach(|py| {
            for cursor in &mut cursors {
                cursor.execute(py, "SELECT 1".to_string(), None).unwrap();
                while cursor.fetchone(py).unwrap().is_some() {}
            }
        });
        let before: Vec<u64> = cursors.iter().map(|c| generation(&mock, c)).collect();
        mock.runtime.block_on(async {
            let client = mock.client.lock().await;
            client.abort_mars_transport();
            assert!(client.mars_awaits_recovery());
        });

        let [recovering, executes, copies, copies_arrow] = &mut cursors[..] else {
            unreachable!()
        };
        let ran = Python::attach(|py| {
            recovering
                .execute(py, "SELECT 1".to_string(), None)
                .map_err(|error| format!("recovering: {error}"))?;
            executes
                .execute(py, "SELECT 1".to_string(), None)
                .map_err(|error| format!("execute: {error}"))?;
            assert!(executes.fetchone(py).unwrap().is_some());
            copy_one_row(py, copies, "dbo.t", false)
                .map_err(|error| format!("bulkcopy: {error}"))?;
            copy_one_row(py, copies_arrow, "dbo.t", true)
                .map_err(|error| format!("bulkcopy_arrow: {error}"))
        });
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(recoveries(&mock), 1);
        let recovered = generation(&mock, &cursors[0]);
        assert_ne!(recovered, before[0]);
        for (index, cursor) in cursors.iter().enumerate().skip(1) {
            let now = generation(&mock, cursor);
            assert_eq!((index, now), (index, recovered));
            assert_ne!((index, now), (index, before[index]));
        }
        Python::attach(|py| {
            for cursor in &mut cursors[..2] {
                while cursor.fetchone(py).unwrap().is_some() {}
            }
        });
        assert_eq!(mock.active_requests(), 0);
        drop(cursors);
        mock.finish();
    }

    /// A break with results pending, or inside a transaction, is not recovered:
    /// the cursors' next commands fail rather than run on new requests.
    #[test]
    fn mars_cursors_fail_after_a_break_with_results_pending_or_a_transaction_open() {
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        let big: Vec<i32> = (0..100_000).collect();
        for pending in [true, false] {
            let mock = super::SyncMarsMock::start_recoverable(|registry| {
                registry.register("SELECT BIG", super::mock_int_rows("n", &big));
                registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
            });
            if !pending {
                mock.runtime.block_on(async {
                    mock.client
                        .lock()
                        .await
                        .begin_transaction_shared(
                            TransactionIsolationLevel::ReadCommitted,
                            None,
                            (),
                        )
                        .await
                        .expect("BEGIN")
                });
            }
            let mut busy = mock.cursor();
            let mut idle = mock.cursor();
            Python::attach(|py| {
                idle.execute(py, "SELECT 1".to_string(), None).unwrap();
                while idle.fetchone(py).unwrap().is_some() {}
                if pending {
                    busy.execute(py, "SELECT BIG".to_string(), None).unwrap();
                    assert!(busy.fetchone(py).unwrap().is_some());
                }
            });
            mock.runtime.block_on(async {
                let client = mock.client.lock().await;
                client.abort_mars_transport();
                assert!(!client.mars_awaits_recovery(), "pending {pending}");
            });
            let failed = Python::attach(|py| {
                [&mut busy, &mut idle]
                    .map(|cursor| cursor.execute(py, "SELECT 1".to_string(), None))
                    .map(|result| result.map_err(|error| error.to_string()))
            });
            assert!(
                failed.iter().all(|result| result
                    .as_ref()
                    .is_err_and(|e| e.contains("Connection closed"))),
                "pending {pending}: {failed:?}"
            );
            assert_eq!(recoveries(&mock), 0, "pending {pending}");
            drop(busy);
            drop(idle);
            mock.finish();
        }
    }

    /// A MARS cursor's command does not wait for the connection's client while
    /// its request is current, so a primary command or bulk copy holding the
    /// client does not hold up sibling cursors.
    #[test]
    fn mars_cursor_runs_while_the_client_is_held() {
        let mock = super::SyncMarsMock::start(|registry| {
            registry.register("SELECT 1", super::mock_int_rows("n", &[1]));
        });
        let mut cursor = mock.cursor();
        let held = mock
            .runtime
            .block_on(std::sync::Arc::clone(&mock.client).lock_owned());
        let (ran_tx, ran_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let cursor = &mut cursor;
            scope.spawn(move || {
                let ran = Python::attach(|py| cursor.execute(py, "SELECT 1".to_string(), None))
                    .map(drop)
                    .map_err(|error| error.to_string());
                ran_tx.send(ran).unwrap();
            });
            let ran = ran_rx.recv_timeout(std::time::Duration::from_secs(5));
            drop(held);
            assert!(matches!(ran, Ok(Ok(()))), "{ran:?}");
        });
        drop(cursor);
        mock.finish();
    }
}
