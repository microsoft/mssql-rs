// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! DB-API exception mapping for asynchronous TDS operations.

use mssql_tds::error::{Error as TdsError, SqlErrorInfo, SqlInfoMessage, SqlServerDiagnostics};
use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::async_entra_token_factory::is_token_cancellation;
use crate::async_session::ClaimError;
use crate::pool::error::{OpenError, PoolError};

create_exception!(mssql_py_core, Error, PyException);
create_exception!(mssql_py_core, Warning, PyException);
create_exception!(mssql_py_core, InterfaceError, Error);
create_exception!(mssql_py_core, DatabaseError, Error);
create_exception!(mssql_py_core, DataError, DatabaseError);
create_exception!(mssql_py_core, OperationalError, DatabaseError);
create_exception!(mssql_py_core, IntegrityError, DatabaseError);
create_exception!(mssql_py_core, InternalError, DatabaseError);
create_exception!(mssql_py_core, ProgrammingError, DatabaseError);
create_exception!(mssql_py_core, NotSupportedError, DatabaseError);

pub(crate) fn map_connection_claim(error: ClaimError, busy_message: &str) -> PyErr {
    match error {
        ClaimError::Closing => InterfaceError::new_err("Connection is closing"),
        ClaimError::Closed => InterfaceError::new_err("Connection is closed"),
        ClaimError::Broken => InterfaceError::new_err("Connection is broken"),
        ClaimError::Busy => InterfaceError::new_err(busy_message.to_owned()),
        ClaimError::NoResultSet => ProgrammingError::new_err("No active result set"),
        // Mapped like the same check failing after work, not as a broken claim.
        ClaimError::CredentialRefused => map_tds_error(
            "Async pool operation failed",
            crate::async_handle::pooled_credential_failure(),
            Vec::new(),
        ),
    }
}

pub(crate) fn map_pool_error(error: PoolError) -> PyErr {
    let message = error.to_string();
    let reason = match &error {
        PoolError::WaitQueueFull => "WaitQueueFull",
        PoolError::Closed => "Closed",
        PoolError::AcquireTimeout { .. } => "AcquireTimeout",
        PoolError::TokenExpired => "TokenExpired",
        PoolError::CleanupTimeout => "CleanupTimeout",
        PoolError::ShutdownTimeout => "ShutdownTimeout",
        _ => "PoolError",
    };
    let mapped = match error {
        PoolError::InvalidConfig { .. } | PoolError::InvalidRequest { .. } | PoolError::Closed => {
            InterfaceError::new_err(message)
        }
        PoolError::Cancelled => Python::attach(|py| {
            py.import("asyncio")?
                .getattr("CancelledError")?
                .call0()
                .map(PyErr::from_value)
        })
        .unwrap_or_else(|error| error),
        PoolError::Open(OpenError::Tds(error))
        | PoolError::Initialize(error)
        | PoolError::Cleanup(error) => {
            map_tds_error("Async pool operation failed", *error, Vec::new())
        }
        PoolError::Internal { .. } | PoolError::InvalidSession => InternalError::new_err(message),
        PoolError::Open(OpenError::Provider(source)) => match source.downcast::<PyErr>() {
            Ok(cause) => Python::attach(|py| {
                if is_token_cancellation(&cause) {
                    return *cause;
                }
                // Login adapters replace provider exceptions with controlled causes.
                let mapped = OperationalError::new_err(message);
                mapped.set_cause(py, Some(*cause));
                mapped
            }),
            Err(_) => OperationalError::new_err(message),
        },
        _ => OperationalError::new_err(message),
    };
    Python::attach(|py| mapped.value(py).setattr("pool_reason", reason))
        .unwrap_or_else(|error| tracing::warn!(%error, "Could not attach pool error reason"));
    mapped
}

pub(crate) fn finish_cleanup(
    result: PyResult<()>,
    block_error: Option<Py<PyAny>>,
    diagnostic: &'static str,
) -> PyResult<()> {
    let Some(block_error) = block_error else {
        return result;
    };
    if result.is_err() {
        tracing::warn!("{diagnostic}");
        Python::attach(|py| {
            let error = block_error.bind(py);
            if error.hasattr("add_note")? {
                error.call_method1("add_note", (diagnostic,))?;
            }
            Ok::<(), PyErr>(())
        })
        .unwrap_or_else(|_| tracing::warn!("Could not annotate block exception"));
    }
    Ok(())
}

