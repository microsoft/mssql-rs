// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Asynchronous connection API for the Core TDS backend.
//!
//! Preview API — unstable. First use emits a `FutureWarning`.
//!
//! Invariant: one `TdsClient` and one TDS wire session per async connection.
//! Cursors retain a logical parent whose physical handle is revoked on close.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::async_pool::{self, ConnectDelivery, PyAsyncPool};
use crate::pool::control::AcquireControl;
use crate::pool::error::AcquireStage;
use pyo3::exceptions::{PyFutureWarning, PyOverflowError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyType};
use tokio::time::Instant;
use tracing::instrument::WithSubscriber;

use mssql_tds::connection::client_context::TdsAuthenticationMethod;
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::error::Error as TdsError;

use crate::async_cursor::PyAsyncCursor;
use crate::async_entra_credentials::BuiltInEntraCredential;
use crate::async_entra_token_factory::AsyncPythonEntraIdTokenFactory;
use crate::async_errors::{InterfaceError, map_connection_claim};
use crate::async_handle::{CloseMode, LogicalConnection};
use crate::async_session::{AsyncConnectionState, ClaimError, OperationId};
use crate::connection::PyCoreConnection;
use crate::python_logger_adapter::python_logger_dispatch;

/// One-shot `FutureWarning` per process; silenceable via `warnings.filterwarnings`.
static PREVIEW_WARNED: AtomicBool = AtomicBool::new(false);

pub(crate) fn optional_context_string(
    dict: &Bound<'_, PyDict>,
    key: &str,
) -> PyResult<Option<String>> {
    dict.get_item(key)?
        .filter(|value| !value.is_none())
        .map(|value| {
            value
                .extract()
                .map_err(|_| InterfaceError::new_err(format!("{key} must be a string or None")))
        })
        .transpose()
}

/// Lists every authentication source in the context other than `exclusive`, if any.
fn auth_conflicts(
    dict: &Bound<'_, PyDict>,
    exclusive: Option<&str>,
) -> PyResult<Vec<&'static str>> {
    let trusted_connection = optional_context_string(dict, "trusted_connection")?;
    let trusted_connection = match trusted_connection.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("yes") => true,
        Some(value) if value.eq_ignore_ascii_case("no") => false,
        None => false,
        Some(_) => {
            return Err(InterfaceError::new_err(
                "Trusted_Connection must be 'Yes' or 'No'",
            ));
        }
    };
    let mut conflicts = Vec::new();
    if trusted_connection {
        conflicts.push("trusted_connection");
    }
    for key in ["authentication", "user_name", "password"] {
        if optional_context_string(dict, key)?.is_some_and(|value| !value.is_empty()) {
            conflicts.push(key);
        }
    }
    for key in ["access_token", "entra_id_token_factory"] {
        if exclusive != Some(key) && dict.get_item(key)?.is_some_and(|value| !value.is_none()) {
            conflicts.push(key);
        }
    }
    Ok(conflicts)
}

pub(crate) fn validate_custom_token_context(dict: &Bound<'_, PyDict>) -> PyResult<()> {
    let conflicts = auth_conflicts(dict, None)?;
    if !conflicts.is_empty() {
        return Err(InterfaceError::new_err(format!(
            "token_provider cannot be combined with: {}",
            conflicts.join(", ")
        )));
    }
    Ok(())
}

/// Returns a caller-supplied raw access token after rejecting every other
/// authentication source. Errors never include the token.
pub(crate) fn validate_access_token_context(dict: &Bound<'_, PyDict>) -> PyResult<Option<String>> {
    let Some(value) = dict
        .get_item("access_token")?
        .filter(|value| !value.is_none())
    else {
        return Ok(None);
    };
    let token = value
        .extract::<String>()
        .ok()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| InterfaceError::new_err("access_token must be a non-empty string"))?;
    let conflicts = auth_conflicts(dict, Some("access_token"))?;
    if !conflicts.is_empty() {
        return Err(InterfaceError::new_err(format!(
            "access_token cannot be combined with: {}",
            conflicts.join(", ")
        )));
    }
    Ok(Some(token))
}

fn emit_preview_warning(py: Python<'_>) -> PyResult<()> {
    if PREVIEW_WARNED.load(Ordering::Acquire) {
        return Ok(());
    }
    let category = py.get_type::<PyFutureWarning>();
    // stacklevel=1: native methods have no Python frame, so 1 lands on the caller's `connect(...)`.
    PyErr::warn(
        py,
        &category,
        c"mssql_py_core async API is a preview and subject to breaking changes without notice; do not depend on it from production code.",
        1,
    )?;
    PREVIEW_WARNED.store(true, Ordering::Release);
    Ok(())
}

