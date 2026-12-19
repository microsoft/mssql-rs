// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Microsoft.Data.SqlClient, an independent TDS and MC-SMP implementation, reads
//! the mock's plain, typed, error, parameterized/prepared RPC, and MARS
//! responses through `tests/sqlclient`, unencrypted and over TLS. The client
//! forces SqlClient's managed networking, so every OS runs the same client code.
//! Needs the .NET 10 SDK and NuGet access, and the TLS run the mock's test
//! certificates (`scripts/generate_mock_tds_server_certs.sh`, or `.ps1` on
//! Windows):
//! `cargo nextest run -p mssql-mock-tds --test sqlclient_reference --run-ignored only`.

use std::process::Output;
use std::time::Duration;

use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, RpcProcCall, SP_EXECUTE,
    SP_EXECUTESQL, SP_PREPARE, SP_PREPEXEC, SP_UNPREPARE, SqlDataType, TerminalError,
};
use tokio::process::Command;
use tokio::sync::oneshot;

const PROJECT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/sqlclient/SqlClientReference.csproj"
);

fn ints(values: &[i32]) -> QueryResponse {
    QueryResponse::new(
        vec![ColumnDefinition::new("v", SqlDataType::Int)],
        values
            .iter()
            .map(|&value| Row::new(vec![ColumnValue::Int(value)]))
            .collect(),
    )
}

/// The batch `Program.cs` sends in several packets over MARS.
fn long_batch() -> String {
    format!("SELECT A /*{}*/", "-".repeat(5000))
}

// Every value shape the mock documents, plus empty and NULL variants.
fn types() -> QueryResponse {
    let columns = [
        ("tiny", SqlDataType::TinyInt),
        ("small", SqlDataType::SmallInt),
        ("big", SqlDataType::BigInt),
        ("n\u{e9}v\u{1f600}", SqlDataType::NVarChar),
        ("plp", SqlDataType::NVarCharMax),
        ("nul", SqlDataType::Int),
        ("bin", SqlDataType::VarBinaryMax),
        ("txt", SqlDataType::VarCharMax),
    ]
    .map(|(name, data_type)| ColumnDefinition::new(name, data_type));
    let smiley: Vec<u16> = "\u{1f600}".encode_utf16().collect();
    QueryResponse::new(
        columns.to_vec(),
        vec![
            Row::new(vec![
                ColumnValue::TinyInt(255),
                ColumnValue::SmallInt(-2),
                ColumnValue::BigInt(-9_007_199_254_740_993),
                ColumnValue::NVarChar("\u{e9}\u{1f600}".into()),
                // The surrogate pair straddles a PLP chunk boundary.
                ColumnValue::NVarCharMax(vec![vec![u16::from(b'a'), smiley[0]], vec![smiley[1]]]),
                ColumnValue::Null,
                ColumnValue::VarBinaryMax(vec![vec![1, 2], vec![3]]),
                // 0xE9 is "é" in code page 1252, used by SQL_Latin1_General_CP1_CI_AS.
                ColumnValue::VarCharMax(vec![b"caf".to_vec(), vec![0xe9]]),
            ]),
            Row::new(vec![
                ColumnValue::TinyInt(0),
                ColumnValue::SmallInt(i16::MAX),
                ColumnValue::BigInt(1),
                ColumnValue::NVarChar(String::new()),
                ColumnValue::NVarCharMaxNull,
                ColumnValue::Int(7),
                ColumnValue::VarBinaryMax(Vec::new()),
                ColumnValue::VarCharMax(Vec::new()),
            ]),
        ],
    )
}

