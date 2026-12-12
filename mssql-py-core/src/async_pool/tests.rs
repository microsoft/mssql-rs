// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::async_errors::OperationalError;
use crate::async_handle::{CLOSE_TIMEOUT, CloseMode};
use crate::pool::connection::{
    AuthBinding, AuthMetadata, ConnectSpec, OpenedConnection, PoolKey, TokenExpiry,
};
use crate::pool::error::OpenError;
use async_trait::async_trait;
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::core::CancelHandle;
use mssql_tds::test_client_support::{
    done_no_more, env_change_reset_connection, tds_client_from_tokens_capturing,
};

struct Factory {
    clients: Mutex<VecDeque<OpenedConnection>>,
    calls: AtomicUsize,
}

#[async_trait]
impl ConnectionFactory for Factory {
    async fn open(&self, _: &ConnectSpec, _: &CancelHandle) -> Result<OpenedConnection, OpenError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.clients.lock().unwrap().pop_front().ok_or_else(|| {
            OpenError::Provider(Box::new(std::io::Error::other("no scripted client")))
        })
    }
}

fn spec() -> ConnectSpec {
    let mut context = ClientContext::with_data_source("tcp:localhost,1433");
    context.connect_retry_count = 0;
    context.user_name = "test-user".into();
    context.password = "test-password".into();
    ConnectSpec::new(context, AuthBinding::new(Box::new([1])).unwrap())
}

fn manager() -> AsyncPoolManager {
    let config = PoolConfig::new(CLOSE_TIMEOUT, CLOSE_TIMEOUT, CLOSE_TIMEOUT)
        .unwrap()
        .with_max_size(1)
        .unwrap();
    let manager = AsyncPoolManager::new(config.clone()).unwrap();
    manager.enable(config).unwrap();
    manager
}

#[test]
fn publication_cancels_private_bridge_before_completing_public_future() {
    Python::attach(|py| {
        let start = PyCFunction::new_closure(py, None, None, move |args, _| {
            ConnectDelivery::new(None, None)
                .bind(args.py(), Box::pin(async { Ok(7_u32) }))
                .map(Bound::unbind)
        })
        .unwrap();
        let globals = PyDict::new(py);
        globals.set_item("start", start).unwrap();
        py.run(
            pyo3::ffi::c_str!(
                r#"
import asyncio

async def run():
    loop = asyncio.get_running_loop()
    create_future = loop.create_future
    created = []
    def track_future():
        future = create_future()
        created.append(future)
        return future
    loop.create_future = track_future
    try:
        completion = start()
    finally:
        loop.create_future = create_future
    assert await asyncio.wait_for(completion, 5) == 7
    assert created[1].cancelled()

asyncio.run(run())
"#
            ),
            Some(&globals),
            None,
        )
        .unwrap();
    });
}

#[test]
fn closed_pool_error_normalization_allows_attempt_reentry() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    let pool = Arc::new(PoolAdapter {
        manager: runtime.block_on(async { manager() }),
        config: PoolConfig::new(CLOSE_TIMEOUT, CLOSE_TIMEOUT, CLOSE_TIMEOUT).unwrap(),
        attempts: Mutex::new(Attempts {
            closed: false,
            next_id: 0,
            pending: HashMap::new(),
        }),
        settled: Notify::new(),
    });
    pool.stop().unwrap();
    let unlocked = Arc::new(AtomicBool::new(false));
    let original = Python::attach(|py| {
        let error_type = py.get_type::<InterfaceError>();
        let original = error_type.getattr("__init__").unwrap().unbind();
        let pool = pool.clone();
        let unlocked = unlocked.clone();
        let initialize = PyCFunction::new_closure(py, None, None, move |_, _| {
            unlocked.store(pool.attempts.try_lock().is_ok(), Ordering::SeqCst);
            Ok::<(), PyErr>(())
        })
        .unwrap();
        error_type.setattr("__init__", initialize).unwrap();
        original
    });
    let error = pool.register().err().unwrap();
    Python::attach(|py| {
        py.get_type::<InterfaceError>()
            .setattr("__init__", original.bind(py))
            .unwrap();
        assert_eq!(
            error
                .value(py)
                .getattr("pool_reason")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "Closed"
        );
    });
    assert!(unlocked.load(Ordering::SeqCst));
}

