// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{Allowances, Class, Host, markdown_anchors};
use crate::{COUNTED, Result, Suite, paired};
use serde_json::{Value, json};
use std::fs;

const PAIRED: &[Suite] = &[
    (
        "mars_workloads",
        &[
            "mars_workloads/tiny_cmd",
            "mars_workloads/big_result",
            "mars_workloads/big_send",
        ],
    ),
    (
        "query_prepared",
        &["prepared_params/int_1000", "prepared_params/nvarchar_1000"],
    ),
];
const POLICY: &str = "# Gate\n\n## SQL Server statement CPU\n\n```md\n## Fenced heading\n```\n\n\
                      ### SMP send window on large batches ##\n####### Seven\n";

fn load(allowances: Value) -> Result<Allowances> {
    let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    fs::write(dir.path().join("policy.md"), POLICY).unwrap();
    let path = dir.path().join("allowances.json");
    let document = json!({"policy": "policy.md", "allowances": allowances});
    fs::write(&path, document.to_string()).unwrap();
    Allowances::load(&path, PAIRED, &["mars_workloads"])
}

fn server_cpu() -> Value {
    json!({
        "policy_section": "sql-server-statement-cpu",
        "share_counter": "server_cpu_seconds",
        "windows": {"sql_server_share_percent": 10.9, "allowed_percent": 16, "evidence": "lab P9"}
    })
}

fn protocol_wait() -> Value {
    json!({
        "policy_section": "smp-send-window-on-large-batches",
        "class": "protocol_wait",
        "model": "send_window",
        "round_trip_probe": "mars_workloads/tiny_cmd",
        "linux": {
            "allocations_delta_per_iteration": 145.0,
            "kib_delta_per_iteration": 1625.4,
            "round_trip_probe_ceiling_ns": 219000.0,
            "evidence": "lab 198421"
        }
    })
}

#[test]
fn both_classes_load_with_their_rules_applied() {
    let mut capped = server_cpu();
    capped["share_counter"] = json!("server_process_cpu_seconds");
    capped["linux"] =
        json!({"sql_server_share_percent": 51.8, "allowed_percent": 25, "provisional": true});
    capped["macos"] =
        json!({"sql_server_share_percent": 2.0, "allowed_percent": 7, "provisional": true});
    let loaded = load(json!({
        "prepared_params/nvarchar_1000": server_cpu(),
        "prepared_params/int_1000": capped,
        "mars_workloads/big_send": protocol_wait(),
    }))
    .unwrap();
    let nvarchar = &loaded.entries["prepared_params/nvarchar_1000"];
    assert_eq!(nvarchar.policy_section, "sql-server-statement-cpu");
    assert_eq!(
        nvarchar.class,
        Class::ServerCpu {
            counter: "server_cpu_seconds"
        }
    );
    assert_eq!(
        nvarchar.hosts["windows"],
        Host::ServerCpu {
            share_percent: 10.9,
            allowed_percent: 16,
            provisional: false
        }
    );
    let int = &loaded.entries["prepared_params/int_1000"];
    assert_eq!(
        int.class,
        Class::ServerCpu {
            counter: "server_process_cpu_seconds"
        }
    );
    assert_eq!(
        int.hosts["linux"],
        Host::ServerCpu {
            share_percent: 51.8,
            allowed_percent: 25,
            provisional: true
        }
    );
    assert_eq!(
        int.hosts["macos"],
        Host::ServerCpu {
            share_percent: 2.0,
            allowed_percent: 7,
            provisional: true
        },
        "a share of exactly 2 points earns an allowance"
    );
    let big_send = &loaded.entries["mars_workloads/big_send"];
    assert_eq!(
        big_send.class,
        Class::ProtocolWait {
            probe: "mars_workloads/tiny_cmd".into()
        }
    );
    assert_eq!(
        big_send.hosts["linux"],
        Host::ProtocolWait {
            allocations: 145.0,
            kib: 1625.4,
            ceiling_ns: 219000.0,
            provisional: false
        }
    );
    assert_eq!(big_send.hosts.len(), 1);
}

#[test]
fn the_committed_allowances_load_against_the_gate_catalog() {
    let loaded = Allowances::load(&Allowances::committed(), &paired(), &COUNTED).unwrap();
    assert_eq!(loaded.document["policy"], "mars-gate-policy.md");
}

