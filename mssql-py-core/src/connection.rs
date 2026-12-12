// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::sync::{Mutex as StdMutex, Weak};
use std::{path::PathBuf, sync::Arc};
use tokio::runtime::Runtime;
use tokio::sync::Mutex;

use crate::odbc_auth::odbc_authentication_transformer::transform_auth;
use crate::odbc_auth::odbc_authentication_validator::validate_auth;
use crate::python_logger_adapter::scoped_tracing_bridge;
use mssql_tds::{
    connection::client_context::{ClientContext, IPAddressPreference},
    connection::tds_client::{TdsClient, TdsRequest},
    connection_provider::tds_connection_provider::TdsConnectionProvider,
    core::{EncryptionOptions, EncryptionSetting, TdsResult},
    message::login_options::ApplicationIntent,
};

const DEFAULT_LIBRARY_NAME: &str = "MS-PYTHON";

/// Python Connection class for Core TDS backend
#[pyclass]
pub struct PyCoreConnection {
    runtime: Option<Runtime>,
    tds_client: Option<Arc<Mutex<TdsClient>>>,
    mars_enabled: bool,
    is_closed: bool,
    /// The requests of this connection's MARS cursors, drained before COMMIT
    /// and ROLLBACK.
    mars_requests: StdMutex<Vec<Weak<Mutex<TdsRequest>>>>,
}

#[pymethods]
impl PyCoreConnection {
    #[new]
    #[pyo3(signature = (client_context_dict, python_logger=None))]
    fn new(
        py: Python<'_>,
        client_context_dict: &Bound<'_, PyDict>,
        python_logger: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        // Set up tracing bridge if logger provided
        let _guard = python_logger
            .map(|logger| scoped_tracing_bridge(Arc::new(logger.clone().unbind()), file!()));

        tracing::info!("Creating new PyCoreConnection");
        let runtime = Runtime::new().map_err(|e| {
            tracing::error!("Failed to create Tokio runtime: {}", e);
            PyRuntimeError::new_err(format!("Failed to create runtime: {e}"))
        })?;

        // Convert PyDict to ClientContext
        tracing::debug!("Converting Python dict to ClientContext");
        let client_context = Self::dict_to_client_context(client_context_dict)?;

        // Log encryption/TLS details for diagnosing handshake failures
        tracing::info!(
            "Encryption options: mode={:?}, trust_server_certificate={}, host_name_in_cert={:?}, server_certificate={:?}",
            client_context.encryption_options.mode,
            client_context.encryption_options.trust_server_certificate,
            client_context.encryption_options.host_name_in_cert,
            client_context.encryption_options.server_certificate,
        );

        // Connect using TdsConnectionProvider
        tracing::info!(
            "Attempting connection to datasource: {}",
            client_context.data_source
        );
        let datasource = client_context.data_source.clone();
        let provider = TdsConnectionProvider {};
        let tds_client = py.detach(|| {
            runtime.block_on(async {
                provider
                    .create_client(client_context, &datasource, None)
                    .await
            })
        });

        match tds_client {
            Ok(client) => {
                let mars_enabled = client.is_mars_enabled();
                tracing::info!("Successfully connected to SQL Server (mars={mars_enabled})");
                Ok(PyCoreConnection {
                    runtime: Some(runtime),
                    tds_client: Some(Arc::new(Mutex::new(client))),
                    mars_enabled,
                    is_closed: false,
                    mars_requests: StdMutex::default(),
                })
            }
            Err(e) => {
                tracing::error!("Failed to connect to SQL Server: {}", e);
                Err(PyRuntimeError::new_err(format!(
                    "Failed to connect to SQL Server: {e}"
                )))
            }
        }
    }

    fn close(&mut self) -> PyResult<()> {
        if !self.is_closed {
            // Send TDS close to the server and shut down the TCP connection
            if let Some(client) = self.tds_client.take() {
                self.runtime().block_on(async {
                    let mut guard = client.lock().await;
                    if let Err(e) = guard.close_connection().await {
                        tracing::warn!("Error closing connection: {}", e);
                    }
                });
            }
            self.mars_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.is_closed = true;
        }
        Ok(())
    }

    fn cursor(&self, py: Python<'_>) -> PyResult<crate::cursor::PyCoreCursor> {
        if self.is_closed {
            return Err(PyRuntimeError::new_err("Connection is closed"));
        }

        if let Some(client) = &self.tds_client {
            // Pass runtime handle to cursor so it can use the same runtime
            let handle = self.runtime().handle().clone();
            if self.mars_enabled {
                let client_clone = client.clone();
                let req = py
                    .detach(|| {
                        handle.block_on(async { client_clone.lock().await.create_request() })
                    })
                    .map_err(|e| {
                        PyRuntimeError::new_err(format!("Failed to create MARS cursor: {e}"))
                    })?;
                let cursor = crate::cursor::PyCoreCursor::new_mars(client.clone(), req, handle);
                if let Some(request) = cursor.mars_request() {
                    let mut requests = self.mars_requests.lock().unwrap_or_else(|e| e.into_inner());
                    requests.retain(|existing| existing.strong_count() > 0);
                    requests.push(Arc::downgrade(request));
                }
                return Ok(cursor);
            }
            Ok(crate::cursor::PyCoreCursor::new(client.clone(), handle))
        } else {
            Err(PyRuntimeError::new_err("No active connection"))
        }
    }