#[test]
fn shutdown_reentry_is_ordered_before_or_after_connection_publication() {
    for phase in ["cancelled", "set_result", "failed_result"] {
        let (client, transport) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let factory = Arc::new(Factory {
            clients: Mutex::new(VecDeque::from([OpenedConnection::new(
                client,
                AuthMetadata {
                    binding: spec().expected_auth().clone(),
                    expiry: TokenExpiry::NonToken,
                },
            )])),
            calls: AtomicUsize::new(0),
        });
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("phase", phase).unwrap();
            globals
                .set_item("_AsyncPool", py.get_type::<PyAsyncPool>())
                .unwrap();
            globals
                .set_item("InterfaceError", py.get_type::<InterfaceError>())
                .unwrap();
            let start = PyCFunction::new_closure(py, None, None, move |args, _| {
                let pool = args.get_item(0)?.extract::<PyRef<'_, PyAsyncPool>>()?;
                let delivery = ConnectDelivery::new(Some(pool.inner.register()?), None);
                let inner = pool.inner.clone();
                let factory = factory.clone();
                let future_delivery = delivery.clone();
                let future = async move {
                    let lease = acquire(&inner.manager, &factory).await;
                    let connection = Arc::new(LogicalConnection::from_handle(
                        ConnHandle::Pooled(Box::new(lease)),
                        CLOSE_TIMEOUT,
                    ));
                    future_delivery.store(connection.clone())?;
                    Python::attach(|py| {
                        Py::new(py, PyAsyncConnection::from_logical(connection, None, false))
                    })
                };
                delivery
                    .bind(args.py(), Box::pin(future))
                    .map(Bound::unbind)
            })
            .unwrap();
            let pending = PyCFunction::new_closure(py, None, None, move |args, _| {
                let pool = args.get_item(0)?.extract::<PyRef<'_, PyAsyncPool>>()?;
                Ok::<_, PyErr>(pool.inner.lock()?.pending.len())
            })
            .unwrap();
            globals.set_item("start", start).unwrap();
            globals.set_item("pending", pending).unwrap();
            py.run(
                cr"
import asyncio

async def run():
    pool = _AsyncPool(acquire_timeout=5, cleanup_timeout=5, shutdown_timeout=5)
    shutdown = None
    retained = None
    class ReentrantFuture(asyncio.Future):
        def cancelled(self):
            nonlocal shutdown
            if phase == 'cancelled' and shutdown is None:
                assert pending(pool) == 1
                shutdown = pool.aclose()
            return super().cancelled()

        def set_result(self, value):
            nonlocal shutdown, retained
            assert pending(pool) == 0
            retained = value
            shutdown = pool.aclose()
            if phase == 'failed_result':
                raise ValueError('publication refused')
            super().set_result(value)

    loop = asyncio.get_running_loop()
    create_future = loop.create_future
    first = True
    def create():
        nonlocal first
        if first:
            first = False
            return ReentrantFuture(loop=loop)
        return create_future()
    loop.create_future = create
    try:
        public = start(pool)
    finally:
        loop.create_future = create_future
    if phase == 'cancelled':
        try:
            await asyncio.wait_for(public, 5)
        except InterfaceError as error:
            assert error.pool_reason == 'Closed'
        else:
            raise AssertionError('Shutdown-winning connect was delivered')
        assert retained is None
    elif phase == 'failed_result':
        try:
            await asyncio.wait_for(public, 5)
        except ValueError as error:
            assert str(error) == 'publication refused'
        else:
            raise AssertionError('Publication failure was lost')
        try:
            retained.cursor()
        except Exception as error:
            assert 'broken' in str(error)
        else:
            raise AssertionError('Failed publication retained a usable lease')
    else:
        connection = await asyncio.wait_for(public, 5)
        assert connection is retained
        await connection.close()
    await asyncio.wait_for(shutdown, 5)
    assert pending(pool) == 0

asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
        assert_eq!(Arc::strong_count(&transport), 1);
    }
}

#[test]
fn shutdown_budget_includes_synchronous_admission_stop() {
    struct SlowCancellation;

    impl std::task::Wake for SlowCancellation {
        fn wake(self: Arc<Self>) {
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    pyo3_async_runtimes::tokio::get_runtime().block_on(async {});
    Python::attach(|py| {
        let pending = Arc::new(Mutex::new(None));
        let held = pending.clone();
        let arm = PyCFunction::new_closure(py, None, None, move |args, _| {
            let pool = args.get_item(0)?.extract::<PyRef<'_, PyAsyncPool>>()?;
            let attempt = pool.inner.register()?;
            let mut cancelled = Box::pin(attempt.cancel.clone().cancelled_owned());
            let waker = std::task::Waker::from(Arc::new(SlowCancellation));
            let mut context = std::task::Context::from_waker(&waker);
            assert!(cancelled.as_mut().poll(&mut context).is_pending());
            *held.lock().unwrap() = Some((attempt, cancelled));
            Ok::<(), PyErr>(())
        })
        .unwrap();
        let settle = PyCFunction::new_closure(py, None, None, move |_, _| {
            drop(pending.lock().unwrap().take());
            Ok::<(), PyErr>(())
        })
        .unwrap();
        let globals = PyDict::new(py);
        globals
            .set_item("_AsyncPool", py.get_type::<PyAsyncPool>())
            .unwrap();
        globals
            .set_item("OperationalError", py.get_type::<OperationalError>())
            .unwrap();
        globals.set_item("arm", arm).unwrap();
        globals.set_item("settle", settle).unwrap();
        py.run(
            pyo3::ffi::c_str!(
                r#"
import asyncio

async def run():
    pool = _AsyncPool(acquire_timeout=1, cleanup_timeout=1, shutdown_timeout=1)
    arm(pool)
    completion = pool.aclose()
    settle()
    try:
        await completion
    except OperationalError as error:
        assert error.pool_reason == "ShutdownTimeout"
    else:
        raise AssertionError("Shutdown excluded synchronous stop from its budget")

asyncio.run(run())
"#
            ),
            Some(&globals),
            None,
        )
        .unwrap();
    });
}

#[tokio::test]
async fn shutdown_rejects_an_expired_original_deadline_when_already_settled() {
    let pool = PoolAdapter {
        manager: manager(),
        config: PoolConfig::new(CLOSE_TIMEOUT, CLOSE_TIMEOUT, CLOSE_TIMEOUT).unwrap(),
        attempts: Mutex::new(Attempts {
            closed: false,
            next_id: 0,
            pending: HashMap::new(),
        }),
        settled: Notify::new(),
    };
    pool.stop().unwrap();
    let error = pool.shutdown(Instant::now()).await.unwrap_err();
    Python::attach(|py| {
        assert!(error.is_instance_of::<OperationalError>(py));
        assert_eq!(
            error
                .value(py)
                .getattr("pool_reason")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "ShutdownTimeout"
        );
    });
}

async fn acquire(manager: &AsyncPoolManager, factory: &Factory) -> crate::pool::session::PoolLease {
    manager
        .acquire(
            PoolKey::new(Box::new([1])).unwrap(),
            &spec(),
            factory,
            isolation(None).unwrap(),
            AcquireControl::from_timeout(Instant::now(), CLOSE_TIMEOUT, CancellationToken::new())
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap()
}

#[test]
fn logical_close_returns_the_lease_and_revokes_old_owners() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (client, transport) = tds_client_from_tokens_capturing(vec![
            done_no_more(),
            env_change_reset_connection(),
            done_no_more(),
        ]);
        let factory = Factory {
            clients: Mutex::new(VecDeque::from([OpenedConnection::new(
                client,
                AuthMetadata {
                    binding: spec().expected_auth().clone(),
                    expiry: TokenExpiry::NonToken,
                },
            )])),
            calls: AtomicUsize::new(0),
        };
        let mut lease = acquire(&manager, &factory).await;
        let physical_id = lease.client_mut().client_connection_id();
        let old = Arc::new(LogicalConnection::from_handle(
            ConnHandle::Pooled(Box::new(lease)),
            CLOSE_TIMEOUT,
        ));
        let cursor = old.clone();
        let operation = old.state.claim_execute(1).unwrap();
        old.state.finish_execute(operation.operation_id, true);
        LogicalConnection::wait_closed(old.start_close(CloseMode::Rollback, CLOSE_TIMEOUT, None))
            .await
            .unwrap();

        let mut next = acquire(&manager, &factory).await;
        assert_eq!(next.client_mut().client_connection_id(), physical_id);
        assert!(matches!(
            cursor.lock_operation(operation.operation_id).await,
            Err(crate::async_session::ClaimError::Closed)
        ));
        old.state.abandon_cursor(1);
        drop(cursor);
        drop(old);
        assert!(!next.client_mut().is_connection_dead());
        assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&transport), 2);
        drop(next);
        assert_eq!(Arc::strong_count(&transport), 1);
        manager.shutdown().await.unwrap();
    });
}

#[test]
fn failed_python_delivery_discards_even_if_a_python_object_retains_the_cell() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    let (manager, logical, transport) = runtime.block_on(async {
        let manager = manager();
        let (client, transport) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let factory = Factory {
            clients: Mutex::new(VecDeque::from([OpenedConnection::new(
                client,
                AuthMetadata {
                    binding: spec().expected_auth().clone(),
                    expiry: TokenExpiry::NonToken,
                },
            )])),
            calls: AtomicUsize::new(0),
        };
        let lease = acquire(&manager, &factory).await;
        let logical = Arc::new(LogicalConnection::from_handle(
            ConnHandle::Pooled(Box::new(lease)),
            CLOSE_TIMEOUT,
        ));
        (manager, logical, transport)
    });
    let delivery = ConnectDelivery::new(None, None);
    delivery.store(logical.clone()).unwrap();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item(
                "retained",
                Py::new(
                    py,
                    PyAsyncConnection::from_logical(logical.clone(), None, false),
                )
                .unwrap(),
            )
            .unwrap();
        let callback = PyCFunction::new_closure(py, None, None, move |args, _| {
            let future = pyo3_async_runtimes::tokio::into_future(args.get_item(0)?)?;
            delivery
                .bind(args.py(), Box::pin(future))
                .map(Bound::unbind)
        })
        .unwrap();
        globals.set_item("bind", callback).unwrap();
        py.run(
            cr"
import asyncio
async def run():
    future = asyncio.get_running_loop().create_future()
    public = bind(future)
    future.cancel()
    try:
        await public
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError('Cancelled native work was delivered')
    try:
        retained.cursor()
    except Exception as error:
        assert 'broken' in str(error)
    else:
        raise AssertionError('Undelivered connection remained usable')
asyncio.run(run())
",
            Some(&globals),
            None,
        )
        .unwrap();
    });
    assert_eq!(Arc::strong_count(&transport), 1);
    runtime.block_on(manager.shutdown()).unwrap();
}

