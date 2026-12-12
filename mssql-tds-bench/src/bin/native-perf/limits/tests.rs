// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{Dec, Kind, Pair, Rule, judge, rules, send_window_waits};
use crate::{COUNTED, allowances::Allowances, paired};
use mssql_tds_bench::prepared_params::NVARCHAR_1000_REQUEST_BYTES;
use serde_json::{Value, json};
use std::{cmp::Ordering, fs};

const BIG_SEND: &str = "mars_workloads/big_send";
const TINY_CMD: &str = "mars_workloads/tiny_cmd";

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn threshold() -> Dec {
    dec("1.05")
}

#[test]
fn decimals_decide_exactly_where_binary_floating_point_does_not() {
    assert_ne!(0.1 + 0.2, 0.3);
    let sum = Dec::of(0.1).unwrap().add(Dec::of(0.2).unwrap()).unwrap();
    assert_eq!(sum.cmp(Dec::of(0.3).unwrap()).unwrap(), Ordering::Equal);
    assert_eq!(dec("-1.50").cmp(dec("-1.5")).unwrap(), Ordering::Equal);
    assert_eq!(
        dec("2").mul(dec("1.05")).unwrap().cmp(dec("2.1")).unwrap(),
        Ordering::Equal
    );
    for text in ["", "1e5", "1.0.0", "-", ".5", "NaN"] {
        assert!(Dec::parse(text).is_err(), "{text}");
    }
    assert!(Dec::parse(&"9".repeat(40)).is_err());
    assert!(Dec::of(f64::INFINITY).is_err());
    let big = dec(&"9".repeat(30));
    assert!(big.mul(big).is_err(), "an overflow is an error, not a wrap");
}

#[test]
fn send_window_waits_follow_the_credit_arithmetic() {
    // big_send's 1,048,602-byte batch: 132 packets of 8,000 bytes and 64 waits,
    // or 65 packets and 31 waits at MARS over TLS's 16,368 (PR6's figures).
    assert_eq!(send_window_waits(8000, 1_048_602), (132, 64));
    assert_eq!(send_window_waits(16_368, 1_048_602), (65, 31));
    // 7,992 bytes of each 8,000-byte packet carry the 22-byte ALL_HEADERS and text.
    assert_eq!(send_window_waits(8000, 4 * 7992 - 22), (4, 0));
    assert_eq!(send_window_waits(8000, 4 * 7992 - 21), (5, 1));
    assert_eq!(send_window_waits(8000, 5 * 7992 - 21), (6, 1));
    assert_eq!(send_window_waits(8000, 6 * 7992 - 21), (7, 2));
    // nvarchar_1000's sp_execute, as the mock measured it: 7 packets of 8,000
    // bytes (2 waits) or 4 of 16,368 (none), as 6/7's triage counted.
    assert_eq!(send_window_waits(8000, NVARCHAR_1000_REQUEST_BYTES), (7, 2));
    assert_eq!(
        send_window_waits(16_368, NVARCHAR_1000_REQUEST_BYTES),
        (4, 0)
    );
}

fn pair(id: &str, result: Value) -> Pair {
    Pair::from([(id.to_owned(), result)])
}

