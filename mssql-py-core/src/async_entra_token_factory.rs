// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Loop-bound adapter for asynchronous Entra credentials.
//!
//! The provider's `get_token(scope)` returns an awaitable whose result exposes
//! a non-empty opaque string in `token`. Acquisition runs on the captured asyncio
//! loop; dropping the Rust operation schedules cancellation there, and a done
//! callback observes the outcome even after the caller has stopped waiting.
//! Successful tokens check the connect future's cancellation state on that loop
//! before publication, without waiting for its deferred done callbacks.
//! Custom providers remain caller-owned. Built-in credentials are acquired and
//! closed on the same loop for each token attempt, before the token reaches TDS.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::DateTime;
use mssql_tds::connection::client_context::{EntraIdTokenFactory, TdsAuthenticationMethod};
use mssql_tds::core::TdsResult;
use mssql_tds::error::Error;
use mssql_tds::security::SecurityError;
use pyo3::exceptions::{
    PyAttributeError, PyRuntimeError, PyTimeoutError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyInt};
use pyo3_async_runtimes::TaskLocals;
use tokio::sync::oneshot;

use crate::async_entra_credentials::{BuiltInEntraCredential, validate_public_target};
use crate::async_errors::InterfaceError;
use crate::pool::connection::ResolvedAccessToken;

const CREDENTIAL_CLOSE_TIMEOUT_SECS: f64 = 5.0;

#[derive(Clone, Copy, Eq, PartialEq)]
enum ExpiryPolicy {
    Ignore,
    #[allow(
        dead_code,
        reason = "exact-token pooling is exercised internally before dependent modes are enabled"
    )]
    Optional,
    Require,
}

enum AcquiredToken {
    Encoded(Vec<u8>),
    Resolved(ResolvedAccessToken),
}

impl AcquiredToken {
    fn into_encoded(self) -> Result<Vec<u8>, TokenAcquisitionError> {
        match self {
            Self::Encoded(bytes) => Ok(bytes),
            Self::Resolved(_) => Err(TokenAcquisitionError::InvalidToken),
        }
    }

    fn into_resolved(self) -> Result<ResolvedAccessToken, TokenAcquisitionError> {
        match self {
            Self::Resolved(token) => Ok(token),
            Self::Encoded(_) => Err(TokenAcquisitionError::InvalidToken),
        }
    }
}

type TokenResult = Result<AcquiredToken, TokenAcquisitionError>;

// Only Rust-created validation kinds may bypass pooled provider redaction.
enum TokenAcquisitionError {
    Python(PyErr),
    InvalidToken,
    EmptyToken,
    InvalidExpiryType,
    InvalidExpiryValue,
}

impl TokenAcquisitionError {
    fn into_login_error(self) -> PyErr {
        match self {
            Self::Python(error) => {
                if is_token_cancellation(&error) {
                    error
                } else {
                    PyRuntimeError::new_err("Async Entra credential provider failed")
                }
            }
            validation => validation.into(),
        }
    }
}

impl From<PyErr> for TokenAcquisitionError {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

impl From<TokenAcquisitionError> for PyErr {
    fn from(error: TokenAcquisitionError) -> Self {
        match error {
            TokenAcquisitionError::Python(error) => error,
            TokenAcquisitionError::InvalidToken => PyTypeError::new_err(
                "Async token provider must return an object with a non-empty string token",
            ),
            TokenAcquisitionError::EmptyToken => {
                PyValueError::new_err("Async token provider returned an empty token")
            }
            TokenAcquisitionError::InvalidExpiryType => {
                PyTypeError::new_err("Async token provider must return integer expires_on")
            }
            TokenAcquisitionError::InvalidExpiryValue => {
                PyValueError::new_err("Async token provider returned invalid expires_on")
            }
        }
    }
}

#[derive(Clone)]
enum TokenProvider {
    Custom(Arc<Py<PyAny>>),
    BuiltIn(Arc<BuiltInEntraCredential>),
}

#[derive(Clone)]
pub(crate) struct AsyncPythonEntraIdTokenFactory {
    provider: TokenProvider,
    locals: TaskLocals,
    dispatch: tracing::Dispatch,
    connect_cancellation: Arc<ConnectCancellationState>,
    cleanup_guard: Option<CleanupGuard>,
    cleanup_registrar: Option<CleanupRegistrar>,
}

/// Held until a token attempt's Python work, including owned-credential close, settles.
pub(crate) type CleanupGuard = Arc<dyn Send + Sync>;

/// Registers one token attempt with its owner only when a token is actually requested.
/// A registration failure, such as a closed owner, fails that token request.
pub(crate) type CleanupRegistrar = Arc<dyn Fn() -> PyResult<CleanupGuard> + Send + Sync>;

impl AsyncPythonEntraIdTokenFactory {
    pub(crate) fn new(py: Python<'_>, provider: Py<PyAny>) -> PyResult<Self> {
        let get_token = provider.bind(py).getattr("get_token").map_err(|_| {
            InterfaceError::new_err("token_provider must have a callable get_token(scope) method")
        })?;
        if !get_token.is_callable() {
            return Err(InterfaceError::new_err(
                "token_provider must have a callable get_token(scope) method",
            ));
        }
        Ok(Self {
            provider: TokenProvider::Custom(Arc::new(provider)),
            locals: pyo3_async_runtimes::tokio::get_current_locals(py)?,
            dispatch: tracing::dispatcher::get_default(Clone::clone),
            connect_cancellation: Arc::default(),
            cleanup_guard: None,
            cleanup_registrar: None,
        })
    }

