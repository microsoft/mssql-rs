// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mssql_mock_tds::protocol::{
    build_done_token, build_feature_ext_ack, build_login_ack, build_prelogin_response,
    build_query_result,
};
use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType, TerminalError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::api::odbc_types::*;
use crate::api::{SQLColumnsW, SQLFetch, SQLFreeStmt, SQLGetData, SQLGetTypeInfoW};
use crate::test_support::TestHandles;

type QueuedResponse = (Duration, Option<Vec<u8>>);

struct Server {
    runtime: tokio::runtime::Runtime,
    task: tokio::task::JoinHandle<()>,
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    responses: Arc<Mutex<VecDeque<QueuedResponse>>>,
}

fn packet(body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(body.len() + 8).unwrap().to_be_bytes();
    let mut result = vec![4, 1, length[0], length[1], 0, 0, 1, 0];
    result.extend_from_slice(body);
    result
}

impl Server {
    fn start(vector: bool, json: bool) -> Self {
        Self::start_recoverable(vector, json, vector)
    }

    fn start_recoverable(vector: bool, json: bool, recovered_vector: bool) -> Self {
        Self::start_with_recovery_info(vector, json, recovered_vector, false)
    }

    fn start_with_recovery_info(
        vector: bool,
        json: bool,
        recovered_vector: bool,
        recovery_info: bool,
    ) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(VecDeque::new()));
        let (address, task) = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::clone(&requests);
            let responses = Arc::clone(&responses);
            let task = tokio::spawn(async move {
                let mut connection = 0;
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let recovered = connection != 0;
                    let vector = if connection == 0 {
                        vector
                    } else {
                        recovered_vector
                    };
                    connection += 1;
                    let requests = Arc::clone(&requests);
                    let responses = Arc::clone(&responses);
                    tokio::spawn(async move {
                        let mut body = Vec::new();
                        loop {
                            let mut header = [0; 8];
                            if socket.read_exact(&mut header).await.is_err() {
                                return;
                            }
                            let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                            let start = body.len();
                            body.resize(start + length - 8, 0);
                            socket.read_exact(&mut body[start..]).await.unwrap();
                            if header[1] & 1 == 0 {
                                continue;
                            }
                            let (delay, response) = match header[0] {
                                0x12 => (Duration::ZERO, Some(build_prelogin_response().to_vec())),
                                0x10 => {
                                    let mut login = build_login_ack().to_vec();
                                    let mut features = vec![(0x01, Vec::new())];
                                    if vector {
                                        features.push((0x0E, vec![1]));
                                    }
                                    if json {
                                        features.push((0x0D, vec![1]));
                                    }
                                    login.extend_from_slice(&build_feature_ext_ack(&features));
                                    if recovered && recovery_info {
                                        login.extend_from_slice(
                                            &mssql_mock_tds::protocol::build_info_token(
                                                &mssql_mock_tds::InfoMessage::new(
                                                    5701,
                                                    10,
                                                    "recovered login warning",
                                                ),
                                            ),
                                        );
                                    }
                                    login.extend_from_slice(&build_done_token(0));
                                    (Duration::ZERO, Some(packet(&login)))
                                }
                                0x03 => {
                                    let all_headers = usize::try_from(u32::from_le_bytes(
                                        body[..4].try_into().unwrap(),
                                    ))
                                    .unwrap();
                                    let length = usize::from(u16::from_le_bytes(
                                        body[all_headers..all_headers + 2].try_into().unwrap(),
                                    ));
                                    let units = body[all_headers + 2..all_headers + 2 + length * 2]
                                        .as_chunks::<2>()
                                        .0
                                        .iter()
                                        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                                        .collect::<Vec<_>>();
                                    requests
                                        .lock()
                                        .unwrap()
                                        .push(String::from_utf16(&units).unwrap());
                                    responses
                                        .lock()
                                        .unwrap()
                                        .pop_front()
                                        .expect("unexpected catalog RPC")
                                }
                                0x06 => {
                                    requests.lock().unwrap().push("ATTENTION".into());
                                    (
                                        Duration::ZERO,
                                        Some(
                                            mssql_mock_tds::protocol::build_attention_ack_packet()
                                                .to_vec(),
                                        ),
                                    )
                                }
                                0x01 => {
                                    requests.lock().unwrap().push("SQL batch".into());
                                    responses
                                        .lock()
                                        .unwrap()
                                        .pop_front()
                                        .expect("unexpected SQL batch")
                                }
                                _ => (Duration::ZERO, Some(packet(&build_done_token(0)))),
                            };
                            body.clear();
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            if let Some(response) = response {
                                socket.write_all(&response).await.unwrap();
                            }
                        }
                    });
                }
            });
            (address, task)
        });
        Self {
            runtime,
            task,
            address,
            requests,
            responses,
        }
    }

    /// Requests VECTOR, as an application must; the mock decides whether to
    /// acknowledge it.
    fn connect(&self, h: &TestHandles) {
        self.connect_with(h, ";VectorTypeSupport=v1");
    }

    fn connect_with(&self, h: &TestHandles, options: &str) {
        let text = crate::test_support::cs(&format!(
            "Server=tcp:{},{};UID=mock;<PW>=unused;Database=master;Encrypt=no{options}",
            self.address.ip(),
            self.address.port()
        ))
        .encode_utf16()
        .chain(Some(0))
        .collect::<Vec<_>>();
        assert_eq!(
            unsafe {
                crate::api::SQLDriverConnectW(
                    h.dbc,
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    SQL_NTS,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    SQL_DRIVER_NOPROMPT,
                )
            },
            SQL_SUCCESS
        );
    }

    fn queue(&self, response: QueryResponse) {
        self.queue_delayed(response, Duration::ZERO);
    }

    fn queue_delayed(&self, response: QueryResponse, delay: Duration) {
        self.responses
            .lock()
            .unwrap()
            .push_back((delay, Some(build_query_result(&response).to_vec())));
    }

    fn queue_database_change(&self, database: &str, response: QueryResponse) {
        let units = database.encode_utf16().collect::<Vec<_>>();
        let mut change = vec![1, u8::try_from(units.len()).unwrap()];
        change.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        change.push(0);
        let mut body = vec![0xE3];
        body.extend_from_slice(&u16::try_from(change.len()).unwrap().to_le_bytes());
        body.extend_from_slice(&change);
        body.extend_from_slice(&build_query_result(&response)[8..]);
        self.responses
            .lock()
            .unwrap()
            .push_back((Duration::ZERO, Some(packet(&body))));
    }

    fn calls(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        self.runtime.block_on(async {
            let _ = (&mut self.task).await;
        });
    }
}