#[test]
fn a_server_cpu_allowance_raises_only_its_hosts_limit() {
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
    let document =
        json!({"policy": "policy.md", "allowances": {"prepared_params/nvarchar_1000": entry}});
    fs::write(&path, document.to_string()).unwrap();
    let allowances = Allowances::load(&path, &paired(), &COUNTED).unwrap();
    assert!(rules(&allowances, "linux").unwrap().is_empty());
    let windows = rules(&allowances, "windows").unwrap();
    let rule = windows.get("prepared_params/nvarchar_1000");
    assert!(rule.is_some());

    let id = "prepared_params/nvarchar_1000";
    let judged = |rule: Option<&Rule>, on: f64| {
        let result = json!({"mars_off_ns": 1_000_000.0, "mars_on_ns": on,
                            "sql_server_share_percent": {"server_cpu_seconds": 9.5}});
        judge(id, rule, threshold(), &pair(id, result)).unwrap()
    };
    assert!(!judged(rule, 1_100_000.0).exceeded);
    assert!(judged(None, 1_100_000.0).exceeded, "no allowance on linux");
    assert!(!judged(rule, 1_140_000.0).exceeded, "14% is not over 14%");
    let over = judged(rule, 1_140_000.5);
    assert!(over.exceeded);
    assert_eq!(over.check["reasons"], json!(["time"]));
    assert_eq!(over.check["limit"], json!(1.14));
    assert_eq!(over.check["allowance"]["provisional"], json!(true));
    // Exactly 14% more, though the binary quotient is 1.1400000000000001.
    assert!(std::hint::black_box(7.98_f64) / 7.0 > 1.14);
    let exact = json!({"mars_off_ns": 7.0, "mars_on_ns": 7.98,
                       "sql_server_share_percent": {"server_cpu_seconds": 9.5}});
    assert!(
        !judge(id, rule, threshold(), &pair(id, exact))
            .unwrap()
            .exceeded
    );

    let unmeasured = json!({"mars_off_ns": 1e6, "mars_on_ns": 1e6});
    let error = judge(id, rule, threshold(), &pair(id, unmeasured))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("needs SQL Server's server_cpu_seconds in every pair"),
        "{error}"
    );
}

/// `big_send` OFF 5.09 ms (lab run 198421), 128 allocations and 1 MiB with MARS
/// off, plus the recorded ON−OFF delta of 145 allocations and 1,625.4 KiB.
fn big_send(on_ns: f64, on_allocations: f64, on_bytes: f64) -> Value {
    let counts = |allocations: f64, bytes: f64| json!({"iterations": 20, "allocations_per_iteration": allocations, "bytes_per_iteration": bytes});
    json!({
        "mars_off_ns": 5_090_000.0, "mars_on_ns": on_ns,
        "mars_off_allocations": counts(128.0, 1_048_576.0),
        "mars_on_allocations": counts(on_allocations, on_bytes),
        "send_window": {"packet_size": 8000, "request_bytes": 1_048_602},
    })
}

const CLEAN_ALLOCATIONS: f64 = 273.0;
const CLEAN_BYTES: f64 = 2_712_985.6;

fn send_window_rule(ceiling_ns: f64, allocations: f64) -> Rule {
    Rule {
        allowance: json!({"class": "protocol_wait"}),
        kind: Kind::SendWindow {
            probe: TINY_CMD.to_owned(),
            ceiling_ns: Dec::of(ceiling_ns).unwrap(),
            allocations: Dec::of(allocations).unwrap(),
            kib: dec("1625.4"),
        },
    }
}

fn with_probe(workload: Value, probe_off_ns: f64, probe_on_ns: f64) -> Pair {
    Pair::from([
        (BIG_SEND.to_owned(), workload),
        (
            TINY_CMD.to_owned(),
            json!({"mars_off_ns": probe_off_ns, "mars_on_ns": probe_on_ns}),
        ),
    ])
}

fn judge_big_send(
    rule: &Rule,
    workload: Value,
    probe_off_ns: f64,
    probe_on_ns: f64,
) -> (bool, Value) {
    let judged = judge(
        BIG_SEND,
        Some(rule),
        threshold(),
        &with_probe(workload, probe_off_ns, probe_on_ns),
    )
    .unwrap();
    (judged.exceeded, judged.check)
}

// Lab run 198421: 64 waits at tiny_cmd's 219 µs over 5.09 ms × 1.05 make a
// budget of 5,344,500 + 14,016,000 = 19,360,500 ns.
const BUDGET_NS: f64 = 19_360_500.0;