    pub(crate) fn built_in(py: Python<'_>, config: BuiltInEntraCredential) -> PyResult<Self> {
        Self::built_in_shared(py, Arc::new(config))
    }

    /// Shares one configuration, including any client secret, instead of copying it.
    pub(crate) fn built_in_shared(
        py: Python<'_>,
        config: Arc<BuiltInEntraCredential>,
    ) -> PyResult<Self> {
        BuiltInEntraCredential::check_dependencies(py)?;
        Ok(Self {
            provider: TokenProvider::BuiltIn(config),
            locals: pyo3_async_runtimes::tokio::get_current_locals(py)?,
            dispatch: tracing::dispatcher::get_default(Clone::clone),
            connect_cancellation: Arc::default(),
            cleanup_guard: None,
            cleanup_registrar: None,
        })
    }

    /// Lets an owner such as a pool wait for cleanup that outlives a cancelled connect.
    pub(crate) fn with_cleanup_guard(mut self, guard: CleanupGuard) -> Self {
        self.cleanup_guard = Some(guard);
        self
    }

    /// Like `with_cleanup_guard`, but registers per token attempt instead of for
    /// this factory's whole lifetime, so an idle operation scope blocks no owner.
    pub(crate) fn with_cleanup_registrar(mut self, registrar: CleanupRegistrar) -> Self {
        self.cleanup_registrar = Some(registrar);
        self
    }

    pub(crate) fn connection_cancellation_callback(
        &self,
        py: Python<'_>,
    ) -> PyResult<Py<ConnectCancellation>> {
        Py::new(
            py,
            ConnectCancellation {
                state: self.connect_cancellation.clone(),
            },
        )
    }

    pub(crate) async fn acquire_login_token(
        &self,
        spn: &str,
        sts_url: &str,
        tenant: &str,
    ) -> PyResult<ResolvedAccessToken> {
        let scope = token_scope(spn)?;
        Python::attach(|py| {
            if !validate_public_target(py, &scope, sts_url)?.eq_ignore_ascii_case(tenant) {
                return Err(PyValueError::new_err("Entra authority tenant changed"));
            }
            Ok(())
        })?;
        self.acquire_token(spn, sts_url, ExpiryPolicy::Require)
            .await
            .and_then(AcquiredToken::into_resolved)
            .map_err(TokenAcquisitionError::into_login_error)
    }

