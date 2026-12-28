// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::async_errors::OperationalError;
use crate::async_handle::{CLOSE_TIMEOUT, CloseMode};
use crate::connection_key::prepare_exact_token_connection;
use crate::pool::connection::{
    AuthBinding, AuthMetadata, ConnectSpec, OpenedConnection, PoolKey, ResolvedAccessToken,
    TokenExpiry,
};
use crate::pool::error::OpenError;
use async_trait::async_trait;
use mssql_tds::connection::client_context::ClientContext;
use mssql_tds::core::CancelHandle;
use mssql_tds::test_client_support::{
    ScriptedToken, done_more_with_count, done_no_more, env_change_reset_connection,
    tds_client_from_tokens_capturing, tds_client_from_tokens_gated,
};
use tokio::sync::Semaphore;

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

fn prepared_exact(
    token_id: u8,
    expires_on: Option<chrono::DateTime<chrono::Utc>>,
    application_name: &str,
) -> (PoolKey, ConnectSpec) {
    let mut context = ClientContext::with_data_source("tcp:localhost,1433"); // DevSkim: ignore DS162092 -- Scripted pool tests use a nonconnecting context.
    context.connect_retry_count = 0;
    context.application_name = application_name.into();
    prepare_exact_token_connection(
        context,
        ResolvedAccessToken::new(
            String::from_utf8(vec![b'a' + token_id; 32]).unwrap(),
            expires_on,
        )
        .unwrap(),
        Duration::ZERO,
    )
    .unwrap()
    .into_parts()
}

fn exact_opened(
    client: mssql_tds::connection::tds_client::TdsClient,
    spec: &ConnectSpec,
) -> OpenedConnection {
    OpenedConnection::new(
        client,
        AuthMetadata {
            binding: spec.expected_auth().clone(),
            expiry: spec.exact_token_expiry().unwrap().clone(),
        },
    )
}

fn exact_factory(
    spec: &ConnectSpec,
    tokens: Vec<ScriptedToken>,
    destroyed: Arc<AtomicUsize>,
) -> Factory {
    let permits = tokens.len();
    Factory {
        clients: Mutex::new(VecDeque::from([exact_opened(
            tds_client_from_tokens_gated(tokens, Arc::new(Semaphore::new(permits)), destroyed),
            spec,
        )])),
        calls: AtomicUsize::new(0),
    }
}

