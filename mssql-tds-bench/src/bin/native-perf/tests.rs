// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{
    Gate, MockEvidence, Run, Sample, allocations, applied_rules, check_historical, command,
    confirmation_ids, decide, median, mock_conformance, mock_evidence, native_source_changes,
    pair_result, records, shares, valid_model, valid_server_cpu, wait_until_closed,
};
use crate::allowances::Allowances;
use crate::limits::{Dec, Kind, Pair, Rule, judge};
use crate::{COUNTED, paired};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

fn sample(home: &Path, label: &str, id: &str, ns: f64) {
    let dest = home.join(id).join(label);
    fs::create_dir_all(&dest).unwrap();
    fs::write(
        dest.join("benchmark.json"),
        format!(r#"{{"full_id":"{id}","throughput":null}}"#),
    )
    .unwrap();
    fs::write(
        dest.join("estimates.json"),
        format!(r#"{{"mean":{{"point_estimate":{ns}}}}}"#),
    )
    .unwrap();
    fs::write(
        dest.join("sample.json"),
        r#"{"iters":[1,2,3,4,5,6,7,8,9,10],"times":[11,21,32,41,53,64,73,81,92,102]}"#,
    )
    .unwrap();
}

#[test]
fn a_file_mode_alone_is_not_a_native_source_change() {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    for (key, value) in [
        ("core.filemode", "true"),
        ("core.autocrlf", "false"),
        ("user.name", "perf"),
        ("user.email", "perf@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&["config", key, value]);
    }
    fs::create_dir(dir.join("mssql-tds")).unwrap();
    fs::write(dir.join("mssql-tds/run.sh"), "echo\n").unwrap();
    git(&["add", "mssql-tds/run.sh"]);
    git(&["update-index", "--chmod=+x", "mssql-tds/run.sh"]);
    git(&["commit", "-q", "--no-verify", "-m", "script"]);
    // As on the Windows perf VM: the clone records the executable bit, and the
    // file on disk has none.
    assert_eq!(git(&["status", "--porcelain"]), " M mssql-tds/run.sh\n");
    assert_eq!(native_source_changes(dir).unwrap(), Vec::<String>::new());
    fs::write(dir.join("mssql-tds/run.sh"), "echo edited\n").unwrap();
    assert_eq!(native_source_changes(dir).unwrap(), [" M mssql-tds/run.sh"]);
}

#[test]
fn comparison_requires_both_raw_samples_and_comparator_rows() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(cwd).unwrap();
    let path = dir.path();
    let table = path.join("compare.txt");
    let ids = ["connect_close".into(), "simple_select_one_row".into()];
    let rows =
        "connect_close 1.00 10ns 0% x 1.10 11ns\nsimple_select_one_row 1.00 20ns 0% x 1.20 24ns\n";
    let check = || check_historical(path, "fixed", "base", "candidate", &table, &ids);
    for (id, ns) in [("connect_close", 10.), ("simple_select_one_row", 20.)] {
        sample(path, "base", id, ns);
    }
    sample(path, "candidate", "connect_close", 11.);
    fs::write(&table, rows).unwrap();
    let error = check().unwrap_err().to_string();
    assert!(
        error.contains("missing") && error.contains("simple_select_one_row"),
        "{error}"
    );
    sample(path, "candidate", "simple_select_one_row", 24.);
    check().unwrap();
    fs::write(&table, rows.lines().next().unwrap()).unwrap();
    assert!(
        check()
            .unwrap_err()
            .to_string()
            .contains("critcmp did not report every matched workload")
    );
    fs::write(&table, rows).unwrap();
    fs::write(
        path.join("simple_select_one_row/candidate/sample.json"),
        r#"{"iters":[],"times":[]}"#,
    )
    .unwrap();
    assert!(
        check()
            .unwrap_err()
            .to_string()
            .contains("incomplete raw samples")
    );
}

#[test]
fn screening_is_not_a_vote_and_five_percent_is_not_over_five_percent() {
    let gate = Gate { runs: 4, quorum: 3 };
    let threshold = Dec::parse("1.05").unwrap();
    let over = |on: f64| {
        let pair = Pair::from([(
            "w".to_owned(),
            json!({"mars_off_ns": 1_000_000.0, "mars_on_ns": on}),
        )]);
        judge("w", None, threshold, &pair).unwrap().exceeded
    };
    let clear = ("no confirmed regression above threshold", 2);
    let votes = [1_050_000.0, 1_051_000.0, 1_070_000.0, 990_000.0].map(over);
    assert_eq!(votes, [false, true, true, false]);
    assert_eq!(
        gate.verdict(false, over(1_180_000.0), &votes).unwrap(),
        clear
    );
    assert_eq!(
        gate.verdict(false, true, &[true, true, true, false])
            .unwrap(),
        ("confirmed regression", 3)
    );
    assert_eq!(
        gate.verdict(false, over(1_050_000.0), &[]).unwrap(),
        ("no confirmed regression above threshold", 0)
    );
    assert!(
        gate.verdict(false, true, &[true; 3])
            .unwrap_err()
            .to_string()
            .contains("expected 4 confirmation pairs, got 3")
    );
    assert_eq!(gate.verdict(true, true, &[]).unwrap(), ("inconclusive", 0));
}

const BIG_SEND: &str = "mars_workloads/big_send";
const TINY_CMD: &str = "mars_workloads/tiny_cmd";

/// A `mars_workloads` pair: `big_send` with its OFF 5.09 ms of lab run 198421
/// and `on_allocations` per iteration against 128 with MARS off, and
/// `tiny_cmd`'s round trip.
fn mars_pair(big_send_on_ns: f64, on_allocations: f64, tiny_on_ns: f64) -> Pair {
    let counts = |allocations: f64, bytes: f64| json!({"iterations": 20, "allocations_per_iteration": allocations, "bytes_per_iteration": bytes});
    Pair::from([
        (
            BIG_SEND.to_owned(),
            json!({
                "mars_off_ns": 5_090_000.0, "mars_on_ns": big_send_on_ns,
                "on_over_off": big_send_on_ns / 5_090_000.0,
                "mars_off_allocations": counts(128.0, 1_048_576.0),
                "mars_on_allocations": counts(on_allocations, 2_712_985.6),
                "send_window": {"packet_size": 8000, "request_bytes": 1_048_602},
            }),
        ),
        (
            TINY_CMD.to_owned(),
            json!({"mars_off_ns": 212_000.0, "mars_on_ns": tiny_on_ns, "on_over_off": tiny_on_ns / 212_000.0}),
        ),
    ])
}

fn big_send_rule() -> BTreeMap<String, Rule> {
    BTreeMap::from([(
        BIG_SEND.to_owned(),
        Rule {
            allowance: json!({"class": "protocol_wait"}),
            kind: Kind::SendWindow {
                probe: TINY_CMD.to_owned(),
                ceiling_ns: Dec::of(219_000.0).unwrap(),
                allocations: Dec::of(145.0).unwrap(),
                kib: Dec::of(1625.4).unwrap(),
            },
        },
    )])
}

#[test]
fn a_probe_prices_its_suspects_budget_without_votes_of_its_own() {
    let gate = Gate { runs: 4, quorum: 3 };
    let rules = big_send_rule();
    let threshold = Dec::parse("1.05").unwrap();
    let ids = [TINY_CMD, BIG_SEND];
    // An extra allocation per packet makes big_send a suspect; tiny_cmd is not.
    let screening = mars_pair(8_380_000.0, 405.0, 219_000.0);
    assert_eq!(
        super::suspects(&ids, &screening, &rules, threshold).unwrap(),
        [BIG_SEND]
    );
    assert_eq!(confirmation_ids(&[BIG_SEND], &rules), [BIG_SEND, TINY_CMD]);
    assert_eq!(
        confirmation_ids(&[BIG_SEND, TINY_CMD], &rules),
        [BIG_SEND, TINY_CMD]
    );
    // tiny_cmd runs 30% slower with MARS in every confirmation pair, and one
    // pair's big_send allocates as recorded.
    let confirmations = [405.0, 405.0, 273.0, 405.0]
        .map(|allocations| mars_pair(8_380_000.0, allocations, 275_600.0));
    let decided = decide(
        &ids,
        &screening,
        &confirmations,
        &rules,
        threshold,
        &gate,
        false,
    )
    .unwrap();
    let verdicts: Vec<_> = decided
        .iter()
        .map(|(id, verdict, workload)| (id.as_str(), *verdict, workload["hits"].clone()))
        .collect();
    assert_eq!(
        verdicts,
        [
            (
                TINY_CMD,
                "no confirmed regression above threshold",
                json!(0)
            ),
            (BIG_SEND, "confirmed regression", json!(3)),
        ]
    );
    let tiny = &decided[0].2;
    assert_eq!(
        tiny["confirmations"],
        json!([]),
        "a probe sample is not a vote"
    );
    let big_send = &decided[1].2;
    assert_eq!(big_send["confirmations"].as_array().unwrap().len(), 4);
    for (pair, expected) in big_send["confirmations"]
        .as_array()
        .unwrap()
        .iter()
        .zip([true, true, false, true])
    {
        assert_eq!(pair["check"]["exceeded"], json!(expected));
        // tiny_cmd's 30% MARS slowdown cannot raise big_send's budget: its
        // waits stay priced at the 219 µs ceiling.
        assert_eq!(
            pair["check"]["send_window"]["round_trip_bound"], "ceiling",
            "{pair}"
        );
        assert_eq!(pair["check"]["send_window"]["round_trip_ns"], 219_000.0);
    }
}

const NVARCHAR: &str = "prepared_params/nvarchar_1000";
const PREPARED_EXECUTE: &str = "prepared_execute";

/// A `query_prepared` pair: `nvarchar_1000` 20% slower with MARS on and
/// `on_allocations` against 100 with it off, and `prepared_execute`'s round
/// trip 10% slower.
fn prepared_pair(on_allocations: f64) -> Pair {
    let counts = |allocations: f64| json!({"iterations": 100, "allocations_per_iteration": allocations, "bytes_per_iteration": 4096.0});
    Pair::from([
        (
            NVARCHAR.to_owned(),
            json!({
                "mars_off_ns": 530_000.0, "mars_on_ns": 636_000.0, "on_over_off": 1.2,
                "mars_off_allocations": counts(100.0),
                "mars_on_allocations": counts(on_allocations),
                "send_window": {"packet_size": 8000,
                                "request_bytes": mssql_tds_bench::prepared_params::NVARCHAR_1000_REQUEST_BYTES},
            }),
        ),
        (
            PREPARED_EXECUTE.to_owned(),
            json!({"mars_off_ns": 140_000.0, "mars_on_ns": 154_000.0, "on_over_off": 1.1}),
        ),
    ])
}

#[test]
fn the_prepared_execute_probe_keeps_its_own_verdict() {
    let gate = Gate { runs: 4, quorum: 3 };
    let rules = BTreeMap::from([(
        NVARCHAR.to_owned(),
        Rule {
            allowance: json!({"class": "protocol_wait"}),
            kind: Kind::SendWindow {
                probe: PREPARED_EXECUTE.to_owned(),
                ceiling_ns: Dec::of(160_000.0).unwrap(),
                allocations: Dec::of(2.0).unwrap(),
                kib: Dec::of(0.0).unwrap(),
            },
        },
    )]);
    let threshold = Dec::parse("1.05").unwrap();
    let ids = [PREPARED_EXECUTE, NVARCHAR];
    // An extra allocation per value makes nvarchar_1000 a suspect, and
    // prepared_execute is one of its own.
    let screening = prepared_pair(1102.0);
    assert_eq!(
        super::suspects(&ids, &screening, &rules, threshold).unwrap(),
        [PREPARED_EXECUTE, NVARCHAR]
    );
    let confirmations = [1102.0, 1102.0, 102.0, 1102.0].map(prepared_pair);
    let decided = decide(
        &ids,
        &screening,
        &confirmations,
        &rules,
        threshold,
        &gate,
        false,
    )
    .unwrap();
    let verdicts: Vec<_> = decided
        .iter()
        .map(|(id, verdict, workload)| (id.as_str(), *verdict, workload["hits"].clone()))
        .collect();
    assert_eq!(
        verdicts,
        [
            (PREPARED_EXECUTE, "confirmed regression", json!(4)),
            (NVARCHAR, "confirmed regression", json!(3)),
        ]
    );
    assert!(
        decided[0].2["confirmations"][0]["check"]
            .get("allowance")
            .is_none(),
        "pricing a wait gives the probe no allowance"
    );
    // Its 154 µs with MARS on is over what its own gate admits: 147 µs.
    let priced = &decided[1].2["screening"]["check"]["send_window"];
    assert_eq!(priced["waits"], 2);
    assert_eq!(priced["round_trip_ns"], 147_000.0);
    assert_eq!(priced["round_trip_bound"], "probe MARS OFF × threshold");
}

#[test]
fn a_server_cpu_share_above_the_basis_asks_for_a_re_derivation() {
    let gate = Gate { runs: 4, quorum: 3 };
    let rules = BTreeMap::from([(
        "prepared_params/nvarchar_1000".to_owned(),
        Rule {
            allowance: json!({"class": "server_cpu"}),
            kind: Kind::ServerCpu {
                ratio: Dec::parse("1.14").unwrap(),
                counter: "server_cpu_seconds",
                basis: 9.0,
            },
        },
    )]);
    let warnings = |share: f64| {
        let pair = Pair::from([(
            "prepared_params/nvarchar_1000".to_owned(),
            json!({"mars_off_ns": 1e6, "mars_on_ns": 1.1e6, "on_over_off": 1.1,
                   "sql_server_share_percent": {"server_cpu_seconds": share}}),
        )]);
        let ids = ["prepared_params/nvarchar_1000"];
        let decided = decide(
            &ids,
            &pair,
            &[],
            &rules,
            Dec::parse("1.05").unwrap(),
            &gate,
            false,
        )
        .unwrap();
        assert_eq!(decided[0].1, "no confirmed regression above threshold");
        decided[0].2.get("warnings").cloned().unwrap_or(Value::Null)
    };
    assert_eq!(warnings(11.0), Value::Null);
    assert!(
        warnings(11.1).to_string().contains(
            "server_cpu_seconds share 11.1 is more than 2 points above the allowance's basis 9"
        ),
        "{}",
        warnings(11.1)
    );
}

#[test]
fn every_counted_workload_needs_valid_allocation_counts() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(cwd).unwrap();
    let path = dir.path();
    let ids = ["mars_workloads/tiny_cmd", "mars_workloads/big_send"];
    let counts = |allocations: f64| json!({"iterations": 10, "allocations_per_iteration": allocations, "bytes_per_iteration": 2048.5});
    let record = |entries: serde_json::Value| {
        fs::write(path.join("allocations-mars_on.json"), entries.to_string()).unwrap()
    };

    record(json!({ids[0]: counts(12.5)}));
    let error = allocations(path, "mars_on", &ids).unwrap_err().to_string();
    assert!(error.contains("mars_on/mars_workloads/big_send"), "{error}");
    record(json!({ids[0]: counts(12.5), ids[1]: counts(-1.0)}));
    let error = allocations(path, "mars_on", &ids).unwrap_err().to_string();
    assert!(error.contains("invalid allocation counts"), "{error}");

    record(json!({ids[0]: counts(12.5), ids[1]: counts(3.0), "mars_overlap/warm": counts(9.0)}));
    let found = allocations(path, "mars_on", &ids).unwrap();
    assert_eq!(
        found
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        ids.into_iter().collect()
    );
    assert_eq!(found[ids[0]], counts(12.5));
    assert_eq!(found[ids[1]], counts(3.0));
    assert!(
        allocations(path, "mars_off", &ids).is_err(),
        "the other mode has no record"
    );
}

#[test]
fn allowances_apply_only_in_full_and_only_with_the_five_percent_budget() {
    let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    fs::write(
        dir.path().join("policy.md"),
        "## SQL Server statement CPU\n",
    )
    .unwrap();
    let path = dir.path().join("allowances.json");
    let entry = json!({
        "policy_section": "sql-server-statement-cpu",
        "share_counter": "server_cpu_seconds",
        "windows": {"sql_server_share_percent": 9.0, "allowed_percent": 14, "provisional": true}
    });
    fs::write(
        &path,
        json!({"policy": "policy.md", "allowances": {"prepared_params/int_1000": entry}})
            .to_string(),
    )
    .unwrap();
    let allowances = Allowances::load(&path, &paired(), &COUNTED).unwrap();
    let applied = |host, smoke, threshold| {
        applied_rules(&allowances, host, smoke, Dec::parse(threshold).unwrap())
            .map(|rules| rules.keys().cloned().collect::<Vec<_>>())
    };
    assert_eq!(
        applied("windows", true, "1.05").unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        applied("windows", false, "1.050").unwrap(),
        ["prepared_params/int_1000"]
    );
    assert!(
        applied("linux", false, "1.10").unwrap().is_empty(),
        "no allowance applies there"
    );
    let error = applied("windows", false, "1.06").unwrap_err().to_string();
    assert!(
        error.contains(
            "BENCH_REGRESSION_RATIO must stay 1.05 while MARS gate allowances apply on windows"
        ),
        "{error}"
    );
}

#[test]
fn a_pair_takes_its_model_facts_from_the_mars_on_leg() {
    let sample = |ns: f64, model: Value| Sample {
        ns,
        throughput: json!({"Bytes": 1_048_602}),
        allocations: Some(
            json!({"iterations": 20, "allocations_per_iteration": 1.0, "bytes_per_iteration": 8.0}),
        ),
        server_cpu: Some(json!({"iterations": 4, "wall_seconds": 2.0, "server_cpu_seconds": 1.0})),
        model: Some(model),
    };
    let off = sample(4e6, json!({"packet_size": 4096, "request_bytes": 1}));
    let on = sample(
        6e6,
        json!({"packet_size": 8000, "request_bytes": 1_048_602}),
    );
    let result = pair_result("mars_workloads/big_send", "off", &off, &on).unwrap();
    assert_eq!(
        result["send_window"],
        json!({"packet_size": 8000, "request_bytes": 1_048_602})
    );
    assert_eq!(result["on_over_off"], json!(1.5));
    assert_eq!(
        result["sql_server_share_percent"],
        json!({"server_cpu_seconds": 0.0})
    );
    assert_eq!(
        result["mars_on_allocations"],
        on.allocations.clone().unwrap()
    );
    let mut other = sample(6e6, json!({}));
    other.throughput = json!({"Elements": 1});
    assert_eq!(
        pair_result("mars_workloads/big_send", "on", &off, &other)
            .unwrap_err()
            .to_string(),
        "mars_workloads/big_send: unmatched throughput"
    );
}

#[test]
fn send_window_facts_must_be_a_negotiated_packet_size_and_some_text() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(cwd).unwrap();
    let ids = ["mars_workloads/big_send"];
    let read = |facts: Value| {
        fs::write(
            dir.path().join("model-mars_on.json"),
            json!({ids[0]: facts}).to_string(),
        )
        .unwrap();
        records(dir.path(), "model", "mars_on", &ids, valid_model)
    };
    for size in [512, 8000, 32767] {
        let facts = json!({"packet_size": size, "request_bytes": 1});
        assert_eq!(read(facts.clone()).unwrap()[ids[0]], facts);
    }
    for facts in [
        json!({"packet_size": 511, "request_bytes": 1}),
        json!({"packet_size": 32768, "request_bytes": 1}),
        json!({"packet_size": 8000, "request_bytes": 0}),
        json!({"packet_size": 8000}),
    ] {
        assert!(read(facts.clone()).is_err(), "{facts}");
    }
}