    /// Resolves once for exact-token keying and captures expiry when the provider supplies it.
    #[allow(
        dead_code,
        reason = "exact-token pooling is exercised internally before dependent modes are enabled"
    )]
    pub(crate) async fn acquire_exact_token(
        &self,
        spn: &str,
        sts_url: &str,
    ) -> PyResult<ResolvedAccessToken> {
        self.acquire_token(spn, sts_url, ExpiryPolicy::Optional)
            .await
            .and_then(AcquiredToken::into_resolved)
            .map_err(TokenAcquisitionError::into_login_error)
    }

    async fn acquire_token(
        &self,
        spn: &str,
        sts_url: &str,
        expiry_policy: ExpiryPolicy,
    ) -> TokenResult {
        let scope = token_scope(spn)?;
        let cleanup_guard = match (&self.cleanup_guard, &self.cleanup_registrar) {
            (Some(guard), _) => Some(guard.clone()),
            (None, Some(register)) => Some(register()?),
            (None, None) => None,
        };
        let (sender, receiver) = oneshot::channel();
        let mut cancellation = Python::attach(|py| {
            let completion = Py::new(
                py,
                TokenCompletion {
                    sender: Some(sender),
                    owned_provider: None,
                    task: None,
                    dispatch: self.dispatch.clone(),
                    connect_cancellation: self.connect_cancellation.clone(),
                    expiry_policy,
                    cleanup_guard,
                },
            )?;
            let request = Py::new(
                py,
                TokenRequest {
                    provider: self.provider.clone(),
                    scope,
                    sts_url: sts_url.to_owned(),
                    completion,
                    cancelled: false,
                },
            )?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("context", self.locals.context(py))?;
            self.locals.event_loop(py).call_method(
                "call_soon_threadsafe",
                (request.bind(py).getattr("start")?,),
                Some(&kwargs),
            )?;
            Ok::<_, PyErr>(AcquisitionCancellation {
                request,
                locals: self.locals.clone(),
                dispatch: self.dispatch.clone(),
                completed: false,
            })
        })?;

        let result = receiver.await.map_err(|_| {
            PyRuntimeError::new_err("Async Entra token dispatcher ended without a result")
        })?;
        cancellation.completed = true;
        result
    }
}

#[async_trait]
impl EntraIdTokenFactory for AsyncPythonEntraIdTokenFactory {
    async fn create_token(
        &self,
        spn: String,
        sts_url: String,
        _auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        let result = self
            .acquire_token(&spn, &sts_url, ExpiryPolicy::Ignore)
            .await;
        // The caller loop can observe cancellation before Tokio drops this future.
        if self.connect_cancellation.cancelled.load(Ordering::Acquire) {
            return Err(Error::OperationCancelledError(
                "Async Entra token acquisition cancelled".into(),
            ));
        }
        result
            .and_then(AcquiredToken::into_encoded)
            .map_err(|error| token_error(error.into()))
    }
}

pub(crate) fn is_token_cancellation(error: &PyErr) -> bool {
    Python::attach(|py| {
        py.import("asyncio")
            .and_then(|module| module.getattr("CancelledError"))
            .is_ok_and(|class| error.is_instance(py, &class))
    })
}

pub(crate) fn token_error(error: PyErr) -> Error {
    if is_token_cancellation(&error) {
        Error::TokenAcquisitionCancelled
    } else {
        // Provider messages can contain credentials or tokens.
        Error::Security(SecurityError::AuthenticationDenied(
            "Async Entra token acquisition failed".into(),
        ))
    }
}

#[derive(Default)]
struct ConnectCancellationState {
    cancelled: AtomicBool,
    // A strong reference would retain the future through its own done callback.
    future: OnceLock<Py<PyAny>>,
}

impl ConnectCancellationState {
    fn before_publish(&self, py: Python<'_>, result: TokenResult) -> TokenResult {
        result.and_then(|bytes| {
            if let Some(reference) = self.future.get() {
                let future = reference.bind(py).call0()?;
                if !future.is_none() && future.call_method0("cancelled")?.is_truthy()? {
                    self.cancelled.store(true, Ordering::Release);
                }
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err(PyErr::from_value(
                    py.import("asyncio")?.getattr("CancelledError")?.call0()?,
                )
                .into());
            }
            Ok(bytes)
        })
    }
}

#[pyclass]
pub(crate) struct ConnectCancellation {
    state: Arc<ConnectCancellationState>,
}

impl ConnectCancellation {
    pub(crate) fn bind_future(&self, future: &Bound<'_, PyAny>) -> PyResult<()> {
        let reference = future
            .py()
            .import("weakref")?
            .getattr("ref")?
            .call1((future,))?;
        self.state
            .future
            .set(reference.unbind())
            .map_err(|_| PyRuntimeError::new_err("Async Entra connect future already bound"))
    }
}

