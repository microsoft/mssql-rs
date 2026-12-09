// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::{Gate, MockEvidence, allocations, check_historical, mock_evidence};
use serde_json::json;
use std::{fs, path::Path};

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
    let gate = Gate {
        threshold: 1.05,
        runs: 4,
        quorum: 3,
    };
    let clear = ("no confirmed regression above threshold", 2);
    assert_eq!(
        gate.verdict(false, 1.18, &[1.05, 1.051, 1.07, 0.99])
            .unwrap(),
        clear
    );
    assert_eq!(
        gate.verdict(false, 1.18, &[1.051, 1.052, 1.07, 0.99])
            .unwrap(),
        ("confirmed regression", 3)
    );
    assert_eq!(
        gate.verdict(false, 1.05, &[]).unwrap(),
        ("no confirmed regression above threshold", 0)
    );
    assert!(
        gate.verdict(false, 1.18, &[1.08; 3])
            .unwrap_err()
            .to_string()
            .contains("expected 4 confirmation pairs, got 3")
    );
    assert_eq!(gate.verdict(true, 1.4, &[]).unwrap(), ("inconclusive", 0));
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

const OFF: (bool, &[u16]) = (false, &[]);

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