#[test]
fn the_send_window_budget_prices_each_wait_at_the_probe() {
    let rule = send_window_rule(250_000.0, 145.0);
    let (exceeded, check) = judge_big_send(
        &rule,
        big_send(8_380_000.0, CLEAN_ALLOCATIONS, CLEAN_BYTES),
        212_000.0,
        219_000.0,
    );
    assert!(!exceeded, "{check}");
    assert_eq!(
        check["send_window"],
        json!({"packet_size": 8000, "request_bytes": 1_048_602, "packets": 132, "waits": 64,
               "round_trip_ns": 219_000.0, "round_trip_bound": "probe MARS ON"})
    );
    assert_eq!(check["limit"], json!(BUDGET_NS / 5_090_000.0));
    assert_eq!(check["allocations_delta_per_iteration"], json!(145.0));
}

#[test]
fn a_pair_exactly_at_its_send_window_budget_passes() {
    // OFF 2 ms and 31 waits of 0.1 ms: 2.1 + 3.1 = 5.2 ms.
    let rule = send_window_rule(100_000.0, 0.0);
    let workload = |on_ns: f64| {
        json!({
            "mars_off_ns": 2_000_000.0, "mars_on_ns": on_ns,
            "mars_off_allocations": {"iterations": 20, "allocations_per_iteration": 1.0, "bytes_per_iteration": 0.0},
            "mars_on_allocations": {"iterations": 20, "allocations_per_iteration": 1.0, "bytes_per_iteration": 0.0},
            "send_window": {"packet_size": 16_368, "request_bytes": 1_048_602},
        })
    };
    let (exceeded, check) = judge_big_send(&rule, workload(5_200_000.0), 100_000.0, 100_000.0);
    assert!(!exceeded, "{check}");
    assert_eq!(check["send_window"]["waits"], json!(31));
    let (exceeded, check) = judge_big_send(&rule, workload(5_200_000.5), 100_000.0, 100_000.0);
    assert!(exceeded);
    assert_eq!(check["reasons"], json!(["time"]));
}

#[test]
fn a_client_regression_fails_on_the_ratchet_with_the_budget_unchanged() {
    let rule = send_window_rule(219_000.0, 145.0);
    let clean = judge_big_send(
        &rule,
        big_send(8_380_000.0, CLEAN_ALLOCATIONS, CLEAN_BYTES),
        212_000.0,
        219_000.0,
    );
    // An extra allocation per packet and an extra 1 MiB copy, 0.5 ms slower.
    let regressed = judge_big_send(
        &rule,
        big_send(
            8_880_000.0,
            CLEAN_ALLOCATIONS + 132.0,
            CLEAN_BYTES + 1_048_576.0,
        ),
        212_000.0,
        219_000.0,
    );
    assert!(!clean.0);
    assert!(regressed.0);
    assert_eq!(regressed.1["reasons"], json!(["allocations", "bytes"]));
    assert_eq!(
        regressed.1["limit"], clean.1["limit"],
        "the budget ignores big_send's own ON cost"
    );
    assert_eq!(regressed.1["send_window"], clean.1["send_window"]);
}

#[test]
fn an_allocation_free_regression_is_caught_only_above_the_time_budget() {
    // The ratchet sees only allocations: work that allocates nothing, such as a
    // copy into a reused buffer, passes until it exceeds the loose budget.
    let rule = send_window_rule(219_000.0, 145.0);
    let at = judge_big_send(
        &rule,
        big_send(BUDGET_NS, CLEAN_ALLOCATIONS, CLEAN_BYTES),
        212_000.0,
        219_000.0,
    );
    assert!(!at.0, "{}", at.1);
    let over = judge_big_send(
        &rule,
        big_send(BUDGET_NS + 1.0, CLEAN_ALLOCATIONS, CLEAN_BYTES),
        212_000.0,
        219_000.0,
    );
    assert!(over.0);
    assert_eq!(over.1["reasons"], json!(["time"]));
}