#[test]
fn a_prepared_workload_prices_its_waits_with_prepared_execute() {
    let load_with = |probe: &str| {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        fs::write(dir.path().join("policy.md"), POLICY).unwrap();
        let path = dir.path().join("allowances.json");
        let mut entry = protocol_wait();
        entry["round_trip_probe"] = json!(probe);
        let document = json!({"policy": "policy.md",
                              "allowances": {"prepared_params/nvarchar_1000": entry}});
        fs::write(&path, document.to_string()).unwrap();
        Allowances::load(&path, &paired(), &COUNTED)
    };
    let loaded = load_with("prepared_execute").unwrap();
    assert_eq!(
        loaded.entries["prepared_params/nvarchar_1000"].class,
        Class::ProtocolWait {
            probe: "prepared_execute".into()
        }
    );
    let error = load_with("mars_workloads/tiny_cmd")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("'round_trip_probe' must be another workload of query_prepared"),
        "{error}"
    );
}

#[test]
fn every_rule_rejects_its_own_violation() {
    let edit = |base: fn() -> Value, f: fn(&mut Value)| {
        let mut entry = base();
        f(&mut entry);
        entry
    };
    let nvarchar = |entry: Value| json!({"prepared_params/nvarchar_1000": entry});
    let big_send = |entry: Value| json!({"mars_workloads/big_send": entry});
    let cases = [
        (
            "no section",
            nvarchar(json!({"windows": {}})),
            "needs a 'policy_section'",
        ),
        (
            "fenced heading",
            nvarchar(edit(server_cpu, |e| {
                e["policy_section"] = json!("fenced-heading")
            })),
            "names no section of policy.md: #fenced-heading",
        ),
        (
            "level 7",
            nvarchar(edit(server_cpu, |e| e["policy_section"] = json!("seven"))),
            "names no section of policy.md: #seven",
        ),
        (
            "unpaired workload",
            json!({"mars_overlap/warm": server_cpu()}),
            "the MARS ON/OFF gate does not pair this workload",
        ),
        (
            "unknown class",
            nvarchar(edit(server_cpu, |e| e["class"] = json!("client"))),
            "'class' must be server_cpu or protocol_wait",
        ),
        (
            "server_cpu with a probe",
            nvarchar(edit(server_cpu, |e| {
                e["round_trip_probe"] = json!("prepared_params/int_1000")
            })),
            "'model' and 'round_trip_probe' belong to protocol_wait",
        ),
        (
            "no counter",
            nvarchar(edit(server_cpu, |e| {
                e.as_object_mut().unwrap().remove("share_counter");
            })),
            "a server_cpu allowance names its 'share_counter', one of",
        ),
        (
            "unknown counter",
            nvarchar(edit(server_cpu, |e| {
                e["share_counter"] = json!("wait_seconds")
            })),
            "a server_cpu allowance names its 'share_counter', one of",
        ),
        (
            "protocol_wait with a counter",
            big_send(edit(protocol_wait, |e| {
                e["share_counter"] = json!("server_cpu_seconds")
            })),
            "'share_counter' belongs to server_cpu",
        ),
        (
            "no model",
            big_send(edit(protocol_wait, |e| {
                e.as_object_mut().unwrap().remove("model");
            })),
            "needs the 'send_window' model",
        ),
        (
            "uncounted suite",
            nvarchar(edit(protocol_wait, |e| {
                e["round_trip_probe"] = json!("prepared_params/int_1000")
            })),
            "query_prepared does not count allocations for the ratchet",
        ),
        (
            "probe is the workload",
            big_send(edit(protocol_wait, |e| {
                e["round_trip_probe"] = json!("mars_workloads/big_send")
            })),
            "'round_trip_probe' must be another workload of mars_workloads",
        ),
        (
            "probe in another suite",
            big_send(edit(protocol_wait, |e| {
                e["round_trip_probe"] = json!("prepared_params/int_1000")
            })),
            "'round_trip_probe' must be another workload of mars_workloads",
        ),
        (
            "probe that is not a round trip",
            big_send(edit(protocol_wait, |e| {
                e["round_trip_probe"] = json!("mars_workloads/big_result")
            })),
            "'mars_workloads/big_result' is not a round-trip probe",
        ),
        (
            "no probe ceiling",
            big_send(edit(protocol_wait, |e| {
                e["linux"]
                    .as_object_mut()
                    .unwrap()
                    .remove("round_trip_probe_ceiling_ns");
            })),
            "'round_trip_probe_ceiling_ns' must be a number",
        ),
        (
            "zero probe ceiling",
            big_send(edit(protocol_wait, |e| {
                e["linux"]["round_trip_probe_ceiling_ns"] = json!(0)
            })),
            "'round_trip_probe_ceiling_ns' must be positive",
        ),
        (
            "probe with an allowance",
            json!({
                "mars_workloads/big_send": protocol_wait(),
                "mars_workloads/tiny_cmd": edit(server_cpu, |e| {
                    e["windows"] = json!({"sql_server_share_percent": 2, "allowed_percent": 7, "provisional": true})
                }),
            }),
            "its round-trip probe 'mars_workloads/tiny_cmd' must have no allowance",
        ),
        (
            "no host",
            nvarchar(
                json!({"policy_section": "sql-server-statement-cpu", "share_counter": "server_cpu_seconds"}),
            ),
            "needs entries keyed by host",
        ),
        (
            "unknown host",
            nvarchar(edit(server_cpu, |e| e["freebsd"] = e["windows"].clone())),
            "needs entries keyed by host",
        ),
        (
            "ratchet field on server_cpu",
            nvarchar(edit(server_cpu, |e| {
                e["windows"]["kib_delta_per_iteration"] = json!(1)
            })),
            "on windows: expected only",
        ),
        (
            "share field on protocol_wait",
            big_send(edit(protocol_wait, |e| {
                e["linux"]["allowed_percent"] = json!(30)
            })),
            "on linux: expected only",
        ),
        (
            "provisional not a flag",
            nvarchar(edit(server_cpu, |e| {
                e["windows"]["provisional"] = json!("yes")
            })),
            "'provisional' must be true or false",
        ),
        (
            "no evidence",
            nvarchar(edit(server_cpu, |e| e["windows"]["evidence"] = json!(" "))),
            "a measured allowance must cite its 'evidence'",
        ),
        (
            "evidence not text",
            big_send(edit(protocol_wait, |e| {
                e["linux"]["evidence"] = json!(198421)
            })),
            "a measured allowance must cite its 'evidence'",
        ),
        (
            "share not a number",
            nvarchar(edit(server_cpu, |e| {
                e["windows"]["sql_server_share_percent"] = json!(true)
            })),
            "'sql_server_share_percent' must be a number",
        ),
        (
            "share below two points",
            nvarchar(edit(
                server_cpu,
                |e| {
                    e["windows"] = json!({"sql_server_share_percent": 1.9, "allowed_percent": 7, "evidence": "x"})
                },
            )),
            "a SQL Server share below 2% needs no allowance",
        ),
        (
            "not rounded up",
            nvarchar(edit(server_cpu, |e| {
                e["windows"]["allowed_percent"] = json!(15)
            })),
            "must be 5% plus the 10.9% SQL Server share, rounded up, at most 25%: 16",
        ),
        (
            "not a whole percent",
            nvarchar(edit(server_cpu, |e| {
                e["windows"]["allowed_percent"] = json!(16.0)
            })),
            "rounded up, at most 25%: 16",
        ),
        (
            "over the cap",
            nvarchar(edit(
                server_cpu,
                |e| e["windows"] = json!({"sql_server_share_percent": 20.1, "allowed_percent": 26, "evidence": "x"}),
            )),
            "rounded up, at most 25%: 25",
        ),
        (
            "ratchet not a number",
            big_send(edit(protocol_wait, |e| {
                e["linux"]["kib_delta_per_iteration"] = json!("1625.4")
            })),
            "'kib_delta_per_iteration' must be a number",
        ),
    ];
    for (name, allowances, expected) in cases {
        let error = load(allowances).unwrap_err().to_string();
        assert!(error.contains(expected), "{name}: {error}");
    }
}

