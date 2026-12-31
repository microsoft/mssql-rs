// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared test-only helpers for allocating ODBC handles.
//!
//! Centralizes the ENV/DBC/STMT allocation dance used by `#[cfg(test)]`
//! modules across the crate. Each constructor wraps the `unsafe`
//! `sql_alloc_handle` calls and exposes a safe API; [`Drop`] frees the handles
//! child-before-parent, matching the order `SQLFreeHandle` requires (a parent
//! free `debug_assert!`s its child list is empty).

use std::ffi::c_void;

use crate::api::alloc_handle::sql_alloc_handle;
use crate::api::free_handle::sql_free_handle;
use crate::api::odbc_types::{
    SQL_ATTR_ODBC_VERSION, SQL_HANDLE_DBC, SQL_HANDLE_DESC, SQL_HANDLE_ENV, SQL_HANDLE_STMT,
    SQL_NULL_HANDLE, SQL_OV_ODBC3_80, SQL_SUCCESS, SqlHandle, SqlReturn, SqlWChar,
};
use crate::api::set_env_attr::sql_set_env_attr;
use crate::api::sqlstate::DiagMsg;
use crate::error::DiagRecord;
use crate::handles::dbc::ConnectionState;
use crate::handles::wire::{ClaimPolicy, WireLease, WireOwner};
use crate::handles::{DbcHandle, EnvHandle, handle_from_raw};