#[test]
fn a_slower_probe_widens_the_budget_only_to_its_clamps() {
    let bound = |ceiling_ns: f64, probe_off_ns: f64, probe_on_ns: f64| {
        let rule = send_window_rule(ceiling_ns, 145.0);
        let workload = big_send(8_380_000.0, CLEAN_ALLOCATIONS, CLEAN_BYTES);
        let check = judge_big_send(&rule, workload, probe_off_ns, probe_on_ns).1;
        (
            check["send_window"]["round_trip_ns"].as_f64().unwrap(),
            check["send_window"]["round_trip_bound"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    };
    assert_eq!(
        bound(250_000.0, 212_000.0, 219_000.0),
        (219_000.0, "probe MARS ON".into())
    );
    // Slower with MARS only: held to what the probe's own gate admits.
    assert_eq!(
        bound(250_000.0, 212_000.0, 438_000.0),
        (222_600.0, "probe MARS OFF × threshold".into())
    );
    // Slower in both modes: held to the ceiling.
    assert_eq!(
        bound(250_000.0, 420_000.0, 438_000.0),
        (250_000.0, "ceiling".into())
    );
    // A probe that doubles only in a confirmation pair cannot rescue a slower
    // big_send: 20 ms is over the 19.36 ms budget of the 219 µs ceiling.
    let rule = send_window_rule(219_000.0, 145.0);
    let (exceeded, check) = judge_big_send(
        &rule,
        big_send(20_000_000.0, CLEAN_ALLOCATIONS, CLEAN_BYTES),
        212_000.0,
        438_000.0,
    );
    assert!(exceeded, "{check}");
    assert_eq!(check["reasons"], json!(["time"]));
}

#[test]
fn the_ratchet_admits_three_percent_or_one_unit() {
    let rule = send_window_rule(219_000.0, 145.0);
    let judged = |allocations: f64, bytes: f64| {
        judge_big_send(
            &rule,
            big_send(8_380_000.0, allocations, bytes),
            212_000.0,
            219_000.0,
        )
    };
    // 145 + 4.35 allocations and 1,625.4 + 48.762 KiB (1,714,341.888 bytes).
    assert!(!judged(277.35, CLEAN_BYTES).0);
    assert_eq!(
        judged(277.36, CLEAN_BYTES).1["reasons"],
        json!(["allocations"])
    );
    assert!(!judged(CLEAN_ALLOCATIONS, 2_762_917.888).0);
    assert_eq!(
        judged(CLEAN_ALLOCATIONS, 2_762_917.889).1["reasons"],
        json!(["bytes"])
    );
    // 3% of 10 is under one allocation.
    let small = send_window_rule(219_000.0, 10.0);
    let small_judged = |allocations: f64| {
        judge_big_send(
            &small,
            big_send(8_380_000.0, allocations, CLEAN_BYTES),
            212_000.0,
            219_000.0,
        )
        .0
    };
    assert!(!small_judged(128.0 + 11.0));
    assert!(small_judged(128.0 + 11.5));
}

#[test]
fn a_send_window_allowance_without_its_evidence_fails_closed() {
    let rule = send_window_rule(219_000.0, 145.0);
    let error = |pair: Pair| {
        judge(BIG_SEND, Some(&rule), threshold(), &pair)
            .unwrap_err()
            .to_string()
    };
    let workload = big_send(8_380_000.0, CLEAN_ALLOCATIONS, CLEAN_BYTES);
    assert!(
        error(pair(BIG_SEND, workload.clone()))
            .contains("needs its round-trip probe mars_workloads/tiny_cmd")
    );
    let mut no_facts = workload.clone();
    no_facts.as_object_mut().unwrap().remove("send_window");
    assert!(
        error(with_probe(no_facts, 212_000.0, 219_000.0))
            .contains("needs the send-window model's facts")
    );
    let mut no_counts = workload;
    no_counts
        .as_object_mut()
        .unwrap()
        .remove("mars_on_allocations");
    assert!(error(with_probe(no_counts, 212_000.0, 219_000.0)).contains("needs allocation counts"));
}