#[test]
fn the_document_has_exactly_a_policy_and_allowances() {
    let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let path = dir.path().join("allowances.json");
    for document in [
        json!({"allowances": {}}),
        json!({"policy": "policy.md", "allowances": []}),
        json!({"policy": "policy.md", "allowances": {}, "threshold": 1.1}),
    ] {
        fs::write(&path, document.to_string()).unwrap();
        let error = Allowances::load(&path, PAIRED, &[])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("expected a 'policy' path and an 'allowances' object"),
            "{document}: {error}"
        );
    }
    // As in the ODBC comparator, only an allowance needs the policy to explain it.
    fs::write(
        &path,
        json!({"policy": "missing.md", "allowances": {}}).to_string(),
    )
    .unwrap();
    assert!(
        Allowances::load(&path, PAIRED, &[])
            .unwrap()
            .entries
            .is_empty()
    );
}

#[test]
fn anchors_follow_the_odbc_comparator() {
    assert_eq!(
        markdown_anchors(POLICY).into_iter().collect::<Vec<_>>(),
        [
            "gate",
            "smp-send-window-on-large-batches",
            "sql-server-statement-cpu"
        ]
    );
    assert_eq!(
        markdown_anchors("### `mars_workloads/big_send`: C# & SMP")
            .into_iter()
            .collect::<Vec<_>>(),
        ["mars_workloadsbig_send-c--smp"]
    );
}