/// Runs `dotnet` with `args`, failing the test only if it cannot start or times out.
async fn dotnet_output(args: &[&str], limit: Duration) -> Output {
    tokio::time::timeout(
        limit,
        Command::new("dotnet")
            .args(args)
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_NOLOGO", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| panic!("dotnet {args:?} timed out"))
    .expect("failed to start dotnet; install the .NET 10 SDK")
}

async fn dotnet(args: &[&str], limit: Duration) -> Output {
    let output = dotnet_output(args, limit).await;
    assert!(
        output.status.success(),
        "dotnet {args:?} failed ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

async fn build_client() {
    // On failure, nextest prints the mock's side of the exchange.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("mssql_mock_tds=debug")
        .with_test_writer()
        .try_init();
    dotnet(
        &["build", PROJECT, "--configuration", "Release"],
        Duration::from_secs(480),
    )
    .await;
}

/// Runs the built client against the mock on `port`, over TLS if `tls`.
async fn run_client(port: &str, tls: bool) -> Output {
    let mut args = vec![
        "run",
        "--project",
        PROJECT,
        "--configuration",
        "Release",
        "--no-build",
        "--",
        port,
    ];
    if tls {
        args.push("tls");
    }
    dotnet_output(&args, Duration::from_secs(60)).await
}

/// The mock's test certificate, made by `scripts/generate_mock_tds_server_certs.sh`
/// (or `.ps1` on Windows).
fn test_identity() -> native_tls::Identity {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mssql-tds/tests/test_certificates"
    );
    load_test_identity(dir)
        .expect("generate the test certificates with scripts/generate_mock_tds_server_certs")
}

#[cfg(windows)]
fn load_test_identity(dir: &str) -> Result<native_tls::Identity, Box<dyn std::error::Error>> {
    mssql_mock_tds::load_identity_from_file(&format!("{dir}/identity.pfx"), "")
}

#[cfg(not(windows))]
fn load_test_identity(dir: &str) -> Result<native_tls::Identity, Box<dyn std::error::Error>> {
    let cert = std::fs::read(format!("{dir}/valid_cert.pem"))?;
    let key = std::fs::read(format!("{dir}/key.pem"))?;
    mssql_mock_tds::create_test_identity(&cert, &key)
}

/// Registers the fixtures on `server`, runs the client against it, and checks
/// what each side saw.
async fn check_reference_run(server: MockTdsServer, tls: bool) {
    let port = server.local_addr().port().to_string();
    {
        let registry = server.query_registry();
        let mut registry = registry.lock().await;
        registry.register("SELECT A", ints(&[11, 12]));
        registry.register(long_batch(), ints(&[11, 12]));
        registry.register("SELECT B", ints(&[21, 22]));
        registry.register("SELECT PARAM", ints(&[31, 32]));
        registry.register("SELECT PREP", ints(&[41, 42]));
        registry.register("SELECT PREP2", ints(&[51, 52]));
        registry.register("SELECT TYPES", types());
        registry.register(
            "SELECT ERR",
            QueryResponse::error_only(TerminalError::new(
                50001,
                16,
                "mock failure \u{e9}\u{1f600}",
            )),
        );
    }
    let store = server.connection_store();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

    let output = run_client(&port, tls).await;
    assert!(
        output.status.success(),
        "the client failed ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "plain: [v:int] 11 | 12",
            "types: [tiny:tinyint small:smallint big:bigint n\u{e9}v\u{1f600}:nvarchar \
             plp:nvarchar nul:int bin:varbinary txt:varchar] \
             255,-2,-9007199254740993,'\u{e9}\u{1f600}','a\u{1f600}',NULL,0x010203,'caf\u{e9}' \
             | 0,32767,1,'',NULL,7,0x,''",
            "error: 50001 16 1 1 mock failure \u{e9}\u{1f600}",
            "after error: [v:int] 21 | 22",
            "param: [v:int] 31 | 32",
            "prepared: [v:int] 41 | 42 ; [v:int] 41 | 42 ; [v:int] 51 | 52 ; [v:int] 51 | 52",
            "sp_prepare: handle=3 exec=[v:int] 41 | 42 after_unprepare=[]",
            "mars: A=11 B=21 A=12 B=22",
            "mars long: [v:int] 11 | 12",
            "mars param: [v:int] 31 | 32",
            "mars prepared: [v:int] 41 | 42 ; [v:int] 41 | 42 ; [v:int] 51 | 52 ; [v:int] 51 | 52",
            "mars sp_prepare: handle=3 exec=[v:int] 41 | 42 after_unprepare=[]",
        ]
    );

    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // `run_with_shutdown` only joins the accept loop; detached connection handlers
    // may still be processing the client's final FIN/EOF, so wait until every
    // connection reports `is_transport_closed` before inspecting final telemetry.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let locked = store.lock().await;
            if locked.all().len() == 2
                && locked
                    .all()
                    .keys()
                    .all(|&id| locked.is_transport_closed(id))
            {
                break;
            }
            drop(locked);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both detached connection handlers must close before telemetry inspection");
    let store = store.lock().await;
    let ids: Vec<u64> = store.all().keys().copied().collect();
    assert_eq!(ids.len(), 2, "expected one plain and one MARS connection");
    assert!(
        ids.iter().all(|&id| store.is_transport_closed(id)),
        "all connections must have released their transport"
    );
    let server_name = format!("tcp:127.0.0.1,{port}");
    // MS-TDS 2.2.5.3.2: autocommit descriptors. Plain runs 4 SQL batches + 9 RPCs;
    // under MARS SqlClient sends its count of open results (TdsParser.WriteMarsHeaderData),
    // so 2 for reader B, 1 for the long batch once both readers close, then 1 for each
    // sequential RPC (sp_executesql, sp_prepexec/sp_execute, sp_prepare/sp_execute/sp_unprepare).
    let mut mars_headers = vec![(0, 1), (0, 2), (0, 1)];
    mars_headers.extend(std::iter::repeat_n((0, 1), 9));
    for (&id, headers) in ids.iter().zip([vec![(0, 1); 13], mars_headers]) {
        let info = store.get(id).unwrap();
        assert_eq!(
            info.received_server_name.as_deref(),
            Some(server_name.as_str())
        );
        assert_eq!(info.transaction_descriptor_headers, headers);
    }
    let plain = store.smp_details(ids[0]).unwrap();
    assert!(!plain.mars_negotiated);
    assert!(plain.opened_sids.is_empty());
    let mars = store.smp_details(ids[1]).unwrap();
    assert!(mars.mars_negotiated);
    // SqlClient opens a default MARS session (SID 0) after login, then a pooled
    // session per open reader (TdsParser.EnableMars and GetSession).
    assert_eq!(mars.opened_sids, [0, 1, 2]);
    // Verify the full parameterized and prepared RPC lifecycle on the wire:
    // sp_executesql, cmd.Prepare() -> sp_prepexec(-1) -> sp_execute(1) ->
    // re-prepare sp_prepexec(1) -> sp_execute(2), and explicit
    // sp_prepare(None) -> sp_execute(3) -> sp_unprepare(3) -> sp_execute(3).
    assert!(
        mars.rpc_calls
            .iter()
            .all(|(sid, _)| *sid != 0 && mars.opened_sids.contains(sid)),
        "expected every RPC on an opened non-default MARS session: {:?}",
        mars.rpc_calls
    );
    let mars_rpc_sequence: Vec<RpcProcCall> =
        mars.rpc_calls.iter().map(|&(_, call)| call).collect();
    assert_eq!(
        mars_rpc_sequence,
        [
            RpcProcCall {
                proc_id: SP_EXECUTESQL,
                first_int: None,
            },
            RpcProcCall {
                proc_id: SP_PREPEXEC,
                first_int: Some(-1),
            },
            RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(1),
            },
            RpcProcCall {
                proc_id: SP_PREPEXEC,
                first_int: Some(1),
            },
            RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(2),
            },
            RpcProcCall {
                proc_id: SP_PREPARE,
                first_int: None,
            },
            RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(3),
            },
            RpcProcCall {
                proc_id: SP_UNPREPARE,
                first_int: Some(3),
            },
            RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(3),
            },
        ]
    );
    // A production client fills every packet that does not end its request to
    // the 4096 bytes the mock negotiates (MS-TDS 2.2.3.1.3), so the mock
    // records no violation of it, or of anything else.
    let unfinished: Vec<_> = mars
        .tds_packets
        .iter()
        .filter(|packet| packet.status & 0x01 == 0)
        .map(|packet| packet.length)
        .collect();
    assert_eq!(unfinished, [4096, 4096]);
    assert!(
        mars.protocol_violations.is_empty(),
        "{:?}",
        mars.protocol_violations
    );
}