#[test]
fn unexpected_first_token_discards_before_the_next_python_checkout() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    for many in [false, true] {
        let manager = runtime.block_on(async { manager() });
        let (client, transport) = tds_client_from_tokens_capturing(vec![
            done_no_more(),
            mssql_tds::test_client_support::order(),
            done_no_more(),
        ]);
        let (replacement, replacement_transport) =
            tds_client_from_tokens_capturing(vec![done_no_more()]);
        let factory = Factory {
            clients: Mutex::new(
                [client, replacement]
                    .into_iter()
                    .map(|client| {
                        OpenedConnection::new(
                            client,
                            AuthMetadata {
                                binding: spec().expected_auth().clone(),
                                expiry: TokenExpiry::NonToken,
                            },
                        )
                    })
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        };
        let lease = runtime.block_on(acquire(&manager, &factory));
        let logical = Arc::new(LogicalConnection::from_handle(
            ConnHandle::Pooled(Box::new(lease)),
            CLOSE_TIMEOUT,
        ));
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("many", many).unwrap();
            globals
                .set_item(
                    "DatabaseError",
                    py.get_type::<crate::async_errors::DatabaseError>(),
                )
                .unwrap();
            globals
                .set_item(
                    "connection",
                    Py::new(
                        py,
                        PyAsyncConnection::from_logical(logical.clone(), None, true),
                    )
                    .unwrap(),
                )
                .unwrap();
            py.run(
                cr"
import asyncio
async def run():
    cursor = connection.cursor()
    try:
        if many:
            await cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
        else:
            await cursor.execute('SELECT 1', use_prepare=False)
    except DatabaseError as error:
        assert 'Unexpected token' in str(error), str(error)
    else:
        raise AssertionError('Unexpected first token was accepted')
    await cursor.close()
    await connection.close()
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
        });
        assert!(logical.state.must_discard());
        assert_eq!(Arc::strong_count(&transport), 1);
        let next = runtime.block_on(acquire(&manager, &factory));
        assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
        assert_eq!(Arc::strong_count(&replacement_transport), 2);
        drop(next);
        runtime.block_on(manager.shutdown()).unwrap();
    }
}

#[test]
#[cfg(debug_assertions)]
fn late_execute_cancellation_discards_pooled_sessions_but_preserves_direct_use() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    for pooled in [false, true] {
        for many in [false, true] {
            let manager = runtime.block_on(async { manager() });
            let mut tokens = Vec::new();
            if pooled {
                tokens.push(done_no_more());
            }
            tokens.extend([
                done_no_more(),
                done_no_more(),
                env_change_reset_connection(),
                done_no_more(),
            ]);
            let (client, transport) = tds_client_from_tokens_capturing(tokens);
            let (replacement, replacement_transport) =
                tds_client_from_tokens_capturing(vec![done_no_more()]);
            let factory = Factory {
                clients: Mutex::new(VecDeque::from([OpenedConnection::new(
                    replacement,
                    AuthMetadata {
                        binding: spec().expected_auth().clone(),
                        expiry: TokenExpiry::NonToken,
                    },
                )])),
                calls: AtomicUsize::new(0),
            };
            let logical = Arc::new(if pooled {
                factory
                    .clients
                    .lock()
                    .unwrap()
                    .push_front(OpenedConnection::new(
                        client,
                        AuthMetadata {
                            binding: spec().expected_auth().clone(),
                            expiry: TokenExpiry::NonToken,
                        },
                    ));
                let lease = runtime.block_on(acquire(&manager, &factory));
                LogicalConnection::from_handle(ConnHandle::Pooled(Box::new(lease)), CLOSE_TIMEOUT)
            } else {
                LogicalConnection::new(client)
            });
            Python::attach(|py| {
                let globals = PyDict::new(py);
                globals.set_item("many", many).unwrap();
                globals
                    .set_item("OperationalError", py.get_type::<OperationalError>())
                    .unwrap();
                globals
                    .set_item(
                        "arm_pause",
                        pyo3::wrap_pyfunction!(
                            crate::async_execute::_arm_execute_publication_pause,
                            py
                        )
                        .unwrap(),
                    )
                    .unwrap();
                globals
                    .set_item(
                        "release_pause",
                        pyo3::wrap_pyfunction!(
                            crate::async_execute::_release_execute_publication_pause,
                            py
                        )
                        .unwrap(),
                    )
                    .unwrap();
                globals
                    .set_item(
                        "connection",
                        Py::new(
                            py,
                            PyAsyncConnection::from_logical(logical.clone(), None, true),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                py.run(
                    cr"
import asyncio
async def run():
    cursor = connection.cursor()
    paused = arm_pause()
    try:
        if many:
            pending = cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
        else:
            pending = cursor.execute('SELECT 1', use_prepare=False)
        await asyncio.wait_for(paused, timeout=5)
        assert not pending.done()
        await asyncio.wait_for(pending._cancel_and_settle(), timeout=6)
        try:
            await pending
        except OperationalError as error:
            assert 'cancel' in str(error).lower(), str(error)
        else:
            raise AssertionError('Cancelled execute published a successful result')
        assert cursor.description is None
        await cursor.execute('SELECT 2', use_prepare=False)
        await cursor.close()
    finally:
        release_pause()
        await connection.close()
asyncio.run(run())
",
                    Some(&globals),
                    None,
                )
                .unwrap();
            });
            assert!(!logical.state.is_broken());
            assert_eq!(
                Arc::strong_count(&transport),
                1,
                "pooled={pooled}, many={many}"
            );
            if pooled {
                let next = runtime.block_on(acquire(&manager, &factory));
                assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
                assert_eq!(Arc::strong_count(&replacement_transport), 2);
                drop(next);
            }
            runtime.block_on(manager.shutdown()).unwrap();
        }
    }
}

#[test]
fn closed_python_cursors_release_the_last_parent_without_collection() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    let manager = runtime.block_on(async { manager() });
    let (client, transport) =
        tds_client_from_tokens_capturing(vec![done_no_more(), done_no_more()]);
    let (replacement, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
    let factory = Factory {
        clients: Mutex::new(
            [client, replacement]
                .into_iter()
                .map(|client| {
                    OpenedConnection::new(
                        client,
                        AuthMetadata {
                            binding: spec().expected_auth().clone(),
                            expiry: TokenExpiry::NonToken,
                        },
                    )
                })
                .collect(),
        ),
        calls: AtomicUsize::new(0),
    };
    let lease = runtime.block_on(acquire(&manager, &factory));
    let logical = Arc::new(LogicalConnection::from_handle(
        ConnHandle::Pooled(Box::new(lease)),
        CLOSE_TIMEOUT,
    ));
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item(
                "connection",
                Py::new(py, PyAsyncConnection::from_logical(logical, None, true)).unwrap(),
            )
            .unwrap();
        py.run(
            cr"
import asyncio
cursor = connection.cursor()
sibling = connection.cursor()
del connection
async def run():
    await cursor.close()
    await sibling.execute('SELECT 1', use_prepare=False)
    await sibling.close()
asyncio.run(run())
",
            Some(&globals),
            None,
        )
        .unwrap();
        assert_eq!(Arc::strong_count(&transport), 1);
        py.detach(|| {
            let next = runtime.block_on(acquire(&manager, &factory));
            assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
            drop(next);
            runtime.block_on(manager.shutdown()).unwrap();
        });
        assert!(globals.contains("cursor").unwrap());
        assert!(globals.contains("sibling").unwrap());
    });
}