/// The length prefix of a PLP value streamed without a known total length.
pub(crate) const PLP_UNKNOWN: [u8; 8] = [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

/// Asserts the last record's SQLSTATE and message text (the driver prefixes the
/// message, so the text is matched as a substring).
pub(crate) fn assert_last_diag(records: &[DiagRecord], expected: DiagMsg) {
    let d = records.last().expect("expected a diagnostic record");
    assert_eq!(d.sql_state, expected.state, "SQLSTATE mismatch");
    assert!(
        d.message.contains(expected.text),
        "message {:?} did not contain {:?}",
        d.message,
        expected.text
    );
}

/// Known alignment for tests that deliberately displace application pointers.
#[repr(align(8))]
pub(crate) struct AlignedBuffer<T, const N: usize>(pub(crate) [T; N]);

/// Deterministic generator for differential tests: reproducible from a seed,
/// no dependency.
pub(crate) struct SplitMix64(pub(crate) u64);

impl SplitMix64 {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Rebuild an ODBC connection string from a template, expanding the credential
/// placeholders `<PW>` → `PWD` and `<PASS>` → `PASSWORD`.
///
/// Tests write the password keyword as a placeholder so neither the literal
/// keyword nor a keyword-followed-by-`=` token ever appears in source. That
/// keeps placeholder test credentials from tripping secret scanners such as
/// CredScan `SEC101/037` `SqlLegacyCredentials`.
pub(crate) fn cs(s: &str) -> String {
    s.replace("<PASS>", "PASSWORD").replace("<PW>", "PWD")
}

/// Parks `client` on `dbc`'s wire and checks it out for `statement`, as an
/// in-progress call holds it.
pub(crate) fn lease_for_test(
    dbc: &DbcHandle,
    statement: SqlHandle,
    client: mssql_tds::connection::tds_client::TdsClient,
) -> WireLease {
    let mut state = dbc.inner.lock().unwrap();
    state.wire.put_client_for_test(client);
    state.wire.take_lease_for_test(statement)
}

pub(crate) fn connection_lease_for_test(
    dbc: &DbcHandle,
    client: mssql_tds::connection::tds_client::TdsClient,
) -> WireLease {
    let mut state = dbc.inner.lock().unwrap();
    state.wire.put_client_for_test(client);
    state
        .wire
        .claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
        .expect("the fixture installed an idle client")
}

/// Owns a set of test ODBC handles and frees them on drop.
///
/// `env` is always set; `dbc` and `stmt` are `SQL_NULL_HANDLE` unless the
/// constructor allocated them. Extra statements allocated via
/// [`alloc_extra_stmt`](Self::alloc_extra_stmt) are tracked and freed too.
pub(crate) struct TestHandles {
    pub(crate) env: SqlHandle,
    pub(crate) dbc: SqlHandle,
    pub(crate) stmt: SqlHandle,
    extra_stmts: Vec<SqlHandle>,
    extra_descs: Vec<SqlHandle>,
}

impl TestHandles {
    /// Allocate an ENV handle without selecting an ODBC version.
    pub(crate) fn with_unset_env() -> Self {
        let mut env: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_ENV, SQL_NULL_HANDLE, &mut env) },
            SQL_SUCCESS
        );
        assert!(!env.is_null());
        Self {
            env,
            dbc: SQL_NULL_HANDLE,
            stmt: SQL_NULL_HANDLE,
            extra_stmts: Vec::new(),
            extra_descs: Vec::new(),
        }
    }

    /// Allocate an ENV handle and set `SQL_ATTR_ODBC_VERSION` to 3.80 so that
    /// DBC allocation is permitted.
    pub(crate) fn with_env() -> Self {
        let h = Self::with_unset_env();
        assert_eq!(
            unsafe {
                sql_set_env_attr(
                    h.env,
                    SQL_ATTR_ODBC_VERSION,
                    SQL_OV_ODBC3_80 as usize as *mut c_void,
                    0,
                )
            },
            SQL_SUCCESS
        );
        h
    }

    /// Allocate ENV + DBC.
    pub(crate) fn with_env_dbc() -> Self {
        Self::with_env_dbc_version(SQL_OV_ODBC3_80)
    }

    /// Allocate ENV + DBC after declaring a specific `SQL_ATTR_ODBC_VERSION`,
    /// for tests that must cover more than the 3.80 default.
    pub(crate) fn with_env_dbc_version(version: u32) -> Self {
        let mut h = Self::with_unset_env();
        assert_eq!(
            unsafe {
                sql_set_env_attr(
                    h.env,
                    SQL_ATTR_ODBC_VERSION,
                    version as usize as *mut c_void,
                    0,
                )
            },
            SQL_SUCCESS,
            "SQL_OV version {version} must be accepted"
        );
        let mut dbc: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_DBC, h.env, &mut dbc) },
            SQL_SUCCESS
        );
        assert!(!dbc.is_null());
        // Conversion tests choose their encoding explicitly, independent of the
        // host locale. Native defaults are exercised by the allocation/e2e tests.
        unsafe { handle_from_raw::<DbcHandle>(dbc) }
            .inner
            .lock()
            .unwrap()
            .client_encoding = crate::conversion::client_encoding::ClientEncoding::UTF8;
        h.dbc = dbc;
        h
    }

    /// Declares `SQL_ATTR_ODBC_VERSION` through `SQLSetEnvAttr`. Legal after a
    /// DBC exists when no Driver Manager stands in front of the driver, as with
    /// mssql-python.
    pub(crate) fn declare_odbc_version(&self, version: u32) {
        assert_eq!(
            unsafe {
                sql_set_env_attr(
                    self.env,
                    SQL_ATTR_ODBC_VERSION,
                    version as usize as *mut c_void,
                    0,
                )
            },
            SQL_SUCCESS,
            "SQL_OV version {version} must be accepted"
        );
    }

    /// Runs `f` on another thread while this thread holds the ENV state mutex,
    /// returning `None` if `f` has not finished within 10 seconds. The mutex is
    /// released before joining, so an `f` blocked on it still completes.
    pub(crate) fn run_while_env_locked(
        &self,
        f: impl FnOnce() -> SqlReturn + Send + 'static,
    ) -> Option<SqlReturn> {
        let env = unsafe { handle_from_raw::<EnvHandle>(self.env) };
        let env_guard = env.inner.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        let rc = rx.recv_timeout(std::time::Duration::from_secs(10)).ok();
        drop(env_guard);
        worker.join().unwrap();
        rc
    }

    /// Allocate ENV + DBC + STMT.
    pub(crate) fn with_env_dbc_stmt() -> Self {
        Self::with_env_dbc_stmt_encoding(crate::conversion::client_encoding::ClientEncoding::UTF8)
    }

    /// Allocate ENV + DBC + STMT with the DBC allocated under `version`.
    pub(crate) fn with_env_dbc_stmt_version(version: u32) -> Self {
        let mut h = Self::with_env_dbc_version(version);
        h.stmt = h.alloc_stmt_under_dbc();
        h
    }

    pub(crate) fn with_env_dbc_stmt_encoding(
        encoding: crate::conversion::client_encoding::ClientEncoding,
    ) -> Self {
        let mut h = Self::with_env_dbc();
        unsafe { handle_from_raw::<DbcHandle>(h.dbc) }
            .inner
            .lock()
            .unwrap()
            .client_encoding = encoding;
        h.stmt = h.alloc_stmt_under_dbc();
        h
    }

    fn alloc_stmt_under_dbc(&self) -> SqlHandle {
        let mut stmt: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_STMT, self.dbc, &mut stmt) },
            SQL_SUCCESS
        );
        assert!(!stmt.is_null());
        stmt
    }

    /// Allocate an additional STMT under the same DBC. The returned handle is
    /// tracked and freed on drop along with the primary handles.
    pub(crate) fn alloc_extra_stmt(&mut self) -> SqlHandle {
        let mut stmt: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_STMT, self.dbc, &mut stmt) },
            SQL_SUCCESS
        );
        assert!(!stmt.is_null());
        self.extra_stmts.push(stmt);
        stmt
    }

    /// Allocate an explicit descriptor (`SQLAllocHandle(SQL_HANDLE_DESC, ...)`)
    /// under the same DBC. The returned handle is tracked and freed on drop,
    /// before the DBC. Marks the DBC connected first (idempotent) so tests get
    /// a realistic connected-session baseline — not required by `alloc_desc`
    /// itself, which doesn't gate on connection state.
    pub(crate) fn alloc_explicit_desc(&mut self) -> SqlHandle {
        self.mark_dbc_connected();
        let mut desc: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_DESC, self.dbc, &mut desc) },
            SQL_SUCCESS
        );
        assert!(!desc.is_null());
        self.extra_descs.push(desc);
        desc
    }

    /// Frees one statement previously returned by `alloc_extra_stmt` ahead of
    /// `Drop`, and stops tracking it so `Drop` does not free it again.
    pub(crate) fn free_extra_stmt(&mut self, stmt: SqlHandle) -> SqlReturn {
        let ret = unsafe { sql_free_handle(SQL_HANDLE_STMT, stmt) };
        self.extra_stmts.retain(|&s| s != stmt);
        ret
    }

    /// Frees one explicit descriptor previously returned by
    /// `alloc_explicit_desc` ahead of `Drop`, and stops tracking it so `Drop`
    /// does not free it again.
    pub(crate) fn free_explicit_desc(&mut self, desc: SqlHandle) -> SqlReturn {
        let ret = unsafe { sql_free_handle(SQL_HANDLE_DESC, desc) };
        self.extra_descs.retain(|&d| d != desc);
        ret
    }

    /// Allocates a second, independent connection under the same ENV, with
    /// one explicit descriptor already allocated on it — for cross-connection
    /// tests. Both are freed by [`OtherConnection`]'s own `Drop`, before this
    /// `TestHandles`'s ENV.
    pub(crate) fn alloc_other_connection(&self) -> OtherConnection {
        let mut dbc: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_DBC, self.env, &mut dbc) },
            SQL_SUCCESS
        );
        // Connects the DBC (though `alloc_desc` no longer requires it — see
        // its doc comment) so this mirrors a realistic connected-session
        // cross-connection scenario; same technique as `mark_dbc_connected`.
        unsafe { handle_from_raw::<DbcHandle>(dbc) }
            .inner
            .lock()
            .unwrap()
            .connection_state = ConnectionState::Connected;
        let mut desc: SqlHandle = SQL_NULL_HANDLE;
        assert_eq!(
            unsafe { sql_alloc_handle(SQL_HANDLE_DESC, dbc, &mut desc) },
            SQL_SUCCESS
        );
        OtherConnection { dbc, desc }
    }

    /// Force the DBC into the `Connected` state without establishing a real
    /// TDS client. Only valid for code paths that gate on `connection_state`
    /// but never touch the client — e.g. SQLPrepare's deferred prepare. Paths
    /// that take the `TdsClient` will still see `None` and must not use this.
    pub(crate) fn mark_dbc_connected(&self) {
        assert!(!self.dbc.is_null(), "mark_dbc_connected requires a DBC");
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.dbc) };
        let Ok(mut state) = dbc.inner.lock() else {
            panic!("dbc mutex poisoned");
        };
        state.connection_state = ConnectionState::Connected;
    }

    /// The implicit application row descriptor (ARD) owned by `self.stmt`.
    pub(crate) fn ard(&self) -> SqlHandle {
        self.stmt_ref().ard
    }

    /// The implicit application parameter descriptor (APD) owned by `self.stmt`.
    pub(crate) fn apd(&self) -> SqlHandle {
        self.stmt_ref().apd
    }

    /// The implicit implementation row descriptor (IRD) owned by `self.stmt`.
    pub(crate) fn ird(&self) -> SqlHandle {
        self.stmt_ref().ird
    }

    /// The implicit implementation parameter descriptor (IPD) owned by `self.stmt`.
    pub(crate) fn ipd(&self) -> SqlHandle {
        self.stmt_ref().ipd
    }

    fn stmt_ref(&self) -> &crate::handles::StmtHandle {
        assert!(!self.stmt.is_null(), "descriptor accessors require a STMT");
        unsafe { handle_from_raw::<crate::handles::StmtHandle>(self.stmt) }
    }
}

