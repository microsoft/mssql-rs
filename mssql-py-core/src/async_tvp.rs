// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::atomic::{AtomicBool, Ordering};

use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
use mssql_tds::datatypes::sql_tvp::{TvpColumnDef, TvpTypeName};
use mssql_tds::datatypes::sqltypes::SqlType;
use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator};
use pyo3::{PyTraverseError, PyVisit};
use pyo3_async_runtimes::TaskLocals;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::async_parameters::{
    parse_input_sizes, parse_tvp_type_name, tvp_cell_sql_type, tvp_column_definition,
    validate_tvp_cell_length, validate_tvp_cell_temporal_scale,
};
use crate::json::JsonSnapshot;
use crate::types::ParameterHint;

#[pyclass(name = "_StreamingTableValuedParameter", frozen)]
pub(crate) struct PyStreamingTableValuedParameter {
    pub(crate) type_name: TvpTypeName,
    columns: Vec<TvpColumnDef>,
    hints: Vec<ParameterHint>,
    rows: Py<PyAny>,
    started: AtomicBool,
}

#[pymethods]
impl PyStreamingTableValuedParameter {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.rows)
    }

    #[new]
    fn new(type_name: String, columns: &Bound<'_, PyAny>, rows: Py<PyAny>) -> PyResult<Self> {
        let type_name = parse_tvp_type_name(type_name, None)?;
        let hints = parse_input_sizes(columns)?
            .ok_or_else(|| PyValueError::new_err("A TVP must define at least one column"))?;
        let columns = hints
            .iter()
            .map(|hint| {
                if !hint.supports_tvp_column() {
                    return Err(PyValueError::new_err(
                        "TVP columns do not support UDT, TEXT, or NTEXT input types",
                    ));
                }
                let column = tvp_column_definition(*hint)
                    .map_err(|error| PyValueError::new_err(error.to_string()))?;
                if matches!(column.column_type, SqlType::Json(_)) && !hint.supports_json_snapshot()
                {
                    return Err(PyValueError::new_err(
                        "SQL_JSON requires zero size and scale",
                    ));
                }
                Ok(column)
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Self {
            type_name,
            columns,
            hints,
            rows,
            started: AtomicBool::new(false),
        })
    }
}

impl PyStreamingTableValuedParameter {
    pub(crate) fn wire_columns(&self) -> Vec<TvpColumnDef> {
        self.columns
            .iter()
            .map(|column| {
                let mut column = column.clone();
                if matches!(column.column_type, SqlType::Json(_)) {
                    column.column_type = SqlType::NVarcharMax(None);
                }
                column
            })
            .collect()
    }
}

pub(crate) struct StreamingTvp {
    pub(crate) name: String,
    pub(crate) source: Py<PyStreamingTableValuedParameter>,
}

pub(crate) struct StreamingExecution {
    pub(crate) streams: Vec<(String, RowStream)>,
    pub(crate) cancelled: CancellationToken,
}

pub(crate) fn prepare_streams(
    py: Python<'_>,
    streams: Vec<StreamingTvp>,
) -> PyResult<Vec<(String, RowStream)>> {
    if streams.is_empty() {
        return Ok(Vec::new());
    }
    let locals = pyo3_async_runtimes::tokio::get_current_locals(py)?;
    streams
        .into_iter()
        .map(|stream| Ok((stream.name, RowStream::new(stream.source, &locals)?)))
        .collect()
}

#[pyclass]
struct RowProducer {
    source: Option<Py<PyStreamingTableValuedParameter>>,
    iterator: Option<Py<PyIterator>>,
    row_index: usize,
}

#[pymethods]
impl RowProducer {
    fn __call__(&mut self) {
        // Last-reference release can run a generator's finally block.
        self.iterator = None;
        self.source = None;
    }
}

