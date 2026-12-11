// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Post-login MARS fixture shared by the TDS and ODBC sequence fuzzers.

use std::sync::Arc;

use mssql_tds::fuzz_support::{TdsClient, create_fuzz_mars_client};
use tokio::io::{duplex, join, split};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::{
    ColumnDefinition, ColumnValue, QueryRegistry, QueryResponse, Row, SmpConnectionDetails,
    SmpMockConfig, SqlDataType, smp::run_smp_connection,
};

/// Disjoint rows for each statement and its next execution, independent of SID allocation.
pub const MARS_BATCHES: [(&str, [i32; 3]); 4] = [
    (
        "SELECT 11 UNION ALL SELECT 12 UNION ALL SELECT 13 ORDER BY 1",
        [11, 12, 13],
    ),
    (
        "SELECT 21 UNION ALL SELECT 22 UNION ALL SELECT 23 ORDER BY 1",
        [21, 22, 23],
    ),
    (
        "SELECT 31 UNION ALL SELECT 32 UNION ALL SELECT 33 ORDER BY 1",
        [31, 32, 33],
    ),
    (
        "SELECT 41 UNION ALL SELECT 42 UNION ALL SELECT 43 ORDER BY 1",
        [41, 42, 43],
    ),
];

/// Must be started on a Tokio runtime; the peer finishes on physical EOF.
pub fn start_mars_fixture(shape: u8) -> (TdsClient, JoinHandle<SmpConnectionDetails>) {
    let mut registry = QueryRegistry::new();
    for (sql, values) in MARS_BATCHES {
        registry.register(
            sql,
            QueryResponse::new(
                vec![ColumnDefinition::new("v", SqlDataType::Int)],
                values.map(|v| Row::new(vec![ColumnValue::Int(v)])).into(),
            ),
        );
    }
    let config = SmpMockConfig {
        split_smp_data_chunk_size: [None, Some(7), Some(13), Some(23)][usize::from(shape & 3)],
        emit_zero_byte_data_before_response: shape & 4 != 0,
        ..Default::default()
    };
    let (client_tx, peer_rx) = duplex(4096);
    let (client_rx, peer_tx) = duplex(4096);
    let (client_rx, keep_read_open) = split(client_rx);
    let client = create_fuzz_mars_client(client_rx, client_tx).expect("activate in-memory MARS");
    let peer = tokio::spawn(async move {
        // MC-SMP 3.1.4.5 permits shutdown without awaiting peer FINs. Keep just
        // the return pipe alive to observe *all* FINs even after the client exits.
        let _keep_read_open = keep_read_open;
        let mut details = SmpConnectionDetails::default();
        run_smp_connection(
            join(peer_rx, peer_tx),
            Arc::new(Mutex::new(registry)),
            config,
            &mut details,
            &mut Vec::new(),
            &mut Vec::new(),
            |_, _, _| std::future::ready(()),
        )
        .await
        .expect("legal SMP exchange");
        // The mock answers the deviations a server may tolerate and only records
        // them, so the fixture's conformance oracle rejects them itself.
        assert!(
            details.protocol_violations.is_empty(),
            "the client broke [MS-TDS] or [MC-SMP]: {:?}",
            details.protocol_violations
        );
        details
    });
    (client, peer)
}