const OFF: (bool, &[u16]) = (false, &[]);

#[test]
fn sql_server_share_is_per_iteration_over_the_off_wall_time() {
    // Binary-exact values: 4 OFF iterations of 0.5 s with 0.25 s of scheduler
    // CPU each, 5 ON iterations of 0.6 s with 0.3125 s each.
    let off = json!({"iterations": 4, "wall_seconds": 2.0, "server_cpu_seconds": 1.0, "server_process_cpu_seconds": 3.0});
    let on = json!({"iterations": 5, "wall_seconds": 3.0, "server_cpu_seconds": 1.5625, "server_process_cpu_seconds": 4.375});
    assert_eq!(
        shares(&off, &on).into_iter().collect::<Vec<_>>(),
        [
            ("server_cpu_seconds", 12.5),
            ("server_process_cpu_seconds", 25.0)
        ]
    );
    let mut scheduler_only = on.clone();
    scheduler_only
        .as_object_mut()
        .unwrap()
        .remove("server_process_cpu_seconds");
    assert_eq!(
        shares(&off, &scheduler_only)
            .into_iter()
            .collect::<Vec<_>>(),
        [("server_cpu_seconds", 12.5)],
        "a counter one leg did not measure has no share"
    );
    // Lab run 198608's first big_send confirmation pair (Linux, 81d0a612), with
    // shares computed in exact decimal from its server-cpu-mars_*.json: MARS
    // moved SQL Server's socket I/O off the workers the first counter counts,
    // so the counters disagree in sign.
    let off = json!({"iterations": 394, "wall_seconds": 2.00390448, "server_cpu_seconds": 1.841, "server_process_cpu_seconds": 1.959});
    let on = json!({"iterations": 257, "wall_seconds": 2.003526209, "server_cpu_seconds": 1.148, "server_process_cpu_seconds": 2.288});
    let lab = shares(&off, &on);
    assert!(
        (lab["server_cpu_seconds"] + 4.043_662_221_098_945).abs() < 1e-9,
        "{lab:?}"
    );
    assert!(
        (lab["server_process_cpu_seconds"] - 77.282_783_047_172_63).abs() < 1e-9,
        "{lab:?}"
    );
    assert_eq!(median(vec![3.0, 1.0, 2.0]), Some(2.0));
    assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), Some(2.5));
    assert_eq!(median(Vec::new()), None);
}

