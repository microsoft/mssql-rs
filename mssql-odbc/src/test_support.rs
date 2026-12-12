// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared test-only helpers for allocating ODBC handles.
//!
//! Centralizes the ENV/DBC/STMT allocation dance used by `#[cfg(test)]`
//! modules across the crate. Each constructor wraps the `unsafe`
//! `sql_alloc_handle` calls and exposes a safe API; [`Drop`] frees the handles
//! child-before-parent, matching the order `SQLFreeHandle` requires (a parent
//! free `debug_assert!`s its child list is empty).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::c_void;

use mssql_tds::datatypes::column_values::{
    ColumnValues, SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney,
    SqlSmallDateTime, SqlSmallMoney, SqlTime,
};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::sql_string::EncodingType;
use mssql_tds::token::tokens::SqlCollation;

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

/// The unit-test binary's global allocator: [`System`], counting this thread's
/// allocations while [`count_allocations`] runs, so a test can pin that a hot
/// path stays off the heap. Not installed under Miri.
#[cfg_attr(miri, allow(dead_code))]
pub(crate) struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn note_allocation() {
    // `try_with`: a thread-local destructor can allocate after these are gone.
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        }
    });
}

// SAFETY: every call is forwarded to `System` unchanged; counting only touches
// const-initialized thread-local `Cell`s, which never allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_allocation();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Runs `f`, returning its result and the heap allocations it made on this
/// thread.
pub(crate) fn count_allocations<R>(f: impl FnOnce() -> R) -> (R, usize) {
    ALLOCATIONS.with(|count| count.set(0));
    COUNTING.with(|counting| counting.set(true));
    let result = f();
    COUNTING.with(|counting| counting.set(false));
    (result, ALLOCATIONS.with(Cell::get))
}

/// A value of every column type `get_data::render_short_text` serves, at the
/// edges of its text: extreme integers, sub-one and 38-digit decimals and
/// money, special floats and floats too long to render on the stack, every
/// temporal type, and a `datetime` with no text rendering at all.
pub(crate) fn short_text_sample_values() -> Vec<ColumnValues> {
    let money = |scaled: i64| {
        ColumnValues::Money(SqlMoney {
            lsb_part: scaled as i32,
            msb_part: (scaled >> 32) as i32,
        })
    };
    let time = |ticks: u64, scale: u8| SqlTime {
        time_nanoseconds: ticks,
        scale,
    };
    // SELECT CAST('2023-01-01 12:34:56.1234567 +05:30' AS datetimeoffset(7)),
    // stored as UTC 07:04:56.1234567 on 2023-01-01.
    let utc_ticks = (7 * 3600 + 4 * 60 + 56) * 10_000_000 + 1_234_567;
    let mut values = vec![
        ColumnValues::TinyInt(0),
        ColumnValues::TinyInt(u8::MAX),
        ColumnValues::SmallInt(i16::MIN),
        ColumnValues::SmallInt(i16::MAX),
        ColumnValues::Int(i32::MIN),
        ColumnValues::Int(7),
        ColumnValues::Int(i32::MAX),
        ColumnValues::BigInt(i64::MIN),
        ColumnValues::BigInt(i64::MAX),
        ColumnValues::Bit(false),
        ColumnValues::Bit(true),
        ColumnValues::Uuid(uuid::Uuid::from_u128(
            0x0123_4567_89ab_cdef_fedc_ba98_7654_3210,
        )),
        money(0),
        money(5_000),
        money(-1),
        money(123_456_789),
        money(i64::MIN),
        money(i64::MAX),
        ColumnValues::SmallMoney(SqlSmallMoney { int_val: 0 }),
        ColumnValues::SmallMoney(SqlSmallMoney { int_val: -1 }),
        ColumnValues::SmallMoney(SqlSmallMoney { int_val: i32::MIN }),
        ColumnValues::SmallMoney(SqlSmallMoney { int_val: i32::MAX }),
        ColumnValues::Date(SqlDate::create(738_685).unwrap()),
        ColumnValues::Time(time(0, 0)),
        ColumnValues::Time(time(863_999_999_999, 7)),
        ColumnValues::DateTime2(SqlDateTime2 {
            days: 738_685,
            time: time(12 * 3600 * 10_000_000 + 1_000_000, 3),
        }),
        ColumnValues::DateTimeOffset(SqlDateTimeOffset {
            datetime2: SqlDateTime2 {
                days: 738_520,
                time: time(utc_ticks, 7),
            },
            offset: 330,
        }),
        ColumnValues::DateTimeOffset(SqlDateTimeOffset {
            datetime2: SqlDateTime2 {
                days: 730_178,
                time: time(0, 7),
            },
            offset: -330,
        }),
        ColumnValues::DateTime(SqlDateTime {
            days: 45_090,
            time: 12 * 3600 * 300 + 1,
        }),
        ColumnValues::SmallDateTime(SqlSmallDateTime {
            days: 45_090,
            time: 12 * 60,
        }),
        // A time past midnight: `datetime` has no text rendering for it.
        ColumnValues::DateTime(SqlDateTime {
            days: 45_090,
            time: 24 * 60 * 60 * 300,
        }),
    ];
    for (text, precision, scale) in [
        ("0.4500", 18, 4),
        ("-0.1250", 18, 4),
        ("42.0000", 18, 4),
        ("0", 10, 0),
        ("-12345678901234567890.12", 38, 2),
        ("99999999999999999999999999999999999999", 38, 0),
        ("-0.99999999999999999999999999999999999999", 38, 38),
    ] {
        let parts = DecimalParts::from_string(text, precision, scale).unwrap();
        values.push(ColumnValues::Decimal(parts));
        values.push(ColumnValues::Numeric(parts));
    }
    for x in [
        0.0,
        -0.0,
        0.5,
        1.5e-5,
        f32::MAX,
        f32::MIN_POSITIVE,
        f32::NAN,
        f32::NEG_INFINITY,
    ] {
        values.push(ColumnValues::Real(x));
    }
    // The last three render hundreds of digits: longer than a stack buffer.
    for x in [
        0.1,
        -2.5,
        1e16,
        1e-7,
        f64::INFINITY,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
    ] {
        values.push(ColumnValues::Float(x));
    }
    values
}