impl RowProducer {
    fn next(&mut self, py: Python<'_>) -> PyResult<Option<Vec<SqlType>>> {
        let source = self
            .source
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("TVP row producer was released"))?
            .get();
        if self.iterator.is_none() {
            if source.started.swap(true, Ordering::AcqRel) {
                return Err(PyRuntimeError::new_err(
                    "A streaming TableValuedParameter row source cannot be replayed",
                ));
            }
            self.iterator = Some(source.rows.bind(py).try_iter()?.unbind());
        }
        let Some(row) = self
            .iterator
            .as_ref()
            .expect("iterator initialized")
            .bind(py)
            .clone()
            .next()
        else {
            return Ok(None);
        };
        let row = row?;
        let mut cells = row.try_iter()?;
        let mut values = Vec::with_capacity(source.columns.len());
        for (column_index, (column, hint)) in source.columns.iter().zip(&source.hints).enumerate() {
            let cell = cells.next().transpose()?.ok_or_else(|| {
                PyValueError::new_err(format!(
                    "TVP row {} has fewer values than its {} declared columns",
                    self.row_index,
                    source.columns.len()
                ))
            })?;
            let value = if cell.is_none() {
                if matches!(column.column_type, SqlType::Json(_)) {
                    SqlType::NVarcharMax(None)
                } else {
                    column.column_type.clone()
                }
            } else if matches!(column.column_type, SqlType::Json(_)) {
                let snapshot = cell.cast::<JsonSnapshot>().map_err(|_| {
                    PyTypeError::new_err(format!(
                        "TVP row {} column {column_index} requires _JsonSnapshot or None",
                        self.row_index
                    ))
                })?;
                // Only this public streaming bridge uses Unicode text transport.
                SqlType::NVarcharMax(Some(SqlString::new(
                    snapshot
                        .get()
                        .text
                        .encode_utf16()
                        .flat_map(u16::to_le_bytes)
                        .collect(),
                    EncodingType::Utf16,
                )))
            } else {
                tvp_cell_sql_type(&cell, *hint, &column.column_type).map_err(|error| {
                    PyTypeError::new_err(format!(
                        "TVP row {} column {column_index}: {error}",
                        self.row_index
                    ))
                })?
            };
            validate_tvp_cell_length(self.row_index, column_index, &column.column_type, &value)?;
            validate_tvp_cell_temporal_scale(self.row_index, column_index, column, &value)?;
            values.push(value);
        }
        if cells.next().transpose()?.is_some() {
            return Err(PyValueError::new_err(format!(
                "TVP row {} has more values than its {} declared columns",
                self.row_index,
                source.columns.len()
            )));
        }
        self.row_index += 1;
        Ok(Some(values))
    }
}

#[pyclass]
struct RowRequest {
    producer: Py<RowProducer>,
    sender: Option<oneshot::Sender<PyResult<Option<Vec<SqlType>>>>>,
    cancelled: CancellationToken,
}

#[pymethods]
impl RowRequest {
    fn __call__(&mut self, py: Python<'_>) {
        let Some(sender) = self.sender.take() else {
            return;
        };
        // A queued callback must not advance user code after cancellation.
        if sender.is_closed() || self.cancelled.is_cancelled() {
            return;
        }
        let result = self.producer.borrow_mut(py).next(py);
        let _ = sender.send(result);
    }
}

pub(crate) struct RowStream {
    producer: Py<RowProducer>,
    event_loop: Py<PyAny>,
    context_kwargs: Py<PyDict>,
}

#[derive(Debug)]
pub(crate) enum RowStreamError {
    Cancelled,
    Python(PyErr),
}

impl From<PyErr> for RowStreamError {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

impl RowStream {
    pub(crate) fn new(
        source: Py<PyStreamingTableValuedParameter>,
        locals: &TaskLocals,
    ) -> PyResult<Self> {
        Python::attach(|py| {
            let context_kwargs = PyDict::new(py);
            context_kwargs.set_item("context", locals.context(py))?;
            Ok(Self {
                producer: Py::new(
                    py,
                    RowProducer {
                        source: Some(source),
                        iterator: None,
                        row_index: 0,
                    },
                )?,
                event_loop: locals.event_loop(py).unbind(),
                context_kwargs: context_kwargs.unbind(),
            })
        })
    }

