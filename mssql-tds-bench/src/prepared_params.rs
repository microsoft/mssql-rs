// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The `prepared_params/*` workloads of the `query_prepared` bench: repeat
//! executes of one prepared statement with 1000 bound values (`sp_prepexec`
//! once, then `sp_execute` with the values bound by ordinal), as an ODBC
//! application's `SQLExecute` loop sends them.

use mssql_tds::connection::tds_client::{PreparedStatement, TdsClient};
use mssql_tds::datatypes::sql_string::SqlString;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

/// One `prepared_params` workload: `count` values of one type, checked
/// through an aggregate that returns one INT.
pub struct ParamWorkload {
    pub name: &'static str,
    pub count: usize,
    pub aggregate: &'static str,
    pub value: fn(usize) -> SqlType,
    pub expected: i32,
}

pub const PARAM_WORKLOADS: [ParamWorkload; 3] = [
    ParamWorkload {
        name: "int_1000",
        count: 1000,
        aggregate: "SUM(v)",
        value: |index| SqlType::Int(Some(index as i32 + 1)),
        expected: 500_500,
    },
    ParamWorkload {
        name: "nvarchar_1000",
        count: 1000,
        aggregate: "SUM(LEN(v))",
        value: |index| {
            SqlType::NVarchar(
                Some(SqlString::from_utf8_string(format!("value-{index:014}"))),
                20,
            )
        },
        expected: 20_000,
    },
    ParamWorkload {
        name: "float_1000",
        count: 1000,
        aggregate: "CAST(SUM(v) AS INT)",
        value: |index| SqlType::Float(Some(index as f64 + 1.0)),
        expected: 500_500,
    },
];

/// The bytes after `ALL_HEADERS` of `nvarchar_1000`'s `sp_execute`
/// (`MS-TDS 2.2.6.6`): its procedure ID, option flags, handle and 1000 unnamed
/// `NVARCHAR(20)` values. `native-perf`'s send-window model predicts the
/// request's waits for SQL Server's send credit from it; a test measures it on
/// the wire.
pub const NVARCHAR_1000_REQUEST_BYTES: u64 = 52_015;

impl ParamWorkload {
    /// `SELECT <aggregate> FROM (VALUES (@P1), ..., (@P<count>)) AS t(v)`.
    pub fn sql(&self) -> String {
        let markers: Vec<String> = (1..=self.count).map(|i| format!("(@P{i})")).collect();
        format!(
            "SELECT {} FROM (VALUES {}) AS t(v)",
            self.aggregate,
            markers.join(", ")
        )
    }

    /// The workload's values, named `@P1` to `@P<count>`.
    pub fn params(&self) -> Vec<RpcParameter> {
        (0..self.count)
            .map(|index| {
                RpcParameter::new(
                    Some(format!("@P{}", index + 1)),
                    StatusFlags::NONE,
                    (self.value)(index),
                )
            })
            .collect()
    }
}

/// Runs `statement` with `params`: its first call prepares it (`sp_prepexec`),
/// later ones execute it (`sp_execute`).
pub async fn execute_params(
    client: &mut TdsClient,
    statement: &mut PreparedStatement,
    params: Vec<RpcParameter>,
) {
    let mut orphaned = None;
    client
        .execute_prepared(statement, params, &mut orphaned, ())
        .await
        .expect("execute_prepared failed");
}

#[cfg(all(test, feature = "mock-smoke"))]
mod tests {
    use super::{NVARCHAR_1000_REQUEST_BYTES, PARAM_WORKLOADS, execute_params};
    use mssql_mock_tds::{
        ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SP_EXECUTE, SP_PREPEXEC,
        SqlDataType,
    };
    use mssql_tds::connection::client_context::ClientContext;
    use mssql_tds::connection::tds_client::PreparedStatement;
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::core::{EncryptionOptions, EncryptionSetting};
    use std::collections::BTreeMap;

    /// MS-TDS 2.2.3.1: every packet starts with an 8-byte header, and status
    /// bit 0x01 ends its message.
    const PACKET_HEADER: u64 = 8;
    const EOM: u8 = 0x01;
    /// MS-TDS 2.2.3.1.1: an RPC request's packet type.
    const RPC: u8 = 0x03;
    /// MS-TDS 2.2.5.3, 2.2.5.3.2: TotalLength and one transaction descriptor
    /// header.
    const ALL_HEADERS: u64 = 22;

    #[test]
    fn nvarchar_1000s_sp_execute_carries_its_recorded_request_bytes() {
        assert_eq!(
            sp_execute_request_bytes("nvarchar_1000"),
            NVARCHAR_1000_REQUEST_BYTES
        );
    }