#[test]
fn terminal_cursor_cleanup_releases_a_retained_cursors_parent() {
    use mssql_tds::connection::tds_client::ExecuteOptions;
    use mssql_tds::test_client_support::{col_metadata_empty, sql_error};
    use tokio::sync::oneshot;
    use tracing::{Subscriber, span::Id};
    use tracing_subscriber::{Layer, layer::Context, prelude::*, registry::LookupSpan};

    struct Started(Mutex<Option<oneshot::Sender<()>>>);
    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Started {
        fn on_enter(&self, id: &Id, context: Context<'_, S>) {
            if context.span(id).unwrap().metadata().name()
                == crate::async_tracing::CURSOR_OPERATION_SPAN_NAME
                && let Some(sender) = self.0.lock().unwrap().take()
            {
                let _ = sender.send(());
            }
        }
    }

    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    for cancelled in [false, true] {
        let manager = runtime.block_on(async { manager() });
        let mut tokens = vec![done_no_more()];
        if !cancelled {
            tokens.extend([
                col_metadata_empty(),
                sql_error(50000, 16, "cursor cleanup failed"),
                done_no_more(),
            ]);
        }
        let (client, transport) = tds_client_from_tokens_capturing(tokens);
        let (replacement, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let factory = Factory {
            clients: Mutex::new(
                [client, replacement]
                    .into_iter()
                    .map(|client| {
                        OpenedConnection::new(
                            client,
                            AuthMetadata {
                                binding: spec().expected_auth().clone(),
                                expiry: TokenExpiry::NonToken,
                            },
                        )
                    })
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        };
        let mut lease = runtime.block_on(acquire(&manager, &factory));
        if !cancelled {
            runtime
                .block_on(
                    lease
                        .client_mut()
                        .execute("SELECT 1".into(), ExecuteOptions::default()),
                )
                .unwrap();
        }
        let logical = Arc::new(LogicalConnection::from_handle(
            ConnHandle::Pooled(Box::new(lease)),
            CLOSE_TIMEOUT,
        ));
        let state = logical.state.clone();
        let held = if cancelled {
            let (operation, _) = state.claim_connection_operation().unwrap();
            let held = runtime.block_on(logical.lock_operation(operation)).unwrap();
            state.release_operation(operation);
            Some(held)
        } else {
            let claim = state.claim_execute(1).unwrap();
            state.finish_execute(claim.operation_id, true);
            None
        };
        let (started, wait) = oneshot::channel();
        let dispatch = cancelled.then(|| {
            tracing::Dispatch::new(
                tracing_subscriber::Registry::default().with(Started(Mutex::new(Some(started)))),
            )
        });
        let retained = Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("cancelled", cancelled).unwrap();
            globals
                .set_item(
                    "DatabaseError",
                    py.get_type::<crate::async_errors::DatabaseError>(),
                )
                .unwrap();
            let wait = Mutex::new(Some(wait));
            let wait_for_start = PyCFunction::new_closure(py, None, None, move |args, _| {
                let wait = wait.lock().unwrap().take().unwrap();
                pyo3_async_runtimes::tokio::future_into_py(args.py(), async move {
                    wait.await.unwrap();
                    Ok(())
                })
                .map(Bound::unbind)
            })
            .unwrap();
            globals.set_item("wait_for_start", wait_for_start).unwrap();
            globals
                .set_item(
                    "connection",
                    Py::new(
                        py,
                        PyAsyncConnection::from_logical(logical.clone(), dispatch, true),
                    )
                    .unwrap(),
                )
                .unwrap();
            py.run(
                cr"
import asyncio
cursor = connection.cursor()
del connection
async def run():
    if cancelled:
        pending = cursor.close()
        await asyncio.wait_for(wait_for_start(), timeout=5)
        pending.cancel()
        try:
            await pending
        except asyncio.CancelledError:
            pass
        else:
            raise AssertionError('Cursor close was not cancelled')
        await asyncio.wait_for(cursor.close(), timeout=5)
    else:
        try:
            await cursor.close()
        except DatabaseError as error:
            assert 'cursor cleanup failed' in str(error), str(error)
        else:
            raise AssertionError('Cursor cleanup unexpectedly succeeded')
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
            globals.unbind()
        });
        // Keep `held` alive until the cancelled task is aborted: Python's
        // `pending.cancel()` aborts the pyo3-async-runtimes wrapper
        // asynchronously on Tokio, so releasing `held` first lets cleanup
        // finish cleanly before `TaskCancellation::drop` runs `mark_broken()`.
        runtime.block_on(async {
            let mut tasks = state.take_close_tasks();
            let mut saw_cancelled = false;
            tokio::time::timeout(CLOSE_TIMEOUT, async {
                while let Some(result) = tasks.join_next().await {
                    if let Err(error) = result {
                        assert!(cancelled && error.is_cancelled(), "{error}");
                        saw_cancelled = true;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(saw_cancelled, cancelled);
        });
        drop(held);
        drop(logical);
        assert!(state.is_broken());
        assert_eq!(Arc::strong_count(&transport), 1, "cancelled={cancelled}");
        let next = runtime.block_on(acquire(&manager, &factory));
        assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
        drop(next);
        runtime.block_on(manager.shutdown()).unwrap();
        Python::attach(|py| assert!(retained.bind(py).contains("cursor").unwrap()));
    }
}

#[test]
#[cfg(debug_assertions)]
fn completed_python_query_futures_do_not_retain_the_last_parent() {
    use mssql_tds::test_client_support::{col_metadata_empty, done_select_no_more};

    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    for case in [
        "execute",
        "executemany",
        "fetchall",
        "cancelled_execute",
        "cancelled_fetchall",
    ] {
        let cancelled = case.starts_with("cancelled_");
        let method = case.strip_prefix("cancelled_").unwrap_or(case);
        let manager = runtime.block_on(async { manager() });
        let tokens = if cancelled && method == "execute" {
            vec![done_no_more(), done_no_more()]
        } else {
            vec![done_no_more(), col_metadata_empty(), done_select_no_more()]
        };
        let (client, transport) = tds_client_from_tokens_capturing(tokens);
        let (replacement, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
        let factory = Factory {
            clients: Mutex::new(
                [client, replacement]
                    .into_iter()
                    .map(|client| {
                        OpenedConnection::new(
                            client,
                            AuthMetadata {
                                binding: spec().expected_auth().clone(),
                                expiry: TokenExpiry::NonToken,
                            },
                        )
                    })
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        };
        let lease = runtime.block_on(acquire(&manager, &factory));
        let logical = Arc::new(LogicalConnection::from_handle(
            ConnHandle::Pooled(Box::new(lease)),
            CLOSE_TIMEOUT,
        ));
        let state = logical.state.clone();
        let retained = Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("method", method).unwrap();
            globals.set_item("cancelled", cancelled).unwrap();
            globals
                .set_item("OperationalError", py.get_type::<OperationalError>())
                .unwrap();
            if cancelled {
                let fetching = method == "fetchall";
                let arm_pause = PyCFunction::new_closure(py, None, None, move |args, _| {
                    if fetching {
                        crate::async_fetch::_arm_fetch_publication_pause(args.py())
                    } else {
                        crate::async_execute::_arm_execute_publication_pause(args.py())
                    }
                    .map(Bound::unbind)
                })
                .unwrap();
                let release_pause = PyCFunction::new_closure(py, None, None, move |_, _| {
                    if fetching {
                        crate::async_fetch::release_fetch_publication_pause();
                    } else {
                        crate::async_execute::release_execute_publication_pause();
                    }
                    Ok::<(), PyErr>(())
                })
                .unwrap();
                globals.set_item("arm_pause", arm_pause).unwrap();
                globals.set_item("release_pause", release_pause).unwrap();
            }
            globals
                .set_item(
                    "connection",
                    Py::new(py, PyAsyncConnection::from_logical(logical, None, true)).unwrap(),
                )
                .unwrap();
            py.run(
                cr"
import asyncio
cursor = connection.cursor()
del connection
async def run():
    global pending
    paused = arm_pause() if cancelled else None
    if method == 'executemany':
        pending = cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
    elif method == 'execute':
        pending = cursor.execute('SELECT 1', use_prepare=False)
    else:
        await cursor.execute('SELECT 1', use_prepare=False)
        pending = cursor.fetchall()
    try:
        if cancelled:
            await asyncio.wait_for(paused, timeout=5)
            await asyncio.wait_for(pending._cancel_and_settle(), timeout=6)
            try:
                await pending
            except OperationalError as error:
                assert 'cancel' in str(error).lower(), str(error)
            else:
                raise AssertionError('Cancelled query published its result')
        else:
            await asyncio.wait_for(asyncio.shield(pending), timeout=5)
        await cursor.close()
    finally:
        if cancelled:
            release_pause()
asyncio.run(run())
",
                Some(&globals),
                None,
            )
            .unwrap();
            globals.unbind()
        });
        runtime.block_on(async {
            let mut tasks = state.take_close_tasks();
            tokio::time::timeout(CLOSE_TIMEOUT, async {
                while let Some(result) = tasks.join_next().await {
                    result.unwrap();
                }
            })
            .await
            .unwrap();
        });
        assert_eq!(Arc::strong_count(&transport), 1, "case={case}");
        let next = runtime.block_on(acquire(&manager, &factory));
        assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
        drop(next);
        runtime.block_on(manager.shutdown()).unwrap();
        Python::attach(|py| {
            let pending = retained.bind(py).get_item("pending").unwrap().unwrap();
            assert!(pending.call_method0("done").unwrap().is_truthy().unwrap());
            assert!(pending.hasattr("_cancel_and_settle").unwrap());
            assert!(retained.bind(py).contains("cursor").unwrap());
        });
    }
}

#[test]
fn failed_result_publication_settles_the_public_future() {
    Python::attach(|py| {
        let delivery = ConnectDelivery::new(None, None);
        let bind = PyCFunction::new_closure(py, None, None, move |args, _| {
            delivery
                .bind(args.py(), Box::pin(async { Ok(()) }))
                .map(Bound::unbind)
        })
        .unwrap();
        let globals = PyDict::new(py);
        globals.set_item("bind", bind).unwrap();
        py.run(
            cr"
import asyncio

class PublicationFailure(asyncio.Future):
    def set_result(self, value):
        raise ValueError('publication refused')

async def run():
    loop = asyncio.get_running_loop()
    create_future = loop.create_future
    first = True
    def create():
        nonlocal first
        if first:
            first = False
            return PublicationFailure(loop=loop)
        return create_future()
    loop.create_future = create
    try:
        public = bind()
    finally:
        loop.create_future = create_future
    try:
        await asyncio.wait_for(public, 1)
    except ValueError as error:
        assert str(error) == 'publication refused'
    else:
        raise AssertionError('Publication failure was lost')
asyncio.run(run())
",
            Some(&globals),
            None,
        )
        .unwrap();
    });
}

#[test]
fn closed_loop_discards_undelivered_connection_with_retained_public_future() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    for close_before_completion in [true, false] {
        let pool = Arc::new(PoolAdapter {
            manager: runtime.block_on(async { manager() }),
            config: PoolConfig::new(CLOSE_TIMEOUT, CLOSE_TIMEOUT, CLOSE_TIMEOUT).unwrap(),
            attempts: Mutex::new(Attempts {
                closed: false,
                next_id: 0,
                pending: HashMap::new(),
            }),
            settled: Notify::new(),
        });
        let (logical, transport) = runtime.block_on(async {
            let (client, transport) = tds_client_from_tokens_capturing(vec![done_no_more()]);
            let factory = Factory {
                clients: Mutex::new(VecDeque::from([OpenedConnection::new(
                    client,
                    AuthMetadata {
                        binding: spec().expected_auth().clone(),
                        expiry: TokenExpiry::NonToken,
                    },
                )])),
                calls: AtomicUsize::new(0),
            };
            let lease = acquire(&pool.manager, &factory).await;
            (
                Arc::new(LogicalConnection::from_handle(
                    ConnHandle::Pooled(Box::new(lease)),
                    CLOSE_TIMEOUT,
                )),
                transport,
            )
        });
        let delivery = ConnectDelivery::new(Some(pool.register().unwrap()), None);
        let (release, wait) = tokio::sync::oneshot::channel();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("close_before_completion", close_before_completion)
                .unwrap();
            let wait = Mutex::new(Some(wait));
            let start = PyCFunction::new_closure(py, None, None, move |args, _| {
                let wait = wait.lock().unwrap().take().unwrap();
                let connection = logical.clone();
                let future_delivery = delivery.clone();
                let future = async move {
                    wait.await.unwrap();
                    future_delivery.store(connection.clone())?;
                    Python::attach(|py| {
                        Py::new(py, PyAsyncConnection::from_logical(connection, None, false))
                    })
                };
                delivery
                    .bind(args.py(), Box::pin(future))
                    .map(Bound::unbind)
            })
            .unwrap();
            let release = Mutex::new(Some(release));
            let release = PyCFunction::new_closure(py, None, None, move |_, _| {
                release.lock().unwrap().take().unwrap().send(()).unwrap();
                Ok::<(), PyErr>(())
            })
            .unwrap();
            globals.set_item("start", start).unwrap();
            globals.set_item("release", release).unwrap();
            py.run(
                cr"
import asyncio
import threading

loop = asyncio.new_event_loop()
publication_attempted = threading.Event()
call_soon_threadsafe = loop.call_soon_threadsafe
def publish(*args, **kwargs):
    try:
        return call_soon_threadsafe(*args, **kwargs)
    finally:
        publication_attempted.set()
loop.call_soon_threadsafe = publish
async def setup():
    return start()
retained_public = loop.run_until_complete(setup())
if close_before_completion:
    loop.close()
release()
assert publication_attempted.wait(5)
if not close_before_completion:
    loop.close()
assert not retained_public.done()
",
                Some(&globals),
                None,
            )
            .unwrap();
            py.detach(|| {
                pool.stop().unwrap();
                runtime.block_on(pool.shutdown(Instant::now() + CLOSE_TIMEOUT))
            })
            .unwrap();
            assert_eq!(Arc::strong_count(&transport), 1);
        });
    }
}

#[test]
fn late_operation_waiter_cancellation_discards_before_pool_return() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Waker};
    use tracing::{Subscriber, span::Attributes};
    use tracing_subscriber::{Layer, layer::Context as LayerContext, prelude::*};

    type Waiter = Pin<Box<dyn Future<Output = PyResult<()>> + Send>>;
    struct CancelDuringRelease {
        drains: AtomicUsize,
        waiter: Mutex<Option<Waiter>>,
    }
    impl<S: Subscriber> Layer<S> for CancelDuringRelease {
        fn on_new_span(
            &self,
            attributes: &Attributes<'_>,
            _: &tracing::span::Id,
            _: LayerContext<'_, S>,
        ) {
            if attributes.metadata().name() == "close_query"
                && self.drains.fetch_add(1, Ordering::SeqCst) == 1
            {
                drop(self.waiter.lock().unwrap().take().unwrap());
            }
        }
    }

    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        for mode in [CloseMode::Commit, CloseMode::Rollback] {
            let manager = manager();
            let (client, transport) = tds_client_from_tokens_capturing(vec![
                done_no_more(),
                env_change_reset_connection(),
                done_no_more(),
            ]);
            let (replacement, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
            let factory = Factory {
                clients: Mutex::new(
                    [client, replacement]
                        .into_iter()
                        .map(|client| {
                            OpenedConnection::new(
                                client,
                                AuthMetadata {
                                    binding: spec().expected_auth().clone(),
                                    expiry: TokenExpiry::NonToken,
                                },
                            )
                        })
                        .collect(),
                ),
                calls: AtomicUsize::new(0),
            };
            let lease = acquire(&manager, &factory).await;
            let logical = Arc::new(LogicalConnection::from_handle(
                ConnHandle::Pooled(Box::new(lease)),
                CLOSE_TIMEOUT,
            ));
            let (release, wait) = tokio::sync::oneshot::channel();
            let (finished, completion) = tokio::sync::oneshot::channel();
            let mut waiter: Waiter = Box::pin(logical.state.clone().run_tracked(async move {
                wait.await.unwrap();
                finished.send(()).unwrap();
                Ok(())
            }));
            assert!(
                waiter
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            release.send(()).unwrap();
            completion.await.unwrap();
            let subscriber = tracing_subscriber::Registry::default().with(CancelDuringRelease {
                drains: AtomicUsize::new(0),
                waiter: Mutex::new(Some(waiter)),
            });
            let result = LogicalConnection::wait_closed(logical.start_close(
                mode,
                CLOSE_TIMEOUT,
                Some(tracing::Dispatch::new(subscriber)),
            ))
            .await;
            assert!(logical.state.is_broken());
            assert_eq!(result.is_err(), matches!(mode, CloseMode::Commit));
            assert_eq!(Arc::strong_count(&transport), 1);
            let next = acquire(&manager, &factory).await;
            assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
            drop(next);
            manager.shutdown().await.unwrap();
        }
    });
}