#[pymethods]
impl ConnectCancellation {
    fn __call__(&self, future: &Bound<'_, PyAny>) -> PyResult<()> {
        if future.call_method0("cancelled")?.is_truthy()? {
            self.state.cancelled.store(true, Ordering::Release);
        }
        Ok(())
    }
}

fn token_scope(spn: &str) -> PyResult<String> {
    let resource = spn.trim_end_matches('/');
    if resource.is_empty()
        || resource
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(PyValueError::new_err(
            "Entra token SPN must be non-empty and contain no whitespace or control characters",
        ));
    }
    Ok(if resource.ends_with("/.default") {
        resource.to_owned()
    } else {
        format!("{resource}/.default")
    })
}

fn schedule_awaitable<'py>(awaitable: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = awaitable.py();
    let result = (|| {
        let asyncio = py.import("asyncio")?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("loop", asyncio.call_method0("get_running_loop")?)?;
        asyncio.call_method("ensure_future", (awaitable,), Some(&kwargs))
    })();
    if result.is_err() {
        let discard = (|| {
            let coroutine = py.import("types")?.getattr("CoroutineType")?;
            if awaitable.is_instance(&coroutine)? {
                awaitable.call_method0("close")?;
            }
            Ok::<_, PyErr>(())
        })();
        if discard.is_err() {
            tracing::warn!("Failed to discard an unscheduled async Entra coroutine");
        }
    }
    result
}

#[pyclass]
struct TokenRequest {
    provider: TokenProvider,
    scope: String,
    sts_url: String,
    completion: Py<TokenCompletion>,
    cancelled: bool,
}

#[pymethods]
impl TokenRequest {
    fn start(&mut self, py: Python<'_>) {
        let dispatch = self.completion.borrow(py).dispatch.clone();
        let _guard = tracing::dispatcher::set_default(&dispatch);
        if self.cancelled
            || self
                .completion
                .borrow(py)
                .sender
                .as_ref()
                .is_none_or(|sender| sender.is_closed())
        {
            self.completion.borrow_mut(py).cleanup_guard.take();
            return;
        }
        tracing::debug!(
            "Starting async Entra token acquisition (driver-owned={})",
            matches!(self.provider, TokenProvider::BuiltIn(_))
        );
        let result = (|| {
            let (provider, token_tenant) = match &self.provider {
                TokenProvider::Custom(provider) => (provider.clone_ref(py), None),
                TokenProvider::BuiltIn(config) => {
                    let (provider, token_tenant) = config.create(py, &self.scope, &self.sts_url)?;
                    self.completion.borrow_mut(py).owned_provider = Some(provider.clone_ref(py));
                    (provider, token_tenant)
                }
            };
            let token_kwargs = token_tenant
                .map(|tenant| {
                    let kwargs = PyDict::new(py);
                    kwargs.set_item("tenant_id", tenant)?;
                    Ok::<_, PyErr>(kwargs)
                })
                .transpose()?;
            let awaitable = provider.bind(py).call_method(
                "get_token",
                (&self.scope,),
                token_kwargs.as_ref(),
            )?;
            let task = schedule_awaitable(&awaitable)?;
            self.completion.borrow_mut(py).task = Some(task.clone().unbind());
            task.call_method1("add_done_callback", (self.completion.bind(py),))?;
            Ok::<_, PyErr>(())
        })();
        if let Err(error) = result {
            self.cancel(py);
            self.completion
                .borrow_mut(py)
                .complete(py, Err(error.into()));
        }
    }

    fn cancel(&mut self, py: Python<'_>) {
        let dispatch = self.completion.borrow(py).dispatch.clone();
        let _guard = tracing::dispatcher::set_default(&dispatch);
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        tracing::debug!("Cancelling async Entra token acquisition");
        if let Some(task) = self.completion.borrow(py).task.as_ref()
            && task.call_method0(py, "cancel").is_err()
        {
            tracing::warn!("Failed to cancel async Entra token acquisition task");
        }
    }
}

#[pyclass]
struct TokenCompletion {
    sender: Option<oneshot::Sender<TokenResult>>,
    owned_provider: Option<Py<PyAny>>,
    // asyncio keeps only weak references to tasks, including cancelled ones.
    task: Option<Py<PyAny>>,
    dispatch: tracing::Dispatch,
    connect_cancellation: Arc<ConnectCancellationState>,
    expiry_policy: ExpiryPolicy,
    cleanup_guard: Option<CleanupGuard>,
}