fn map_connect_error(error: TdsError, uses_async_auth: bool) -> PyErr {
    if matches!(error, TdsError::TokenAcquisitionCancelled)
        || (uses_async_auth && matches!(error, TdsError::OperationCancelledError(_)))
    {
        tracing::debug!("PyAsyncConnection::connect: token acquisition cancelled");
        return Python::attach(|py| {
            py.import("asyncio")?
                .getattr("CancelledError")?
                .call0()
                .map(PyErr::from_value)
        })
        .unwrap_or_else(|error| error);
    }
    tracing::error!("PyAsyncConnection::connect: failed: {error}");
    crate::async_errors::map_tds_error("Failed to connect to SQL Server", error, Vec::new())
}

fn map_claim_error(error: ClaimError) -> PyErr {
    map_connection_claim(error, "Connection is busy with another operation")
}

/// Owns the session claim for an in-flight commit or rollback.
///
/// `complete()` checks interruption when releasing the claim. Dropping
/// before completion indicates cancellation or an interrupted protocol exchange,
/// so the connection is marked broken before the claim is released.
struct ConnectionOperationGuard {
    session_state: Arc<AsyncConnectionState>,
    operation_id: OperationId,
    completed: bool,
}

impl ConnectionOperationGuard {
    /// Creates a guard for an already-acquired connection-operation claim.
    fn new(session_state: Arc<AsyncConnectionState>, operation_id: OperationId) -> Self {
        Self {
            session_state,
            operation_id,
            completed: false,
        }
    }

    /// Releases the claim while checking for interruption during finalization.
    fn complete(&mut self) -> PyResult<()> {
        let result = self
            .session_state
            .complete_connection_operation(self.operation_id);
        self.completed = true;
        result
    }
}

impl Drop for ConnectionOperationGuard {
    /// Marks the connection broken when an operation is cancelled or interrupted.
    fn drop(&mut self) {
        if !self.completed {
            self.session_state.mark_broken();
            self.session_state.release_operation(self.operation_id);
        }
    }
}

pub(crate) async fn with_optional_dispatch<F>(
    future: F,
    dispatch: Option<tracing::Dispatch>,
) -> F::Output
where
    F: Future,
{
    match dispatch {
        Some(dispatch) => future.with_subscriber(dispatch).await,
        None => future.await,
    }
}

/// Asynchronous Python connection backed by the Core TDS client.
///
/// This API is a preview and may change between minor releases. Cancelling
/// commit or rollback invalidates the connection. Cancelling a close waiter
/// does not stop bounded cleanup; another close waits for the same outcome.
#[pyclass]
pub struct PyAsyncConnection {
    /// Removing this wrapper's reference does not revoke surviving cursor owners.
    tds_client: Option<Arc<LogicalConnection>>,
    tracing_dispatch: Option<tracing::Dispatch>,
    /// Shared now so future cursor execution observes the connection mode.
    autocommit: Arc<AtomicBool>,
    session_state: Arc<AsyncConnectionState>,
    /// Default query timeout (seconds) applied to cursors created from this
    /// connection. `0` = no timeout, per pyodbc/ODBC `SQL_ATTR_QUERY_TIMEOUT`.
    /// Pure Python-side state — the setter performs no I/O.
    default_query_timeout: u32,
}