    pub(crate) async fn next(
        &self,
        execution: &StreamingExecution,
    ) -> Result<Option<Vec<SqlType>>, RowStreamError> {
        let (sender, receiver) = oneshot::channel();
        Python::attach(|py| {
            let request = Py::new(
                py,
                RowRequest {
                    producer: self.producer.clone_ref(py),
                    sender: Some(sender),
                    cancelled: execution.cancelled.clone(),
                },
            )?;
            self.event_loop.bind(py).call_method(
                "call_soon_threadsafe",
                (request,),
                Some(self.context_kwargs.bind(py)),
            )?;
            Ok::<_, PyErr>(())
        })?;
        Self::wait_for_row(&execution.cancelled, receiver).await
    }

    async fn wait_for_row(
        cancelled: &CancellationToken,
        receiver: impl Future<
            Output = Result<PyResult<Option<Vec<SqlType>>>, oneshot::error::RecvError>,
        >,
    ) -> Result<Option<Vec<SqlType>>, RowStreamError> {
        tokio::select! {
            biased;
            () = cancelled.cancelled() => Err(RowStreamError::Cancelled),
            result = receiver => match result {
                Ok(row) => row.map_err(RowStreamError::Python),
                Err(_) if cancelled.is_cancelled() => Err(RowStreamError::Cancelled),
                Err(_) => Err(PyRuntimeError::new_err("TVP row dispatcher ended without a result").into()),
            },
        }
    }
}

impl Drop for RowStream {
    fn drop(&mut self) {
        if Python::try_attach(|py| {
            if let Err(error) = self.event_loop.bind(py).call_method(
                "call_soon_threadsafe",
                (self.producer.bind(py),),
                Some(self.context_kwargs.bind(py)),
            ) {
                tracing::error!(%error, "Failed to release TVP row producer on its event loop");
            }
        })
        .is_none()
        {
            tracing::warn!("Python is unavailable while releasing TVP row producer");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::sync::Arc;

    use pyo3::types::{PyModule, PyTuple};

    use super::*;
    use crate::async_parameters::{ParameterBindingPlan, bind_parameters};
    use crate::async_query_recovery::QueryControl;
    use crate::async_session::AsyncConnectionState;

    fn producer_error(error: RowStreamError) -> PyErr {
        match error {
            RowStreamError::Python(error) => error,
            RowStreamError::Cancelled => panic!("unexpected cancellation"),
        }
    }

    fn globals(py: Python<'_>) -> Bound<'_, PyDict> {
        let globals = PyDict::new(py);
        globals
            .set_item("TVP", py.get_type::<PyStreamingTableValuedParameter>())
            .unwrap();
        globals
            .set_item("Snapshot", py.get_type::<JsonSnapshot>())
            .unwrap();
        globals
    }

    #[test]
    fn streaming_adapter_row_source_cycles_are_collectable() {
        Python::attach(|py| {
            let globals = globals(py);
            py.run(
                c"
import gc
import weakref

class Rows:
    def __iter__(self):
        raise AssertionError('consumed')

rows = Rows()
reference = weakref.ref(rows)
tvp = TVP('dbo.T', [244], rows)
rows.adapter = tvp
del rows
gc.collect()
assert reference() is not None
del tvp
gc.collect()
assert reference() is None
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }

    #[test]
    fn streaming_schema_and_binding_never_iterate_rows() {
        Python::attach(|py| {
            let globals = globals(py);
            py.run(c"class Rows:\n def __iter__(self): raise AssertionError('consumed')\ntvp = TVP('dbo.T', [(4,0,0), (244,0,0)], Rows())", Some(&globals), None).unwrap();
            let tvp = globals.get_item("tvp").unwrap().unwrap();
            let parameters = PyTuple::new(py, [&tvp]).unwrap();
            let mut streams = Vec::new();
            bind_parameters("SELECT ?".into(), &parameters, None, &mut streams).unwrap();
            assert_eq!(streams.len(), 1);
            let plan = ParameterBindingPlan::new("SELECT ?", false).unwrap();
            assert!(
                plan.bind_row(parameters.as_any(), None)
                    .unwrap_err()
                    .to_string()
                    .contains("executemany")
            );
            let hints = [ParameterHint::new(4, 0, 0).unwrap()];
            assert!(
                bind_parameters(
                    "SELECT ?".into(),
                    &parameters,
                    Some(&hints),
                    &mut Vec::new()
                )
                .is_err()
            );
            let repeated = PyTuple::new(py, [&tvp, &tvp]).unwrap();
            assert!(
                bind_parameters("SELECT ?, ?".into(), &repeated, None, &mut Vec::new()).is_err()
            );
            for hints in [
                vec![],
                vec![(-151, 0, 0)],
                vec![(244, 1, 0)],
                vec![(3, 4, 5)],
            ] {
                assert!(
                    py.get_type::<PyStreamingTableValuedParameter>()
                        .call1(("dbo.T", hints, py.None()))
                        .is_err()
                );
            }
        });
    }

    #[test]
    fn streaming_row_rejects_trailing_cells() {
        Python::attach(|py| {
            let source = py
                .get_type::<PyStreamingTableValuedParameter>()
                .call1(("dbo.T", [4], [[1, 2]]))
                .unwrap()
                .extract()
                .unwrap();
            let mut producer = RowProducer {
                source: Some(source),
                iterator: None,
                row_index: 0,
            };
            let error = producer.next(py).unwrap_err();
            assert!(error.is_instance_of::<PyValueError>(py));
            assert!(error.to_string().contains("more values"));
        });
    }

    #[test]
    fn streaming_rows_own_json_bytes_and_preserve_source_exceptions() {
        Python::attach(|py| {
            let globals = globals(py);
            py.run(c"error = KeyboardInterrupt('original')\ndef rows():\n yield [Snapshot(' {\"a\":1,\"a\":2} '), None]\n raise error\ntvp = TVP('dbo.T', [244,244], rows())", Some(&globals), None).unwrap();
            let source = globals.get_item("tvp").unwrap().unwrap().extract().unwrap();
            let mut producer = RowProducer {
                source: Some(source),
                iterator: None,
                row_index: 0,
            };
            let values = producer.next(py).unwrap().unwrap();
            let SqlType::NVarcharMax(Some(json)) = &values[0] else {
                panic!("expected JSON's Unicode transport")
            };
            assert_eq!(json.to_utf8_string(), " {\"a\":1,\"a\":2} ");
            assert!(matches!(values[1], SqlType::NVarcharMax(None)));
            let error = producer.next(py).unwrap_err();
            assert!(
                error
                    .value(py)
                    .is(globals.get_item("error").unwrap().unwrap())
            );
            assert_eq!(json.to_utf8_string(), " {\"a\":1,\"a\":2} ");
            let mut replay = RowProducer {
                source: producer.source,
                iterator: None,
                row_index: 0,
            };
            assert!(
                replay
                    .next(py)
                    .unwrap_err()
                    .to_string()
                    .contains("replayed")
            );
        });
    }

    #[test]
    fn unicode_json_transport_is_scoped_to_the_streaming_bridge() {
        Python::attach(|py| {
            let globals = globals(py);
            globals
                .set_item(
                    "Eager",
                    py.get_type::<crate::async_parameters::PyTableValuedParameter>(),
                )
                .unwrap();
            py.run(
                c"lazy = TVP('dbo.T', [244], [])\neager = Eager('dbo.T', [244], [[{'a': 1}]])\nscalar = Snapshot('{\"a\":1}')",
                Some(&globals), None
            ).unwrap();
            let lazy = globals
                .get_item("lazy")
                .unwrap()
                .unwrap()
                .cast_into::<PyStreamingTableValuedParameter>()
                .unwrap();
            assert!(matches!(
                lazy.get().columns[0].column_type,
                SqlType::Json(None)
            ));
            assert!(matches!(
                lazy.get().wire_columns()[0].column_type,
                SqlType::NVarcharMax(None)
            ));
            for name in ["eager", "scalar"] {
                let value = globals.get_item(name).unwrap().unwrap();
                let args = PyTuple::new(py, [value]).unwrap();
                let (_, parameters, _) =
                    bind_parameters("SELECT ?".into(), &args, None, &mut Vec::new()).unwrap();
                match parameters[0].get_value().unwrap() {
                    SqlType::Table(_, Some(table)) => {
                        assert!(matches!(table.columns[0].column_type, SqlType::Json(None)));
                        assert!(matches!(table.rows[0][0], SqlType::Json(Some(_))));
                    }
                    SqlType::Json(Some(json)) => assert_eq!(json.bytes, b"{\"a\":1}"),
                    other => panic!("unexpected parameter: {other:?}"),
                }
            }
        });
    }

    #[pyfunction]
    fn consume<'py>(
        py: Python<'py>,
        source: Py<PyStreamingTableValuedParameter>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let execution = StreamingExecution {
            streams: Vec::new(),
            cancelled: CancellationToken::new(),
        };
        let locals = pyo3_async_runtimes::tokio::get_current_locals(py)?;
        let stream = RowStream::new(source, &locals)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let mut count = 0;
            while let Some(row) = stream.next(&execution).await.map_err(producer_error)? {
                assert!(
                    matches!(&row[0], SqlType::NVarcharMax(Some(json)) if json.to_utf8_string() == "[1]")
                );
                count += 1;
                tokio::task::yield_now().await;
            }
            Ok(count)
        })
    }

    #[test]
    fn row_dispatch_preserves_event_loop_thread_context_and_bounded_rows() {
        crate::async_runtime::init();
        Python::attach(|py| {
            let globals = globals(py);
            let module = PyModule::new(py, "_stream_test").unwrap();
            module
                .add_function(wrap_pyfunction!(consume, &module).unwrap())
                .unwrap();
            globals
                .set_item("consume", module.getattr("consume").unwrap())
                .unwrap();
            let code = CString::new(
                r#"
import asyncio, contextvars, threading, weakref
context = contextvars.ContextVar("tvp_context")
class Row(list): pass
async def run():
    loop = asyncio.get_running_loop()
    thread = threading.get_ident()
    context.set("request")
    calls = []
    def rows():
        previous = None
        for index in range(100):
            assert asyncio.get_running_loop() is loop
            assert threading.get_ident() == thread
            assert context.get() == "request"
            assert previous is None or previous() is None
            row = Row([Snapshot("[1]")])
            previous = weakref.ref(row)
            calls.append(index)
            yield row
            del row
    source = TVP("dbo.T", [244], rows())
    assert calls == []
    assert await consume(source) == 100
    assert len(calls) == 100
asyncio.run(run())
"#,
            )
            .unwrap();
            py.run(&code, Some(&globals), None).unwrap();
        });
    }

    #[tokio::test]
    async fn dispatcher_loss_is_not_a_producer_error_after_cancellation() {
        for cancel in [false, true] {
            let token = CancellationToken::new();
            let (sender, receiver) = oneshot::channel();
            let error = RowStream::wait_for_row(&token, async {
                // The biased select has already polled the cancellation arm.
                if cancel {
                    token.cancel();
                }
                drop(sender);
                receiver.await
            })
            .await
            .unwrap_err();
            if cancel {
                assert!(matches!(error, RowStreamError::Cancelled));
            } else {
                Python::attach(|py| {
                    assert!(producer_error(error).is_instance_of::<PyRuntimeError>(py))
                });
            }
        }
    }

    #[test]
    fn closing_during_public_execute_skips_the_queued_row_request() {
        use crate::async_cursor::PyAsyncCursor;
        use crate::async_errors::OperationalError;
        use crate::async_handle::LogicalConnection;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens_capturing};
        use pyo3::types::PyCFunction;

        crate::async_runtime::init();
        for prepared in [false, true] {
            let (client, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
            let connection = Arc::new(LogicalConnection::new(client));
            let session = connection.state.clone();
            let cursor = PyAsyncCursor::new(
                connection,
                None,
                Arc::new(AtomicBool::new(true)),
                session.clone(),
                1,
                0,
            );
            Python::attach(|py| {
                let globals = globals(py);
                let begin_close = PyCFunction::new_closure(py, None, None, move |_, _| {
                    session.begin_close();
                    Ok::<_, PyErr>(())
                })
                .unwrap();
                globals.set_item("begin_close", begin_close).unwrap();
                globals
                    .set_item("cursor", Py::new(py, cursor).unwrap())
                    .unwrap();
                globals.set_item("prepared", prepared).unwrap();
                globals
                    .set_item("RowRequest", py.get_type::<RowRequest>())
                    .unwrap();
                globals
                    .set_item("OperationalError", py.get_type::<OperationalError>())
                    .unwrap();
                py.run(c"
import asyncio
async def run():
    loop = asyncio.get_running_loop()
    schedule = loop.call_soon_threadsafe
    events = []
    def intercept(callback, *args, **kwargs):
        if isinstance(callback, RowRequest):
            def close_then_dispatch():
                events.append('close')
                begin_close()
                callback()
            return schedule(close_then_dispatch, **kwargs)
        return schedule(callback, *args, **kwargs)
    def rows():
        events.append('pull')
        yield [None]
    loop.call_soon_threadsafe = intercept
    try:
        await asyncio.wait_for(cursor.execute('SELECT ?', (TVP('dbo.T', [244], rows()),), use_prepare=prepared), 5)
    except OperationalError as error:
        assert 'cancel' in str(error).lower(), str(error)
    else:
        raise AssertionError('close should cancel streaming execute')
    finally:
        loop.call_soon_threadsafe = schedule
    assert events == ['close'], events
asyncio.run(run())
", Some(&globals), None).unwrap();
            });
        }
    }

    #[test]
    fn cancelled_queued_callback_does_not_consume_source() {
        Python::attach(|py| {
            let columns = PyTuple::new(py, [244]).unwrap();
            let source = Py::new(
                py,
                PyStreamingTableValuedParameter::new("dbo.T".into(), columns.as_any(), py.None())
                    .unwrap(),
            )
            .unwrap();
            let producer = Py::new(
                py,
                RowProducer {
                    source: Some(source.clone_ref(py)),
                    iterator: None,
                    row_index: 0,
                },
            )
            .unwrap();
            let (sender, receiver) = oneshot::channel();
            drop(receiver);
            RowRequest {
                producer: producer.clone_ref(py),
                sender: Some(sender),
                cancelled: CancellationToken::new(),
            }
            .__call__(py);
            assert!(!source.get().started.load(Ordering::Acquire));

            for close in [false, true] {
                let session = Arc::new(AsyncConnectionState::new());
                let claim = session.claim_execute(1).unwrap();
                let (sender, receiver) = oneshot::channel();
                let mut request = RowRequest {
                    producer: producer.clone_ref(py),
                    sender: Some(sender),
                    cancelled: claim.cancel_handle.child_token(),
                };
                if close {
                    session.begin_close();
                } else {
                    let control = QueryControl::new(session, "test");
                    control.register_execute(claim.operation_id);
                    control.cancel();
                }
                request.__call__(py);
                assert!(!source.get().started.load(Ordering::Acquire));
                drop(receiver);
            }
        });
    }

    #[pyfunction]
    #[pyo3(signature = (source, cancel = false))]
    fn stop_after_one<'py>(
        py: Python<'py>,
        source: Py<PyStreamingTableValuedParameter>,
        cancel: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let execution = StreamingExecution {
            streams: Vec::new(),
            cancelled: CancellationToken::new(),
        };
        let locals = pyo3_async_runtimes::tokio::get_current_locals(py)?;
        let stream = RowStream::new(source, &locals)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            stream.next(&execution).await.map_err(producer_error)?;
            if cancel {
                execution.cancelled.cancel();
                assert!(matches!(
                    stream.next(&execution).await,
                    Err(RowStreamError::Cancelled)
                ));
            }
            drop(stream);
            Python::attach(|_| {});
            Ok(())
        })
    }

    #[test]
    fn interrupted_producer_finalizes_on_its_event_loop_thread() {
        crate::async_runtime::init();
        Python::attach(|py| {
            let globals = globals(py);
            let module = PyModule::new(py, "_stream_test").unwrap();
            module
                .add_function(wrap_pyfunction!(stop_after_one, &module).unwrap())
                .unwrap();
            module
                .add_function(wrap_pyfunction!(consume, &module).unwrap())
                .unwrap();
            globals
                .set_item("stop_after_one", module.getattr("stop_after_one").unwrap())
                .unwrap();
            globals
                .set_item("consume", module.getattr("consume").unwrap())
                .unwrap();
            py.run(
                c"
import asyncio, contextvars, threading
context = contextvars.ContextVar('producer_context')
async def run():
    thread = threading.get_ident()
    context.set('request')
    finalized = []
    def rows():
        try:
            yield [Snapshot('[1]')]
            yield [Snapshot('[2]')]
        finally:
            finalized.append((threading.get_ident(), context.get()))
    for cancel in [False, True]:
        finalized.clear()
        await stop_after_one(TVP('dbo.T', [244], rows()), cancel)
        await asyncio.sleep(0)
        assert finalized == [(thread, 'request')], (finalized, thread)
    finalized.clear()
    retained = rows()
    await stop_after_one(TVP('dbo.T', [244], retained))
    assert finalized == []
    assert next(retained)[0] is not None
    retained.close()
    assert finalized == [(thread, 'request')]
    finalized.clear()
    error = KeyboardInterrupt('original')
    def broken_rows():
        try:
            yield [Snapshot('[1]')]
            raise error
        finally:
            finalized.append((threading.get_ident(), context.get()))
    try:
        await consume(TVP('dbo.T', [244], broken_rows()))
    except BaseException as caught:
        assert caught is error
    else:
        raise AssertionError('producer exception was lost')
    assert finalized == [(thread, 'request')]
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }

    #[tokio::test]
    async fn connection_close_wakes_pending_row_without_running_callback() {
        let session = AsyncConnectionState::new();
        let claim = session.claim_execute(1).unwrap();
        let execution = StreamingExecution {
            streams: Vec::new(),
            cancelled: claim.cancel_handle.child_token(),
        };
        let (event_loop, stream) = Python::attach(|py| {
            let event_loop = py
                .import("asyncio")
                .unwrap()
                .call_method0("new_event_loop")
                .unwrap();
            let source = py
                .get_type::<PyStreamingTableValuedParameter>()
                .call1(("dbo.T", [4], py.None()))
                .unwrap()
                .extract()
                .unwrap();
            let locals = TaskLocals::new(event_loop.clone());
            (
                event_loop.unbind(),
                RowStream::new(source, &locals).unwrap(),
            )
        });
        {
            let next = stream.next(&execution);
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = &mut next => panic!("row completed before the event loop ran"),
                () = std::future::ready(()) => {}
            }
            session.begin_close();
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(1), next)
                    .await
                    .unwrap(),
                Err(RowStreamError::Cancelled)
            ));
        }
        drop(stream);
        Python::attach(|py| event_loop.bind(py).call_method0("close").unwrap().unbind());
    }