impl TokenCompletion {
    fn complete(&mut self, py: Python<'_>, result: TokenResult) {
        if let Some(provider) = self.owned_provider.take() {
            tracing::debug!("Closing driver-owned async Entra credential");
            let cleanup = (|| {
                let completion = Py::new(
                    py,
                    CredentialCloseCompletion {
                        sender: None,
                        result: None,
                        provider: None,
                        task: None,
                        timer: None,
                        dispatch: self.dispatch.clone(),
                        connect_cancellation: self.connect_cancellation.clone(),
                        cleanup_guard: None,
                    },
                )?;
                let close = provider.call_method0(py, "close")?;
                let task = schedule_awaitable(close.bind(py))?;
                task.call_method1("add_done_callback", (completion.bind(py),))?;
                completion.borrow_mut(py).task = Some(task.unbind());
                let timer = py
                    .import("asyncio")?
                    .call_method0("get_running_loop")?
                    .call_method1(
                        "call_later",
                        (
                            CREDENTIAL_CLOSE_TIMEOUT_SECS,
                            completion.bind(py).getattr("timeout")?,
                        ),
                    )?;
                completion.borrow_mut(py).timer = Some(timer.unbind());
                Ok::<_, PyErr>(completion)
            })();
            match cleanup {
                Ok(completion) => {
                    let mut completion = completion.borrow_mut(py);
                    completion.sender = self.sender.take();
                    completion.result = Some(result);
                    completion.provider = Some(provider);
                    completion.cleanup_guard = self.cleanup_guard.take();
                    return;
                }
                Err(error) => {
                    tracing::warn!("Failed to schedule driver-owned Entra credential cleanup");
                    self.send(py, result.and(Err(error.into())));
                    return;
                }
            }
        }
        self.send(py, result);
    }

    fn send(&mut self, py: Python<'_>, result: TokenResult) {
        self.cleanup_guard.take();
        if let Some(sender) = self.sender.take() {
            // A dropped receiver means the native operation was cancelled.
            let _ = sender.send(self.connect_cancellation.before_publish(py, result));
        }
    }
}

#[pymethods]
impl TokenCompletion {
    fn __call__(&mut self, task: &Bound<'_, PyAny>) {
        let dispatch = self.dispatch.clone();
        let _guard = tracing::dispatcher::set_default(&dispatch);
        self.task.take();
        // Always retrieve the outcome, even after the Rust receiver is dropped.
        let provider_result = task
            .call_method0("result")
            .map_err(TokenAcquisitionError::Python);
        let result = provider_result.and_then(|value| {
            let py = value.py();
            let token = value
                .getattr("token")
                .map_err(|error| {
                    if error.is_instance_of::<PyAttributeError>(py) {
                        TokenAcquisitionError::InvalidToken
                    } else {
                        error.into()
                    }
                })?
                .extract::<String>()
                .map_err(|_| TokenAcquisitionError::InvalidToken)?;
            if token.trim().is_empty() {
                return Err(TokenAcquisitionError::EmptyToken);
            }
            if self.expiry_policy == ExpiryPolicy::Ignore {
                return Ok(AcquiredToken::Encoded(
                    token.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                ));
            }
            let policy = self.expiry_policy;
            let expires_on = match value.getattr("expires_on") {
                Err(error)
                    if matches!(policy, ExpiryPolicy::Optional)
                        && error.is_instance_of::<PyAttributeError>(py) =>
                {
                    None
                }
                Err(error) if error.is_instance_of::<PyAttributeError>(py) => {
                    return Err(TokenAcquisitionError::InvalidExpiryType);
                }
                Err(error) => return Err(error.into()),
                // A provider may report unknown expiry as None instead of omitting it.
                Ok(expiry) if matches!(policy, ExpiryPolicy::Optional) && expiry.is_none() => None,
                Ok(expiry) => {
                    if expiry.is_instance_of::<PyBool>() || !expiry.is_instance_of::<PyInt>() {
                        return Err(TokenAcquisitionError::InvalidExpiryType);
                    }
                    let expiry = expiry
                        .extract::<i64>()
                        .map_err(|_| TokenAcquisitionError::InvalidExpiryValue)?;
                    Some(
                        DateTime::from_timestamp(expiry, 0)
                            .ok_or(TokenAcquisitionError::InvalidExpiryValue)?,
                    )
                }
            };
            ResolvedAccessToken::new(token, expires_on)
                .map(AcquiredToken::Resolved)
                .map_err(|_| TokenAcquisitionError::EmptyToken)
        });
        if result.is_err() {
            tracing::debug!("Async Entra token acquisition failed or was cancelled");
        } else {
            tracing::debug!("Async Entra token acquisition completed");
        }
        self.complete(task.py(), result);
    }
}