#[pymethods]
impl PyAsyncConnection {
    /// Establish a connection and return an awaitable resolving to it.
    ///
    /// `client_context_dict` supplies the SQL Server connection options.
    /// `autocommit` defaults to `False`.
    /// `token_provider` optionally supplies a caller-owned async credential whose
    /// `get_token(scope)` awaitable returns an object with a non-empty `token`
    /// string. It cannot be combined with other authentication sources. The
    /// driver never closes the provider.
    /// Built-in ActiveDirectoryDefault, ActiveDirectoryMSI, and client-secret
    /// ActiveDirectoryServicePrincipal use azure.identity.aio. They require the
    /// azure-async extra and support Azure Public Cloud only. Driver-created
    /// credentials are closed after each acquisition attempt.
    /// Built-in Default requests the validated FedAuth tenant; custom providers
    /// retain their own tenant policy and receive only the scope argument.
    /// Acquisition shares the native login deadline. Owned cleanup has a
    /// separate five-second settlement limit; a cleanup timeout fails login
    /// even if the close coroutine suppresses cancellation. Keep the originating
    /// loop running until credential tasks have settled.
    /// Cancelled connect futures cannot publish tokens from queued acquisition
    /// or credential-close completions.
    /// TDS connect failures use DB-API exceptions regardless of authentication
    /// mode; async Entra cancellation raises asyncio.CancelledError.
    /// With `pool`, `entra_tenant` is the preferred trusted concrete tenant for
    /// explicit managed identity and client-secret service principal
    /// authentication. `managed_identity_tenant` remains a managed-identity-only
    /// compatibility alias. For `ActiveDirectoryMSI`, an empty `user_name`
    /// selects system-assigned identity, while a client ID selects user-assigned
    /// identity. System-assigned identity also requires its trusted current ARM
    /// `principalId` in `managed_identity_principal_id`. These values are part of
    /// the pool key; FEDAUTHINFO authorities must match the configured tenant.
    /// With `pool` and SQL password authentication, the context's
    /// `connect_retry_count` and `connect_retry_interval` (default 1 and 10
    /// seconds) govern connect retry on a physical open and transparent session
    /// recovery of the borrowed connection, as on a direct connection; zero
    /// disables both. Pooled Entra connections are never recovered: an
    /// omitted count means 0 and a nonzero count fails before any I/O.
    /// With `pool`, `token_provider` is awaited exactly once per logical connect,
    /// on the caller's loop and contextvars, for the Azure Public SQL scope
    /// before pool lookup, including on hits. The resulting token keys the
    /// lookup and is reused for any physical miss; no other identity is tried.
    /// Such a connection is never recovered, as for pooled Entra connections.
    /// Because that scope is fixed, a server in a national cloud DNS zone (for
    /// example `*.database.chinacloudapi.cn` or `*.database.usgovcloudapi.net`)
    /// fails before the provider is awaited or any socket opens, with the same
    /// `OperationalError` the pooled built-in modes raise for a non-public
    /// FEDAUTHINFO resource. For sovereign clouds, connect without `pool`, which
    /// requests the server-advertised resource, until a scope override exists.
    /// An integer `expires_on` is checked against the pool's refresh margin; a
    /// missing or `None` value means unknown expiry with no refresh promise.
    /// Pooled reuse requires the provider to cache and return the identical
    /// token until it rotates. A provider that returns a fresh token on every
    /// call logs in on every connect, and each new token retires the idle
    /// clients of the previous one, with no error or warning.
    /// A raw `access_token` context string (the plain token, not the ODBC
    /// structure) must be the only authentication source on both paths. With
    /// `pool` it keys the lookup by its exact fingerprint with unknown expiry
    /// and no refresh promise; it never invokes a provider. It is sent as
    /// supplied, with its own audience, so national cloud hosts are not rejected.
    /// With `pool`, `ActiveDirectoryDefault` requires the trusted tenant in
    /// `entra_tenant` and no UID, PWD or other authentication source. A
    /// driver-owned `DefaultAzureCredential` requests that tenant once per
    /// logical connect before lookup and is closed once its work settles; the
    /// exact token keys the lookup because Default can switch identities. It
    /// requests the same fixed Azure Public scope, so the national cloud check
    /// above also rejects pooled Default before any credential exists.
    /// Pooled Default is never recovered, like the other pooled Entra modes: an
    /// omitted `connect_retry_count` means 0 and a nonzero count fails before
    /// any credential is created or socket opens.
    /// Pooled Default reuses a session only when it returns the identical token.
    /// The credential is created per connect, so a source whose token cache
    /// lives only in that instance (an environment service principal or
    /// workload identity) is expected to return a new token on every connect,
    /// which logs in again and retires the previous token's idle sessions, with
    /// no error or warning. Managed identity and the Azure CLI, Azure Developer
    /// CLI and Azure PowerShell sources are expected to keep reuse only while
    /// the managed identity endpoint or the tool returns its own cached token.
    /// When reuse matters, omit Authentication and pass a long-lived,
    /// caller-owned caching credential as `token_provider`.
    #[classmethod]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (client_context_dict, python_logger=None, autocommit=false, *, token_provider=None, pool=None, acquire_timeout=None, isolation_level=None, entra_tenant=None, managed_identity_tenant=None, managed_identity_principal_id=None))]
    fn connect<'py>(
        cls: &Bound<'py, PyType>,
        client_context_dict: &Bound<'_, PyDict>,
        python_logger: Option<&Bound<'_, PyAny>>,
        autocommit: bool,
        token_provider: Option<Py<PyAny>>,
        pool: Option<PyRef<'_, PyAsyncPool>>,
        acquire_timeout: Option<&Bound<'_, PyAny>>,
        isolation_level: Option<String>,
        entra_tenant: Option<String>,
        managed_identity_tenant: Option<String>,
        managed_identity_principal_id: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let started = Instant::now();
        let py = cls.py();

        let dispatch = python_logger
            .map(|logger| python_logger_dispatch(Arc::new(logger.clone().unbind()), file!()));
        let _guard = dispatch.as_ref().map(tracing::dispatcher::set_default);

        emit_preview_warning(py)?;