fn failure(number: u32) -> QueryResponse {
    QueryResponse::error_only(TerminalError::new(number, 16, "catalog error"))
}

fn empty(count: usize) -> QueryResponse {
    QueryResponse::new(
        (0..count)
            .map(|i| ColumnDefinition::new(format!("c{i}"), SqlDataType::Int))
            .collect(),
        Vec::new(),
    )
}

fn columns(h: &TestHandles, catalog: Option<&str>) -> SqlReturn {
    let text = catalog.map(|value| value.encode_utf16().chain(Some(0)).collect::<Vec<_>>());
    unsafe {
        SQLColumnsW(
            h.stmt,
            text.as_ref().map_or(std::ptr::null(), |text| text.as_ptr()),
            if catalog.is_some() { SQL_NTS } else { 0 },
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
        )
    }
}

fn close(h: &TestHandles) {
    assert_eq!(unsafe { SQLFreeStmt(h.stmt, SQL_CLOSE) }, SQL_SUCCESS);
}

#[test]
fn a_default_connection_ignores_an_unsolicited_vector_ack() {
    let server = Server::start(true, false);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect_with(&h, "");
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
    close(&h);
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
    assert_eq!(
        server.calls(),
        ["[sys].sp_columns_100", "[sys].sp_datatype_info_100"]
    );
}

