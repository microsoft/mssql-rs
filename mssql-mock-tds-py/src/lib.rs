// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Python bindings for the mock TDS server
//!
//! This module exposes the mock TDS server to Python for testing purposes.
//! It allows Python tests to:
//! - Start a mock TDS server with FedAuth support
//! - Verify that access tokens were correctly received by the server

use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SqlDataType,
};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use std::path::Path;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokio::sync::{Mutex, oneshot};

/// Load test TLS identity from certificate files
/// Looks for certificates in mssql-tds/tests/test_certificates/ relative to the workspace
/// Windows requires PKCS#12; PEM identity construction uses OpenSSL on Unix.
fn load_test_identity() -> Result<native_tls::Identity, Box<dyn std::error::Error>> {
    // Try multiple possible paths for the certificates
    let possible_paths = [
        "mssql-tds/tests/test_certificates", // Running from mssql-tds workspace root
        "tests/test_certificates",           // Running from mssql-tds crate
        "../mssql-tds/tests/test_certificates", // Running from sibling crate
    ];

    for base_path in &possible_paths {
        // A prebuilt identity needs no platform-specific PEM conversion.
        let pfx_path = format!("{}/identity.pfx", base_path);
        if Path::new(&pfx_path).exists() {
            return mssql_mock_tds::load_identity_from_file(&pfx_path, "");
        }
        let cert_path = format!("{}/valid_cert.pem", base_path);
        let key_path = format!("{}/key.pem", base_path);

        if cfg!(not(windows)) && Path::new(&cert_path).exists() && Path::new(&key_path).exists() {
            let cert_pem = std::fs::read(&cert_path)?;
            let key_pem = std::fs::read(&key_path)?;
            return mssql_mock_tds::create_test_identity(&cert_pem, &key_pem);
        }
    }

    Err("Test certificates not found. Generate them using:\n\
         ./scripts/generate_mock_tds_server_certs.sh\n\
         \n\
         Expected files:\n\
         - mssql-tds/tests/test_certificates/valid_cert.pem\n\
         - mssql-tds/tests/test_certificates/key.pem"
        .into())
}

/// Information about a connection received by the mock server
#[pyclass(skip_from_py_object)]
#[derive(Clone)]
pub struct PyConnectionInfo {
    /// Client address as string
    #[pyo3(get)]
    pub addr: String,
    /// Access token received (as string, decoded from UTF-16LE)
    #[pyo3(get)]
    pub access_token: Option<String>,
    /// Whether the client authenticated successfully
    #[pyo3(get)]
    pub authenticated: bool,
    /// User Agent sent by the client
    #[pyo3(get)]
    pub user_agent: Option<String>,
    /// Number of SQL batch and RPC requests received.
    #[pyo3(get)]
    pub request_count: usize,
    #[pyo3(get)]
    pub mars_negotiated: bool,
    #[pyo3(get)]
    pub opened_sids: Vec<u16>,
    /// Each rule the client broke under MARS, as the SMP engine records it; a
    /// test that expects success checks that it is empty.
    #[pyo3(get)]
    pub protocol_violations: Vec<String>,
    /// Whether Login7 carried session-recovery state.
    #[pyo3(get)]
    pub recovery_login: bool,
    /// Whether the server's connection handler has released its transport.
    #[pyo3(get)]
    pub transport_closed: bool,
}

#[pymethods]
impl PyConnectionInfo {
    fn __repr__(&self) -> String {
        format!(
            "ConnectionInfo(addr='{}', authenticated={}, user_agent='{:?}', has_token={})",
            self.addr,
            self.authenticated,
            self.user_agent,
            self.access_token.is_some()
        )
    }
}

/// Python wrapper for the Mock TDS Server
#[pyclass]
pub struct PyMockTdsServer {
    /// Tokio runtime for async operations
    runtime: Arc<Runtime>,
    /// The actual mock server (wrapped in Arc<Mutex> for thread safety)
    server: Option<Arc<MockTdsServer>>,
    /// Shutdown channel sender
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Server handle
    server_handle: Option<std::thread::JoinHandle<()>>,
    /// Local address the server is bound to
    local_addr: String,
    /// Port the server is listening on
    port: u16,
    /// Connection store for accessing received tokens
    connection_store: Arc<Mutex<mssql_mock_tds::server::ConnectionStore>>,
    query_registry: Arc<Mutex<mssql_mock_tds::QueryRegistry>>,
}