pub(crate) fn add_exceptions(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add("Error", py.get_type::<Error>())?;
    module.add("Warning", py.get_type::<Warning>())?;
    module.add("InterfaceError", py.get_type::<InterfaceError>())?;
    module.add("DatabaseError", py.get_type::<DatabaseError>())?;
    module.add("DataError", py.get_type::<DataError>())?;
    module.add("OperationalError", py.get_type::<OperationalError>())?;
    module.add("IntegrityError", py.get_type::<IntegrityError>())?;
    module.add("InternalError", py.get_type::<InternalError>())?;
    module.add("ProgrammingError", py.get_type::<ProgrammingError>())?;
    module.add("NotSupportedError", py.get_type::<NotSupportedError>())?;
    Ok(())
}

pub(crate) fn map_tds_error(
    context: &str,
    error: TdsError,
    statement_info_messages: Vec<SqlInfoMessage>,
) -> PyErr {
    let message = format!("{context}: {error}");
    match error {
        TdsError::TokenAcquisitionCancelled => Python::attach(|py| {
            py.import("asyncio")?
                .getattr("CancelledError")?
                .call0()
                .map(PyErr::from_value)
        })
        .unwrap_or_else(|error| error),
        TdsError::SqlServerError { mut diagnostics } => {
            diagnostics.info_messages.extend(statement_info_messages);
            database_error_with_diagnostics(message, diagnostics)
        }
        TdsError::UsageError(_) | TdsError::VectorVersionUnsupported { .. } => {
            ProgrammingError::new_err(message)
        }
        TdsError::TypeConversionError(_)
        | TdsError::EncodedValueTooLong { .. }
        | TdsError::UnsupportedEncoding { .. }
        | TdsError::ColumnEncryptionError(_) => DataError::new_err(message),
        TdsError::TvpCellSerialization { source, .. } => match *source {
            TdsError::UsageError(_) | TdsError::VectorVersionUnsupported { .. } => {
                ProgrammingError::new_err(message)
            }
            TdsError::TypeConversionError(_)
            | TdsError::EncodedValueTooLong { .. }
            | TdsError::UnsupportedEncoding { .. }
            | TdsError::ColumnEncryptionError(_) => DataError::new_err(message),
            TdsError::UnimplementedFeature { .. } => NotSupportedError::new_err(message),
            _ => OperationalError::new_err(message),
        },
        TdsError::UnimplementedFeature { .. } => NotSupportedError::new_err(message),
        TdsError::ProtocolError(_)
        | TdsError::ImplementationError(_)
        | TdsError::ConnectionResetNotAcknowledged => InternalError::new_err(message),
        TdsError::Io(_)
        | TdsError::Redirection { .. }
        | TdsError::ConnectionError(_)
        | TdsError::TlsError(_)
        | TdsError::TlsHandshakeError { .. }
        | TdsError::TimeoutError(_)
        | TdsError::OperationCancelledError(_)
        | TdsError::ConnectionClosed(_)
        | TdsError::CertificateNotFound { .. }
        | TdsError::InvalidCertificateFormat { .. }
        | TdsError::CertificateExpired
        | TdsError::CertificateMismatch
        | TdsError::CertificateFileIoError { .. }
        | TdsError::NoServerCertificate
        | TdsError::BulkCopyError(_)
        | TdsError::Security(_)
        | TdsError::SessionRecoveryFailed { .. }
        | TdsError::SessionNotRecoverable(_)
        | TdsError::ReconnectionValidationFailed { .. }
        | TdsError::SessionRecoveryDisabled => OperationalError::new_err(message),
    }
}

fn database_error_with_diagnostics(message: String, diagnostics: SqlServerDiagnostics) -> PyErr {
    let error = DatabaseError::new_err(message);
    Python::attach(|py| {
        let value = error.value(py);
        let errors = diagnostics
            .errors
            .iter()
            .map(|item| sql_error_dict(py, item))
            .collect::<PyResult<Vec<_>>>()?;
        let info_messages = diagnostics
            .info_messages
            .iter()
            .map(|item| sql_info_dict(py, item))
            .collect::<PyResult<Vec<_>>>()?;
        value.setattr("sql_errors", PyList::new(py, errors)?)?;
        value.setattr("info_messages", PyList::new(py, info_messages)?)?;
        Ok::<(), PyErr>(())
    })
    .unwrap_or_else(|attribute_error| {
        tracing::warn!(
            "Failed to attach SQL Server diagnostics to Python exception: {attribute_error}"
        );
    });
    error
}