#[tokio::test]
async fn close_waiters_preserve_pool_error_reason() {
    let error = map_pool_error(PoolError::CleanupTimeout);
    let (_sender, receiver) = tokio::sync::watch::channel(Some(Err(Arc::new(error))));
    for _ in 0..2 {
        let error = LogicalConnection::wait_closed(receiver.clone())
            .await
            .unwrap_err();
        Python::attach(|py| {
            assert!(error.is_instance_of::<OperationalError>(py));
            assert_eq!(
                error
                    .value(py)
                    .getattr("pool_reason")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "CleanupTimeout",
            );
        });
    }
}

#[test]
fn delivery_after_cancellation_cannot_install_a_client() {
    let (client, transport) = tds_client_from_tokens_capturing(vec![]);
    let logical = Arc::new(LogicalConnection::new(client));
    let delivery = ConnectDelivery::new(None, None);
    delivery.finish(true).unwrap();
    assert!(delivery.store(logical.clone()).is_err());
    assert_eq!(Arc::strong_count(&transport), 1);
}

#[test]
fn pool_errors_keep_dbapi_categories_and_native_reasons() {
    Python::attach(|py| {
        for error in [
            PoolError::WaitQueueFull,
            PoolError::CleanupTimeout,
            PoolError::ShutdownTimeout,
            PoolError::AcquireTimeout {
                stage: AcquireStage::Delivery,
            },
        ] {
            let mapped = map_pool_error(error);
            assert!(mapped.is_instance_of::<OperationalError>(py));
            assert!(mapped.value(py).hasattr("pool_reason").unwrap());
        }

        let invalid = map_pool_error(PoolError::InvalidRequest {
            field: "auth",
            reason: "unsupported",
        });
        assert!(invalid.is_instance_of::<InterfaceError>(py));
        assert!(map_pool_error(PoolError::Closed).is_instance_of::<InterfaceError>(py));
        let cancelled = map_pool_error(PoolError::Cancelled);
        assert!(
            cancelled.is_instance(
                py,
                &py.import("asyncio")
                    .unwrap()
                    .getattr("CancelledError")
                    .unwrap()
            )
        );
        let internal = map_pool_error(PoolError::Internal { reason: "sentinel" });
        assert!(internal.is_instance_of::<InternalError>(py));
    });
}

