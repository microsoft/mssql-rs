// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{
    MockEvidence, Result, mock_conformance, mock_evidence, read_json, run_modes, wait_until_closed,
};
use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SmpMockConfig, SqlDataType,
};
use serde_json::json;
use std::{collections::BTreeSet, fs, path::Path, time::Duration};

pub(super) fn run(results: &Path) -> Result<()> {
    let runtime = mssql_tds_bench::runtime();
    let server = runtime
        .block_on(MockTdsServer::new("127.0.0.1:0"))?
        .with_smp_config(SmpMockConfig {
            split_smp_data_chunk_size: Some(192),
            ..Default::default()
        });
    let address = server.local_addr();
    let store = server.connection_store();
    runtime.block_on(async {
        let registry = server.query_registry();
        let mut registry = registry.lock().await;
        // Literal independent fixture: a cross-wired SID, a short payload or
        // either truncated result must fail the production benchmark's checks.
        for &tag in b"LRP" {
            let sql = format!(
                "SELECT value, CAST(REPLICATE('{}', 200) AS VARBINARY(200)) FROM GENERATE_SERIES(1, 16) ORDER BY value",
                char::from(tag)
            );
            let columns = vec![
                ColumnDefinition::new("value", SqlDataType::Int),
                ColumnDefinition::new("payload", SqlDataType::VarBinaryMax),
            ];
            let rows = (1..=16)
                .map(|n| Row::new(vec![ColumnValue::Int(n), ColumnValue::VarBinaryMax(vec![vec![tag; 200]])]))
                .collect();
            registry.register(sql, QueryResponse::new(columns, rows));
        }
    });
    let (shutdown, rx) = tokio::sync::oneshot::channel();
    let server_task = runtime.spawn(server.run_with_shutdown(rx));
    // The mock records each connection at login, so when the overlap benchmarks start, the
    // store holds every connection of the ordinary legs, whose processes have exited.
    let mut ordinary = BTreeSet::new();
    let evidence = run_modes("mock-smoke", results, Some(address), || {
        ordinary = runtime
            .block_on(store.lock())
            .all()
            .keys()
            .copied()
            .collect();
    });
    shutdown
        .send(())
        .map_err(|_| "mock server exited before shutdown")?;
    runtime.block_on(server_task)??;
    evidence?;
    wait_until_closed(
        || {
            let store = runtime.block_on(store.lock());
            let open = store.all().keys().copied();
            open.filter(|id| !store.is_transport_closed(*id)).collect()
        },
        Duration::from_secs(30),
    )?;
    let store = runtime.block_on(store.lock());
    let (mut ordinary_legs, mut overlap, mut violations) = (Vec::new(), Vec::new(), Vec::new());
    for id in store.all().keys() {
        let smp = store.smp_details(*id).ok_or("missing mock telemetry")?;
        let phase = if ordinary.contains(id) {
            &mut ordinary_legs
        } else {
            &mut overlap
        };
        phase.push((smp.mars_negotiated, smp.opened_sids.as_slice()));
        violations.push((*id, smp.protocol_violations.as_slice()));
    }
    mock_conformance(violations)?;
    let MockEvidence {
        off,
        two_sid,
        four_sid,
    } = mock_evidence(ordinary_legs, overlap)?;
    let path = results.join("mars-results.json");
    let mut report = read_json(&path)?;
    let counted = report["overlap"]
        .as_object()
        .is_some_and(|overlap| overlap.values().all(|w| w["allocations"].is_object()));
    if !counted {
        return Err("overlap workloads were reported without allocation counts".into());
    }
    report["mock_telemetry"] = json!({
        "off_physical_connections": off,
        "distinct_two_sid_physical_connections": two_sid,
        "four_sid_physical_connections": four_sid,
        "smp_chunk_bytes": 192,
        "rows_per_request": 16,
        "payload_bytes_per_row": 200
    });
    report["status"] = json!("complete");
    fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "Mock independently observed {off} OFF TCP connections in the ordinary legs, and {two_sid} two-SID and {four_sid} four-SID ones in the overlap benchmarks."
    );
    Ok(())
}