#[test]
fn client_cpu_is_reported_per_iteration_and_never_gated() {
    // Binary-exact: 4 OFF iterations of 0.5 s with 0.25 s and 1,000 cycles of
    // client CPU each, 5 ON iterations of 0.6 s with 0.3125 s and 1,250 cycles.
    let off = json!({"iterations": 4, "wall_seconds": 2.0, "client_cpu_seconds": 1.0, "client_cpu_cycles": 4000});
    let on = json!({"iterations": 5, "wall_seconds": 3.0, "client_cpu_seconds": 1.5625, "client_cpu_cycles": 6250});
    assert_eq!(
        super::client_cpu(&off, &on).into_iter().collect::<Vec<_>>(),
        [("client_cpu_cycles", 25.0), ("client_cpu_seconds", 12.5)]
    );
    let mut no_off_cycles = off.clone();
    no_off_cycles["client_cpu_cycles"] = json!(0);
    assert_eq!(
        super::client_cpu(&no_off_cycles, &on)
            .into_iter()
            .collect::<Vec<_>>(),
        [("client_cpu_seconds", 12.5)]
    );

    // A client-only record, as from a server that reports no CPU: no share,
    // a client percentage, and the same time verdict however large it is.
    let sample = |ns: f64, cpu: &Value| Sample {
        ns,
        throughput: json!(null),
        allocations: None,
        server_cpu: Some(cpu.clone()),
        model: None,
    };
    let id = "prepared_params/int_1000";
    let result = pair_result(id, "off", &sample(1e6, &off), &sample(1e6, &on)).unwrap();
    assert!(result.get("sql_server_share_percent").is_none(), "{result}");
    assert_eq!(
        result["client_cpu_percent"],
        json!({"client_cpu_cycles": 25.0, "client_cpu_seconds": 12.5})
    );
    let pair = Pair::from([(id.to_owned(), result)]);
    let gate = Gate { runs: 4, quorum: 3 };
    let decided = decide(
        &[id],
        &pair,
        &[],
        &BTreeMap::new(),
        Dec::parse("1.05").unwrap(),
        &gate,
        false,
    )
    .unwrap();
    assert_eq!(decided[0].1, "no confirmed regression above threshold");
    assert_eq!(
        decided[0].2["client_cpu_percent"],
        json!({"client_cpu_cycles": 25.0, "client_cpu_seconds": 12.5})
    );
}