impl Drop for TestHandles {
    fn drop(&mut self) {
        unsafe {
            for stmt in self.extra_stmts.drain(..) {
                sql_free_handle(SQL_HANDLE_STMT, stmt);
            }
            if !self.stmt.is_null() {
                sql_free_handle(SQL_HANDLE_STMT, self.stmt);
            }
            for desc in self.extra_descs.drain(..) {
                sql_free_handle(SQL_HANDLE_DESC, desc);
            }
            if !self.dbc.is_null() {
                sql_free_handle(SQL_HANDLE_DBC, self.dbc);
            }
            if !self.env.is_null() {
                sql_free_handle(SQL_HANDLE_ENV, self.env);
            }
        }
    }
}

/// A second, independent connection (with one explicit descriptor already
/// allocated on it) returned by [`TestHandles::alloc_other_connection`], for
/// cross-connection rejection tests. Frees the descriptor, then the DBC, on
/// drop.
pub(crate) struct OtherConnection {
    pub(crate) dbc: SqlHandle,
    pub(crate) desc: SqlHandle,
}

impl Drop for OtherConnection {
    fn drop(&mut self) {
        unsafe {
            sql_free_handle(SQL_HANDLE_DESC, self.desc);
            sql_free_handle(SQL_HANDLE_DBC, self.dbc);
        }
    }
}