#[test]
fn either_negotiated_json_or_vector_selects_modern_catalogs() {
    for (vector, json) in [(false, false), (false, true), (true, false), (true, true)] {
        let server = Server::start(vector, json);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        server.queue(empty(18));
        assert_eq!(columns(&h, None), SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        close(&h);
        server.queue(empty(19));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        let suffix = if vector || json { "170" } else { "100" };
        assert_eq!(
            server.calls(),
            [
                format!("[sys].sp_columns_{suffix}"),
                format!("[sys].sp_datatype_info_{suffix}"),
            ]
        );
    }
}

#[test]
fn json_ack_selects_modern_catalogs_with_vector_off() {
    let server = Server::start(false, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect_with(&h, ";VectorTypeSupport=off");
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    close(&h);
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(
        server.calls(),
        ["[sys].sp_columns_170", "[sys].sp_datatype_info_170"]
    );
}

#[test]
fn missing_columns_are_cached_per_exact_database_and_independently_of_type_info() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue(failure(2812));
    server.queue(empty(18));
    assert_eq!(columns(&h, Some("db]a")), SQL_SUCCESS);
    close(&h);
    for database in ["db_b", "db]a"] {
        server.queue(empty(18));
        assert_eq!(columns(&h, Some(database)), SQL_SUCCESS);
        close(&h);
    }
    server.queue(empty(19));
    assert_eq!(
        unsafe { SQLGetTypeInfoW(h.stmt, SQL_ALL_TYPES) },
        SQL_SUCCESS
    );
    assert_eq!(
        server.calls(),
        [
            "[db]]a].sys.sp_columns_170",
            "[db]]a].sys.sp_columns_100",
            "[db_b].sys.sp_columns_170",
            "[db]]a].sys.sp_columns_100",
            "[sys].sp_datatype_info_170",
        ]
    );
}

#[test]
fn permission_errors_do_not_fallback_or_poison_the_cache() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    for _ in 0..2 {
        server.queue(failure(229));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_ERROR);
        let state =
            unsafe { crate::handles::handle_from_raw::<crate::handles::StmtHandle>(h.stmt) }
                .inner
                .lock()
                .unwrap();
        assert_eq!(state.diag_records.last().unwrap().native_error, 229);
    }
    assert_eq!(server.calls(), ["[sys].sp_datatype_info_170"; 2]);
}

#[test]
fn empty_legacy_type_info_is_not_replaced_with_a_synthetic_json_row() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue(failure(2812));
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
    close(&h);
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
    assert_eq!(
        server.calls(),
        [
            "[sys].sp_datatype_info_170",
            "[sys].sp_datatype_info_100",
            "[sys].sp_datatype_info_100",
        ]
    );
}