#[test]
fn sql_server_cpu_records_are_optional_but_never_invalid() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(cwd).unwrap();
    let path = dir.path();
    let ids = ["prepared_params/int_1000", "prepared_params/nvarchar_1000"];
    let read = || records(path, "server-cpu", "mars_on", &ids, valid_server_cpu);
    assert!(read().unwrap().is_empty(), "no record file");

    let cpu = json!({"iterations": 3, "wall_seconds": 2.5, "server_cpu_seconds": 0.0});
    let write = |record: serde_json::Value| {
        fs::write(
            path.join("server-cpu-mars_on.json"),
            json!({ids[1]: record, "mars_workloads/tiny_cmd": {}}).to_string(),
        )
        .unwrap()
    };
    write(cpu.clone());
    let found = read().unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), [ids[1]]);
    assert_eq!(found[ids[1]], cpu);

    for (key, value) in [
        ("iterations", json!(0)),
        ("wall_seconds", json!(0.0)),
        ("server_cpu_seconds", json!(-0.001)),
        ("server_cpu_seconds", json!(null)),
        ("server_process_cpu_seconds", json!(-1.0)),
        ("server_process_cpu_seconds", json!("1.0")),
    ] {
        let mut invalid = cpu.clone();
        invalid[key] = value.clone();
        write(invalid);
        let error = read().unwrap_err().to_string();
        assert_eq!(
            error, "mars_on/prepared_params/nvarchar_1000: invalid server-cpu record",
            "{key} = {value}"
        );
    }
    let mut no_counter = cpu.clone();
    no_counter
        .as_object_mut()
        .unwrap()
        .remove("server_cpu_seconds");
    write(no_counter.clone());
    assert!(read().is_err(), "a record needs at least one counter");
    // Express and LocalDB report only their process's CPU.
    no_counter["server_process_cpu_seconds"] = json!(1.5);
    write(no_counter.clone());
    assert_eq!(read().unwrap()[ids[1]], no_counter);
    // Without a monitor connection, the pass records only the client's CPU.
    let client_only = json!({"iterations": 3, "wall_seconds": 2.5, "client_cpu_seconds": 0.75, "client_cpu_cycles": 12});
    write(client_only.clone());
    assert_eq!(read().unwrap()[ids[1]], client_only);
    for (key, value) in [
        ("client_cpu_seconds", json!(-0.5)),
        ("client_cpu_cycles", json!("12")),
    ] {
        let mut invalid = client_only.clone();
        invalid[key] = value;
        write(invalid);
        assert!(read().is_err(), "{key}");
    }
}