fn sql_error_dict<'py>(py: Python<'py>, item: &SqlErrorInfo) -> PyResult<Bound<'py, PyDict>> {
    diagnostic_dict(
        py,
        &item.message,
        item.state,
        item.class,
        item.number,
        item.server_name.as_deref(),
        item.proc_name.as_deref(),
        item.line_number,
    )
}

fn sql_info_dict<'py>(py: Python<'py>, item: &SqlInfoMessage) -> PyResult<Bound<'py, PyDict>> {
    diagnostic_dict(
        py,
        &item.message,
        item.state,
        item.class,
        item.number,
        item.server_name.as_deref(),
        item.proc_name.as_deref(),
        item.line_number,
    )
}

#[allow(clippy::too_many_arguments)]
fn diagnostic_dict<'py>(
    py: Python<'py>,
    message: &str,
    state: u8,
    class: i32,
    number: u32,
    server_name: Option<&str>,
    proc_name: Option<&str>,
    line_number: Option<i32>,
) -> PyResult<Bound<'py, PyDict>> {
    let diagnostic = PyDict::new(py);
    diagnostic.set_item("message", message)?;
    diagnostic.set_item("state", state)?;
    diagnostic.set_item("class", class)?;
    diagnostic.set_item("number", number)?;
    diagnostic.set_item("server_name", server_name)?;
    diagnostic.set_item("proc_name", proc_name)?;
    diagnostic.set_item("line_number", line_number)?;
    Ok(diagnostic)
}

#[cfg(test)]
mod tests {
    use mssql_tds::error::{Error as TdsError, SqlErrorInfo, SqlInfoMessage, SqlServerDiagnostics};
    use pyo3::types::PyAnyMethods;
    use pyo3::{Py, PyAny, Python};

    use crate::pool::error::{OpenError, PoolError};

    use super::{
        DataError, DatabaseError, InternalError, NotSupportedError, OperationalError,
        ProgrammingError, map_pool_error, map_tds_error,
    };

    #[test]
    fn maps_timeout_to_operational_error() {
        let error = map_tds_error(
            "PyAsyncCursor.fetchone failed while reading rows",
            TdsError::TimeoutError(mssql_tds::error::TimeoutErrorType::String(
                "deadline exceeded".to_string(),
            )),
            Vec::new(),
        );

        Python::attach(|py| assert!(error.is_instance_of::<OperationalError>(py)));
        assert!(error.to_string().contains("deadline exceeded"));
    }

    #[test]
    fn provider_cancellation_does_not_change_explicit_cancellation_mapping() {
        Python::attach(|py| {
            let cancelled = py
                .import("asyncio")
                .unwrap()
                .getattr("CancelledError")
                .unwrap();
            let provider = map_tds_error(
                "query failed",
                TdsError::TokenAcquisitionCancelled,
                Vec::new(),
            );
            assert!(provider.is_instance(py, &cancelled));
            let explicit = map_tds_error(
                "query failed",
                TdsError::OperationCancelledError(TdsError::TokenAcquisitionCancelled.to_string()),
                Vec::new(),
            );
            assert!(explicit.is_instance_of::<OperationalError>(py));
            assert!(!explicit.is_instance(py, &cancelled));
        });
    }

    #[test]
    fn native_provider_failure_maps_to_redacted_operational_error() {
        let error = map_pool_error(PoolError::Open(OpenError::Provider(Box::new(
            std::io::Error::other("private-native-provider-diagnostic"),
        ))));
        Python::attach(|py| {
            assert!(error.is_instance_of::<OperationalError>(py));
            assert_eq!(
                error
                    .value(py)
                    .getattr("pool_reason")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "PoolError"
            );
            assert!(error.cause(py).is_none());
            let rendered = py
                .import("traceback")
                .unwrap()
                .call_method1("format_exception", (error.value(py),))
                .unwrap()
                .extract::<Vec<String>>()
                .unwrap()
                .concat();
            assert!(!rendered.contains("private-native-provider-diagnostic"));
        });
    }