#[tokio::test]
#[ignore = "needs the .NET 10 SDK and NuGet access; run with --run-ignored only"]
async fn sqlclient_reads_plain_typed_error_and_mars_responses() {
    build_client().await;
    let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
    check_reference_run(server, false).await;
}

/// The same run with every connection encrypted after PRELOGIN (MS-TDS 2.2.6.5):
/// SqlClient's TLS stack against the mock's.
#[tokio::test]
#[ignore = "needs the .NET 10 SDK, NuGet access and the mock's test certificates; run with \
            --run-ignored only"]
async fn sqlclient_reads_the_same_responses_over_tls() {
    build_client().await;
    // A client that requires encryption refuses the plaintext mock, so the run
    // below cannot pass unencrypted.
    let plain = MockTdsServer::new("127.0.0.1:0").await.unwrap();
    let port = plain.local_addr().port().to_string();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(plain.run_with_shutdown(shutdown_rx));
    let refused = run_client(&port, true).await;
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && stderr.contains("does not support encryption"),
        "the client did not refuse the plaintext mock ({}):\n{}{stderr}",
        refused.status,
        String::from_utf8_lossy(&refused.stdout),
    );
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let server = MockTdsServer::new_with_tls("127.0.0.1:0", Some(test_identity()))
        .await
        .unwrap();
    check_reference_run(server, true).await;
}