#[test]
fn only_a_full_run_asks_for_sql_server_cpu() {
    let requested = |run: Run| {
        let cmd = command(Path::new("bench"), Path::new("home"), "on", &[], false, run);
        cmd.get_envs()
            .find(|(key, _)| *key == "BENCH_SERVER_CPU")
            .and_then(|(_, value)| value?.to_str().map(str::to_owned))
    };
    let mock = Some("127.0.0.1:1433".parse().unwrap());
    let full = Run {
        smoke: false,
        mock: None,
    };
    let smoke = Run {
        smoke: true,
        mock: None,
    };
    assert_eq!(requested(full).as_deref(), Some("1"));
    assert_eq!(requested(smoke).as_deref(), Some("0"));
    assert_eq!(requested(Run { smoke: true, mock }).as_deref(), Some("0"));
}

#[test]
fn mock_overlap_evidence_comes_only_from_the_overlap_benchmarks() {
    // Ordinary ON legs opened sessions one after another, while the overlap
    // benchmarks were serialized onto one session at a time.
    let error = mock_evidence(
        [OFF, (true, &[0, 1][..]), (true, &[0, 1, 2, 3][..])],
        [(true, &[0][..]), (true, &[0, 0][..])],
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "mock saw 0 two-SID and 0 four-SID connections in the overlap benchmarks"
    );
}