#[test]
fn modern_type_info_preserves_json_size_and_case_sensitivity() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    let mut response = empty(19);
    response.columns[0] = ColumnDefinition::new("TYPE_NAME", SqlDataType::NVarChar);
    let mut values = vec![ColumnValue::Int(0); 19];
    values[0] = ColumnValue::NVarChar("json".into());
    values[1] = ColumnValue::Int(i32::from(SQL_SS_JSON));
    values[2] = ColumnValue::Int(i32::MAX);
    values[7] = ColumnValue::Int(1);
    response.rows.push(Row::new(values));
    server.queue(response);
    assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
    for (ordinal, expected) in [(2, i32::from(SQL_SS_JSON)), (3, i32::MAX), (8, 1)] {
        let mut value = 0i32;
        let mut indicator = 0;
        assert_eq!(
            unsafe {
                SQLGetData(
                    h.stmt,
                    ordinal,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    4,
                    &mut indicator,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(value, expected);
        assert_eq!(indicator, 4);
    }
    assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
}

#[test]
fn recovery_cache_forgets_old_sessions_but_preserves_database_entries_within_a_session() {
    let mut cache = CatalogProcedureCache::default();
    let first = uuid::Uuid::new_v4();
    let next = uuid::Uuid::new_v4();
    assert!(!cache.select(first, "master", Procedure::Columns));
    cache.remember(first, "master".into(), Procedure::Columns);
    assert!(!cache.select(first, "db_b", Procedure::Columns));
    assert!(cache.select(first, "master", Procedure::Columns));
    assert!(!cache.select(first, "master", Procedure::TypeInfo));
    assert!(!cache.select(next, "master", Procedure::Columns));
    cache.remember(first, "master".into(), Procedure::Columns);
    assert!(!cache.select(next, "master", Procedure::Columns));
}

#[test]
fn session_recovery_reselects_catalogs_before_sending_on_the_new_session() {
    for recovered_vector in [false, true] {
        let server = Server::start_recoverable(true, false, recovered_vector);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        server.queue(failure(2812));
        server.queue(empty(19));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        close(&h);
        let dbc = unsafe { crate::handles::handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .client_mut_for_test()
            .unwrap()
            .mark_connection_dead();
        server.queue(empty(19));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        assert_eq!(
            server.calls(),
            [
                "[sys].sp_datatype_info_170",
                "[sys].sp_datatype_info_100",
                if recovered_vector {
                    "[sys].sp_datatype_info_170"
                } else {
                    "[sys].sp_datatype_info_100"
                },
            ]
        );
    }
}

/// `SQLBindParameter`'s vector check reads the version the DBC stores, while
/// msodbcsql asks the live connection (`ISVECTORSUPPORTED`, `sqlcprot.h:1555`).
/// Returning a lease republishes it, so a recovered session without the
/// acknowledgement refuses the next vector bind with `07006`.
#[test]
fn session_recovery_republishes_the_vector_version_for_binding() {
    use crate::api::SQLBindParameter;
    use crate::api::sqlstate::SQLSTATE_07006;
    use crate::conversion::vector::buffer_size;
    for recovered_vector in [true, false] {
        let server = Server::start_recoverable(true, false, recovered_vector);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        let dbc = unsafe { crate::handles::handle_from_raw::<DbcHandle>(h.dbc) };
        assert_eq!(dbc.negotiated_vector_version(), 1);
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .client_mut_for_test()
            .unwrap()
            .mark_connection_dead();
        server.queue(empty(19));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        close(&h);
        assert_eq!(
            dbc.negotiated_vector_version(),
            u8::from(recovered_vector),
            "recovered_vector={recovered_vector}"
        );

        let mut struct_bytes = [0u8; 32];
        let mut indicator = buffer_size(3) as SqlLen;
        let rc = unsafe {
            SQLBindParameter(
                h.stmt,
                1,
                SQL_PARAM_INPUT,
                SQL_C_SS_VECTOR,
                SQL_SS_VECTOR,
                buffer_size(3) as SqlULen,
                0,
                struct_bytes.as_mut_ptr().cast(),
                buffer_size(3) as SqlLen,
                &mut indicator,
            )
        };
        if recovered_vector {
            assert_eq!(rc, SQL_SUCCESS);
        } else {
            assert_eq!(rc, SQL_ERROR);
            let stmt =
                unsafe { crate::handles::handle_from_raw::<crate::handles::StmtHandle>(h.stmt) };
            assert_eq!(
                stmt.inner.lock().unwrap().diag_records[0].sql_state,
                SQLSTATE_07006
            );
        }
    }
}

#[test]
fn reconnecting_the_same_odbc_handle_forgets_missing_catalog_procedures() {
    let server = Server::start(true, true);
    let mut h = TestHandles::with_env_dbc();
    server.connect(&h);
    let stmt = h.alloc_extra_stmt();
    server.queue(failure(2812));
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(stmt) }, SQL_NO_DATA);
    assert_eq!(h.free_extra_stmt(stmt), SQL_SUCCESS);
    assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
    server.connect(&h);
    let stmt = h.alloc_extra_stmt();
    server.queue(empty(19));
    assert_eq!(unsafe { SQLGetTypeInfoW(stmt, SQL_SS_JSON) }, SQL_SUCCESS);
    assert_eq!(unsafe { SQLFetch(stmt) }, SQL_NO_DATA);
    assert_eq!(
        server.calls(),
        [
            "[sys].sp_datatype_info_170",
            "[sys].sp_datatype_info_100",
            "[sys].sp_datatype_info_170",
        ]
    );
}

#[test]
fn an_empty_modern_catalog_is_not_cached_as_missing() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    for _ in 0..2 {
        server.queue(empty(19));
        assert_eq!(unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }, SQL_SUCCESS);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        close(&h);
    }

    assert_eq!(server.calls(), ["[sys].sp_datatype_info_170"; 2]);
}