    #[getter]
    fn mars_enabled(&self) -> bool {
        self.mars_enabled
    }

    fn commit(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.is_closed {
            return Err(PyRuntimeError::new_err("Connection is closed"));
        }

        if let Some(client) = self.tds_client.clone() {
            let handle = self.runtime().handle().clone();
            let is_mars = self.mars_enabled;
            let cursors = self.live_mars_requests();
            py.detach(|| {
                handle.block_on(async {
                    let mut guard = client.lock().await;
                    if is_mars {
                        if guard.has_active_transaction() {
                            drain_mars_requests(&cursors).await?;
                            guard.commit_transaction_shared(None, ()).await?;
                        }
                    } else {
                        guard.close_query().await?;
                        if guard.has_active_transaction() {
                            guard.commit_transaction(None, None).await?;
                        }
                    }
                    TdsResult::Ok(())
                })
            })
            .map_err(|e| PyRuntimeError::new_err(format!("Failed to commit transaction: {e}")))?;
        }
        Ok(())
    }

    fn rollback(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.is_closed {
            return Err(PyRuntimeError::new_err("Connection is closed"));
        }

        if let Some(client) = self.tds_client.clone() {
            let handle = self.runtime().handle().clone();
            let is_mars = self.mars_enabled;
            let cursors = self.live_mars_requests();
            py.detach(|| {
                handle.block_on(async {
                    let mut guard = client.lock().await;
                    if is_mars {
                        if guard.has_active_transaction() {
                            drain_mars_requests(&cursors).await?;
                            guard.rollback_transaction_shared(None, ()).await?;
                        }
                    } else {
                        guard.close_query().await?;
                        if guard.has_active_transaction() {
                            guard.rollback_transaction(None, None).await?;
                        }
                    }
                    TdsResult::Ok(())
                })
            })
            .map_err(|e| {
                PyRuntimeError::new_err(format!("Failed to roll back transaction: {e}"))
            })?;
        }
        Ok(())
    }

    fn is_connected(&self) -> PyResult<bool> {
        Ok(!self.is_closed && self.tds_client.is_some())
    }

    fn __repr__(&self) -> String {
        if self.is_closed {
            "DdbcConnection(closed)".to_string()
        } else {
            "DdbcConnection(connected)".to_string()
        }
    }
}

/// SQL Server refuses COMMIT and ROLLBACK while a request of the transaction
/// has unread results (error 3981), so a transaction ends only after every
/// cursor's request is drained, as on the async connection.
async fn drain_mars_requests(requests: &[Arc<Mutex<TdsRequest>>]) -> TdsResult<()> {
    for request in requests {
        request.lock().await.close_query().await?;
    }
    Ok(())
}

impl Drop for PyCoreConnection {
    fn drop(&mut self) {
        // Python GC can finalize a previous connection from a bulk producer's
        // callback, while another Tokio runtime is entered on this thread.
        if let Some(runtime) = self.runtime.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            runtime.shutdown_background();
        }
    }
}

impl PyCoreConnection {
    fn runtime(&self) -> &Runtime {
        self.runtime
            .as_ref()
            .expect("runtime is present until drop")
    }

    fn live_mars_requests(&self) -> Vec<Arc<Mutex<TdsRequest>>> {
        let mut requests = self.mars_requests.lock().unwrap_or_else(|e| e.into_inner());
        requests.retain(|request| request.strong_count() > 0);
        requests.iter().filter_map(Weak::upgrade).collect()
    }

    /// Convert Python dict (ClientContext fields) to Rust ClientContext
    pub(crate) fn dict_to_client_context(dict: &Bound<'_, PyDict>) -> PyResult<ClientContext> {
        tracing::debug!("Extracting connection parameters from Python dict");
        // Extract required fields with defaults
        let server = dict
            .get_item("server")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "localhost".to_string());

        tracing::debug!("Server: {}", server);
        // Keep the server string as datasource for create_client
        let datasource = server.clone();

        let user_name = dict
            .get_item("user_name")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_default();

        let password = dict
            .get_item("password")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_default();

        let database = dict
            .get_item("database")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_default();