#[test]
fn mock_off_evidence_comes_only_from_the_ordinary_legs() {
    // Every ordinary leg negotiated MARS; the one connection without it came
    // from the overlap benchmarks.
    let error = mock_evidence(
        [(true, &[0][..]), (true, &[0][..])],
        [OFF, (true, &[0, 1][..]), (true, &[0, 1, 2, 3][..])],
    )
    .unwrap_err()
    .to_string();
    assert_eq!(
        error,
        "mock saw no connection without MARS in the ordinary legs"
    );
}

#[test]
fn mock_evidence_counts_each_phase_by_its_own_connections() {
    let ordinary = [OFF, OFF, (true, &[0][..]), (true, &[0, 1][..])];
    let overlap = [
        (true, &[0, 1][..]),
        (true, &[1, 0][..]),
        (true, &[0, 0][..]),
        (true, &[0, 1, 2][..]),
        (true, &[0, 1, 2, 3, 4][..]),
        OFF,
    ];
    assert_eq!(
        mock_evidence(ordinary, overlap).unwrap(),
        MockEvidence {
            off: 2,
            two_sid: 2,
            four_sid: 1,
        }
    );
}

#[test]
fn mock_smoke_fails_on_a_protocol_violation_the_mock_tolerated() {
    let tolerated = [
        "SMP FIN SEQNUM 0 on SID 1 is not the last DATA SEQNUM 2 (MC-SMP 2.2.1, 3.1.5.1.3)"
            .to_owned(),
    ];
    mock_conformance([(1, &[][..]), (2, &[][..])]).unwrap();
    let error = mock_conformance([(1, &[][..]), (2, &tolerated[..]), (3, &[][..])])
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        r#"mock recorded client protocol violations: [(2, ["SMP FIN SEQNUM 0 on SID 1 is not the last DATA SEQNUM 2 (MC-SMP 2.2.1, 3.1.5.1.3)"])]"#
    );
}

#[test]
fn mock_smoke_reads_the_mock_only_once_it_closed_every_connection() {
    let mut looks = 0;
    wait_until_closed(
        || {
            looks += 1;
            if looks < 3 { vec![7] } else { Vec::new() }
        },
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(looks, 3);
    let error = wait_until_closed(|| vec![7, 9], std::time::Duration::ZERO)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "mock connections [7, 9] were still open after their benchmarks exited"
    );
}