/// A running mock TDS server plus the real, connected `TdsClient` installed on
/// a DBC by [`connect_mock_server`]. Dropping it shuts the server down.
///
/// The server runs on its own dedicated Tokio runtime/thread — never the
/// DBC's own runtime — matching how a real SQL Server is a separate process
/// that never shares the driver's runtime. This is what lets a query-timeout
/// regression test tell "the timeout bounded the wait" from "the server just
/// answered quickly": the server can independently delay a response for
/// seconds while the DBC-side call is timed.
pub(crate) struct MockServer {
    address: std::net::SocketAddr,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
    server_runtime: tokio::runtime::Runtime,
    query_registry: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::QueryRegistry>>,
    connection_store: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
}

impl MockServer {
    /// Starts a mock server with its registry configured before any clients log in.
    pub(crate) fn start(configure: impl FnOnce(&mut mssql_mock_tds::QueryRegistry)) -> Self {
        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (address, shutdown_tx, server_handle, query_registry, connection_store) =
            server_runtime.block_on(async {
                let server = mssql_mock_tds::MockTdsServer::new("127.0.0.1:0")
                    .await
                    .expect("failed to start mock server");
                let address = server.local_addr();
                let registry = server.query_registry();
                let connections = server.connection_store();
                {
                    let mut registry = registry.lock().await;
                    configure(&mut registry);
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let handle = tokio::spawn(async move {
                    let _ = server.run_with_shutdown(rx).await;
                });
                (address, tx, handle, registry, connections)
            });
        Self {
            address,
            shutdown_tx: Some(shutdown_tx),
            server_handle: Some(server_handle),
            server_runtime,
            query_registry,
            connection_store,
        }
    }

    pub(crate) fn local_addr(&self) -> std::net::SocketAddr {
        self.address
    }

    /// The number of logins the server has accepted, including the one
    /// [`connect_mock_server`] made for the DBC.
    pub(crate) fn connection_count(&self) -> usize {
        self.server_runtime
            .block_on(async { self.connection_store.lock().await.count() })
    }

    pub(crate) fn register_query(&self, query: &str, response: mssql_mock_tds::QueryResponse) {
        self.server_runtime.block_on(async {
            self.query_registry.lock().await.register(query, response);
        });
    }

    pub(crate) fn register_result_sets(
        &self,
        query: &str,
        result_sets: Vec<mssql_mock_tds::ResultSetResponse>,
    ) {
        self.server_runtime.block_on(async {
            self.query_registry
                .lock()
                .await
                .register_result_sets(query, result_sets);
        });
    }

    /// Registers a delay for the server's answer to the TDS Transaction
    /// Manager `Begin` request — the implicit transaction begin an
    /// autocommit-off connection issues before its first statement. Lets a
    /// test prove `SQL_ATTR_QUERY_TIMEOUT` bounds that step specifically,
    /// the same way [`connect_mock_server`]'s `response` bounds a query.
    pub(crate) fn set_tm_begin_delay(&self, delay: std::time::Duration) {
        self.server_runtime.block_on(async {
            self.query_registry.lock().await.register(
                mssql_mock_tds::TM_BEGIN_DELAY_KEY,
                mssql_mock_tds::QueryResponse::select_one().with_delay(delay),
            );
        });
    }

    pub(crate) fn set_tm_end_delay(&self, commit: bool, delay: std::time::Duration) {
        let key = if commit {
            mssql_mock_tds::TM_COMMIT_DELAY_KEY
        } else {
            mssql_mock_tds::TM_ROLLBACK_DELAY_KEY
        };
        self.register_query(
            key,
            mssql_mock_tds::QueryResponse::select_one().with_delay(delay),
        );
    }

    /// `(RequestType, XACT_FLAGS)` of every TransactionManager request.
    pub(crate) fn transaction_manager_requests(&self) -> Vec<(u16, Option<u8>)> {
        self.server_runtime.block_on(async {
            let store = self.connection_store.lock().await;
            store
                .all()
                .values()
                .flat_map(|info| info.transaction_manager_requests.iter().copied())
                .collect()
        })
    }

    /// The ALL_HEADERS transaction descriptor of every batch and RPC.
    pub(crate) fn request_transaction_descriptors(&self) -> Vec<u64> {
        self.server_runtime.block_on(async {
            let store = self.connection_store.lock().await;
            store
                .all()
                .values()
                .flat_map(|info| info.transaction_descriptor_headers.iter().map(|h| h.0))
                .collect()
        })
    }

    /// Registers a delay for the server's answer to any RPC request that
    /// matched no specific registration.
    ///
    /// The substring match `connect_mock_server`'s `query` relies on can only
    /// address RPCs whose wire text the test chooses (`sp_prepexec`'s `@stmt`).
    /// Catalog procedures, `sp_datatype_info_100` and
    /// `sp_describe_undeclared_parameters` are named by the driver in lower
    /// case, so this is how a test holds *those* responses back long enough to
    /// prove `SQL_ATTR_QUERY_TIMEOUT` bounds the RPC itself.
    pub(crate) fn set_rpc_delay(&self, delay: std::time::Duration) {
        self.server_runtime.block_on(async {
            self.query_registry.lock().await.register(
                mssql_mock_tds::RPC_DELAY_KEY,
                mssql_mock_tds::QueryResponse::select_one().with_delay(delay),
            );
        });
    }

    /// Registers a delay for the server's answer to every later login, which
    /// stalls a secondary connection's handshake while the DBC's own session
    /// stays usable.
    pub(crate) fn set_login_delay(&self, delay: std::time::Duration) {
        self.server_runtime.block_on(async {
            self.query_registry.lock().await.register(
                mssql_mock_tds::LOGIN_DELAY_KEY,
                mssql_mock_tds::QueryResponse::select_one().with_delay(delay),
            );
        });
    }
}

/// Arms `stmt` with a pending `sp_unprepare` that will actually reach the wire.
///
/// `flush_pending_unprepare` runs before every statement-scoped operation and
/// is best-effort for non-cancellation errors: it logs a failure — including a
/// timeout — and returns normally. That is why each call site re-checks the budget
/// afterwards, and it is the only step whose timeout can be *survived*, so it
/// is the one way a test can reach those "budget exhausted before the statement
/// could be sent" arms deterministically rather than by racing a stopwatch.
///
/// `TdsClient::unprepare` skips the round trip when it holds no handle for the
/// id, so the handle is registered on the live client and the id it issues is
/// parked on the statement.
pub(crate) fn arm_pending_unprepare(
    dbc: &crate::handles::dbc::DbcHandle,
    stmt: &crate::handles::StmtHandle,
) {
    let statement_id = {
        let mut dbc_state = dbc.inner.lock().unwrap();
        dbc_state
            .wire
            .client_mut_for_test()
            .expect("connect_mock_server installs a live client")
            .register_prepared_handle_for_test(1)
    };
    stmt.inner.lock().unwrap().pending_unprepare = Some(statement_id);
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.server_handle.take() {
            let _ = self.server_runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(2), handle).await
            });
        }
    }
}