#[pymethods]
impl PyMockTdsServer {
    /// Create a new mock TDS server.
    ///
    /// The server always supports both FedAuth (access token) and username/password authentication.
    ///
    /// Args:
    ///     port: Port to listen on (0 for automatic port selection)
    ///     tls: Enable TLS encryption (requires certificates in mssql-tds/tests/test_certificates/)
    ///     empty_eom_delay_ms: On MARS sessions, end every response with a
    ///         payload-free end-of-message packet held back this long, so a
    ///         request that read its final DONE is still pending server-side
    ///
    /// Returns:
    ///     PyMockTdsServer instance
    #[new]
    #[pyo3(signature = (port=0, tls=false, empty_eom_delay_ms=None))]
    pub fn new(port: u16, tls: bool, empty_eom_delay_ms: Option<u64>) -> PyResult<Self> {
        let runtime = Runtime::new().map_err(|e| {
            PyRuntimeError::new_err(format!("Failed to create Tokio runtime: {}", e))
        })?;

        let addr = format!("127.0.0.1:{}", port); // DevSkim: ignore DS162092 -- Mock servers intentionally bind only to loopback.

        // Create the server - FedAuth and user/pass are always supported
        let mut server = runtime
            .block_on(async {
                if tls {
                    // Load TLS identity from test certificates
                    let identity = load_test_identity().map_err(|e| {
                        std::io::Error::other(format!("Failed to load TLS identity: {}", e))
                    })?;
                    mssql_mock_tds::MockTdsServer::new_with_tls(&addr, Some(identity)).await
                } else {
                    MockTdsServer::new(&addr).await
                }
            })
            .map_err(|e| PyRuntimeError::new_err(format!("Failed to create mock server: {}", e)))?;
        if let Some(delay_ms) = empty_eom_delay_ms {
            server = server.with_smp_config(mssql_mock_tds::SmpMockConfig {
                empty_eom_after_response: true,
                empty_eom_delay: Some(std::time::Duration::from_millis(delay_ms)),
                ..Default::default()
            });
        }

        let local_addr = server.local_addr();
        let actual_port = local_addr.port();
        let connection_store = server.connection_store();
        let query_registry = server.query_registry();

        Ok(Self {
            runtime: Arc::new(runtime),
            server: Some(Arc::new(server)),
            shutdown_tx: None,
            server_handle: None,
            local_addr: local_addr.to_string(),
            port: actual_port,
            connection_store,
            query_registry,
        })
    }

    /// Start the server in the background
    ///
    /// This starts the server in a background thread. Use stop() to shut it down.
    pub fn start(&mut self) -> PyResult<()> {
        if self.server_handle.is_some() {
            return Err(PyRuntimeError::new_err("Server is already running"));
        }

        let server = self
            .server
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("Server has already been started or stopped"))?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        self.shutdown_tx = Some(shutdown_tx);

        let runtime = self.runtime.clone();

        // Run the server in a separate thread
        let handle = std::thread::spawn(move || {
            runtime.block_on(async move {
                if let Err(e) = Arc::try_unwrap(server)
                    .unwrap_or_else(|_| panic!("Server has multiple references"))
                    .run_with_shutdown(shutdown_rx)
                    .await
                {
                    eprintln!("Server error: {}", e);
                }
            });
        });