    /// `perf-lab/mars-gate-policy.md` gives `float_1000` a SQL Server CPU
    /// allowance rather than a send-window one: this request fits the 4 packets
    /// of credit SQL Server grants a MARS session, so it never waits.
    #[test]
    fn float_1000s_sp_execute_fits_the_initial_send_credit() {
        // MS-TDS 2.2.6.6: 15 bytes of procedure ID, option flags and handle, as
        // for nvarchar_1000, then per value an empty name (1 byte), its status
        // (1), FLTN's TYPE_INFO (2) and its length-prefixed 8 bytes (9).
        let bytes = sp_execute_request_bytes("float_1000");
        assert_eq!(bytes, 15 + 1000 * 13);
        assert_eq!((ALL_HEADERS + bytes).div_ceil(8000 - PACKET_HEADER), 2);
    }

    /// The bytes after `ALL_HEADERS` of workload `name`'s `sp_execute`, as the
    /// mock receives it over MARS.
    fn sp_execute_request_bytes(name: &str) -> u64 {
        let workload = PARAM_WORKLOADS.iter().find(|w| w.name == name).unwrap();
        // The mock finds a statement by its text in the request, and finds no
        // handle for these workloads' long ones. sp_execute carries only the
        // handle and the values, so a short statement sends the same request.
        let sql = "SELECT 1 AS v";
        let rt = crate::runtime();
        let server = rt.block_on(MockTdsServer::new("127.0.0.1:0")).unwrap();
        let address = server.local_addr();
        let store = server.connection_store();
        rt.block_on(async {
            server.query_registry().lock().await.register(
                sql,
                QueryResponse::new(
                    vec![ColumnDefinition::new("v", SqlDataType::Int)],
                    vec![Row::new(vec![ColumnValue::Int(1)])],
                ),
            );
        });
        let (shutdown, rx) = tokio::sync::oneshot::channel();
        let server_task = rt.spawn(server.run_with_shutdown(rx));
        rt.block_on(async {
            let mut context = ClientContext::default();
            context.mars_enabled = true;
            context.user_name = "sa".into();
            context.password = "MockPassword123!".into();
            context.encryption_options = EncryptionOptions {
                mode: EncryptionSetting::PreferOff,
                trust_server_certificate: true,
                host_name_in_cert: None,
                server_certificate: None,
            };
            let mut client = TdsConnectionProvider {}
                .create_client(context, &format!("tcp:127.0.0.1,{}", address.port()), None)
                .await
                .unwrap();
            assert!(client.is_mars_enabled());
            let mut statement = PreparedStatement::new(sql);
            for _ in 0..2 {
                execute_params(&mut client, &mut statement, workload.params()).await;
                assert_eq!(crate::drain(&mut client).await, 1);
            }
            client.close_connection().await.unwrap();
        });
        shutdown.send(()).unwrap();
        rt.block_on(server_task).unwrap().unwrap();
        // The mock records a connection's last frames, such as its FINs, after
        // the client closes it, and stopping the server does not wait for that.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let closed = {
                let store = rt.block_on(store.lock());
                store.all().keys().all(|id| store.is_transport_closed(*id))
            };
            if closed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the mock never closed the connection"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let store = rt.block_on(store.lock());
        let ids: Vec<_> = store.all().keys().copied().collect();
        assert_eq!(ids.len(), 1, "one physical connection");
        let smp = store.smp_details(ids[0]).unwrap();
        // The mock tolerates and records some violations, such as a request
        // packet that is not full but does not end its message (MS-TDS
        // 2.2.3.1.3), which would change the packet count the send-window model
        // derives from these bytes.
        assert!(smp.protocol_violations.is_empty(), "{smp:?}");
        let calls: Vec<_> = smp.rpc_calls.iter().map(|(_, call)| call.proc_id).collect();
        assert_eq!(calls, [SP_PREPEXEC, SP_EXECUTE]);
        let mut open = BTreeMap::new();
        let mut messages = Vec::new();
        for packet in smp.tds_packets.iter().filter(|p| p.packet_type == RPC) {
            let bytes = open.entry(packet.sid).or_insert(0u64);
            *bytes += u64::from(packet.length) - PACKET_HEADER;
            if packet.status & EOM != 0 {
                messages.push(open.remove(&packet.sid).unwrap());
            }
        }
        assert!(open.is_empty(), "every RPC message ended: {open:?}");
        assert_eq!(messages.len(), 2, "{messages:?}");
        messages[1] - ALL_HEADERS
    }
}