/// A `SELECT 1` padded with a comment to exactly `len` UTF-16 units, and a
/// buffer holding it followed by a different statement and a terminator. A
/// driver that reads anything other than exactly `len` units sees different
/// text; the terminator keeps a mistaken `SQL_NTS` scan in bounds.
pub(crate) fn padded_statement_text(len: usize) -> (String, Vec<SqlWChar>) {
    const PREFIX: &str = "SELECT 1 /*";
    const SUFFIX: &str = "*/";
    let fill = len - PREFIX.len() - SUFFIX.len();
    let text = format!("{PREFIX}{}{SUFFIX}", "x".repeat(fill));
    let buffer = text
        .encode_utf16()
        .chain(" SELECT 2\0".encode_utf16())
        .collect();
    (text, buffer)
}

/// Starts a mock TDS server registered to answer `query` with `response`,
/// then connects a real `TdsClient` to it over a real TCP socket (via `dbc`'s
/// own runtime) and installs it as `dbc`'s active, connected client — so a
/// unit test can drive the real `SQLExecute` / `SQLExecDirectW` code path
/// against a genuinely slow (or fast) server response instead of a scripted,
/// instantaneous one.
///
/// Keep the returned [`MockServer`] alive for the duration of the test; it
/// shuts the server down on drop.
pub(crate) fn connect_mock_server(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
) -> MockServer {
    connect_mock_server_with_trailing_info(dbc, query, response, Vec::new())
}