    #[tokio::test]
    async fn closed_loop_rejects_dispatch_without_consuming_or_panicking_on_drop() {
        let (stream, execution, source) = Python::attach(|py| {
            let event_loop = py
                .import("asyncio")
                .unwrap()
                .call_method0("new_event_loop")
                .unwrap();
            event_loop.call_method0("close").unwrap();
            let execution = StreamingExecution {
                streams: Vec::new(),
                cancelled: CancellationToken::new(),
            };
            let locals = TaskLocals::new(event_loop);
            let columns = PyTuple::new(py, [244]).unwrap();
            let source = Py::new(
                py,
                PyStreamingTableValuedParameter::new("dbo.T".into(), columns.as_any(), py.None())
                    .unwrap(),
            )
            .unwrap();
            let stream = RowStream::new(source.clone_ref(py), &locals).unwrap();
            (stream, execution, source)
        });
        let error = producer_error(stream.next(&execution).await.unwrap_err());
        drop(stream);
        assert!(!source.get().started.load(Ordering::Acquire));
        Python::attach(|py| {
            assert!(error.is_instance_of::<PyRuntimeError>(py));
            assert!(error.to_string().contains("Event loop is closed"));
        });
    }

    #[pyfunction]
    fn abandon_pending<'py>(
        py: Python<'py>,
        sources: Vec<Py<PyStreamingTableValuedParameter>>,
        pull_first: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let mut execution = StreamingExecution {
            streams: prepare_streams(
                py,
                sources
                    .into_iter()
                    .enumerate()
                    .map(|(index, source)| StreamingTvp {
                        name: format!("@p{index}"),
                        source,
                    })
                    .collect(),
            )?,
            cancelled: CancellationToken::new(),
        };
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = if pull_first {
                let (_, stream) = execution.streams.remove(0);
                stream
                    .next(&execution)
                    .await
                    .map(|_| ())
                    .map_err(producer_error)
            } else {
                Ok(())
            };
            drop(execution);
            Python::attach(|_| {});
            result
        })
    }

    #[test]
    fn pending_sources_finalize_on_their_loop_before_their_first_pull() {
        crate::async_runtime::init();
        Python::attach(|py| {
            let globals = globals(py);
            let module = PyModule::new(py, "_stream_test").unwrap();
            module
                .add_function(wrap_pyfunction!(abandon_pending, &module).unwrap())
                .unwrap();
            globals
                .set_item(
                    "abandon_pending",
                    module.getattr("abandon_pending").unwrap(),
                )
                .unwrap();
            py.run(
                c"
import asyncio, contextvars, threading
context = contextvars.ContextVar('pending_context', default='wrong-context')
async def run():
    thread = threading.get_ident()
    context.set('request')
    finalized = []
    def pending_source():
        def rows():
            try:
                yield [Snapshot('[1]')]
                raise AssertionError('pending source was consumed')
            finally:
                finalized.append((threading.get_ident(), context.get()))
        source = rows()
        next(source)
        return TVP('dbo.T', [244], source)
    error = KeyboardInterrupt('first producer failed')
    class Broken:
        def __iter__(self):
            raise error
    for pull_first in [False, True]:
        finalized.clear()
        try:
            await abandon_pending(
                [TVP('dbo.T', [244], Broken()), pending_source(), pending_source()],
                pull_first,
            )
        except BaseException as caught:
            assert pull_first and caught is error
        else:
            assert not pull_first
        await asyncio.sleep(0)
        assert finalized == [(thread, 'request')] * 2, (finalized, thread)
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
    }
}