        self.server_handle = Some(handle);
        Ok(())
    }

    /// Stop the server
    pub fn stop(&mut self) -> PyResult<()> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        if let Some(handle) = self.server_handle.take() {
            handle
                .join()
                .map_err(|_| PyRuntimeError::new_err("Failed to join server thread"))?;
        }

        Ok(())
    }

    /// Get the server address (host:port format)
    #[getter]
    pub fn address(&self) -> String {
        self.local_addr.clone()
    }

    /// Get the server address in SQL Server format (host,port)
    #[getter]
    pub fn sql_address(&self) -> String {
        format!("127.0.0.1,{}", self.port) // DevSkim: ignore DS162092 -- Return the mock server's loopback endpoint.
    }

    /// Get the port the server is listening on
    #[getter]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Get the number of connections received
    pub fn connection_count(&self) -> PyResult<usize> {
        let runtime = &self.runtime;
        let store = self.connection_store.clone();

        Ok(runtime.block_on(async { store.lock().await.count() }))
    }

    /// Acknowledge session recovery in subsequent logins.
    pub fn set_session_recovery(&self, enabled: bool) {
        self.runtime.block_on(async {
            self.query_registry
                .lock()
                .await
                .set_session_recovery(enabled);
        });
    }

    /// Acknowledge RESETCONNECTION requests. On by default; pass `False` to model a server that omits the acknowledgement.
    pub fn set_reset_connection_ack(&self, enabled: bool) {
        self.runtime.block_on(async {
            self.query_registry
                .lock()
                .await
                .set_reset_connection_ack(enabled);
        });
    }

    /// Register integer rows with known values for cursor isolation tests.
    pub fn register_int_rows(
        &self,
        query: String,
        columns: Vec<String>,
        rows: Vec<Vec<i32>>,
    ) -> PyResult<()> {
        // MS-TDS 2.2.7.4 reserves 0xFFFF for NoMetaData and encodes column names as B_VARCHAR
        // (at most 255 UTF-16 code units); validate before mutating the registry so execution never panics.
        if columns.is_empty() || columns.len() >= usize::from(u16::MAX) {
            return Err(PyValueError::new_err(
                "column list must contain between 1 and 65,534 columns",
            ));
        }
        if columns
            .iter()
            .any(|column| column.encode_utf16().count() > usize::from(u8::MAX))
        {
            return Err(PyValueError::new_err(
                "each column name must be at most 255 UTF-16 code units",
            ));
        }
        if rows.iter().any(|row| row.len() != columns.len()) {
            return Err(PyValueError::new_err("each row must match the column list"));
        }
        let response = QueryResponse::new(
            columns
                .into_iter()
                .map(|column| ColumnDefinition::new(column, SqlDataType::Int))
                .collect(),
            rows.into_iter()
                .map(|row| Row::new(row.into_iter().map(ColumnValue::Int).collect()))
                .collect(),
        );
        self.runtime.block_on(async {
            self.query_registry.lock().await.register(query, response);
        });
        Ok(())
    }

    /// Return SELECT 1 for this batch, then close its connection.
    pub fn close_connection_after(&self, query: &str) {
        self.runtime.block_on(async {
            let mut registry = self.query_registry.lock().await;
            registry.register(query, mssql_mock_tds::QueryResponse::select_one());
            registry.close_connection_after(query);
        });
    }

    /// Get all received connection info
    pub fn get_connections(&self) -> PyResult<Vec<PyConnectionInfo>> {
        let runtime = &self.runtime;
        let store = self.connection_store.clone();

        Ok(runtime.block_on(async {
            let store = store.lock().await;
            store
                .all()
                .iter()
                .map(|(id, info)| {
                    let smp = store.smp_details(*id);
                    PyConnectionInfo {
                        addr: info.addr.to_string(),
                        access_token: info.received_token_as_string(),
                        authenticated: info.authenticated,
                        user_agent: info.user_agent.clone(),
                        request_count: info.transaction_descriptor_headers.len(),
                        mars_negotiated: smp.is_some_and(|s| s.mars_negotiated),
                        opened_sids: smp.map_or_else(Vec::new, |s| s.opened_sids.clone()),
                        protocol_violations: smp
                            .map_or_else(Vec::new, |s| s.protocol_violations.clone()),
                        recovery_login: store
                            .login_details(*id)
                            .is_some_and(|details| details.recovery_login),
                        transport_closed: store.is_transport_closed(*id),
                    }
                })
                .collect()
        }))
    }

    /// Get the access token from the most recent connection
    ///
    /// Returns None if no connections have been made or no token was received.
    pub fn get_last_access_token(&self) -> PyResult<Option<String>> {
        let runtime = &self.runtime;
        let store = self.connection_store.clone();

        Ok(runtime.block_on(async {
            let store = store.lock().await;
            store
                .all()
                .values()
                .last()
                .and_then(|info| info.received_token_as_string())
        }))
    }

    /// Clear all stored connection info. Any still-live connection re-seeds its
    /// cumulative snapshot on its next published request or SMP frame.
    pub fn clear_connections(&self) -> PyResult<()> {
        let runtime = &self.runtime;
        let store = self.connection_store.clone();

        runtime.block_on(async {
            store.lock().await.clear();
        });

        Ok(())
    }

    /// Check if any connection received the specified access token
    ///
    /// Args:
    ///     token: The access token to look for
    ///
    /// Returns:
    ///     True if any connection received this exact token
    pub fn has_received_token(&self, token: &str) -> PyResult<bool> {
        let runtime = &self.runtime;
        let store = self.connection_store.clone();

        Ok(runtime.block_on(async {
            let store = store.lock().await;
            store
                .all()
                .values()
                .any(|info| info.received_token_as_string().as_deref() == Some(token))
        }))
    }

    fn __enter__(slf: Py<Self>, py: Python<'_>) -> PyResult<Py<Self>> {
        slf.borrow_mut(py).start()?;
        Ok(slf)
    }

    fn __exit__(
        &mut self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.stop()?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!(
            "PyMockTdsServer(address='{}', port={})",
            self.local_addr, self.port
        )
    }
}

/// Python module for mock TDS server bindings
#[pymodule]
#[pyo3(name = "mssql_mock_tds")]
fn mssql_mock_tds_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyMockTdsServer>()?;
    m.add_class::<PyConnectionInfo>()?;
    Ok(())
}