#[pyclass]
struct CredentialCloseCompletion {
    sender: Option<oneshot::Sender<TokenResult>>,
    result: Option<TokenResult>,
    provider: Option<Py<PyAny>>,
    task: Option<Py<PyAny>>,
    timer: Option<Py<PyAny>>,
    dispatch: tracing::Dispatch,
    connect_cancellation: Arc<ConnectCancellationState>,
    // Released only when close actually finishes, not at the publication timeout.
    cleanup_guard: Option<CleanupGuard>,
}

impl CredentialCloseCompletion {
    fn finish(&mut self, py: Python<'_>, closed: PyResult<()>) {
        if let Some(sender) = self.sender.take()
            && let Some(result) = self.result.take()
        {
            let result = result.and_then(|bytes| closed.map(|_| bytes).map_err(Into::into));
            let _ = sender.send(self.connect_cancellation.before_publish(py, result));
        }
    }
}

#[pymethods]
impl CredentialCloseCompletion {
    fn timeout(&mut self, py: Python<'_>) {
        let dispatch = self.dispatch.clone();
        let _guard = tracing::dispatcher::set_default(&dispatch);
        self.timer.take();
        tracing::warn!(
            "Timed out closing driver-owned async Entra credential; requesting cancellation"
        );
        if let Some(task) = self.task.as_ref()
            && task.call_method0(py, "cancel").is_err()
        {
            tracing::warn!("Failed to cancel driver-owned Entra credential cleanup task");
        }
        // wait_for can exceed its timeout when close suppresses cancellation.
        // Keep observing the task, but never publish its token after the deadline.
        self.finish(
            py,
            Err(PyTimeoutError::new_err(
                "Timed out closing driver-owned async Entra credential",
            )),
        );
    }

    fn __call__(&mut self, task: &Bound<'_, PyAny>) {
        let dispatch = self.dispatch.clone();
        let _guard = tracing::dispatcher::set_default(&dispatch);
        if let Some(timer) = self.timer.take()
            && timer.call_method0(task.py(), "cancel").is_err()
        {
            tracing::warn!("Failed to cancel async Entra credential cleanup timer");
        }
        self.task.take();
        let closed = task.call_method0("result").map(|_| ());
        if closed.is_err() {
            tracing::warn!("Failed to close driver-owned async Entra credential");
        } else {
            tracing::debug!("Driver-owned async Entra credential closed");
        }
        self.provider.take();
        self.finish(task.py(), closed);
        self.cleanup_guard.take();
    }
}

struct AcquisitionCancellation {
    request: Py<TokenRequest>,
    locals: TaskLocals,
    dispatch: tracing::Dispatch,
    completed: bool,
}

impl Drop for AcquisitionCancellation {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let _guard = tracing::dispatcher::set_default(&self.dispatch);
        Python::attach(|py| {
            let result = self.request.bind(py).getattr("cancel").and_then(|cancel| {
                self.locals
                    .event_loop(py)
                    .call_method1("call_soon_threadsafe", (cancel,))
            });
            if result.is_err() {
                tracing::warn!(
                    "Failed to schedule async Entra token cancellation on the originating loop"
                );
            }
        });
    }
}

/// Internal bridge exerciser; no connection or Azure SDK dependency is required.
#[pyfunction]
pub(crate) fn _invoke_async_entra_id_token_factory<'py>(
    py: Python<'py>,
    provider: Py<PyAny>,
    spn: String,
) -> PyResult<Bound<'py, PyAny>> {
    let factory = AsyncPythonEntraIdTokenFactory::new(py, provider)?;
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let token = factory
            .acquire_token(&spn, "", ExpiryPolicy::Ignore)
            .await?
            .into_encoded()?;
        Python::attach(|py| Ok(PyBytes::new(py, &token).unbind()))
    })
}