async fn acquire_exact(
    manager: &AsyncPoolManager,
    key: PoolKey,
    spec: &ConnectSpec,
    factory: &Factory,
) -> crate::pool::session::PoolLease {
    manager
        .acquire(
            key,
            spec,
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
fn exact_token_resolution_is_once_context_bound_and_deadline_bounded() {
    Python::attach(|py| {
        let start = PyCFunction::new_closure(py, None, None, move |args, _| {
            let provider = args.get_item(0)?.unbind();
            let budget = Duration::from_secs_f64(args.get_item(1)?.extract::<f64>()?);
            let preexpired = args.get_item(2)?.extract::<bool>()?;
            let factory = AsyncPythonEntraIdTokenFactory::new(args.py(), provider)?;
            let cancellation = CancellationToken::new();
            let control = if preexpired {
                AcquireControl::new(Instant::now(), cancellation.clone())
            } else {
                AcquireControl::from_timeout(Instant::now(), budget, cancellation.clone())
                    .map_err(map_pool_error)?
            };
            let mut context = ClientContext::with_data_source("tcp:localhost,1433"); // DevSkim: ignore DS162092 -- No transport is opened by this preparation test.
            context.connect_retry_count = 0;
            let future = pyo3_async_runtimes::tokio::future_into_py(args.py(), async move {
                let prepared = resolve_exact_token_connection(
                    context,
                    &factory,
                    "https://database.windows.net/",
                    "",
                    &control,
                    Duration::ZERO,
                )
                .await?;
                let (_, spec) = prepared.into_parts();
                Ok((
                    spec.context().access_token.is_some(),
                    matches!(spec.exact_token_expiry(), Some(TokenExpiry::Known(_))),
                ))
            })?;
            let cancel = PyCFunction::new_closure(args.py(), None, None, move |_, _| {
                cancellation.cancel();
                Ok::<(), PyErr>(())
            })?;
            Ok::<_, PyErr>((future.unbind(), cancel.unbind()))
        })
        .unwrap();
        let globals = PyDict::new(py);
        globals.set_item("start", start).unwrap();
        globals
            .set_item("OperationalError", py.get_type::<OperationalError>())
            .unwrap();
        py.run(
            pyo3::ffi::c_str!(
                r#"
import asyncio
import contextvars
import time

marker = contextvars.ContextVar("marker")

async def run():
    calls = 0

    class Provider:
        async def get_token(self, scope):
            nonlocal calls
            calls += 1
            assert marker.get() == "caller-context"
            await asyncio.sleep(0)
            result = type("TokenResult", (), {})()
            result.token = chr(113) * 32
            result.expires_on = int(time.time()) + 3600
            return result

    marker.set("caller-context")
    future, _ = start(Provider(), 5, False)
    assert await future == (True, True)
    assert calls == 1

    class ProviderWithoutExpiry:
        async def get_token(self, scope):
            result = type("TokenResult", (), {})()
            result.token = chr(114) * 32
            return result

    future, _ = start(ProviderWithoutExpiry(), 5, False)
    assert await future == (True, False)

    class ProviderWithNoneExpiry:
        async def get_token(self, scope):
            result = type("TokenResult", (), {})()
            result.token = chr(115) * 32
            result.expires_on = None
            return result

    future, _ = start(ProviderWithNoneExpiry(), 5, False)
    assert await future == (True, False)

    prestart_calls = 0
    class PreStartProvider:
        async def get_token(self, scope):
            nonlocal prestart_calls
            prestart_calls += 1

    future, _ = start(PreStartProvider(), 5, True)
    try:
        await future
        assert False
    except OperationalError as error:
        assert error.pool_reason == "AcquireTimeout"
        assert "ResolveToken" in str(error)
    assert prestart_calls == 0

    entered = asyncio.Event()
    cancelled = asyncio.Event()
    class SlowProvider:
        async def get_token(self, scope):
            entered.set()
            try:
                await asyncio.Event().wait()
            finally:
                cancelled.set()

    future, cancel = start(SlowProvider(), 5, False)
    await asyncio.wait_for(entered.wait(), 1)
    cancel()
    try:
        await future
        assert False
    except asyncio.CancelledError:
        pass
    await asyncio.wait_for(cancelled.wait(), 1)

    stalled_entered = asyncio.Event()
    stalled_cancelled = asyncio.Event()
    class StalledProvider:
        async def get_token(self, scope):
            stalled_entered.set()
            try:
                await asyncio.sleep(30)
            except asyncio.CancelledError:
                stalled_cancelled.set()
                raise

    started = time.monotonic()
    future, _ = start(StalledProvider(), 1, False)
    await asyncio.wait_for(stalled_entered.wait(), 1)
    try:
        await asyncio.wait_for(future, 10)
        assert False
    except OperationalError as error:
        assert error.pool_reason == "AcquireTimeout"
        assert "ResolveToken" in str(error)
    assert time.monotonic() - started < 10
    await asyncio.wait_for(stalled_cancelled.wait(), 1)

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
async fn prepared_exact_token_rotation_composes_family_from_physical_settings() {
    let manager = manager();
    let (first_key, first_spec) = prepared_exact(1, None, "application");
    let (rotated_key, rotated_spec) = prepared_exact(2, None, "application");
    let (expiry_key, expiry_spec) = prepared_exact(
        2,
        Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        "application",
    );
    let (isolated_key, isolated_spec) = prepared_exact(3, None, "other-application");
    assert_ne!(first_key, rotated_key);
    assert_ne!(rotated_key, expiry_key);
    assert_ne!(first_key, isolated_key);
    let first_destroyed = Arc::new(AtomicUsize::new(0));
    let first_factory = exact_factory(&first_spec, vec![done_no_more()], first_destroyed.clone());
    acquire_exact(&manager, first_key, &first_spec, &first_factory)
        .await
        .return_quiescent()
        .unwrap();

    let isolated_destroyed = Arc::new(AtomicUsize::new(0));
    let isolated_factory = exact_factory(
        &isolated_spec,
        vec![
            done_no_more(),
            env_change_reset_connection(),
            done_more_with_count(0),
            done_no_more(),
        ],
        isolated_destroyed.clone(),
    );
    acquire_exact(
        &manager,
        isolated_key.clone(),
        &isolated_spec,
        &isolated_factory,
    )
    .await
    .return_quiescent()
    .unwrap();

    let rotated_destroyed = Arc::new(AtomicUsize::new(0));
    let rotated_factory = exact_factory(
        &rotated_spec,
        vec![done_no_more()],
        rotated_destroyed.clone(),
    );
    acquire_exact(&manager, rotated_key, &rotated_spec, &rotated_factory)
        .await
        .return_quiescent()
        .unwrap();
    assert_eq!(
        first_destroyed.load(Ordering::SeqCst),
        1,
        "the rotating caller's return must destroy the rotated-out client"
    );

    let expiry_factory = exact_factory(
        &expiry_spec,
        vec![done_no_more()],
        Arc::new(AtomicUsize::new(0)),
    );
    acquire_exact(&manager, expiry_key, &expiry_spec, &expiry_factory)
        .await
        .return_quiescent()
        .unwrap();
    assert_eq!(
        rotated_destroyed.load(Ordering::SeqCst),
        1,
        "the rotating caller's return must destroy the rotated-out client"
    );

    let isolated_hit = Factory {
        clients: Mutex::new(VecDeque::new()),
        calls: AtomicUsize::new(0),
    };
    acquire_exact(&manager, isolated_key, &isolated_spec, &isolated_hit)
        .await
        .return_quiescent()
        .unwrap();
    assert_eq!(isolated_hit.calls.load(Ordering::SeqCst), 0);
    assert_eq!(isolated_destroyed.load(Ordering::SeqCst), 0);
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
fn token_validity_is_rechecked_before_public_python_delivery() {
    let (client, transport) = tds_client_from_tokens_capturing(vec![]);
    let logical = Arc::new(LogicalConnection::new(client));
    let delivery = ConnectDelivery::new(None, None);
    delivery.store(logical.clone()).unwrap();
    let validity = TokenValidity::new(
        chrono::Utc::now() + chrono::Duration::seconds(30),
        Duration::ZERO,
    )
    .unwrap();
    // Valid at native publication, inside the margin by the time Python delivers.
    delivery
        .require_token(validity, Duration::from_secs(60))
        .unwrap();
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
        assert 'token' in str(error).lower()
    else:
        raise AssertionError('Connection inside the refresh margin was delivered')
asyncio.run(run())
",
            Some(&globals),
            None,
        )
        .unwrap();
    });
    assert_eq!(Arc::strong_count(&transport), 1);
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

fn opened(client: mssql_tds::connection::tds_client::TdsClient) -> OpenedConnection {
    OpenedConnection::new(
        client,
        AuthMetadata {
            binding: spec().expected_auth().clone(),
            expiry: TokenExpiry::NonToken,
        },
    )
}

#[test]
fn pooled_access_retires_dead_or_refused_recovery_but_direct_access_does_not() {
    use crate::async_session::ClaimError;
    use mssql_tds::error::Error;

    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    runtime.block_on(async {
        for (pooled, case) in [
            (true, "dead"),
            (true, "refused"),
            (true, "other"),
            (false, "dead"),
            (false, "refused"),
        ] {
            let manager = manager();
            let (client, _) = tds_client_from_tokens_capturing(vec![
                done_no_more(),
                env_change_reset_connection(),
                done_no_more(),
            ]);
            let (replacement, _) = tds_client_from_tokens_capturing(vec![done_no_more()]);
            let factory = Factory {
                clients: Mutex::new(VecDeque::from([opened(client), opened(replacement)])),
                calls: AtomicUsize::new(0),
            };
            let logical = Arc::new(if pooled {
                let lease = acquire(&manager, &factory).await;
                LogicalConnection::from_handle(ConnHandle::Pooled(Box::new(lease)), CLOSE_TIMEOUT)
            } else {
                LogicalConnection::new(tds_client_from_tokens_capturing(vec![]).0)
            });
            let claim = logical.state.claim_execute(1).unwrap();
            {
                let mut access = logical.lock_operation(claim.operation_id).await.unwrap();
                assert_eq!(access.is_pooled(), pooled);
                match case {
                    "dead" => access.mark_connection_dead(),
                    "refused" => access.observe_error(&Error::ConnectionClosed(
                        "session state does not allow recovery".into(),
                    )),
                    _ => access.observe_error(&Error::OperationCancelledError(
                        "attention acknowledged".into(),
                    )),
                }
            }
            let retired = pooled && case != "other";
            assert_eq!(logical.state.is_broken(), retired, "{pooled} {case}");
            assert_eq!(logical.state.must_discard(), retired, "{pooled} {case}");
            if retired {
                assert!(matches!(
                    logical.lock_operation(claim.operation_id).await,
                    Err(ClaimError::Broken)
                ));
            }
            logical.state.release_operation(claim.operation_id);
            LogicalConnection::wait_closed(logical.start_close(
                CloseMode::Rollback,
                CLOSE_TIMEOUT,
                None,
            ))
            .await
            .unwrap();
            if pooled {
                // max_size=1: a retired session is destroyed and its slot reopened.
                drop(acquire(&manager, &factory).await);
                assert_eq!(
                    factory.calls.load(Ordering::SeqCst),
                    if retired { 2 } else { 1 }
                );
            }
            manager.shutdown().await.unwrap();
        }
    });
}

#[test]
fn pooled_entra_recovery_requires_the_operations_active_bound_scope() {
    use crate::async_handle::{BindingReader, PooledEntraAuth, ScopeBuilder};
    use crate::async_session::ClaimError;
    use crate::pool::auth::RecoveryAuth;
    use mssql_mock_tds::{MockTdsServer, QueryResponse};
    use mssql_tds::connection::client_context::TdsAuthenticationMethod;
    use mssql_tds::connection::tds_client::ExecuteOptions;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
    use pyo3::types::PyModule;

    const CLOSING: &str = "SELECT 1 AS close_session";

    Python::attach(|py| {
        let event_loop = py
            .import("asyncio")
            .unwrap()
            .call_method0("new_event_loop")
            .unwrap();
        let locals = pyo3_async_runtimes::TaskLocals::new(event_loop.clone())
            .copy_context(py)
            .unwrap();
        let provider = PyModule::from_code(
            py,
            c"import time\nfrom types import SimpleNamespace\nclass Credential:\n    def __init__(self):\n        self.calls = 0\n        self.epoch = 1\n        self.switch_on = 0\n    async def get_token(self, scope):\n        self.calls += 1\n        if self.calls == self.switch_on:\n            self.epoch = 2\n        return SimpleNamespace(token='opaque', expires_on=int(time.time()) + 3600)\n",
            c"pooled_scope_credential.py",
            c"pooled_scope_credential",
        )
        .unwrap()
        .getattr("Credential")
        .unwrap()
        .call0()
        .unwrap()
        .unbind();
        let provider = Arc::new(provider);
        let future =
            pyo3_async_runtimes::tokio::future_into_py_with_locals(py, locals, async move {
                let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
                let address = server.local_addr();
                let connections = server.connection_store();
                {
                    let registry = server.query_registry();
                    let mut registry = registry.lock().await;
                    registry.set_session_recovery(true);
                    registry.set_reset_connection_ack(true);
                    registry.register("SELECT 1", QueryResponse::select_one());
                    registry.register(CLOSING, QueryResponse::select_one());
                    registry.close_connection_after(CLOSING);
                }
                let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
                let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

                let get = |name: &'static str| {
                    Python::attach(|py| {
                        provider
                            .getattr(py, name)
                            .unwrap()
                            .extract::<usize>(py)
                            .unwrap()
                    })
                };
                let set = |name: &'static str, value: usize| {
                    Python::attach(|py| provider.setattr(py, name, value).unwrap())
                };
                let factory = {
                    let provider = provider.clone();
                    move || {
                        Python::attach(|py| {
                            crate::async_entra_token_factory::AsyncPythonEntraIdTokenFactory::new(
                                py,
                                provider.clone_ref(py),
                            )
                        })
                    }
                };
                let reader: BindingReader = {
                    let provider = provider.clone();
                    Arc::new(move || {
                        Python::attach(|py| {
                            let epoch = provider
                                .getattr(py, "epoch")
                                .unwrap()
                                .extract::<u8>(py)
                                .unwrap();
                            AuthBinding::new(vec![epoch].into_boxed_slice())
                        })
                    })
                };
                let binding = AuthBinding::new(vec![1].into_boxed_slice()).unwrap();
                let mut context = ClientContext::with_data_source(&format!(
                    "tcp:{},{}",
                    address.ip(),
                    address.port()
                ));
                context.tds_authentication_method =
                    TdsAuthenticationMethod::ActiveDirectoryManagedIdentity;
                context.user_name = "11111111-2222-3333-4444-555555555555".into();
                context.connect_retry_count = 1;
                context.connect_retry_interval = 1;
                context.encryption_options = EncryptionOptions {
                    mode: EncryptionSetting::PreferOff,
                    trust_server_certificate: true,
                    ..Default::default()
                };
                let spec = ConnectSpec::managed_identity(
                    context,
                    binding.clone(),
                    "test-tenant".into(),
                    None,
                );
                let manager = manager();
                for mode in ["scoped", "inactive", "changed-before", "changed-during"] {
                    set("epoch", 1);
                    set("switch_on", 0);
                    let login = RecoveryAuth::new(binding.clone(), "test-tenant".into())
                        .unwrap()
                        .activate(
                            factory().unwrap(),
                            {
                                let reader = reader.clone();
                                move || reader()
                            },
                            Duration::ZERO,
                        )
                        .unwrap();
                    let lease = manager
                        .acquire(
                            PoolKey::new(Box::new([2])).unwrap(),
                            &spec,
                            &login,
                            isolation(None).unwrap(),
                            AcquireControl::from_timeout(
                                Instant::now(),
                                CLOSE_TIMEOUT,
                                CancellationToken::new(),
                            )
                            .unwrap(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    // The login scope ends with connect; idle clients keep only the weak callback.
                    drop(login);
                    let builder: ScopeBuilder = {
                        let factory = factory.clone();
                        Arc::new(move |_| factory())
                    };
                    let logical = Arc::new(
                        LogicalConnection::from_handle(
                            ConnHandle::Pooled(Box::new(lease)),
                            CLOSE_TIMEOUT,
                        )
                        .with_pooled_auth(PooledEntraAuth::new(
                            builder,
                            reader.clone(),
                            Duration::ZERO,
                        )),
                    );

                    let claim = logical.state.claim_execute(1).unwrap();
                    {
                        let mut access = logical.lock_operation(claim.operation_id).await.unwrap();
                        access
                            .execute(CLOSING.into(), ExecuteOptions::default())
                            .await
                            .unwrap();
                        access.close_query().await.unwrap();
                    }
                    logical.state.release_operation(claim.operation_id);
                    // The leased session is the newest login: wait until the server closed it.
                    let session = *connections.lock().await.all().keys().max().unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !connections.lock().await.is_transport_closed(session) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                    tokio::time::sleep(Duration::from_millis(50)).await;

                    let calls = get("calls");
                    let claim = logical.state.claim_execute(1).unwrap();
                    if mode == "changed-before" {
                        set("epoch", 2);
                        let auth = Python::attach(|py| logical.operation_auth(py)).unwrap();
                        assert!(auth.is_some());
                        assert!(matches!(
                            logical
                                .lock_operation_with_auth(claim.operation_id, auth)
                                .await,
                            Err(ClaimError::CredentialRefused)
                        ));
                    } else {
                        if mode == "changed-during" {
                            set("switch_on", calls + 1);
                        }
                        let auth = if mode == "inactive" {
                            None
                        } else {
                            Python::attach(|py| logical.operation_auth(py)).unwrap()
                        };
                        let mut access = logical
                            .lock_operation_with_auth(claim.operation_id, auth)
                            .await
                            .unwrap();
                        let result = access
                            .execute("SELECT 1".into(), ExecuteOptions::default())
                            .await;
                        if mode == "scoped" {
                            result.unwrap();
                            access.close_query().await.unwrap();
                            assert_eq!(access.connection_recovery_count(), 1);
                        } else {
                            assert!(result.is_err(), "{mode}");
                        }
                    }
                    logical.state.release_operation(claim.operation_id);
                    assert_eq!(logical.state.is_broken(), mode != "scoped", "{mode}");
                    let acquired = usize::from(matches!(mode, "scoped" | "changed-during"));
                    assert_eq!(get("calls"), calls + acquired, "{mode}");
                    LogicalConnection::wait_closed(logical.start_close(
                        CloseMode::Rollback,
                        CLOSE_TIMEOUT,
                        None,
                    ))
                    .await
                    .unwrap();
                }
                manager.shutdown().await.unwrap();
                {
                    let store = connections.lock().await;
                    // Only the scoped recovery reached application work.
                    let recovered_requests = store
                        .all()
                        .iter()
                        .filter(|(id, info)| {
                            store
                                .login_details(**id)
                                .is_some_and(|login| login.recovery_login)
                                && !info.transaction_descriptor_headers.is_empty()
                        })
                        .count();
                    assert_eq!(recovered_requests, 1);
                }
                shutdown.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                Ok(())
            })
            .unwrap();
        event_loop
            .call_method1("run_until_complete", (future,))
            .unwrap();
        event_loop.call_method0("close").unwrap();
    });
}

/// What the client had sent and read when its binding reader was called.
#[derive(Clone, Copy, Debug)]
struct BindingRead {
    sent: usize,
    reads: usize,
}

struct BoundConnection {
    manager: AsyncPoolManager,
    logical: Arc<LogicalConnection>,
    transport: Arc<std::sync::Mutex<Vec<u8>>>,
    reads: Arc<std::sync::Mutex<Vec<BindingRead>>>,
    /// Scope builds from this zero-based attempt on fail as a missing dependency does.
    fail_builds_from: Arc<AtomicUsize>,
}

/// A managed-identity lease whose scope's binding reader changes after
/// `changes_after` reads; each read records how far the transport had got.
fn bound_entra_connection(
    tokens: Vec<mssql_tds::test_client_support::ScriptedToken>,
    changes_after: usize,
) -> BoundConnection {
    use crate::async_handle::PooledEntraAuth;
    use crate::pool::auth::RecoveryAuth;
    use crate::pool::connection::TokenValidity;
    use mssql_tds::connection::client_context::TdsAuthenticationMethod;
    use mssql_tds::test_client_support::tds_client_from_tokens_capturing_gated;

    struct Scoped(Mutex<Option<OpenedConnection>>);

    #[async_trait]
    impl ConnectionFactory for Scoped {
        async fn open(
            &self,
            _: &ConnectSpec,
            _: &CancelHandle,
        ) -> Result<OpenedConnection, OpenError> {
            Ok(self.0.lock().unwrap().take().unwrap())
        }
    }

    let binding = AuthBinding::new(Box::new([1])).unwrap();
    let mut context = ClientContext::with_data_source("tcp:localhost,1433");
    context.tds_authentication_method = TdsAuthenticationMethod::ActiveDirectoryManagedIdentity;
    context.user_name = "11111111-2222-3333-4444-555555555555".into();
    let spec = ConnectSpec::managed_identity(context, binding.clone(), "tenant".into(), None);
    // Spare permits let an over-read fail on the exhausted script instead of hanging.
    let permits = tokens.len() + 16;
    let gate = Arc::new(tokio::sync::Semaphore::new(permits));
    let (client, transport) = tds_client_from_tokens_capturing_gated(tokens, gate.clone());
    let factory = Scoped(Mutex::new(Some(OpenedConnection::with_recovery_for_test(
        client,
        AuthMetadata {
            binding: binding.clone(),
            expiry: TokenExpiry::Known(
                TokenValidity::new(
                    chrono::Utc::now() + chrono::Duration::hours(1),
                    Duration::ZERO,
                )
                .unwrap(),
            ),
        },
        RecoveryAuth::new(binding.clone(), "tenant".into()).unwrap(),
    ))));
    let runtime = pyo3_async_runtimes::tokio::get_runtime();
    let manager = runtime.block_on(async { manager() });
    let lease = runtime
        .block_on(
            manager.acquire(
                PoolKey::new(Box::new([3])).unwrap(),
                &spec,
                &factory,
                isolation(None).unwrap(),
                AcquireControl::from_timeout(
                    Instant::now(),
                    CLOSE_TIMEOUT,
                    CancellationToken::new(),
                )
                .unwrap(),
            ),
        )
        .unwrap()
        .unwrap();
    let provider = Python::attach(|py| {
        let provider = py
            .import("types")
            .unwrap()
            .getattr("SimpleNamespace")
            .unwrap()
            .call0()
            .unwrap();
        // Never called: no recovery happens, but the bridge needs a callable.
        provider
            .setattr(
                "get_token",
                py.import("builtins").unwrap().getattr("str").unwrap(),
            )
            .unwrap();
        provider.unbind()
    });
    let provider = Arc::new(provider);
    let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fail_builds_from = Arc::new(AtomicUsize::new(usize::MAX));
    let builds = AtomicUsize::new(0);
    let auth = PooledEntraAuth::new(
        Arc::new({
            let fail_builds_from = fail_builds_from.clone();
            move |py| {
                if builds.fetch_add(1, Ordering::SeqCst) >= fail_builds_from.load(Ordering::SeqCst)
                {
                    return Err(pyo3::exceptions::PyImportError::new_err(
                        "azure-identity is not installed",
                    ));
                }
                crate::async_entra_token_factory::AsyncPythonEntraIdTokenFactory::new(
                    py,
                    provider.clone_ref(py),
                )
            }
        }),
        {
            let reads = reads.clone();
            let transport = transport.clone();
            Arc::new(move || {
                let mut reads = reads.lock().unwrap();
                let read = reads.len();
                reads.push(BindingRead {
                    sent: transport.lock().unwrap().len(),
                    reads: permits - gate.available_permits(),
                });
                AuthBinding::new(Box::new([if read < changes_after { 1 } else { 2 }]))
            })
        },
        Duration::ZERO,
    );
    let logical = Arc::new(
        LogicalConnection::from_handle(ConnHandle::Pooled(Box::new(lease)), CLOSE_TIMEOUT)
            .with_pooled_auth(auth),
    );
    BoundConnection {
        manager,
        logical,
        transport,
        reads,
        fail_builds_from,
    }
}

/// Runs `operation` on a cursor of `logical` and returns what it raised, if anything.
/// `close` first leaves a second result set unread, so closing has a batch to drain.
fn run_bound_operation(
    py: Python<'_>,
    logical: &Arc<LogicalConnection>,
    operation: &str,
) -> Option<PyErr> {
    let globals = PyDict::new(py);
    globals.set_item("operation", operation).unwrap();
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
        if operation == 'execute':
            await cursor.execute('SELECT 1', use_prepare=False)
        elif operation == 'executemany':
            await cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
        else:
            await cursor.execute('SELECT 1; SELECT 2', use_prepare=False)
            await cursor.close()
    except Exception as error:
        result = error
    else:
        result = None
    await connection.close()
    return result
outcome = asyncio.run(run())
",
        Some(&globals),
        None,
    )
    .unwrap();
    let outcome = globals.get_item("outcome").unwrap().unwrap();
    (!outcome.is_none()).then(|| PyErr::from_value(outcome))
}

/// The isolation SET, then the application work.
fn bound_operation_tokens(operation: &str) -> Vec<mssql_tds::test_client_support::ScriptedToken> {
    use mssql_tds::test_client_support::{col_metadata_empty, done_more, done_select_no_more};

    if operation == "close" {
        vec![
            done_no_more(),
            col_metadata_empty(),
            done_more(),
            col_metadata_empty(),
            done_select_no_more(),
        ]
    } else {
        vec![done_no_more(), done_no_more()]
    }
}

fn contains_utf16(wire: &[u8], text: &str) -> bool {
    let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    wire.windows(text.len()).any(|bytes| bytes == text)
}

#[test]
fn credential_binding_change_after_successful_work_never_publishes_success() {
    for operation in ["execute", "executemany", "close"] {
        // close's preceding execute activates and completes one scope first.
        let activation = if operation == "close" { 2 } else { 0 };
        let BoundConnection {
            manager,
            logical,
            transport,
            reads,
            ..
        } = bound_entra_connection(bound_operation_tokens(operation), activation + 1);
        let outcome = Python::attach(|py| {
            let outcome = run_bound_operation(py, &logical, operation).unwrap_or_else(|| {
                panic!("{operation} published success after its binding changed")
            });
            let message = outcome.value(py).to_string();
            assert!(
                message.contains("credential binding"),
                "{operation}: {message}"
            );
            assert!(
                outcome.is_instance_of::<OperationalError>(py),
                "{operation}: {message}"
            );
            message
        });
        // The scope was activated cleanly; only the check after the work failed.
        let reads = reads.lock().unwrap().clone();
        assert_eq!(reads.len(), activation + 2, "{operation}: {outcome}");
        let (activated, completed) = (reads[activation], reads[activation + 1]);
        if operation == "close" {
            // Closing drained the unread result set between the two checks.
            assert!(completed.reads > activated.reads, "{operation}: {reads:?}");
        } else {
            let wire = transport.lock().unwrap();
            assert!(completed.sent > activated.sent, "{operation}: {reads:?}");
            assert!(
                contains_utf16(&wire[activated.sent..completed.sent], "SELECT"),
                "{operation} sent no application request before its completion check"
            );
        }
        assert!(logical.state.is_broken());
        assert!(logical.state.must_discard());
        pyo3_async_runtimes::tokio::get_runtime()
            .block_on(manager.shutdown())
            .unwrap();
    }
}

#[test]
fn credential_binding_change_before_work_is_an_operational_error() {
    for operation in ["execute", "executemany", "close"] {
        let activation = if operation == "close" { 2 } else { 0 };
        let BoundConnection {
            manager,
            logical,
            transport,
            reads,
            ..
        } = bound_entra_connection(bound_operation_tokens(operation), activation);
        let message = Python::attach(|py| {
            let outcome = run_bound_operation(py, &logical, operation)
                .unwrap_or_else(|| panic!("{operation} ran after its binding changed"));
            let message = outcome.value(py).to_string();
            // Classified like the same check failing after work, not as a broken claim.
            assert!(
                outcome.is_instance_of::<OperationalError>(py),
                "{operation}: {message}"
            );
            assert!(
                message.contains("credential binding"),
                "{operation}: {message}"
            );
            message
        });
        let reads = reads.lock().unwrap().clone();
        assert_eq!(reads.len(), activation + 1, "{operation}: {message}");
        // Nothing was sent or read after the refused activation.
        let refused = reads[activation];
        assert_eq!(transport.lock().unwrap().len(), refused.sent, "{operation}");
        assert!(logical.state.is_broken());
        assert!(logical.state.must_discard());
        pyo3_async_runtimes::tokio::get_runtime()
            .block_on(manager.shutdown())
            .unwrap();
    }
}

fn run_scoped_script<'py>(
    py: Python<'py>,
    logical: &Arc<LogicalConnection>,
    operation: &str,
    script: &std::ffi::CStr,
) -> Bound<'py, PyDict> {
    let globals = PyDict::new(py);
    globals.set_item("operation", operation).unwrap();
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
    py.run(script, Some(&globals), None).unwrap();
    globals
}

#[test]
fn busy_operation_neither_builds_a_scope_nor_retires_the_held_lease() {
    for operation in ["execute", "executemany", "close"] {
        let BoundConnection {
            manager,
            logical,
            fail_builds_from,
            ..
        } = bound_entra_connection(bound_operation_tokens("close"), usize::MAX);
        // Only the pending cursor's execute can build a scope.
        fail_builds_from.store(1, Ordering::SeqCst);
        Python::attach(|py| {
            let globals = run_scoped_script(
                py,
                &logical,
                operation,
                cr"
import asyncio
async def run():
    pending = connection.cursor()
    await pending.execute('SELECT 1; SELECT 2', use_prepare=False)
    other = connection.cursor()
    try:
        if operation == 'execute':
            await other.execute('SELECT 3', use_prepare=False)
        elif operation == 'executemany':
            await other.executemany('SELECT ?', [(1,)], use_prepare=False)
        else:
            await other.close()
    except Exception as error:
        refused = error
    else:
        refused = None
    advanced = await pending.nextset()
    await connection.close()
    return refused, advanced
refused, advanced = asyncio.run(run())
",
            );
            let refused = globals.get_item("refused").unwrap().unwrap();
            assert!(
                refused.is_instance_of::<crate::async_errors::InterfaceError>(),
                "{operation}: {refused}"
            );
            assert!(
                refused.to_string().contains("busy"),
                "{operation}: {refused}"
            );
            // The held lease still served its cursor.
            assert!(
                globals
                    .get_item("advanced")
                    .unwrap()
                    .unwrap()
                    .is_truthy()
                    .unwrap(),
                "{operation}"
            );
        });
        assert!(!logical.state.is_broken(), "{operation}");
        assert!(!logical.state.must_discard(), "{operation}");
        pyo3_async_runtimes::tokio::get_runtime()
            .block_on(manager.shutdown())
            .unwrap();
    }
}

#[test]
fn scope_setup_failure_after_a_claim_releases_it_and_retires_the_lease() {
    for operation in ["execute", "executemany", "close"] {
        let (tokens, first_failing_build) = if operation == "close" {
            (bound_operation_tokens("close"), 1)
        } else {
            (vec![done_no_more()], 0)
        };
        let BoundConnection {
            manager,
            logical,
            transport,
            fail_builds_from,
            ..
        } = bound_entra_connection(tokens, usize::MAX);
        fail_builds_from.store(first_failing_build, Ordering::SeqCst);
        let sent = transport.lock().unwrap().len();
        Python::attach(|py| {
            let globals = run_scoped_script(
                py,
                &logical,
                operation,
                cr"
import asyncio
async def run():
    cursor = connection.cursor()
    if operation == 'close':
        await cursor.execute('SELECT 1; SELECT 2', use_prepare=False)
    try:
        if operation == 'execute':
            await cursor.execute('SELECT 1', use_prepare=False)
        elif operation == 'executemany':
            await cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
        else:
            await cursor.close()
    except Exception as error:
        return error
failure = asyncio.run(run())
",
            );
            let failure = globals.get_item("failure").unwrap().unwrap();
            assert!(
                failure.is_instance_of::<OperationalError>(),
                "{operation}: {failure}"
            );
            assert!(
                failure
                    .to_string()
                    .contains("credential scope setup failed"),
                "{operation}: {failure}"
            );
        });
        assert_eq!(logical.state.active_operation_id(), None, "{operation}");
        assert!(logical.state.is_broken(), "{operation}");
        if operation != "close" {
            assert_eq!(transport.lock().unwrap().len(), sent, "{operation}");
        }
        Python::attach(|py| {
            run_scoped_script(
                py,
                &logical,
                operation,
                cr"
import asyncio
async def close():
    await connection.close()
asyncio.run(close())
",
            );
        });
        pyo3_async_runtimes::tokio::get_runtime()
            .block_on(manager.shutdown())
            .unwrap();
    }
}

#[test]
fn missing_caller_loop_is_a_usage_error_that_keeps_the_connection() {
    for operation in ["execute", "executemany", "close"] {
        let tokens = if operation == "close" {
            vec![done_no_more()]
        } else {
            bound_operation_tokens(operation)
        };
        let BoundConnection {
            manager, logical, ..
        } = bound_entra_connection(tokens, usize::MAX);
        Python::attach(|py| {
            let globals = run_scoped_script(
                py,
                &logical,
                operation,
                cr"
import asyncio
cursor = connection.cursor()
def start():
    if operation == 'execute':
        return cursor.execute('SELECT 1', use_prepare=False)
    if operation == 'executemany':
        return cursor.executemany('SELECT ?', [(1,)], use_prepare=False)
    return cursor.close()
try:
    start()
except Exception as error:
    no_loop = error
else:
    no_loop = None
async def run():
    await start()
    await connection.close()
asyncio.run(run())
",
            );
            let no_loop = globals.get_item("no_loop").unwrap().unwrap();
            assert!(
                no_loop.is_exact_instance_of::<pyo3::exceptions::PyRuntimeError>(),
                "{operation}: {no_loop}"
            );
        });
        assert!(!logical.state.is_broken(), "{operation}");
        assert!(!logical.state.must_discard(), "{operation}");
        pyo3_async_runtimes::tokio::get_runtime()
            .block_on(manager.shutdown())
            .unwrap();
    }
}

#[test]
fn national_cloud_hosts_resolve_their_own_sql_resource() {
    for host in [
        "x.database.chinacloudapi.cn",
        "X.DATABASE.CHINACLOUDAPI.CN.",
        "x.sql.azuresynapse.azure.cn",
        "x.database.usgovcloudapi.net",
        "x.database.cloudapi.de",
    ] {
        assert_ne!(server_sql_resource(host), SQL_RESOURCE_SPN, "{host}");
    }
    for host in [
        "x.database.windows.net",
        "127.0.0.1",
        "localhost",
        "xchinacloudapi.cn",
        "x.database.chinacloudapi.cn.example.com",
    ] {
        assert_eq!(server_sql_resource(host), SQL_RESOURCE_SPN, "{host}");
    }
}

#[test]
fn public_server_guard_reads_the_data_source_host() {
    Python::attach(|py| {
        for (source, public) in [
            ("tcp:x.database.usgovcloudapi.net,1433", false),
            ("x.database.chinacloudapi.cn\\instance", false),
            ("tcp:127.0.0.1,1433", true),
            ("x.database.windows.net", true),
        ] {
            let result = validate_public_server(&ClientContext::with_data_source(source));
            assert_eq!(result.is_ok(), public, "{source}");
            if let Err(error) = result {
                assert!(error.is_instance_of::<OperationalError>(py), "{source}");
                let cause = error.cause(py).expect("guard cause");
                assert!(cause.is_instance_of::<pyo3::exceptions::PyValueError>(py));
                assert!(cause.to_string().contains("Azure Public SQL scope"));
            }
        }
    });
}