#[test]
fn original_deadline_is_checked_before_public_python_delivery() {
    let (client, transport) = tds_client_from_tokens_capturing(vec![]);
    let logical = Arc::new(LogicalConnection::new(client));
    let delivery = ConnectDelivery::new(None, Some(Instant::now()));
    delivery.store(logical.clone()).unwrap();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item("OperationalError", py.get_type::<OperationalError>())
            .unwrap();
        let bind = PyCFunction::new_closure(py, None, None, move |args, _| {
            let future = pyo3_async_runtimes::tokio::into_future(args.get_item(0)?)?;
            delivery
                .bind(args.py(), Box::pin(future))
                .map(Bound::unbind)
        })
        .unwrap();
        globals.set_item("bind", bind).unwrap();
        py.run(
            cr"
import asyncio
async def run():
    native = asyncio.get_running_loop().create_future()
    public = bind(native)
    native.set_result(object())
    try:
        await public
    except OperationalError as error:
        assert error.pool_reason == 'AcquireTimeout'
        assert 'delivery' in str(error).lower()
    else:
        raise AssertionError('Expired acquisition was delivered')
asyncio.run(run())
",
            Some(&globals),
            None,
        )
        .unwrap();
    });
    assert_eq!(Arc::strong_count(&transport), 1);
}

/// A MARS mock with `queries` registered as `n` integer rows, and a factory
/// that opens `clients` real MARS connections to it.
async fn mars_pool_factory(
    config: mssql_mock_tds::SmpMockConfig,
    queries: &[(&str, usize)],
    clients: usize,
) -> (
    Factory,
    Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
    Arc<tokio::sync::Mutex<mssql_mock_tds::QueryRegistry>>,
    tokio::sync::oneshot::Sender<()>,
) {
    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SqlDataType,
    };
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::EncryptionSetting;

    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .unwrap()
        .with_smp_config(config);
    let address = server.local_addr();
    {
        let registry = server.query_registry();
        let mut registry = registry.lock().await;
        for &(sql, rows) in queries {
            let rows = (0..rows)
                .map(|n| Row::new(vec![ColumnValue::Int(n as i32)]))
                .collect();
            registry.register(
                sql,
                QueryResponse::new(vec![ColumnDefinition::new("n", SqlDataType::Int)], rows),
            );
        }
    }
    let store = server.connection_store();
    let registry = server.query_registry();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(server.run_with_shutdown(shutdown_rx));
    let mut opened = VecDeque::new();
    for _ in 0..clients {
        let mut context = ClientContext::default();
        context.user_name = "sa".into();
        context.password = "MockPass123!".into();
        context.encryption_options.mode = EncryptionSetting::PreferOff;
        context.mars_enabled = true;
        let mut client = TdsConnectionProvider
            .create_client(
                context,
                &format!("tcp:{},{}", address.ip(), address.port()),
                None,
            )
            .await
            .unwrap();
        assert!(client.is_mars_enabled());
        client.wait_for_mars_idle(Some(10), None).await.unwrap();
        opened.push_back(OpenedConnection::new(
            client,
            AuthMetadata {
                binding: spec().expected_auth().clone(),
                expiry: TokenExpiry::NonToken,
            },
        ));
    }
    let factory = Factory {
        clients: Mutex::new(opened),
        calls: AtomicUsize::new(0),
    };
    (factory, store, registry, shutdown)
}