/// [`connect_mock_server`], with info tokens emitted after the response's last
/// row instead of before its first — where SQL Server puts an aggregate
/// warning, and the only placement a driver's terminal read-ahead can observe.
pub(crate) fn connect_mock_server_with_trailing_info(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
    trailing_info: Vec<mssql_mock_tds::InfoMessage>,
) -> MockServer {
    connect_mock_server_configured(dbc, query, response, trailing_info, None, false)
}

pub(crate) fn connect_mock_server_with_json_ack(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
    json_ack: Option<Vec<u8>>,
) -> MockServer {
    connect_mock_server_configured(dbc, query, response, Vec::new(), json_ack, false)
}

/// [`connect_mock_server`] through a relay that splits every server packet into
/// packets of the size the mock negotiates. The mock writes a whole response as
/// one packet, so without the relay no value can span a packet boundary.
pub(crate) fn connect_mock_server_in_packets(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
) -> MockServer {
    // The mock's u16 packet length wraps past 64 KiB, which the relay would
    // read as a shorter packet and desynchronize on.
    let packet_len = mssql_mock_tds::protocol::build_query_result(&response).len();
    assert!(
        packet_len <= usize::from(u16::MAX),
        "a {packet_len}-byte mock response cannot be framed as one TDS packet"
    );
    connect_mock_server_configured(dbc, query, response, Vec::new(), None, true)
}