        if let Some(pool) = pool {
            return async_pool::connect(
                py,
                &pool,
                client_context_dict,
                acquire_timeout,
                isolation_level.as_deref(),
                token_provider,
                entra_tenant.as_deref(),
                managed_identity_tenant.as_deref(),
                managed_identity_principal_id.as_deref(),
                autocommit,
                dispatch.clone(),
                started,
            );
        }
        if entra_tenant.is_some()
            || managed_identity_tenant.is_some()
            || managed_identity_principal_id.is_some()
        {
            return Err(InterfaceError::new_err(
                "Entra binding options require a private async pool",
            ));
        }
        let budget = acquire_timeout
            .map(|value| async_pool::duration(value, "acquire_timeout", false))
            .transpose()?;
        let delivery =
            ConnectDelivery::new(None, budget.and_then(|budget| started.checked_add(budget)));
        let control = budget
            .map(|budget| {
                AcquireControl::from_timeout(started, budget, delivery.cancel.clone())
                    .map_err(crate::async_errors::map_pool_error)
            })
            .transpose()?;
        let isolation = isolation_level
            .as_deref()
            .map(|value| async_pool::isolation(Some(value)))
            .transpose()?;
        tracing::debug!("PyAsyncConnection::connect: extracting client context");
        let mut uses_async_auth = token_provider.is_some();
        if uses_async_auth {
            validate_custom_token_context(client_context_dict)?;
        } else {
            validate_access_token_context(client_context_dict)?;
        }
        let mut context = PyCoreConnection::dict_to_client_context(client_context_dict)?;
        let mut auth_cancellation_callback = None;
        if let Some(provider) = token_provider {
            let factory = AsyncPythonEntraIdTokenFactory::new(py, provider)?;
            auth_cancellation_callback = Some(factory.connection_cancellation_callback(py)?);
            context.tds_authentication_method =
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential;
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
                Box::new(factory),
            );
        } else if let Some(config) = BuiltInEntraCredential::from_context(&mut context)? {
            let factory = AsyncPythonEntraIdTokenFactory::built_in(py, config)?;
            auth_cancellation_callback = Some(factory.connection_cancellation_callback(py)?);
            context
                .auth_method_map
                .insert(context.tds_authentication_method.clone(), Box::new(factory));
            uses_async_auth = true;
        }
        let datasource = context.data_source.clone();

        tracing::info!(
            "PyAsyncConnection::connect: encryption mode={:?}, trust_server_certificate={}, host_name_in_cert={:?}, server_certificate={:?}",
            context.encryption_options.mode,
            context.encryption_options.trust_server_certificate,
            context.encryption_options.host_name_in_cert,
            context.encryption_options.server_certificate,
        );

        tracing::info!(
            "PyAsyncConnection::connect: authentication method={:?}",
            context.tds_authentication_method,
        );

        tracing::info!(
            "PyAsyncConnection::connect: attempting connection to datasource: {}",
            datasource
        );

        let future_dispatch = dispatch.clone();
        let future_delivery = delivery.clone();
        let connect = async move {
            let provider = TdsConnectionProvider {};
            let mut client = provider
                .create_client(context, &datasource, None)
                .await
                .map_err(|error| map_connect_error(error, uses_async_auth))?;
            if let Some(isolation) = isolation {
                isolation
                    .apply(&mut client)
                    .await
                    .map_err(crate::async_errors::map_pool_error)?;
            }

            tracing::info!("PyAsyncConnection::connect: connection established");
            let connection = Arc::new(LogicalConnection::new(client));
            future_delivery.store(connection.clone())?;
            Python::attach(|py| {
                Py::new(
                    py,
                    PyAsyncConnection::from_logical(connection, dispatch, autocommit),
                )
            })
        };
        let future = async move {
            if let Some(control) = control {
                control
                    .check(AcquireStage::Admission)
                    .map_err(crate::async_errors::map_pool_error)?;
                let result = tokio::time::timeout_at(control.deadline(), connect)
                    .await
                    .map_err(|_| {
                        crate::async_errors::map_pool_error(
                            crate::pool::error::PoolError::AcquireTimeout {
                                stage: AcquireStage::Open,
                            },
                        )
                    })?;
                control
                    .check(AcquireStage::Delivery)
                    .map_err(crate::async_errors::map_pool_error)?;
                result
            } else {
                connect.await
            }
        };
        let public = delivery.bind(
            py,
            Box::pin(with_optional_dispatch(future, future_dispatch)),
        )?;
        if let Some(callback) = auth_cancellation_callback {
            callback.borrow(py).bind_future(&public)?;
            public.call_method1("add_done_callback", (callback,))?;
        }

        Ok(public)
    }

    /// Default query timeout (seconds) inherited by cursors created from this
    /// connection. `0` means no timeout.
    #[getter]
    fn timeout(&self) -> u32 {
        self.default_query_timeout
    }

    /// Set the default query timeout (seconds) for future cursors. Existing
    /// cursors and in-flight queries are unaffected. Negative values raise
    /// `ValueError`; values above `u32::MAX` raise `OverflowError`.
    #[setter]
    fn set_timeout(&mut self, value: i64) -> PyResult<()> {
        if value < 0 {
            return Err(PyValueError::new_err("Timeout cannot be negative"));
        }
        let value = u32::try_from(value)
            .map_err(|_| PyOverflowError::new_err("Timeout exceeds maximum supported value"))?;

        let _guard = self
            .tracing_dispatch
            .as_ref()
            .map(tracing::dispatcher::set_default);
        tracing::info!(
            "PyAsyncConnection::set_timeout: default query timeout set to {}s",
            value
        );
        self.default_query_timeout = value;
        Ok(())
    }

    /// Whether statements use SQL Server autocommit mode. The mode is fixed at
    /// connection time until async transition semantics are implemented.
    // TODO: Add an awaitable mode-change API. Enabling autocommit must commit
    // active work before changing mode and preserve the old mode on failure;
    // disabling it must defer begin until the next execute.
    #[getter]
    fn autocommit(&self) -> bool {
        self.autocommit.load(Ordering::Relaxed)
    }

    /// True after `close()` has been called. Cheap LBYL check; performs no I/O.
    #[getter]
    fn closed(&self) -> bool {
        self.tds_client.is_none()
            || matches!(
                self.session_state.ensure_open(),
                Err(ClaimError::Closing | ClaimError::Closed)
            )
    }

    /// Inverse of `.closed`, provided for sync-path parity with `PyCoreConnection`.
    fn is_connected(&self) -> bool {
        !self.closed()
    }

    fn __repr__(&self) -> &'static str {
        if self.closed() {
            "PyAsyncConnection(closed)"
        } else {
            "PyAsyncConnection(connected)"
        }
    }

    /// Close the connection, draining results before rolling back active work.
    /// Idempotent; concurrent callers await the same cleanup and outcome.
    /// Cleanup uses the pool's budget, or five seconds for direct connections,
    /// even if a caller is cancelled.
    /// Returns an awaitable that resolves to `None`.
    fn close<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let dispatch = self.tracing_dispatch.clone();
        let _guard = dispatch.as_ref().map(tracing::dispatcher::set_default);
        tracing::info!("PyAsyncConnection::close: initiating close");
        self.close_awaitable(py, CloseMode::Rollback, None)
    }

    /// Async context manager entry. Resolves to `self` with no I/O.
    fn __aenter__<'py>(slf: Py<Self>, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        slf.borrow(py)
            .session_state
            .ensure_open()
            .map_err(map_claim_error)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move { Ok(slf) })
    }

    /// Commit on clean exit or roll back on exceptional exit when autocommit is
    /// disabled, then always close. Cleanup never masks the block's exception.
    fn __aexit__<'py>(
        &mut self,
        py: Python<'py>,
        exc_type: &Bound<'_, PyAny>,
        exc_val: &Bound<'_, PyAny>,
        _exc_tb: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let autocommit = self.autocommit.load(Ordering::Relaxed);
        let has_block_error = !exc_type.is_none();
        let mode = if !autocommit && !has_block_error {
            CloseMode::Commit
        } else {
            CloseMode::Rollback
        };
        self.close_awaitable(py, mode, has_block_error.then(|| exc_val.clone().unbind()))
    }

    /// Commit the current transaction. No-op if none is active.
    /// Drains pending results first; interrupted or failed I/O invalidates the connection.
    fn commit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.transaction_awaitable(py, CloseMode::Commit)
    }

    /// Roll back the current transaction. No-op if none is active.
    /// Drains pending results first; interrupted or failed I/O invalidates the connection.
    fn rollback<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.transaction_awaitable(py, CloseMode::Rollback)
    }

    /// Create an async cursor. Sync per DB-API 2.0. Raises `InterfaceError` if the
    /// connection is closed. Additional cursors are allowed; all share the same
    /// TDS session and serialize on the same async mutex.
    fn cursor(&self) -> PyResult<PyAsyncCursor> {
        self.session_state.ensure_open().map_err(map_claim_error)?;
        let client = self
            .tds_client
            .as_ref()
            .ok_or_else(|| InterfaceError::new_err("Connection is closed"))?
            .clone();
        Ok(PyAsyncCursor::new(
            client,
            self.tracing_dispatch.clone(),
            self.autocommit.clone(),
            self.session_state.clone(),
            self.session_state.allocate_cursor_id(),
            self.default_query_timeout,
        ))
    }
}