    #[test]
    fn token_expiry_keeps_its_operational_pool_classification() {
        let error = map_pool_error(PoolError::TokenExpired);
        Python::attach(|py| {
            assert!(error.is_instance_of::<OperationalError>(py));
            assert_eq!(
                error
                    .value(py)
                    .getattr("pool_reason")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "TokenExpired"
            );
        });
    }

    #[test]
    fn maps_client_error_categories() {
        Python::attach(|py| {
            let usage = map_tds_error(
                "operation failed",
                TdsError::UsageError("usage".into()),
                Vec::new(),
            );
            assert!(usage.is_instance_of::<ProgrammingError>(py));

            let vector = map_tds_error(
                "operation failed",
                TdsError::VectorVersionUnsupported {
                    version: 1,
                    operation: mssql_tds::error::VectorOperation::Parameters,
                },
                Vec::new(),
            );
            assert!(vector.is_instance_of::<ProgrammingError>(py));

            let conversion = map_tds_error(
                "operation failed",
                TdsError::TypeConversionError("conversion".into()),
                Vec::new(),
            );
            assert!(conversion.is_instance_of::<DataError>(py));

            let encoded_overflow = map_tds_error(
                "operation failed",
                TdsError::EncodedValueTooLong {
                    actual: 2,
                    maximum: 1,
                },
                Vec::new(),
            );
            assert!(encoded_overflow.is_instance_of::<DataError>(py));

            let unsupported = map_tds_error(
                "operation failed",
                TdsError::UnimplementedFeature {
                    feature: "feature".into(),
                    context: "context".into(),
                },
                Vec::new(),
            );
            assert!(unsupported.is_instance_of::<NotSupportedError>(py));

            let protocol = map_tds_error(
                "operation failed",
                TdsError::ProtocolError("protocol".into()),
                Vec::new(),
            );
            assert!(protocol.is_instance_of::<InternalError>(py));

            for error in [
                TdsError::ConnectionClosed("closed".into()),
                TdsError::ReconnectionValidationFailed {
                    kind: mssql_tds::error::ReconnectionValidationKind::ServerMajorVersion,
                    message: "server major version changed".into(),
                },
                TdsError::SessionRecoveryDisabled,
            ] {
                let connection = map_tds_error("operation failed", error, Vec::new());
                assert!(connection.is_instance_of::<OperationalError>(py));
            }
        });
    }

    #[test]
    fn preserves_sql_server_diagnostics() {
        let diagnostics = SqlServerDiagnostics::new(
            vec![SqlErrorInfo {
                message: "test failure".to_string(),
                state: 2,
                class: 16,
                number: 50_001,
                server_name: Some("server".to_string()),
                proc_name: Some("procedure".to_string()),
                line_number: Some(7),
                ..Default::default()
            }],
            vec![SqlInfoMessage {
                message: "existing info".to_string(),
                state: 1,
                class: 0,
                number: 0,
                server_name: Some("server".to_string()),
                proc_name: None,
                line_number: Some(5),
                ..Default::default()
            }],
        );
        let error = map_tds_error(
            "PyAsyncCursor.nextset failed while advancing results",
            TdsError::SqlServerError { diagnostics },
            vec![SqlInfoMessage {
                message: "statement info".to_string(),
                state: 1,
                class: 10,
                number: 50_000,
                server_name: Some("server".to_string()),
                proc_name: Some("procedure".to_string()),
                line_number: Some(6),
                ..Default::default()
            }],
        );

        Python::attach(|py| {
            assert!(error.is_instance_of::<DatabaseError>(py));
            let errors = error
                .value(py)
                .getattr("sql_errors")
                .unwrap()
                .extract::<Vec<Py<PyAny>>>()
                .unwrap();
            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0]
                    .bind(py)
                    .get_item("number")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                50_001
            );
            let info_messages = error
                .value(py)
                .getattr("info_messages")
                .unwrap()
                .extract::<Vec<Py<PyAny>>>()
                .unwrap();
            assert_eq!(info_messages.len(), 2);
            assert_eq!(
                info_messages[0]
                    .bind(py)
                    .get_item("message")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "existing info"
            );
            assert_eq!(
                info_messages[1]
                    .bind(py)
                    .get_item("message")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "statement info"
            );
            assert_eq!(
                info_messages[1]
                    .bind(py)
                    .get_item("number")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                50_000
            );
        });
    }
}