/// Executes `sql` on cursor `cursor_id`, leaving its results unread.
async fn mars_execute(
    connection: &LogicalConnection,
    cursor_id: crate::async_session::CursorId,
    sql: &str,
) -> crate::async_session::OperationId {
    let claim = connection.state.claim_execute(cursor_id).unwrap();
    let mut cursor = connection
        .lock_cursor_operation(claim.operation_id)
        .await
        .unwrap();
    assert_eq!(
        cursor
            .execute(
                sql.into(),
                mssql_tds::connection::tds_client::ExecuteOptions::default()
            )
            .await
            .unwrap(),
        mssql_tds::connection::tds_client::StatementResult::Rows
    );
    drop(cursor);
    assert!(connection.state.finish_execute(claim.operation_id, true));
    claim.operation_id
}

/// Fetches one row of cursor `cursor_id`'s result set.
async fn mars_fetch(
    connection: &LogicalConnection,
    cursor_id: crate::async_session::CursorId,
) -> Option<i32> {
    use mssql_tds::datatypes::column_values::ColumnValues;
    use mssql_tds::datatypes::row_writer::DefaultRowWriter;

    let claim = connection.state.claim_fetch(cursor_id).unwrap();
    let mut cursor = connection
        .lock_cursor_operation(claim.operation_id)
        .await
        .unwrap();
    let mut writer = DefaultRowWriter::new(1);
    let row = cursor.next_row_into(&mut writer).await.unwrap().then(|| {
        match writer.take_row().as_slice() {
            [ColumnValues::Int(n)] => *n,
            other => panic!("unexpected row {other:?}"),
        }
    });
    let has_open_batch = cursor.has_open_batch();
    drop(cursor);
    assert_eq!(
        connection.state.finish_fetch(
            claim.operation_id,
            claim.fetch_id,
            row.is_none(),
            has_open_batch
        ),
        crate::async_session::FetchCompletion::Published
    );
    row
}

fn pooled(lease: crate::pool::session::PoolLease) -> Arc<LogicalConnection> {
    Arc::new(LogicalConnection::from_handle(
        ConnHandle::Pooled(Box::new(lease)),
        CLOSE_TIMEOUT,
    ))
}

/// Cursors of a pooled MARS connection run on requests of their own, and
/// closing with results unread returns a quiescent physical connection that
/// the next checkout reuses, with no stale request admitted.
#[test]
fn pooled_mars_cursors_overlap_and_release_for_reuse() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT A", 3), ("SELECT BIG", 50_000)],
            1,
        )
        .await;
        let mut lease = acquire(&manager, &factory).await;
        let physical = lease.client_mut().client_connection_id();
        let connection = pooled(lease);
        assert!(connection.is_mars_enabled());

        mars_execute(&connection, 1, "SELECT A").await;
        assert_eq!(mars_fetch(&connection, 1).await, Some(0));
        // Cursor 2 runs while cursor 1 still has unread rows.
        mars_execute(&connection, 2, "SELECT BIG").await;
        assert_eq!(mars_fetch(&connection, 2).await, Some(0));
        assert_eq!(mars_fetch(&connection, 1).await, Some(1));
        assert_eq!(mars_fetch(&connection, 2).await, Some(1));

        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .expect("close drains both cursors and returns the lease");

        let mut next = acquire(&manager, &factory).await;
        assert_eq!(next.client_mut().client_connection_id(), physical);
        assert_eq!(next.client_mut().active_mars_request_count(), 0);
        assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
        let reused = pooled(next);
        mars_execute(&reused, 1, "SELECT A").await;
        assert_eq!(mars_fetch(&reused, 1).await, Some(0));
        LogicalConnection::wait_closed(reused.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// A request created from a lease is revoked when the lease is released, so
/// it cannot run on the connection's next borrower.
#[test]
fn pooled_mars_release_revokes_requests_of_the_previous_borrower() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT A", 1)],
            1,
        )
        .await;
        let lease = acquire(&manager, &factory).await;
        let mut stale = lease.create_mars_request().unwrap();
        let connection = pooled(lease);
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();

        let next = acquire(&manager, &factory).await;
        assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
        assert!(stale.execute("SELECT A".into(), ()).await.is_err());
        let reused = pooled(next);
        mars_execute(&reused, 1, "SELECT A").await;
        assert_eq!(mars_fetch(&reused, 1).await, Some(0));
        LogicalConnection::wait_closed(reused.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        manager.shutdown().await.unwrap();
        drop(stale);
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// Inside a transaction, close with COMMIT drains a cursor with unsent output
/// and waits for a settling session before the COMMIT (either would fail with
/// 3981), then returns the connection for reuse.
#[test]
fn pooled_mars_commit_on_close_drains_and_settles_before_reuse() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        for tail in [false, true] {
            let manager = manager();
            let (factory, store, _registry, shutdown) = mars_pool_factory(
                mssql_mock_tds::SmpMockConfig {
                    empty_eom_after_response: tail,
                    empty_eom_delay: tail.then_some(Duration::from_millis(300)),
                    ..Default::default()
                },
                &[("SELECT BIG", 50_000), ("SELECT A", 1)],
                1,
            )
            .await;
            let mut lease = acquire(&manager, &factory).await;
            let physical = lease.client_mut().client_connection_id();
            lease
                .client_mut()
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await
                .unwrap();
            lease
                .client_mut()
                .wait_for_mars_idle(Some(5), None)
                .await
                .unwrap();
            let connection = pooled(lease);
            if tail {
                mars_execute(&connection, 1, "SELECT A").await;
                assert_eq!(mars_fetch(&connection, 1).await, Some(0));
                assert_eq!(mars_fetch(&connection, 1).await, None);
            } else {
                mars_execute(&connection, 1, "SELECT BIG").await;
                assert_eq!(mars_fetch(&connection, 1).await, Some(0));
            }
            LogicalConnection::wait_closed(connection.start_close(
                CloseMode::Commit,
                CLOSE_TIMEOUT,
                None,
            ))
            .await
            .unwrap_or_else(|error| panic!("tail {tail}: {error}"));
            assert_eq!(
                crate::async_handle::transaction_request_types(&store).await,
                vec![5, 7],
                "tail {tail}: BEGIN, then one COMMIT"
            );
            let mut next = acquire(&manager, &factory).await;
            assert_eq!(next.client_mut().client_connection_id(), physical);
            assert!(!next.client_mut().has_active_transaction());
            assert_eq!(factory.calls.load(Ordering::SeqCst), 1);
            drop(next);
            manager.shutdown().await.unwrap();
            drop(factory);
            crate::async_handle::assert_no_protocol_violations(&store).await;
            let _ = shutdown.send(());
        }
    });
}