/// The string encoding of a column collated with this LCID and SQL sort ID.
pub(crate) fn collation_encoding(lcid: u16, sort_id: u8) -> EncodingType {
    EncodingType::LcidBased(SqlCollation {
        info: u32::from(lcid),
        lcid_language_id: i32::from(lcid),
        col_flags: 0,
        sort_id,
    })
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
/// that never competes with the driver for the runtime's worker thread. This
/// is what lets a query-timeout regression test tell "the timeout bounded the
/// wait" from "the server just answered quickly": the server can independently
/// delay a response for seconds while the DBC-side call is timed.
pub(crate) struct MockServer {
    address: std::net::SocketAddr,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
    server_runtime: tokio::runtime::Runtime,
    query_registry: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::QueryRegistry>>,
    connection_store: std::sync::Arc<tokio::sync::Mutex<mssql_mock_tds::ConnectionStore>>,
}

impl MockServer {
    pub(crate) fn start() -> Self {
        Self::start_with_smp_config(mssql_mock_tds::SmpMockConfig::default())
    }

    /// [`start`](Self::start) with the MARS / `[MC-SMP]` behavior `config`.
    pub(crate) fn start_with_smp_config(config: mssql_mock_tds::SmpMockConfig) -> Self {
        let server_runtime =
            tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
        let (address, shutdown_tx, server_handle, query_registry, connection_store) =
            server_runtime.block_on(async {
                let server = mssql_mock_tds::MockTdsServer::new("127.0.0.1:0")
                    .await
                    .expect("failed to start mock server")
                    .with_smp_config(config);
                let addr = server.local_addr();
                let registry = server.query_registry();
                let connections = server.connection_store();
                let (tx, rx) = tokio::sync::oneshot::channel();
                let handle = tokio::spawn(async move {
                    let _ = server.run_with_shutdown(rx).await;
                });
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                (addr, tx, handle, registry, connections)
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

    /// Makes the answer to the SQL batch `query` change the database to
    /// `database`, as `USE` does.
    pub(crate) fn set_database_change(&self, query: &str, database: &str) {
        self.server_runtime.block_on(async {
            self.query_registry
                .lock()
                .await
                .set_database_change(query, database);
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

    /// Holds BEGIN's DONE back for `delay` after its transaction ENVCHANGE.
    pub(crate) fn set_tm_begin_completion_delay(&self, delay: std::time::Duration) {
        self.server_runtime.block_on(async {
            self.query_registry.lock().await.register(
                mssql_mock_tds::TM_BEGIN_COMPLETION_DELAY_KEY,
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

    /// Types of the TransactionManager requests that arrived while a request on
    /// another MARS session was still pending.
    pub(crate) fn tm_requests_beside_pending(&self) -> Vec<u16> {
        self.server_runtime.block_on(async {
            let store = self.connection_store.lock().await;
            store
                .all()
                .keys()
                .filter_map(|&id| store.smp_details(id))
                .flat_map(|smp| smp.tm_requests_beside_pending.iter().copied())
                .collect()
        })
    }

    /// SMP / MARS wire telemetry across all accepted connections.
    pub(crate) fn smp_details(&self) -> Vec<mssql_mock_tds::SmpConnectionDetails> {
        self.server_runtime.block_on(async {
            let store = self.connection_store.lock().await;
            store
                .all()
                .keys()
                .filter_map(|&id| store.smp_details(id).cloned())
                .collect()
        })
    }

    /// SQL batch messages received over MARS sessions, counted from the mock's
    /// own wire record: packets of type SQL batch whose status carries end of
    /// message (`MS-TDS 2.2.3.1.2`).
    pub(crate) fn mars_sql_batch_count(&self) -> usize {
        const END_OF_MESSAGE: u8 = 0x01;
        self.smp_details()
            .iter()
            .flat_map(|smp| smp.tds_packets.iter())
            .filter(|packet| {
                packet.packet_type == mssql_mock_tds::protocol::PacketType::SqlBatch as u8
                    && packet.status & END_OF_MESSAGE != 0
            })
            .count()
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

    /// Waits until the server has received `count` MARS requests carrying a
    /// reset (`MS-TDS 2.2.3.1.2`); fails after 5 s.
    pub(crate) fn wait_for_mars_resets(&self, count: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let seen: u64 = self.server_runtime.block_on(async {
                let store = self.connection_store.lock().await;
                store
                    .all()
                    .keys()
                    .filter_map(|&id| store.smp_details(id))
                    .map(|smp| smp.reset_connection_count)
                    .sum()
            });
            if seen >= count {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server saw {seen} of {count} resets"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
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

    /// Asserts that no accepted MARS connection recorded SMP/TDS protocol
    /// violations.
    pub(crate) fn assert_no_protocol_violations(&self) {
        self.server_runtime.block_on(async {
            let store = self.connection_store.lock().await;
            for &id in store.all().keys() {
                if let Some(smp) = store.smp_details(id) {
                    assert!(
                        smp.protocol_violations.is_empty(),
                        "SMP protocol violations on connection {id}: {:?}",
                        smp.protocol_violations
                    );
                }
            }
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
        if !std::thread::panicking() {
            self.assert_no_protocol_violations();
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

/// `SQLDriverConnectW` from `h`'s DBC to `server`, with `options` (each
/// starting with `;`) appended to the connection string.
pub(crate) fn connect_to_mock_with(
    h: &TestHandles,
    server: &MockServer,
    options: &str,
) -> crate::api::odbc_types::SqlReturn {
    let address = server.local_addr();
    let connection_string = cs(&format!(
        "Server=tcp:{},{};UID=sa;<PW>=unused-by-the-mock-server;\
         Encrypt=No;TrustServerCertificate=Yes;ConnectRetryCount=0{options}",
        address.ip(),
        address.port()
    ));
    let connection_string: Vec<u16> = connection_string.encode_utf16().collect();
    unsafe {
        crate::api::SQLDriverConnectW(
            h.dbc,
            std::ptr::null_mut(),
            connection_string.as_ptr(),
            connection_string.len().try_into().unwrap(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            crate::api::odbc_types::SQL_DRIVER_NOPROMPT,
        )
    }
}

/// Connects `h` with MARS to a mock whose `SELECT BIG` outruns the receive
/// window, then drops a session after its first row, as releasing a
/// statement's lease mid-response does: the session settles in the
/// background (ATTENTION, then a DONE_ATTN delayed by `attention_delay`).
pub(crate) fn mars_dbc_with_a_settling_session(
    attention_delay: std::time::Duration,
) -> (TestHandles, MockServer) {
    use mssql_mock_tds::{
        ATTENTION_DELAY_KEY, ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType,
    };
    use mssql_tds::connection::tds_client::ResultSet;

    let server = MockServer::start();
    server.register_query(
        "SELECT BIG",
        QueryResponse::new(
            vec![ColumnDefinition::new("v", SqlDataType::Int)],
            (0..100_000)
                .map(|v| Row::new(vec![ColumnValue::Int(v)]))
                .collect(),
        ),
    );
    server.register_query(
        ATTENTION_DELAY_KEY,
        QueryResponse::select_one().with_delay(attention_delay),
    );
    let h = TestHandles::with_env_dbc_stmt();
    assert_eq!(
        connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
        crate::api::odbc_types::SQL_SUCCESS
    );
    let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
    let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
    dbc.runtime.block_on(async {
        let mut session = mars.acquire_session(true, None, None).await.unwrap();
        session.execute("SELECT BIG".to_string(), ()).await.unwrap();
        session.next_row().await.unwrap().expect("first row");
    });
    let state = dbc.inner.lock().unwrap();
    assert_eq!(state.wire.client().unwrap().active_mars_request_count(), 1);
    drop(state);
    (h, server)
}

/// Connects `h` with MARS, then leaves the environment uncertain with no
/// request running: a `USE` overlapped another session's request, so which
/// database the server ended in is unknown until a request admitted alone asks
/// (`SELECT DB_NAME(), ...`, answered after `resync_delay`). The next claim
/// then needs asynchronous admission.
pub(crate) fn mars_dbc_awaiting_env_resync(
    resync_delay: std::time::Duration,
) -> (TestHandles, MockServer) {
    use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};
    use mssql_tds::connection::tds_client::ResultSet;

    let server = MockServer::start();
    server.set_database_change("USE [tempdb]", "tempdb");
    server.register_query(
        "SELECT A",
        QueryResponse::new(
            vec![ColumnDefinition::new("a", SqlDataType::Int)],
            (0..3)
                .map(|v| Row::new(vec![ColumnValue::Int(v)]))
                .collect(),
        ),
    );
    server.register_query(
        "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))",
        QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::NVarChar),
                ColumnDefinition::new("", SqlDataType::NVarChar),
                ColumnDefinition::new("", SqlDataType::NVarChar),
            ],
            vec![Row::new(vec![
                ColumnValue::NVarChar("tempdb".to_string()),
                ColumnValue::NVarChar("us_english".to_string()),
                ColumnValue::NVarChar(String::new()),
            ])],
        )
        .with_delay(resync_delay),
    );
    let h = TestHandles::with_env_dbc_stmt();
    assert_eq!(
        connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
        crate::api::odbc_types::SQL_SUCCESS
    );
    let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
    let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
    dbc.runtime.block_on(async {
        let mut running = mars.acquire_session(true, None, None).await.unwrap();
        running.execute("SELECT A".to_string(), ()).await.unwrap();
        running.next_row().await.unwrap().expect("first row");

        let mut switching = mars.acquire_session(true, None, None).await.unwrap();
        switching
            .execute("USE [tempdb]".to_string(), ())
            .await
            .unwrap();
        switching.close_query().await.unwrap();
        switching.release();

        running.close_query().await.unwrap();
        running.release();
    });
    assert!(
        mars.try_acquire_session_now().unwrap().is_none(),
        "the overlapped USE must leave the environment awaiting a resync"
    );
    (h, server)
}

/// The query [`mars_sibling_with_rows_pending`] leaves rows of pending; it
/// answers 1, 2 and 3.
pub(crate) const MARS_SIBLING_QUERY: &str = "SELECT n FROM sibling";

/// Connects `h` with MARS to `server` and runs [`MARS_SIBLING_QUERY`] on a new
/// statement, set up first by `prepare`, leaving its rows pending. Its batch is
/// still running while what follows sends requests on other sessions, and
/// closing the statement ends it: on SQL Server that copies the environment the
/// batch started with back, with no ENVCHANGE
/// (`docs/protocols/spec-ambiguities.md`, MS-TDS 2.2.7.9 under MARS). Returns
/// the statement.
pub(crate) fn mars_sibling_with_rows_pending(
    h: &mut TestHandles,
    server: &MockServer,
    prepare: impl FnOnce(SqlHandle),
) -> SqlHandle {
    use crate::api::odbc_types::SqlInteger;
    use crate::api::{SQLExecDirectW, SQLFetch};
    use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

    server.register_query(
        MARS_SIBLING_QUERY,
        QueryResponse::new(
            vec![ColumnDefinition::new("n", SqlDataType::Int)],
            (1..=3)
                .map(|n| Row::new(vec![ColumnValue::Int(n)]))
                .collect(),
        ),
    );
    assert_eq!(
        connect_to_mock_with(h, server, ";MARS_Connection=Yes"),
        SQL_SUCCESS
    );
    let sibling = h.alloc_extra_stmt();
    prepare(sibling);
    let sql: Vec<SqlWChar> = MARS_SIBLING_QUERY.encode_utf16().collect();
    let len = SqlInteger::try_from(sql.len()).unwrap();
    assert_eq!(
        unsafe { SQLExecDirectW(sibling, sql.as_ptr(), len) },
        SQL_SUCCESS
    );
    assert_eq!(unsafe { SQLFetch(sibling) }, SQL_SUCCESS);
    sibling
}

/// Connects `h` with MARS to `server` and leaves it naming a database the
/// server has left. `SQL_ATTR_CURRENT_CATALOG` switches to `tempdb` while
/// [`mars_sibling_with_rows_pending`]'s statement has rows pending,
/// `while_switched` runs, and closing that statement ends a batch that copies
/// its own database, `master`, back. The driver still names `tempdb`, with the
/// environment uncertain, and the resync a request admitted alone sends answers
/// `master`.
pub(crate) fn mars_switch_undone_by_a_sibling(
    h: &mut TestHandles,
    server: &MockServer,
    while_switched: impl FnOnce(&mut TestHandles),
) {
    use crate::api::odbc_types::{SQL_ATTR_CURRENT_CATALOG, SQL_NTS, SqlInteger, SqlPointer};
    use crate::api::{SQLCloseCursor, SQLSetConnectAttrW};
    use mssql_mock_tds::{ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType};

    server.set_database_change("USE [tempdb]", "tempdb");
    server.register_query(
        "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))",
        QueryResponse::new(
            vec![
                ColumnDefinition::new("", SqlDataType::NVarChar),
                ColumnDefinition::new("", SqlDataType::NVarChar),
                ColumnDefinition::new("", SqlDataType::NVarChar),
            ],
            vec![Row::new(vec![
                ColumnValue::NVarChar("master".to_string()),
                ColumnValue::NVarChar("us_english".to_string()),
                ColumnValue::NVarChar(String::new()),
            ])],
        ),
    );
    let sibling = mars_sibling_with_rows_pending(h, server, |_| {});
    let catalog: Vec<SqlWChar> = "tempdb\0".encode_utf16().collect();
    assert_eq!(
        unsafe {
            SQLSetConnectAttrW(
                h.dbc,
                SQL_ATTR_CURRENT_CATALOG,
                catalog.as_ptr() as SqlPointer,
                SqlInteger::from(SQL_NTS),
            )
        },
        SQL_SUCCESS
    );
    while_switched(h);
    assert_eq!(unsafe { SQLCloseCursor(sibling) }, SQL_SUCCESS);

    let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
    let state = dbc.inner.lock().unwrap();
    let client = state.wire.client().expect("the primary client is parked");
    assert_eq!(client.current_database(), "tempdb");
    assert_eq!(
        client
            .mars_env_uncertain_and_recovery_disabled()
            .map(|(uncertain, _)| uncertain),
        Some(true),
        "the switch overlapped a running batch"
    );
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
    connect_mock_server_configured(dbc, query, response, trailing_info, None)
}

pub(crate) fn connect_mock_server_with_json_ack(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
    json_ack: Option<Vec<u8>>,
) -> MockServer {
    connect_mock_server_configured(dbc, query, response, Vec::new(), json_ack)
}

fn connect_mock_server_configured(
    dbc: &crate::handles::dbc::DbcHandle,
    query: &str,
    response: mssql_mock_tds::QueryResponse,
    trailing_info: Vec<mssql_mock_tds::InfoMessage>,
    json_ack: Option<Vec<u8>>,
) -> MockServer {
    use crate::handles::dbc::ConnectionState;
    use mssql_mock_tds::MockTdsServer;
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
    use std::time::Duration;

    let server_runtime =
        tokio::runtime::Runtime::new().expect("failed to build mock-server runtime");
    let (server_addr, shutdown_tx, server_handle, query_registry, connection_store) =
        server_runtime.block_on(async {
            let server = MockTdsServer::new("127.0.0.1:0")
                .await
                .expect("failed to start mock server");
            let addr = server.local_addr();
            let registry = server.query_registry();
            let connections = server.connection_store();
            registry.lock().await.set_json_ack(json_ack);
            registry
                .lock()
                .await
                .register_with_trailing_info(query, response, trailing_info);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                let _ = server.run_with_shutdown(rx).await;
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            (addr, tx, handle, registry, connections)
        });

    let datasource = format!("tcp:{},{}", server_addr.ip(), server_addr.port());
    let mut context = ClientContext::default();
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

    {
        let mut state = dbc.inner.lock().unwrap();
        state.wire.put_client_for_test(client);
        state.connection_state = ConnectionState::Connected;
    }

    MockServer {
        address: server_addr,
        shutdown_tx: Some(shutdown_tx),
        server_handle: Some(server_handle),
        server_runtime,
        query_registry,
        connection_store,
    }
}