impl PyAsyncConnection {
    pub(crate) fn from_logical(
        connection: Arc<LogicalConnection>,
        dispatch: Option<tracing::Dispatch>,
        autocommit: bool,
    ) -> Self {
        Self {
            session_state: connection.state.clone(),
            tds_client: Some(connection),
            tracing_dispatch: dispatch,
            autocommit: Arc::new(AtomicBool::new(autocommit)),
            default_query_timeout: 0,
        }
    }
    fn transaction_awaitable<'py>(
        &self,
        py: Python<'py>,
        mode: CloseMode,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self
            .tds_client
            .as_ref()
            .ok_or_else(|| InterfaceError::new_err("Connection is closed"))?
            .clone();
        let state = self.session_state.clone();
        let (operation_id, previous) = state
            .claim_connection_operation()
            .map_err(map_claim_error)?;
        let future_state = state.clone();
        let dispatch = self.tracing_dispatch.clone();
        let future = async move {
            let mut guard = ConnectionOperationGuard::new(future_state, operation_id);
            let mut client = client
                .lock_operation(operation_id)
                .await
                .map_err(map_claim_error)?;
            let result = async {
                client.close_query().await?;
                if guard.session_state.is_broken() {
                    return Err(TdsError::OperationCancelledError(
                        match mode {
                            CloseMode::Commit => {
                                "Cannot commit a broken connection; connection discarded"
                            }
                            CloseMode::Rollback => {
                                "Cannot roll back a broken connection; connection discarded"
                            }
                        }
                        .into(),
                    ));
                }
                if client.has_active_transaction() {
                    match mode {
                        CloseMode::Commit => client.commit_transaction(None, None).await?,
                        CloseMode::Rollback => client.rollback_transaction(None, None).await?,
                    }
                }
                Ok::<(), TdsError>(())
            }
            .await;
            let result = result.map_err(|error| {
                crate::async_errors::map_tds_error(
                    "Transaction completion failed",
                    error,
                    client.take_info_messages(),
                )
            });
            drop(client);
            if result.is_ok() {
                guard.complete()?;
            }
            result?;
            Python::attach(|py| Ok(py.None()))
        };
        match pyo3_async_runtimes::tokio::future_into_py(
            py,
            state
                .clone()
                .run_tracked(with_optional_dispatch(future, dispatch)),
        ) {
            Ok(awaitable) => Ok(awaitable),
            Err(error) => {
                state.restore_connection_operation(operation_id, previous);
                Err(error)
            }
        }
    }

    fn close_awaitable<'py>(
        &self,
        py: Python<'py>,
        mode: CloseMode,
        block_error: Option<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self
            .tds_client
            .as_ref()
            .ok_or_else(|| InterfaceError::new_err("Connection is closed"))?;
        // Start before constructing the awaitable: construction failure cannot strand cleanup.
        let receiver =
            client.start_close(mode, client.cleanup_timeout, self.tracing_dispatch.clone());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = LogicalConnection::wait_closed(receiver).await;
            crate::async_errors::finish_cleanup(
                result,
                block_error,
                "Connection cleanup failed; connection discarded",
            )?;
            Python::attach(|py| Ok(py.None()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use mssql_tds::error::{Error, SqlErrorInfo, SqlServerDiagnostics, TimeoutErrorType};
    use pyo3::prelude::*;

    use super::{CloseMode, PyAsyncConnection, map_connect_error};
    use crate::async_errors::{DatabaseError, OperationalError};
    use crate::async_handle::CLOSE_TIMEOUT;
    use crate::async_handle::LogicalConnection;

    #[test]
    fn cancelled_python_close_waiter_does_not_finish_a_concurrent_close_early() {
        use pyo3::types::{PyCFunction, PyDict};

        let runtime = pyo3_async_runtimes::tokio::get_runtime();
        let (client, transport) =
            mssql_tds::test_client_support::tds_client_from_tokens_capturing(Vec::new());
        let connection = std::sync::Arc::new(LogicalConnection::new(client));
        let state = connection.state.clone();
        let (operation, _) = state.claim_connection_operation().unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = connection.clone();
        let (result, _) = state
            .spawn_task(async move {
                let _client = worker.lock_operation(operation).await.unwrap();
                started.send(()).unwrap();
                wait.await.unwrap();
            })
            .unwrap();
        runtime.block_on(ready).unwrap();
        let wrapper = PyAsyncConnection {
            tds_client: Some(connection),
            tracing_dispatch: None,
            autocommit: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_state: state.clone(),
            default_query_timeout: 0,
        };
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("conn", Py::new(py, wrapper).unwrap())
                .unwrap();
            let release = std::sync::Mutex::new(Some(release));
            let release = PyCFunction::new_closure(py, None, None, move |_, _| {
                release.lock().unwrap().take().unwrap().send(()).unwrap();
                Ok::<(), PyErr>(())
            })
            .unwrap();
            globals.set_item("release", release).unwrap();
            py.run(
                cr"import asyncio
async def run():
    first = conn.close()
    second = conn.close()
    assert not first.done()
    assert not second.done()
    first.cancel()
    try:
        await first
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError('close caller cancellation was not preserved')
    assert not second.done()
    release()
    await asyncio.wait_for(second, 5)
    assert conn.closed
    assert await conn.close() is None
asyncio.run(run())",
                Some(&globals),
                None,
            )
            .unwrap();
        });
        runtime.block_on(result).unwrap();
        assert_eq!(std::sync::Arc::strong_count(&transport), 1);
        assert!(transport.lock().unwrap().is_empty());
    }

    #[test]
    fn late_waiter_cancellation_cannot_commit_or_report_transaction_success() {
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Waker};

        use crate::async_session::SessionOperationGuard;
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction, env_change_rollback_transaction,
            tds_client_from_tokens_capturing,
        };
        use pyo3::types::PyDict;
        use tracing::{Subscriber, span::Attributes};
        use tracing_subscriber::{Layer, layer::Context as LayerContext, prelude::*};

        type Waiter = Pin<Box<dyn std::future::Future<Output = PyResult<()>> + Send>>;
        struct CancelAtPhase {
            phase: &'static str,
            waiter: Arc<Mutex<Option<Waiter>>>,
        }
        impl<S: Subscriber> Layer<S> for CancelAtPhase {
            fn on_new_span(
                &self,
                attributes: &Attributes<'_>,
                _id: &tracing::span::Id,
                _context: LayerContext<'_, S>,
            ) {
                if attributes.metadata().name() == self.phase {
                    drop(self.waiter.lock().unwrap().take().unwrap());
                }
            }
        }

        let runtime = pyo3_async_runtimes::tokio::get_runtime();
        for (phase, mode) in [
            ("close_query", CloseMode::Commit),
            ("commit_transaction", CloseMode::Commit),
            ("close_query", CloseMode::Rollback),
            ("rollback_transaction", CloseMode::Rollback),
            ("no_cancellation", CloseMode::Commit),
            ("no_cancellation", CloseMode::Rollback),
        ] {
            let (mut client, transport) = tds_client_from_tokens_capturing(vec![
                env_change_begin_transaction(7),
                col_metadata_empty(),
                done_no_more(),
                match mode {
                    CloseMode::Commit => env_change_commit_transaction(),
                    CloseMode::Rollback => env_change_rollback_transaction(),
                },
                done_no_more(),
            ]);
            runtime
                .block_on(client.execute("SELECT 1".into(), ExecuteOptions::default()))
                .unwrap();
            let initial_bytes = transport.lock().unwrap().len();
            let connection = Arc::new(LogicalConnection::new(client));
            let state = connection.state.clone();
            let future_state = state.clone();
            let (release, wait) = tokio::sync::oneshot::channel();
            let (completed, completion) = tokio::sync::oneshot::channel();
            let mut waiter: Waiter = Box::pin(state.clone().run_tracked_preflight(
                move |preflight| async move {
                    wait.await.unwrap();
                    let claim = preflight.claim_execute(1).unwrap();
                    let mut guard = SessionOperationGuard::new(future_state, claim.operation_id);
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
            runtime.block_on(completion).unwrap();
            let waiter = Arc::new(Mutex::new(Some(waiter)));
            let subscriber = tracing_subscriber::registry().with(CancelAtPhase {
                phase,
                waiter: waiter.clone(),
            });
            let wrapper = PyAsyncConnection {
                tds_client: Some(connection),
                tracing_dispatch: Some(tracing::Dispatch::new(subscriber)),
                autocommit: Arc::new(AtomicBool::new(false)),
                session_state: state.clone(),
                default_query_timeout: 0,
            };
            Python::attach(|py| {
                let globals = PyDict::new(py);
                globals
                    .set_item("conn", Py::new(py, wrapper).unwrap())
                    .unwrap();
                globals
                    .set_item("OperationalError", py.get_type::<OperationalError>())
                    .unwrap();
                globals
                    .set_item(
                        "method",
                        match mode {
                            CloseMode::Commit => "commit",
                            CloseMode::Rollback => "rollback",
                        },
                    )
                    .unwrap();
                globals
                    .set_item(
                        "expected",
                        if phase == "no_cancellation" {
                            None
                        } else if phase == "close_query" {
                            Some(match mode {
                                CloseMode::Commit => "Cannot commit a broken connection",
                                CloseMode::Rollback => "Cannot roll back a broken connection",
                            })
                        } else {
                            Some("outcome may be unknown")
                        },
                    )
                    .unwrap();
                py.run(
                    cr"import asyncio
async def run():
    if expected is None:
        assert await getattr(conn, method)() is None
    else:
        try:
            await getattr(conn, method)()
        except OperationalError as error:
            assert expected in str(error), error
        else:
            raise AssertionError('interrupted transaction reported success')
    await conn.close()
asyncio.run(run())",
                    Some(&globals),
                    None,
                )
                .unwrap();
            });
            if phase == "no_cancellation" {
                let waiting = waiter.lock().unwrap().take().unwrap();
                runtime.block_on(waiting).unwrap();
                assert!(!state.is_broken());
            } else {
                assert!(waiter.lock().unwrap().is_none());
                assert!(state.is_broken());
            }
            if phase == "close_query" {
                assert_eq!(transport.lock().unwrap().len(), initial_bytes);
            } else {
                assert!(transport.lock().unwrap().len() > initial_bytes);
            }
            assert_eq!(Arc::strong_count(&transport), 1);
        }
    }

    #[test]
    fn context_exit_after_handle_revocation_closes_without_io() {
        let (client, transport) =
            mssql_tds::test_client_support::tds_client_from_tokens_capturing(Vec::new());
        let connection = std::sync::Arc::new(LogicalConnection::new(client));
        drop(
            pyo3_async_runtimes::tokio::get_runtime()
                .block_on(connection.take_for_close())
                .unwrap(),
        );
        let state = connection.state.clone();
        let wrapper = PyAsyncConnection {
            tds_client: Some(connection),
            tracing_dispatch: None,
            autocommit: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_state: state.clone(),
            default_query_timeout: 0,
        };
        Python::attach(|py| {
            let globals = pyo3::types::PyDict::new(py);
            globals
                .set_item("conn", Py::new(py, wrapper).unwrap())
                .unwrap();
            py.run(
                cr"import asyncio
async def run():
    assert await conn.__aexit__(None, None, None) is None
    assert conn.closed
    assert await conn.close() is None
asyncio.run(run())",
                Some(&globals),
                None,
            )
            .unwrap();
        });
        assert_eq!(
            state.lifecycle(),
            crate::async_session::ConnectionLifecycle::Closed
        );
        assert_eq!(std::sync::Arc::strong_count(&transport), 1);
        assert!(transport.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn close_after_handle_revocation_is_a_noop() {
        let (client, transport) =
            mssql_tds::test_client_support::tds_client_from_tokens_capturing(Vec::new());
        let connection = std::sync::Arc::new(LogicalConnection::new(client));
        drop(connection.take_for_close().await.unwrap());

        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Rollback,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        LogicalConnection::wait_closed(connection.start_close(
            CloseMode::Commit,
            CLOSE_TIMEOUT,
            None,
        ))
        .await
        .unwrap();
        assert_eq!(std::sync::Arc::strong_count(&transport), 1);
        assert!(transport.lock().unwrap().is_empty());
        assert!(connection.take_for_close().await.is_none());
    }

    #[test]
    fn connect_transport_errors_are_independent_of_auth_mode() {
        for uses_async_auth in [false, true] {
            for error in [
                Error::ConnectionError("connection refused".into()),
                Error::TlsHandshakeError {
                    source: Box::new(io::Error::other("certificate verification failed")),
                    expected_host: "server".into(),
                },
                Error::TimeoutError(TimeoutErrorType::String("login timed out".into())),
            ] {
                let error = map_connect_error(error, uses_async_auth);
                Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
                assert!(
                    error
                        .to_string()
                        .contains("Failed to connect to SQL Server")
                );
            }
        }
    }

    #[test]
    fn connect_login_errors_preserve_diagnostics_for_all_auth_modes() {
        for uses_async_auth in [false, true] {
            let error = map_connect_error(
                Error::SqlServerError {
                    diagnostics: SqlServerDiagnostics::new(
                        vec![SqlErrorInfo {
                            message: "Login failed".into(),
                            state: 1,
                            class: 14,
                            number: 18456,
                            server_name: Some("server".into()),
                            proc_name: None,
                            line_number: None,
                            ..Default::default()
                        }],
                        Vec::new(),
                    ),
                },
                uses_async_auth,
            );
            Python::attach(|py| {
                assert!(error.is_instance_of::<DatabaseError>(py));
                assert_eq!(
                    error
                        .value(py)
                        .getattr("sql_errors")
                        .unwrap()
                        .get_item(0)
                        .unwrap()
                        .get_item("number")
                        .unwrap()
                        .extract::<i32>()
                        .unwrap(),
                    18456
                );
            });
        }
    }

    #[test]
    fn only_async_auth_connect_cancellation_raises_cancelled_error() {
        Python::attach(|py| {
            let cancelled_error = py
                .import("asyncio")
                .unwrap()
                .getattr("CancelledError")
                .unwrap();
            for uses_async_auth in [false, true] {
                let error = map_connect_error(
                    Error::OperationCancelledError("cancelled".into()),
                    uses_async_auth,
                );
                assert_eq!(error.is_instance(py, &cancelled_error), uses_async_auth);
                assert_eq!(
                    error.is_instance_of::<OperationalError>(py),
                    !uses_async_auth
                );
            }
        });
    }

    #[test]
    fn provider_connect_cancellation_logs_at_debug() {
        use std::sync::{Arc, Mutex};

        use tracing_subscriber::prelude::*;

        struct EventLevels(Arc<Mutex<Vec<tracing::Level>>>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventLevels {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _context: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.lock().unwrap().push(*event.metadata().level());
            }
        }

        let levels = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(EventLevels(levels.clone()));
        tracing::subscriber::with_default(subscriber, || {
            Python::attach(|py| {
                let cancelled_error = py
                    .import("asyncio")
                    .unwrap()
                    .getattr("CancelledError")
                    .unwrap();
                for uses_async_auth in [false, true] {
                    let error =
                        map_connect_error(Error::TokenAcquisitionCancelled, uses_async_auth);
                    assert!(error.is_instance(py, &cancelled_error));
                }
            });
        });
        assert_eq!(
            *levels.lock().unwrap(),
            vec![tracing::Level::DEBUG, tracing::Level::DEBUG]
        );
    }
}