        let application_name = dict
            .get_item("application_name")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "mssql-python".to_string());

        let connect_timeout = dict
            .get_item("connect_timeout")?
            .and_then(|v| v.extract::<u32>().ok())
            .unwrap_or(15);

        // Extract packet_size and validate it's within acceptable range
        let packet_size = dict
            .get_item("packet_size")?
            .and_then(|v| {
                // Accept both i32 (from Python int) and i64, then validate and convert to u16
                v.extract::<i64>()
                    .ok()
                    .or_else(|| v.extract::<i32>().ok().map(|x| x as i64))
                    .and_then(|size| {
                        if (512..=32768).contains(&size) {
                            Some(size as u16)
                        } else {
                            None
                        }
                    })
            })
            .unwrap_or(4096);

        let mars_enabled = dict
            .get_item("mars_enabled")?
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(false);

        let multi_subnet_failover = Self::extract_optional_bool(
            dict.get_item("multi_subnet_failover")?
                .filter(|value| !value.is_none()),
            "MultiSubnetFailover",
            "Yes",
            "No",
        )?;
        if Self::extract_optional_bool(
            dict.get_item("transparent_network_ip_resolution")?,
            "TransparentNetworkIPResolution",
            "Enabled",
            "Disabled",
        )? == Some(true)
        {
            return Err(PyRuntimeError::new_err(
                "TransparentNetworkIPResolution is not supported; use MultiSubnetFailover instead",
            ));
        }

        let trust_server_certificate =
            Self::extract_yes_no_bool(dict, "trust_server_certificate", "TrustServerCertificate")?;

        // Extract server_spn for Kerberos authentication
        let server_spn = dict
            .get_item("server_spn")?
            .and_then(|v| v.extract::<String>().ok());

        // HostnameInCertificate - used to specify the expected hostname in the server certificate
        // when it differs from the server name in the connection string
        let host_name_in_cert = dict
            .get_item("host_name_in_certificate")?
            .and_then(|v| v.extract::<String>().ok());

        // Parse encryption setting (case-insensitive)
        // Default matches ODBC Driver 18 secure-by-default: Encrypt=Yes (Mandatory)
        let encryption_str = dict
            .get_item("encryption")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "Mandatory".to_string());

        let encryption_mode = match encryption_str.to_ascii_lowercase().as_str() {
            "yes" | "true" | "mandatory" | "required" => EncryptionSetting::Required,
            "no" | "false" | "optional" | "disabled" => EncryptionSetting::PreferOff,
            "strict" => EncryptionSetting::Strict,
            other => {
                return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                    "Invalid Encrypt value '{}'. Expected: Yes, No, True, False, Optional, Mandatory, Strict",
                    other
                )));
            }
        };

        // ServerCertificate - path to the server certificate file for validation
        let server_certificate = dict
            .get_item("server_certificate")?
            .and_then(|v| v.extract::<PathBuf>().ok());

        let encryption_options = EncryptionOptions {
            mode: encryption_mode,
            trust_server_certificate,
            host_name_in_cert,
            server_certificate,
        };

        // Parse application intent (case-insensitive)
        let application_intent_str = dict
            .get_item("application_intent")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "ReadWrite".to_string());

        let application_intent = match application_intent_str.to_ascii_lowercase().as_str() {
            "readonly" => ApplicationIntent::ReadOnly,
            "readwrite" => ApplicationIntent::ReadWrite,
            other => {
                return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                    "Invalid ApplicationIntent value '{}'. Expected: ReadOnly, ReadWrite",
                    other
                )));
            }
        };

        let workstation_id = dict
            .get_item("workstation_id")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| {
                hostname::get()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            });

        let language = dict
            .get_item("language")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "us_english".to_string());

        // Connection retry settings
        // Defaults: 1 retry attempt, 10 seconds between retries per SQL Server defaults
        let connect_retry_count = dict
            .get_item("connect_retry_count")?
            .and_then(|v| v.extract::<u32>().ok())
            .unwrap_or(1);

        let connect_retry_interval = dict
            .get_item("connect_retry_interval")?
            .and_then(|v| v.extract::<u32>().ok())
            .unwrap_or(10);

        // IpAddressPreference - controls IPv4 vs IPv6 preference for DNS resolution
        // Values: "IPv4First", "IPv6First", "UsePlatformDefault" (default)
        // Case-insensitive comparison
        let ipaddress_preference_str = dict
            .get_item("ip_address_preference")?
            .and_then(|v| v.extract::<String>().ok())
            .unwrap_or_else(|| "UsePlatformDefault".to_string());

        let ipaddress_preference = match ipaddress_preference_str.to_ascii_lowercase().as_str() {
            "ipv4first" => IPAddressPreference::IPv4First,
            "ipv6first" => IPAddressPreference::IPv6First,
            "useplatformdefault" => IPAddressPreference::UsePlatformDefault,
            other => {
                return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                    "Invalid IPAddressPreference value '{}'. Expected: IPv4First, IPv6First, UsePlatformDefault",
                    other
                )));
            }
        };

        // TCP Keep-alive settings (milliseconds)
        // Defaults: 30000ms (30s) for keep_alive, 1000ms (1s) for interval per SQL Server defaults
        // Named to match ODBC Driver's "KeepAlive" and "KeepAliveInterval" parameters
        let keep_alive_in_ms = dict
            .get_item("keep_alive")?
            .and_then(|v| v.extract::<u32>().ok())
            .unwrap_or(30_000);

        let keep_alive_interval_in_ms = dict
            .get_item("keep_alive_interval")?
            .and_then(|v| v.extract::<u32>().ok())
            .unwrap_or(1_000);

        // Extract raw JWT access token (if provided by Python at bulk copy time).
        // This is a fresh token acquired by mssql-python's Azure Identity SDK,
        // NOT the ODBC struct format — just the plain JWT string.
        let access_token: Option<String> = dict
            .get_item("access_token")?
            .and_then(|v| v.extract::<String>().ok());

        // Authentication keyword (e.g., "ActiveDirectoryPassword", "SqlPassword")
        let authentication: Option<String> = dict
            .get_item("authentication")?
            .and_then(|v| v.extract::<String>().ok());

        // Trusted_Connection (Integrated Security / SSPI)
        // ODBC only accepts "Yes"/"No" — reject "true"/"false" and other values.
        let trusted_connection: Option<bool> = match dict
            .get_item("trusted_connection")?
            .and_then(|v| v.extract::<String>().ok())
        {
            Some(val) if val.eq_ignore_ascii_case("yes") => Some(true),
            Some(val) if val.eq_ignore_ascii_case("no") => Some(false),
            Some(val) => {
                return Err(PyRuntimeError::new_err(format!(
                    "Invalid Trusted_Connection value: '{val}'. Only 'Yes' or 'No' are accepted."
                )));
            }
            None => None,
        };

        // Validate auth inputs (ODBC-parity conflict checks)
        validate_auth(
            authentication.as_deref(),
            trusted_connection,
            &user_name,
            &password,
            access_token.as_deref(),
        )
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        // Transform validated inputs into final auth method + cleaned credentials
        let transformed = transform_auth(
            authentication.as_deref(),
            trusted_connection,
            &user_name,
            &password,
            access_token.as_deref(),
        );

        // Create ClientContext with the data source (transport_context will be set by parse_datasource)
        tracing::debug!(
            "Creating ClientContext - database: {:?}, app: {}, timeout: {}s, packet_size: {}, encryption: {:?}",
            if database.is_empty() {
                None
            } else {
                Some(&database)
            },
            application_name,
            connect_timeout,
            packet_size,
            encryption_mode
        );
        let mut context = ClientContext::with_data_source(&datasource);
        context.user_name = transformed.user_name;
        context.password = transformed.password;
        context.database = database;
        context.application_name = application_name;
        context.connect_timeout = connect_timeout;
        context.connect_retry_count = connect_retry_count;
        context.connect_retry_interval = connect_retry_interval;
        context.packet_size = packet_size;
        context.mars_enabled = mars_enabled;
        context.multi_subnet_failover = multi_subnet_failover;
        context.encryption_options = encryption_options;
        context.application_intent = application_intent;
        context.workstation_id = workstation_id;
        context.language = language;
        context.server_spn = server_spn;
        context.ipaddress_preference = ipaddress_preference;
        context.keep_alive_in_ms = keep_alive_in_ms;
        context.keep_alive_interval_in_ms = keep_alive_interval_in_ms;
        // Block authentication methods not yet supported through py-core.
        // ActiveDirectoryIntegrated requires Kerberos ticket forwarding via
        // Entra ID which has no token-provider wired up yet.
        // ActiveDirectoryPassword requires an Entra ID token provider callback
        // that py-core does not register.
        match &transformed.method {
            mssql_tds::connection::client_context::TdsAuthenticationMethod::ActiveDirectoryIntegrated => {
                return Err(PyRuntimeError::new_err(
                    "Authentication method 'ActiveDirectoryIntegrated' is not currently supported by mssql-py-core."
                ));
            }
            mssql_tds::connection::client_context::TdsAuthenticationMethod::ActiveDirectoryPassword => {
                return Err(PyRuntimeError::new_err(
                    "Authentication method 'ActiveDirectoryPassword' is not currently supported by mssql-py-core."
                ));
            }
            _ => {}
        }

        context.tds_authentication_method = transformed.method;
        context.access_token = transformed.access_token;

        // Optional Entra ID token factory provided by Python (e.g. mssql-python
        // wires this up for ActiveDirectoryServicePrincipal to acquire a JWT
        // via azure-identity during the FedAuth handshake). The factory is
        // registered under the resolved auth method; mssql-tds dispatches to
        // it via `ClientContext::entra_id_token_factory()`.
        if let Some(factory_obj) = dict.get_item("entra_id_token_factory")?
            && !factory_obj.is_none()
        {
            if !factory_obj.is_callable() {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "entra_id_token_factory must be a callable (e.g., a function) that returns an access token",
                ));
            }

            let factory = crate::python_entra_token_factory::PythonEntraIdTokenFactory::new(
                factory_obj.unbind(),
            );
            context
                .auth_method_map
                .insert(context.tds_authentication_method.clone(), Box::new(factory));

            // For factory-based AD methods (ServicePrincipal, Password) the
            // login-packet user_name/password fields are not serialized on the
            // wire: the factory captures the credentials itself and delivers a
            // JWT during FedAuth. Drop them from ClientContext so the
            // client_secret does not outlive the registration any longer than
            // necessary.
            if matches!(
                context.tds_authentication_method,
                mssql_tds::connection::client_context::TdsAuthenticationMethod::ActiveDirectoryServicePrincipal
                    | mssql_tds::connection::client_context::TdsAuthenticationMethod::ActiveDirectoryPassword
            ) {
                context.user_name = String::new();
                context.password = String::new();
            }
        }

        // Set library_name to "mssql-python" for Python driver
        context.library_name = "mssql-python".to_string();

        // Exclusively override the driver name for the User-Agent payload
        context
            .user_agent
            .set_library_name(DEFAULT_LIBRARY_NAME.to_string());

        if let Some(raw_version) = crate::get_raw_driver_version() {
            context.user_agent.set_driver_version(raw_version);
        }

        if let Some(global_details) = crate::RUNTIME_DETAILS.get() {
            context.user_agent.set_runtime(global_details.clone());
        }

        // Fetch driver version natively using module-level configuration or Cargo fallback
        context.driver_version = crate::get_driver_version();

        Ok(context)
    }

    fn extract_optional_bool(
        value: Option<Bound<'_, PyAny>>,
        display_name: &str,
        on: &str,
        off: &str,
    ) -> PyResult<Option<bool>> {
        let Some(value) = value else {
            return Ok(None);
        };
        if let Ok(value) = value.extract::<bool>() {
            return Ok(Some(value));
        }
        let value = value.extract::<String>().map_err(|_| {
            PyTypeError::new_err(format!("{display_name} must be a bool or '{on}'/'{off}'"))
        })?;
        if value.eq_ignore_ascii_case(on) {
            Ok(Some(true))
        } else if value.eq_ignore_ascii_case(off) {
            Ok(Some(false))
        } else {
            Err(PyRuntimeError::new_err(format!(
                "Invalid {display_name} value '{value}'. Expected '{on}' or '{off}'."
            )))
        }
    }

    /// Extract a Yes/No string (ODBC-style) or Python bool, defaulting to `false`.
    fn extract_yes_no_bool(
        dict: &Bound<'_, PyDict>,
        key: &str,
        display_name: &str,
    ) -> PyResult<bool> {
        match dict.get_item(key)? {
            Some(v) if v.extract::<String>().is_ok() => {
                let s = v.extract::<String>()?;
                match s.to_ascii_lowercase().as_str() {
                    "yes" => Ok(true),
                    "no" => Ok(false),
                    _ => Err(PyErr::new::<PyRuntimeError, _>(format!(
                        "Invalid {display_name} value '{s}'. Only 'Yes' or 'No' are accepted."
                    ))),
                }
            }
            Some(v) => Ok(v.extract::<bool>().unwrap_or(false)),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connection_can_be_collected_during_a_bulk_source_callback() {
        let connection = PyCoreConnection {
            runtime: Some(Runtime::new().unwrap()),
            tds_client: None,
            mars_enabled: false,
            is_closed: true,
            mars_requests: StdMutex::default(),
        };
        drop(connection);
    }

    #[test]
    fn missing_msf_preserves_inheritance() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            let context = PyCoreConnection::dict_to_client_context(&dict).unwrap();
            assert_eq!(context.multi_subnet_failover, None);
        });
    }

    #[test]
    fn none_msf_preserves_inheritance() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("multi_subnet_failover", py.None()).unwrap();
            let context = PyCoreConnection::dict_to_client_context(&dict).unwrap();
            assert_eq!(context.multi_subnet_failover, None);
        });
    }

    #[test]
    fn msf_strings_reach_the_client_context() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for (value, enabled) in [("Yes", true), ("yEs", true), ("No", false), ("nO", false)] {
                dict.set_item("multi_subnet_failover", value).unwrap();
                let context = PyCoreConnection::dict_to_client_context(&dict).unwrap();
                assert_eq!(context.multi_subnet_failover, Some(enabled), "{value}");
            }
        });
    }

    #[test]
    fn tnir_off_does_not_disable_multi_subnet_failover() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for multi_subnet_failover in [false, true] {
                dict.set_item("multi_subnet_failover", multi_subnet_failover)
                    .unwrap();
                for disabled in ["Disabled", "dIsAbLeD"] {
                    dict.set_item("transparent_network_ip_resolution", disabled)
                        .unwrap();
                    let context = PyCoreConnection::dict_to_client_context(&dict).unwrap();
                    assert_eq!(context.multi_subnet_failover, Some(multi_subnet_failover));
                }
                dict.set_item("transparent_network_ip_resolution", false)
                    .unwrap();
                assert_eq!(
                    PyCoreConnection::dict_to_client_context(&dict)
                        .unwrap()
                        .multi_subnet_failover,
                    Some(multi_subnet_failover)
                );
            }
        });
    }

    #[test]
    fn tnir_on_is_not_supported() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for value in ["Enabled", "eNaBlEd"] {
                dict.set_item("transparent_network_ip_resolution", value)
                    .unwrap();
                let Err(error) = PyCoreConnection::dict_to_client_context(&dict) else {
                    panic!("TNIR must not be enabled");
                };
                assert!(error.to_string().contains("not supported"));
            }
            dict.set_item("transparent_network_ip_resolution", true)
                .unwrap();
            assert!(PyCoreConnection::dict_to_client_context(&dict).is_err());
        });
    }

    #[test]
    fn tnir_rejects_invalid_strings() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for value in ["", "yes", "no", "true", "false", "1", "EnabledExtra"] {
                dict.set_item("transparent_network_ip_resolution", value)
                    .unwrap();
                let Err(error) = PyCoreConnection::dict_to_client_context(&dict) else {
                    panic!("accepted invalid TNIR value {value:?}");
                };
                assert!(error.is_instance_of::<PyRuntimeError>(py));
                assert!(
                    error
                        .to_string()
                        .contains("Invalid TransparentNetworkIPResolution value")
                );
            }
        });
    }

    #[test]
    fn tnir_rejects_non_bool_non_string_values() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for value in [0, 1, 7] {
                dict.set_item("transparent_network_ip_resolution", value)
                    .unwrap();
                let Err(error) = PyCoreConnection::dict_to_client_context(&dict) else {
                    panic!("accepted integer TNIR value {value}");
                };
                assert!(error.is_instance_of::<PyTypeError>(py));
            }
            dict.set_item("transparent_network_ip_resolution", py.None())
                .unwrap();
            let Err(error) = PyCoreConnection::dict_to_client_context(&dict) else {
                panic!("accepted None as a TNIR value");
            };
            assert!(error.is_instance_of::<PyTypeError>(py));
        });
    }

    #[test]
    fn tnir_invalid_input_is_rejected_by_both_python_entry_points() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            dict.set_item("transparent_network_ip_resolution", "invalid")
                .unwrap();
            for result in [
                py.get_type::<PyCoreConnection>().call1((&dict,)),
                py.get_type::<crate::async_connection::PyAsyncConnection>()
                    .call_method1("connect", (&dict,)),
            ] {
                let Err(error) = result else {
                    panic!("accepted invalid TNIR option at the Python entry point");
                };
                assert!(error.is_instance_of::<PyRuntimeError>(py));
                assert!(
                    error
                        .to_string()
                        .contains("Invalid TransparentNetworkIPResolution value")
                );
            }
        });
    }

    #[test]
    fn msf_invalid_input_is_rejected_by_both_python_entry_points() {
        Python::attach(|py| {
            let dict = PyDict::new(py);
            for value in ["", "false", "true", "0", "1", "Disabled"] {
                dict.set_item("multi_subnet_failover", value).unwrap();
                for result in [
                    py.get_type::<PyCoreConnection>().call1((&dict,)),
                    py.get_type::<crate::async_connection::PyAsyncConnection>()
                        .call_method1("connect", (&dict,)),
                ] {
                    let error = result.unwrap_err();
                    assert!(error.is_instance_of::<PyRuntimeError>(py));
                    assert!(
                        error
                            .to_string()
                            .contains("Invalid MultiSubnetFailover value")
                    );
                }
            }
            for value in [0, 1, 7] {
                dict.set_item("multi_subnet_failover", value).unwrap();
                let Err(error) = PyCoreConnection::dict_to_client_context(&dict) else {
                    panic!("integers are not MSF booleans");
                };
                assert!(error.is_instance_of::<PyTypeError>(py));
            }
        });
    }

    /// COMMIT and ROLLBACK under MARS drain the cursors' unread results first:
    /// SQL Server refuses either while a request of the transaction still has
    /// pending results (error 3981), as the async connection's do.
    #[test]
    fn mars_commit_and_rollback_drain_the_cursors_first() {
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        // MS-TDS 2.2.6.9: transaction manager RequestType values.
        const TM_COMMIT_XACT: u16 = 7;
        const TM_ROLLBACK_XACT: u16 = 8;
        let big: Vec<i32> = (0..100_000).collect();
        for (commit, request_type) in [(true, TM_COMMIT_XACT), (false, TM_ROLLBACK_XACT)] {
            let crate::cursor::SyncMarsMock {
                runtime,
                client,
                store,
                shutdown,
            } = crate::cursor::SyncMarsMock::start(|registry| {
                registry.register("SELECT BIG", crate::cursor::mock_int_rows("n", &big));
            });
            let mut connection = PyCoreConnection {
                runtime: Some(runtime),
                tds_client: Some(Arc::clone(&client)),
                mars_enabled: true,
                is_closed: false,
                mars_requests: StdMutex::default(),
            };
            connection.runtime().block_on(async {
                client
                    .lock()
                    .await
                    .begin_transaction_shared(TransactionIsolationLevel::ReadCommitted, None, ())
                    .await
                    .expect("BEGIN")
            });
            let ended = Python::attach(|py| {
                let cursor = Py::new(py, connection.cursor(py).unwrap()).unwrap();
                cursor.call_method1(py, "execute", ("SELECT BIG",)).unwrap();
                assert!(!cursor.call_method0(py, "fetchone").unwrap().is_none(py));
                let ended = if commit {
                    connection.commit(py)
                } else {
                    connection.rollback(py)
                };
                drop(cursor);
                ended.map_err(|error| error.to_string())
            });
            let (sent, beside_pending) = connection.runtime().block_on(async {
                let store = store.lock().await;
                let sent: Vec<u16> = store
                    .all()
                    .values()
                    .flat_map(|info| info.transaction_manager_requests.iter().map(|r| r.0))
                    .collect();
                let beside: Vec<u16> = store
                    .all()
                    .keys()
                    .filter_map(|&id| store.smp_details(id))
                    .flat_map(|smp| smp.tm_requests_beside_pending.iter().copied())
                    .collect();
                (sent, beside)
            });
            assert!(ended.is_ok(), "commit {commit}: {ended:?}");
            assert_eq!(
                sent.last(),
                Some(&request_type),
                "commit {commit}: {sent:?}"
            );
            assert!(
                beside_pending.is_empty(),
                "commit {commit}: {beside_pending:?}"
            );
            drop(connection.tds_client.take());
            drop(client);
            connection
                .runtime()
                .block_on(crate::async_handle::assert_no_protocol_violations(&store));
            drop(shutdown);
        }
    }

    fn non_mars_transaction_drains_pending_cursor(commit: bool) {
        use mssql_tds::message::transaction_management::TransactionIsolationLevel;
        const TM_BEGIN_XACT: u16 = 5;
        const TM_COMMIT_XACT: u16 = 7;
        const TM_ROLLBACK_XACT: u16 = 8;
        let rows: Vec<i32> = (0..100_000).collect();
        let expected = if commit {
            TM_COMMIT_XACT
        } else {
            TM_ROLLBACK_XACT
        };
        let crate::cursor::SyncMarsMock {
            runtime,
            client,
            store,
            shutdown,
        } = crate::cursor::SyncMarsMock::start_without_mars(|registry| {
            registry.register("SELECT BIG", crate::cursor::mock_int_rows("n", &rows));
        });
        let mut connection = PyCoreConnection {
            runtime: Some(runtime),
            tds_client: Some(Arc::clone(&client)),
            mars_enabled: false,
            is_closed: false,
            mars_requests: StdMutex::default(),
        };
        connection.runtime().block_on(async {
            client
                .lock()
                .await
                .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
                .await
                .unwrap();
        });
        let ended = Python::attach(|py| {
            let cursor = Py::new(py, connection.cursor(py).unwrap()).unwrap();
            cursor.call_method1(py, "execute", ("SELECT BIG",)).unwrap();
            assert!(!cursor.call_method0(py, "fetchone").unwrap().is_none(py));
            let result = if commit {
                connection.commit(py)
            } else {
                connection.rollback(py)
            };
            drop(cursor);
            result.map_err(|error| error.to_string())
        });
        assert!(ended.is_ok(), "commit {commit}: {ended:?}");
        let requests = connection.runtime().block_on(async {
            store
                .lock()
                .await
                .all()
                .values()
                .flat_map(|info| info.transaction_manager_requests.iter().map(|r| r.0))
                .collect::<Vec<_>>()
        });
        assert_eq!(requests, [TM_BEGIN_XACT, expected]);
        drop(connection.tds_client.take());
        drop(client);
        drop(shutdown);
    }

    #[test]
    fn non_mars_commit_drains_pending_cursor() {
        non_mars_transaction_drains_pending_cursor(true);
    }

    #[test]
    fn non_mars_rollback_drains_pending_cursor() {
        non_mars_transaction_drains_pending_cursor(false);
    }

    #[test]
    fn non_mars_transaction_ending_in_pending_batch_is_not_ended_twice() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_rollback_transaction, tds_client_from_tokens_capturing,
        };
        for commit in [true, false] {
            let (mut client, sent) = tds_client_from_tokens_capturing(vec![
                env_change_begin_transaction(7),
                col_metadata_empty(),
                env_change_rollback_transaction(),
                done_no_more(),
            ]);
            let runtime = Runtime::new().unwrap();
            runtime
                .block_on(client.execute(
                    "BEGIN TRAN; SELECT 1; ROLLBACK".into(),
                    ExecuteOptions::default(),
                ))
                .unwrap();
            assert!(client.has_active_transaction());
            let before = sent.lock().unwrap().len();
            let mut connection = PyCoreConnection {
                runtime: Some(runtime),
                tds_client: Some(Arc::new(Mutex::new(client))),
                mars_enabled: false,
                is_closed: false,
                mars_requests: StdMutex::default(),
            };
            Python::attach(|py| {
                if commit {
                    connection.commit(py).unwrap();
                } else {
                    connection.rollback(py).unwrap();
                }
            });
            assert_eq!(sent.lock().unwrap().len(), before);
            assert!(!connection.runtime().block_on(async {
                connection
                    .tds_client
                    .as_ref()
                    .unwrap()
                    .lock()
                    .await
                    .has_active_transaction()
            }));
        }
    }

    #[test]
    fn non_mars_transaction_beginning_in_pending_batch_is_completed() {
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::test_client_support::{
            col_metadata_empty, done_no_more, env_change_begin_transaction,
            env_change_commit_transaction, env_change_rollback_transaction,
            tds_client_from_tokens_capturing,
        };
        for commit in [true, false] {
            let (mut client, sent) = tds_client_from_tokens_capturing(vec![
                col_metadata_empty(),
                env_change_begin_transaction(7),
                done_no_more(),
                if commit {
                    env_change_commit_transaction()
                } else {
                    env_change_rollback_transaction()
                },
                done_no_more(),
            ]);
            let runtime = Runtime::new().unwrap();
            runtime
                .block_on(client.execute("SELECT 1; BEGIN TRAN".into(), ExecuteOptions::default()))
                .unwrap();
            assert!(!client.has_active_transaction());
            let before = sent.lock().unwrap().len();
            let mut connection = PyCoreConnection {
                runtime: Some(runtime),
                tds_client: Some(Arc::new(Mutex::new(client))),
                mars_enabled: false,
                is_closed: false,
                mars_requests: StdMutex::default(),
            };
            Python::attach(|py| {
                if commit {
                    connection.commit(py).unwrap();
                } else {
                    connection.rollback(py).unwrap();
                }
            });
            assert!(sent.lock().unwrap().len() > before);
            assert!(!connection.runtime().block_on(async {
                connection
                    .tds_client
                    .as_ref()
                    .unwrap()
                    .lock()
                    .await
                    .has_active_transaction()
            }));
        }
    }

    /// Creating and dropping MARS cursors without `commit()` or `rollback()`
    /// must not grow `PyCoreConnection::mars_requests` without bound: expired
    /// weak entries are pruned before each insert while live cursors remain
    /// tracked, and `close()` clears the registry.
    #[test]
    fn mars_cursor_creation_prunes_dropped_requests_without_commit_or_rollback() {
        use std::time::{Duration, Instant};

        let crate::cursor::SyncMarsMock {
            runtime,
            client,
            store,
            shutdown,
        } = crate::cursor::SyncMarsMock::start(|_| {});
        let mut connection = PyCoreConnection {
            runtime: Some(runtime),
            tds_client: Some(Arc::clone(&client)),
            mars_enabled: true,
            is_closed: false,
            mars_requests: StdMutex::default(),
        };

        let wait_expired = |weak: &Weak<Mutex<TdsRequest>>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while weak.strong_count() > 0 {
                assert!(
                    Instant::now() < deadline,
                    "dropped cursor request never released its Arc"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        Python::attach(|py| {
            for _ in 0..16 {
                let cursor = connection.cursor(py).unwrap();
                let weak = Arc::downgrade(cursor.mars_request().unwrap());
                drop(cursor);
                wait_expired(&weak);
            }

            let live_a = connection.cursor(py).unwrap();
            assert_eq!(
                connection.mars_requests.lock().unwrap().len(),
                1,
                "expired weak entries must be pruned on cursor creation"
            );

            for _ in 0..4 {
                let transient = connection.cursor(py).unwrap();
                let weak = Arc::downgrade(transient.mars_request().unwrap());
                drop(transient);
                wait_expired(&weak);
            }

            let live_b = connection.cursor(py).unwrap();
            assert_eq!(connection.mars_requests.lock().unwrap().len(), 2);
            assert_eq!(connection.live_mars_requests().len(), 2);

            let weak_a = Arc::downgrade(live_a.mars_request().unwrap());
            let weak_b = Arc::downgrade(live_b.mars_request().unwrap());
            drop(live_a);
            drop(live_b);
            wait_expired(&weak_a);
            wait_expired(&weak_b);
        });

        assert_eq!(connection.mars_requests.lock().unwrap().len(), 2);
        connection.close().unwrap();
        assert!(connection.mars_requests.lock().unwrap().is_empty());
        drop(client);
        connection
            .runtime()
            .block_on(crate::async_handle::assert_no_protocol_violations(&store));
        drop(shutdown);
    }
}