/// A cursor request dropped with unread results inside a transaction retires
/// the physical MARS connection (`TdsRequest` drop): close must discard it,
/// and the pool opens another.
#[test]
fn pooled_mars_dirty_drop_in_a_transaction_discards_the_connection() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT BIG", 50_000)],
            2,
        )
        .await;
        let mut lease = acquire(&manager, &factory).await;
        let physical = lease.client_mut().client_connection_id();
        lease
            .client_mut()
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        let connection = pooled(lease);
        mars_execute(&connection, 1, "SELECT BIG").await;
        assert_eq!(mars_fetch(&connection, 1).await, Some(0));
        connection.remove_mars_request(1);
        assert!(
            !connection.state.is_broken(),
            "only the physical connection retired"
        );

        // Whether cleanup reports the retired connection or not, it must not
        // return it to the pool.
        let _ = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await;
        let mut next = acquire(&manager, &factory).await;
        assert_ne!(next.client_mut().client_connection_id(), physical);
        assert_eq!(factory.calls.load(Ordering::SeqCst), 2);
        drop(next);
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// Cleanup that cannot settle a cursor's session within its budget discards
/// the connection, sends no COMMIT, and frees its pool capacity.
#[test]
fn pooled_mars_cleanup_past_its_budget_discards_and_frees_capacity() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(Duration::from_millis(1500)),
                ..Default::default()
            },
            &[("SELECT A", 1)],
            2,
        )
        .await;
        let mut lease = acquire(&manager, &factory).await;
        let physical = lease.client_mut().client_connection_id();
        lease
            .client_mut()
            .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
            .await
            .unwrap();
        lease
            .client_mut()
            .wait_for_mars_idle(Some(5), None)
            .await
            .unwrap();
        let connection = pooled(lease);
        mars_execute(&connection, 1, "SELECT A").await;
        assert_eq!(mars_fetch(&connection, 1).await, Some(0));
        assert_eq!(mars_fetch(&connection, 1).await, None);

        let start = Instant::now();
        let closed = LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            Duration::from_millis(300),
            None,
        ))
        .await;
        assert!(closed.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(
            crate::async_handle::transaction_request_types(&store).await,
            vec![5],
            "no COMMIT sent"
        );
        let mut next = acquire(&manager, &factory).await;
        assert_ne!(next.client_mut().client_connection_id(), physical);
        drop(next);
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// A pooled lease creates MARS requests only on the pool's runtime.
#[test]
fn pooled_mars_request_creation_rejects_a_foreign_runtime() {
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    let (manager, factory, store, shutdown) = runtime.block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) =
            mars_pool_factory(mssql_mock_tds::SmpMockConfig::default(), &[], 1).await;
        (manager, factory, store, shutdown)
    });
    let lease = runtime.block_on(acquire(&manager, &factory));
    let lease = std::thread::spawn(move || {
        let foreign = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        foreign.block_on(async {
            assert!(matches!(
                lease.create_mars_request(),
                Err(PoolError::InvalidRequest {
                    field: "runtime",
                    ..
                })
            ));
        });
        lease
    })
    .join()
    .unwrap();
    runtime.block_on(async {
        assert!(lease.create_mars_request().is_ok());
        drop(lease);
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}
/// Close racing a cursor's first request creation never leaves a request
/// that can run on a pooled connection: the late claim fails, and the next
/// borrower gets an idle connection (close cancels the claim, so the
/// conservative discard policy may open a fresh one).
#[test]
fn pooled_mars_close_racing_request_creation_returns_an_idle_connection() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT A", 1)],
            2,
        )
        .await;
        let lease = acquire(&manager, &factory).await;
        let connection = pooled(lease);
        let claim = connection.state.claim_execute(1).unwrap();
        let close = connection.start_close(CloseMode::Rollback, CLOSE_TIMEOUT, None);
        assert!(
            connection
                .lock_cursor_operation(claim.operation_id)
                .await
                .is_err()
        );
        let _ = LogicalConnection::wait_closed(close).await;

        let mut next = acquire(&manager, &factory).await;
        let client = next.client_mut();
        assert!(!client.is_connection_dead());
        assert_eq!(client.active_mars_request_count(), 0);
        let reused = pooled(next);
        mars_execute(&reused, 1, "SELECT A").await;
        assert_eq!(mars_fetch(&reused, 1).await, Some(0));
        LogicalConnection::wait_closed(reused.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// A server error on one cursor leaves its sibling streaming, and the pooled
/// connection is reused afterwards.
#[test]
fn pooled_mars_sql_error_on_one_cursor_keeps_the_sibling_and_the_connection() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT BIG", 50_000)],
            1,
        )
        .await;
        registry.lock().await.register(
            "SELECT FAILS",
            mssql_mock_tds::QueryResponse::error_only(mssql_mock_tds::TerminalError::new(
                50000,
                16,
                "cursor 2 failed",
            )),
        );
        let mut lease = acquire(&manager, &factory).await;
        let physical = lease.client_mut().client_connection_id();
        let connection = pooled(lease);
        mars_execute(&connection, 1, "SELECT BIG").await;
        assert_eq!(mars_fetch(&connection, 1).await, Some(0));

        let claim = connection.state.claim_execute(2).unwrap();
        let mut failing = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .unwrap();
        let failed = failing
            .execute(
                "SELECT FAILS".into(),
                mssql_tds::connection::tds_client::ExecuteOptions::default(),
            )
            .await;
        assert!(
            matches!(failed, Err(mssql_tds::error::Error::SqlServerError { .. })),
            "{failed:?}"
        );
        drop(failing);
        assert!(connection.state.finish_execute(claim.operation_id, false));

        assert_eq!(mars_fetch(&connection, 1).await, Some(1));
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        let mut next = acquire(&manager, &factory).await;
        assert_eq!(next.client_mut().client_connection_id(), physical);
        drop(next);
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}

/// An acknowledged ATTENTION on one cursor leaves its sibling streaming, and
/// release returns the connection only once it is idle.
#[test]
fn pooled_mars_acknowledged_cancel_keeps_the_sibling_and_releases_idle() {
    pyo3_async_runtimes::tokio::get_runtime().block_on(async {
        let manager = manager();
        let (factory, store, _registry, shutdown) = mars_pool_factory(
            mssql_mock_tds::SmpMockConfig::default(),
            &[("SELECT BIG", 50_000), ("SELECT OTHER", 50_000)],
            1,
        )
        .await;
        let lease = acquire(&manager, &factory).await;
        let connection = pooled(lease);
        mars_execute(&connection, 1, "SELECT BIG").await;
        mars_execute(&connection, 2, "SELECT OTHER").await;
        assert_eq!(mars_fetch(&connection, 1).await, Some(0));
        assert_eq!(mars_fetch(&connection, 2).await, Some(0));

        let claim = connection.state.claim_fetch(2).unwrap();
        let mut cancelled = connection
            .lock_cursor_operation(claim.operation_id)
            .await
            .unwrap();
        assert!(
            cancelled
                .send_attention_with_timeout(Duration::from_secs(5))
                .await
                .unwrap()
        );
        assert!(!cancelled.has_open_batch());
        drop(cancelled);
        connection.state.release_operation(claim.operation_id);

        assert_eq!(mars_fetch(&connection, 1).await, Some(1));
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        let mut next = acquire(&manager, &factory).await;
        assert_eq!(next.client_mut().active_mars_request_count(), 0);
        assert!(!next.client_mut().reset_pending());
        drop(next);
        manager.shutdown().await.unwrap();
        drop(factory);
        crate::async_handle::assert_no_protocol_violations(&store).await;
        let _ = shutdown.send(());
    });
}
