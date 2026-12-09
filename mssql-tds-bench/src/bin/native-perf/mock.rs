// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{Result, read_json, run_modes};
use mssql_mock_tds::{
    ColumnDefinition, ColumnValue, MockTdsServer, QueryResponse, Row, SmpMockConfig, SqlDataType,
};
use serde_json::json;
use std::{fs, path::Path};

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
    let evidence = run_modes("mock-smoke", results, Some(address));
    shutdown
        .send(())
        .map_err(|_| "mock server exited before shutdown")?;
    runtime.block_on(server_task)??;
    evidence?;
    let store = runtime.block_on(store.lock());
    let mut plain = 0;
    let mut overlapping = 0;
    let mut parallel = 0;
    for id in store.all().keys() {
        let smp = store.smp_details(*id).ok_or("missing mock telemetry")?;
        if !smp.mars_negotiated {
            plain += 1;
        }
        if smp.mars_negotiated
            && smp.opened_sids.len() == 2
            && smp.opened_sids[0] != smp.opened_sids[1]
        {
            overlapping += 1;
        }
        let distinct: std::collections::BTreeSet<_> = smp.opened_sids.iter().collect();
        if smp.mars_negotiated && distinct.len() >= 4 {
            parallel += 1;
        }
    }
    if plain == 0 || overlapping == 0 || parallel == 0 {
        return Err(
            "mock did not observe ordinary, two-SID and four-SID physical connections".into(),
        );
    }
    let path = results.join("mars-results.json");
    let mut report = read_json(&path)?;
    let counted = report["overlap"]
        .as_object()
        .is_some_and(|overlap| overlap.values().all(|w| w["allocations"].is_object()));
    if !counted {
        return Err("overlap workloads were reported without allocation counts".into());
    }
    report["mock_telemetry"] = json!({
        "off_physical_connections": plain,
        "distinct_two_sid_physical_connections": overlapping,
        "four_sid_physical_connections": parallel,
        "smp_chunk_bytes": 192,
        "rows_per_request": 16,
        "payload_bytes_per_row": 200
    });
    report["status"] = json!("complete");
    fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "Mock independently observed {plain} OFF, {overlapping} two-SID and {parallel} four-SID TCP connections."
    );
    Ok(())
}