#[test]
fn database_envchange_selects_and_restores_the_effective_database_cache() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue(failure(2812));
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    close(&h);
    for database in ["db_b", "master"] {
        server.queue_database_change(database, empty(18));
        assert_eq!(columns(&h, None), SQL_SUCCESS);
        close(&h);
    }
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    assert_eq!(
        server.calls(),
        [
            "[sys].sp_columns_170",
            "[sys].sp_columns_100",
            "[sys].sp_columns_100",
            "[sys].sp_columns_170",
            "[sys].sp_columns_100",
        ]
    );
}

#[test]
fn missing_modern_with_database_change_still_retries_legacy() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue_database_change("db_b", failure(2812));
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    close(&h);
    server.queue(empty(18));
    assert_eq!(columns(&h, None), SQL_SUCCESS);
    assert_eq!(
        server.calls(),
        [
            "[sys].sp_columns_170",
            "[sys].sp_columns_100",
            "[sys].sp_columns_170",
        ]
    );
}

#[test]
fn empty_catalog_tracks_the_effective_database_after_envchange() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue(failure(2812));
    server.queue(empty(18));
    assert_eq!(columns(&h, Some("")), SQL_SUCCESS);
    close(&h);
    server.queue_database_change("db_b", empty(18));
    assert_eq!(columns(&h, Some("")), SQL_SUCCESS);
    close(&h);
    server.queue(empty(18));
    assert_eq!(columns(&h, Some("")), SQL_SUCCESS);
    assert_eq!(
        server.calls(),
        [
            "[sys].sp_columns_170",
            "[sys].sp_columns_100",
            "[sys].sp_columns_100",
            "[sys].sp_columns_170",
        ]
    );
}

#[test]
fn escaped_and_literal_catalog_names_share_the_effective_database_cache() {
    let server = Server::start(true, true);
    let h = TestHandles::with_env_dbc_stmt();
    server.connect(&h);
    server.queue(failure(2812));
    server.queue(empty(18));
    assert_eq!(columns(&h, Some(r"db\_a")), SQL_SUCCESS);
    close(&h);
    server.queue(empty(18));
    assert_eq!(columns(&h, Some("db_a")), SQL_SUCCESS);
    assert_eq!(
        server.calls(),
        [
            "[db_a].sys.sp_columns_170",
            "[db_a].sys.sp_columns_100",
            "[db_a].sys.sp_columns_100",
        ]
    );
}

