// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use pyo3::prelude::*;
use std::sync::OnceLock;

use mssql_tds::connection::client_context::DriverVersion;

mod arrow_bulkcopy;
mod async_connection;
mod async_cursor;
mod async_description;
mod async_entra_credentials;
mod async_entra_token_factory;
mod async_errors;
mod async_execute;
mod async_fetch;
mod async_handle;
mod async_parameters;
mod async_pool;
mod async_query_recovery;
mod async_runtime;
mod async_session;
mod async_tracing;
mod async_tvp;
mod bulkcopy;
mod connection;
mod connection_key;
mod cursor;
mod json;
mod odbc_auth;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Pool contracts include authentication and configuration seams beyond the SQL-password adapter"
    )
)]
mod pool;
mod python_entra_token_factory;
mod python_logger_adapter;
mod row_writer;
mod tracing_init;
mod types;
mod utils;
mod vector;

pub use python_logger_adapter::{init_tracing_bridge, scoped_tracing_bridge};

/// Module-level driver version, set once by the host Python package.
/// Falls back to mssql-tds crate version if never set.
pub(crate) static DRIVER_VERSION: OnceLock<DriverVersion> = OnceLock::new();

/// Unparsed raw module-level driver version string for User-Agent telemetry.
pub(crate) static RAW_DRIVER_VERSION: OnceLock<String> = OnceLock::new();

/// Module-level runtime details, set once by the host Python package.
pub(crate) static RUNTIME_DETAILS: OnceLock<String> = OnceLock::new();

/// Configure this native runtime before its first connection.
#[pyfunction]
fn set_default_multi_subnet_failover(enabled: bool) -> PyResult<()> {
    mssql_tds::connection::multi_subnet_failover::set_default_multi_subnet_failover(enabled)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Returns the driver version, falling back to the mssql-tds crate version.
pub(crate) fn get_driver_version() -> DriverVersion {
    DRIVER_VERSION
        .get()
        .copied()
        .unwrap_or_else(DriverVersion::from_cargo_version)
}

/// Returns the unparsed driver version string if set.
pub(crate) fn get_raw_driver_version() -> Option<String> {
    RAW_DRIVER_VERSION.get().cloned()
}

/// Python module for Core TDS connectivity
#[pymodule(name = "mssql_py_core")]
fn mssql_py_core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Initialize tracing on module load (via MSSQL_TDS_TRACE env var)
    tracing_init::init_tracing();

    // Register the shared Tokio runtime with `pyo3-async-runtimes` before any
    // async connection can be created from Python. Idempotent via `Once`.
    async_runtime::init();

    // Statically capture the Python version once during module initialization
    let py_version = pyo3::Python::version_str();
    let _ = RUNTIME_DETAILS.set(format!("Python {}", py_version));

    // Statically capture the mssql_python driver version during module initialization
    if let Ok(ver_str) = m
        .py()
        .import("mssql_python")
        .and_then(|module| module.getattr("__version__"))
        .and_then(|v| v.extract::<String>())
    {
        let parts: Vec<&str> = ver_str.split('.').collect();
        if parts.len() >= 3 {
            // Helper to solidly extract only leading digits from parts like "3rc1" or "12dev"
            let parse_part = |s: &str| {
                let digits_only: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits_only
            };

            #[allow(clippy::collapsible_if)]
            if let (Ok(major), Ok(minor), Ok(build)) = (
                parse_part(parts[0]).parse::<u8>(),
                parse_part(parts[1]).parse::<u8>(),
                parse_part(parts[2]).parse::<u16>(),
            ) {
                let _ = DRIVER_VERSION.set(DriverVersion::new(major, minor, build));
            }
        }

        let _ = RAW_DRIVER_VERSION.set(ver_str);
    }

    m.add_class::<connection::PyCoreConnection>()?;
    m.add_function(wrap_pyfunction!(set_default_multi_subnet_failover, m)?)?;
    m.add_class::<cursor::PyCoreCursor>()?;
    m.add_class::<vector::BulkCopyVector>()?;
    m.add_class::<json::BulkCopyJson>()?;
    m.add_class::<json::JsonSnapshot>()?;
    m.add("_ASYNC_JSON_SNAPSHOT_VERSION", 1)?;
    m.add_class::<async_connection::PyAsyncConnection>()?;
    m.add_class::<async_pool::PyAsyncPool>()?;
    m.add("_ASYNC_POOL_AUTH_VERSION", 2)?;
    // Independent of the auth version so stacked consumers can detect pooled
    // caller-owned token providers without relying on a signature change.
    m.add("_ASYNC_POOL_TOKEN_PROVIDER_VERSION", 1)?;
    // Pooled raw access tokens supplied as the plain `access_token` context string.
    m.add("_ASYNC_POOL_RAW_TOKEN_VERSION", 1)?;
    // Pooled ActiveDirectoryDefault keyed by its exact token, with entra_tenant.
    m.add("_ASYNC_POOL_DEFAULT_VERSION", 1)?;
    // Pooled connections accept nonzero ConnectRetryCount and recover transparently.
    m.add("_ASYNC_POOL_RECOVERY_VERSION", 1)?;
    m.add_class::<async_cursor::PyAsyncCursor>()?;
    m.add_class::<async_parameters::PyTableValuedParameter>()?;
    m.add_class::<async_tvp::PyStreamingTableValuedParameter>()?;
    m.add("_ASYNC_STREAMING_TVP_VERSION", 1)?;
    m.add("_ASYNC_JSON_RESULT_VERSION", 1)?;
    async_errors::add_exceptions(m)?;
    // SQL Server-specific TDS type tokens accepted by setinputsizes().
    m.add("SQL_MONEY", 60)?;
    m.add("SQL_SMALLMONEY", 122)?;
    m.add("SQL_XML", 241)?;
    m.add("SQL_JSON", 244)?;
    m.add("SQL_VECTOR", 245)?;
    m.add("apilevel", "2.0")?;
    m.add("threadsafety", 1)?;
    // DB-API allows one declared style; named pyformat markers are an extension.
    m.add("paramstyle", "qmark")?;

    // Test-only hook to drive PythonEntraIdTokenFactory::create_token from
    // Python tests. Underscore-prefixed to mark as internal/test-only.
    m.add_function(wrap_pyfunction!(
        python_entra_token_factory::invoke_entra_id_token_factory,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        async_entra_token_factory::_invoke_async_entra_id_token_factory,
        m
    )?)?;
    #[cfg(debug_assertions)]
    {
        m.add_class::<pool::auth::RecoveryAuthHarness>()?;
        m.add_function(wrap_pyfunction!(
            async_execute::_arm_execute_publication_pause,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            async_execute::_release_execute_publication_pause,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            async_fetch::_arm_fetch_publication_pause,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            async_fetch::_release_fetch_publication_pause,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            async_fetch::_arm_fetch_materialized_pause,
            m
        )?)?;
        m.add_function(wrap_pyfunction!(
            async_fetch::_release_fetch_materialized_pause,
            m
        )?)?;
    }
    Ok(())
}