/// Connects to the mock through a relay that stamps each server packet with `spid`.
pub(crate) fn connect_mock_server_with_spid(
    dbc: &crate::handles::dbc::DbcHandle,
    spid: u16,
) -> MockServer {
    let server = MockServer::start(|_| {});
    let addr = start_packet_relay(&server.server_runtime, server.local_addr(), Some(spid));
    connect_mock_client(dbc, addr, Default::default());
    server
}

/// Listens for clients and connects each to `server_addr` through
/// [`relay_in_packets`]; returns the address to connect to.
fn start_packet_relay(
    runtime: &tokio::runtime::Runtime,
    server_addr: std::net::SocketAddr,
    spid: Option<u16>,
) -> std::net::SocketAddr {
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to start the packet relay");
        let relay_addr = listener.local_addr().expect("relay address");
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = tokio::net::TcpStream::connect(server_addr)
                    .await
                    .expect("relay failed to reach the mock server");
                let (mut client_read, client_write) = client.into_split();
                let (server_read, mut server_write) = server.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                });
                tokio::spawn(relay_in_packets(
                    server_read,
                    client_write,
                    mssql_mock_tds::protocol::MAX_PACKET_SIZE,
                    spid,
                ));
            }
        });
        relay_addr
    })
}

/// Copies server-to-client TDS packets, re-framing any body longer than
/// `max_packet_size` into consecutive packets whose `EOM` bit is set only on
/// the last (MS-TDS 2.2.3.1.2) and whose packet ids keep counting.
async fn relay_in_packets(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    max_packet_size: usize,
    spid: Option<u16>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut header = [0_u8; 8];
    loop {
        from.read_exact(&mut header).await?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let mut body = vec![0; length.saturating_sub(header.len())];
        from.read_exact(&mut body).await?;
        if let Some(spid) = spid {
            header[4..6].copy_from_slice(&spid.to_be_bytes());
        }
        if body.len() + header.len() <= max_packet_size {
            to.write_all(&header).await?;
            to.write_all(&body).await?;
            continue;
        }
        let pieces = body.chunks(max_packet_size - header.len());
        let last = pieces.len() - 1;
        for (index, piece) in pieces.enumerate() {
            let mut piece_header = header;
            if index != last {
                piece_header[1] &= !0x01;
            }
            piece_header[2..4].copy_from_slice(&((piece.len() + 8) as u16).to_be_bytes());
            piece_header[6] = header[6].wrapping_add(index as u8);
            to.write_all(&piece_header).await?;
            to.write_all(piece).await?;
        }
    }
}