#[test]
fn recovery_login_info_survives_reselection_and_missing_procedure_fallback() {
    for missing in [false, true] {
        let server = Server::start_with_recovery_info(true, true, true, true);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        let dbc = unsafe { crate::handles::handle_from_raw::<DbcHandle>(h.dbc) };
        dbc.inner
            .lock()
            .unwrap()
            .wire
            .client_mut_for_test()
            .unwrap()
            .mark_connection_dead();
        if missing {
            server.queue(failure(2812));
        }
        server.queue(empty(19));
        assert_eq!(
            unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) },
            SQL_SUCCESS_WITH_INFO
        );
        let stmt = unsafe { crate::handles::handle_from_raw::<crate::handles::StmtHandle>(h.stmt) };
        let state = stmt.inner.lock().unwrap();
        assert_eq!(state.diag_records.len(), 1);
        assert_eq!(state.diag_records[0].native_error, 5701);
    }
}
#[test]
fn delayed_catalog_timeout_drains_attention_before_sql_on_the_same_connection() {
    for type_info in [false, true] {
        let server = Server::start(true, true);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        let dbc = unsafe { crate::handles::handle_from_raw::<DbcHandle>(h.dbc) };
        let connection = || {
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .client_mut_for_test()
                .unwrap()
                .client_connection_id()
        };
        let original_connection = connection();
        assert_eq!(
            unsafe {
                crate::api::SQLSetStmtAttrW(h.stmt, SQL_ATTR_QUERY_TIMEOUT, 1usize as SqlPointer, 0)
            },
            SQL_SUCCESS
        );
        // Withhold the catalog response until the client sends ATTENTION.
        server
            .responses
            .lock()
            .unwrap()
            .push_back((Duration::ZERO, None));
        let started = Instant::now();
        assert_eq!(
            if type_info {
                unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }
            } else {
                columns(&h, None)
            },
            SQL_ERROR
        );
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        {
            let stmt =
                unsafe { crate::handles::handle_from_raw::<crate::handles::StmtHandle>(h.stmt) };
            let state = stmt.inner.lock().unwrap();
            assert_eq!(state.diag_records[0].sql_state, *b"HYT00");
        }

        server.queue(QueryResponse::new(
            vec![ColumnDefinition::new("answer", SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(42)])],
        ));
        let sql = "SELECT 42".encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            unsafe { crate::api::SQLExecDirectW(h.stmt, sql.as_ptr(), sql.len() as i32) },
            SQL_SUCCESS
        );
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_SUCCESS);
        let mut answer = 0i32;
        let mut length = 0;
        assert_eq!(
            unsafe {
                SQLGetData(
                    h.stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut answer as *mut i32).cast(),
                    4,
                    &mut length,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(answer, 42);
        assert_eq!(length, 4);
        assert_eq!(unsafe { SQLFetch(h.stmt) }, SQL_NO_DATA);
        assert_eq!(connection(), original_connection);
        assert_eq!(
            server.calls(),
            [
                if type_info {
                    "[sys].sp_datatype_info_170"
                } else {
                    "[sys].sp_columns_170"
                },
                "ATTENTION",
                "SQL batch",
            ]
        );
    }
}

#[test]
fn missing_procedure_fallback_does_not_restart_an_exhausted_budget() {
    for type_info in [false, true] {
        let server = Server::start(true, true);
        let h = TestHandles::with_env_dbc_stmt();
        server.connect(&h);
        for (attribute, value) in [
            (SQL_ATTR_QUERY_TIMEOUT, 1),
            (SQL_ATTR_MAX_LENGTH, MIN_TEXT_SIZE),
        ] {
            assert_eq!(
                unsafe { crate::api::SQLSetStmtAttrW(h.stmt, attribute, value as SqlPointer, 0) },
                SQL_SUCCESS
            );
        }
        // Each request fits its one-second allowance; together they exhaust
        // the original budget before the missing-procedure retry.
        let delay = Duration::from_millis(600);
        server.queue_delayed(QueryResponse::new(Vec::new(), Vec::new()), delay);
        server.queue_delayed(failure(2812), delay);
        server.queue(empty(if type_info { 19 } else { 18 }));
        let started = Instant::now();
        assert_eq!(
            if type_info {
                unsafe { SQLGetTypeInfoW(h.stmt, SQL_SS_JSON) }
            } else {
                columns(&h, None)
            },
            SQL_ERROR
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
        let stmt = unsafe { crate::handles::handle_from_raw::<crate::handles::StmtHandle>(h.stmt) };
        assert_eq!(
            stmt.inner.lock().unwrap().diag_records[0].sql_state,
            *b"HYT00"
        );
        assert_eq!(
            server.calls(),
            [
                "SQL batch",
                if type_info {
                    "[sys].sp_datatype_info_170"
                } else {
                    "[sys].sp_columns_170"
                },
            ]
        );
        assert_eq!(server.responses.lock().unwrap().len(), 1);
    }
}