fn connect_mock_server_configured(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
    trailing_info: Vec<mssql_mock_tds::InfoMessage>,
    json_ack: Option<Vec<u8>>,
    relay: bool,
) -> MockServer {
    let server = MockServer::start(|registry| {
        registry.set_json_ack(json_ack);
        registry.register_with_trailing_info(query, response, trailing_info);
    });
    let client_addr = if relay {
        start_packet_relay(&server.server_runtime, server.local_addr(), None)
    } else {
        server.local_addr()
    };
    connect_mock_client(dbc, client_addr, Default::default());
    server
}

/// Installs a real mock-server connection on a DBC with the given client settings.
pub(crate) fn connect_mock_client(
    dbc: &DbcHandle,
    client_addr: std::net::SocketAddr,
    mut context: mssql_tds::connection::client_context::ClientContext,
) {
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};

    let datasource = format!("tcp:{},{}", client_addr.ip(), client_addr.port());
    context.set_connection_trace(std::sync::Arc::clone(&dbc.trace));
    context.user_name = "sa".to_string();
    context.password = "unused-by-the-mock-server".to_string();
    context.database = "master".to_string();
    context.encryption_options = EncryptionOptions {
        mode: EncryptionSetting::PreferOff,
        trust_server_certificate: true,
        host_name_in_cert: None,
        server_certificate: None,
    };

    let provider = TdsConnectionProvider {};
    let client = dbc
        .runtime
        .block_on(provider.create_client(context, &datasource, None))
        .expect("mock client failed to connect");

    let mut state = dbc.inner.lock().unwrap();
    state.wire.install(client);
    state.connection_state = ConnectionState::Connected;
}

/// Counts heap allocations made on the current thread inside
/// [`allocations_during`], so a test can prove a path allocates nothing.
/// Every other allocation passes straight through to the system allocator.
///
/// Not installed under Miri: on Windows, std's `System` allocator reads a
/// header just before the pointer it returned, which Stacked Borrows rejects
/// once a wrapper sits between it and the allocation, failing every test in
/// the binary at teardown.
#[cfg(not(miri))]
struct CountingAllocator;

#[cfg(not(miri))]
thread_local! {
    static COUNTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(not(miri))]
impl CountingAllocator {
    fn record() {
        // `try_with`: allocations during thread-local teardown are not counted
        // rather than panicking inside the allocator.
        if COUNTING.try_with(std::cell::Cell::get).unwrap_or(false) {
            let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        }
    }
}

// SAFETY: every method forwards unchanged to `System`, which upholds the
// `GlobalAlloc` contract; the counters are const-initialized thread-locals
// without destructors, so touching them never allocates or re-enters.
#[cfg(not(miri))]
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::record();
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::record();
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Self::record();
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
}

#[cfg(not(miri))]
#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Runs `f` and returns how many allocations and reallocations it made on this
/// thread, or `None` under Miri, where nothing is counted. Allocations by other
/// threads are not counted.
#[cfg(not(miri))]
pub(crate) fn allocations_during<R>(f: impl FnOnce() -> R) -> (R, Option<usize>) {
    ALLOCATIONS.with(|count| count.set(0));
    COUNTING.with(|counting| counting.set(true));
    let result = f();
    COUNTING.with(|counting| counting.set(false));
    (result, Some(ALLOCATIONS.with(std::cell::Cell::get)))
}

#[cfg(miri)]
pub(crate) fn allocations_during<R>(f: impl FnOnce() -> R) -> (R, Option<usize>) {
    (f(), None)
}
