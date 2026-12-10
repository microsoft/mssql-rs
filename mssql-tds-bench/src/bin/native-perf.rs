// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Collect matched Criterion samples; never infer a zero delta from a missing row.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use mssql_tds::connection::client_context::DriverVersion;
use serde_json::{Value, json};

#[cfg(feature = "mock-smoke")]
#[path = "native-perf/mock.rs"]
mod mock;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Suite = (&'static str, &'static [&'static str]);

const PERF: Suite = (
    "tds_perf",
    &[
        "connect_only",
        "connect_fetch_multiple_packets",
        "row_iteration/iter_rows",
        "fetch_large_encrypted/fetch_large_encrypted",
    ],
);
const FIXED: &[Suite] = &[
    (
        "connection",
        &[
            "connect_close",
            "concurrent_connects/50",
            "concurrent_connects/100",
        ],
    ),
    (
        "query_rows",
        &[
            "simple_select_one_row",
            "select_n_rows/100",
            "select_n_rows/1000",
            "select_n_rows/10000",
            "single_insert",
        ],
    ),
    (
        "query_procs",
        &[
            "parameterized_sp_executesql",
            "stored_procedure",
            "stored_procedure_output",
        ],
    ),
    (
        "query_prepared",
        &[
            "prepared_execute",
            "prepared_prepexec",
            "batched_statements",
            "prepared_params/int_1000",
            "prepared_params/nvarchar_1000",
            "prepared_params/float_1000",
        ],
    ),
    (
        "datatypes",
        &[
            "primitives/decode",
            "scalars/decode",
            "strings",
            "temporal/decode",
            "lob/1048576",
            "lob/20971520",
        ],
    ),
    ("bulk", &["bulk_insert/500", "bulk_insert/5000"]),
    (
        "tds_specific",
        &[
            "packet_size_sensitivity/4096",
            "packet_size_sensitivity/8192",
            "packet_size_sensitivity/32768",
            "row_iteration_throughput/next_row",
        ],
    ),
];
const SMOKE: &[Suite] = &[
    ("tds_perf", &["connect_only", "row_iteration/iter_rows"]),
    ("query_rows", &["simple_select_one_row"]),
    ("mars_workloads", &["mars_workloads/tiny_cmd"]),
];
const OVERLAP: Suite = (
    "mars_overlap",
    &[
        "mars_overlap/cold",
        "mars_overlap/warm",
        "mars_overlap/parallel_4x",
    ],
);
/// One request at a time: on the client with MARS off, through a MARS request
/// with it on.
const MARS_WORKLOADS: Suite = (
    "mars_workloads",
    &[
        "mars_workloads/tiny_cmd",
        "mars_workloads/big_result",
        "mars_workloads/big_send",
    ],
);
/// Suites whose benchmarks also count their allocations per iteration.
const COUNTED: [&str; 2] = [MARS_WORKLOADS.0, OVERLAP.0];
/// SQL Server CPU counters `mssql_tds_bench::server_cpu` records: its
/// schedulers' workers' and its whole process's.
const SHARE_COUNTERS: [&str; 2] = ["server_cpu_seconds", "server_process_cpu_seconds"];

/// Every suite the ON/OFF gate pairs, in the order `full` measures them.
fn paired() -> Vec<Suite> {
    [FIXED, &[PERF, MARS_WORKLOADS]].concat()
}

#[derive(Debug)]
struct Sample {
    ns: f64,
    throughput: Value,
    allocations: Option<Value>,
    server_cpu: Option<Value>,
}

fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(
        &fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?,
    )?)
}

fn read_samples(dir: &Path, label: &str, samples: &mut BTreeMap<String, Sample>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if entry.file_name() != label {
            read_samples(&path, label, samples)?;
            continue;
        }
        let metadata = read_json(&path.join("benchmark.json"))?;
        let id = metadata["full_id"]
            .as_str()
            .ok_or("missing Criterion workload ID")?;
        let estimate = read_json(&path.join("estimates.json"))?;
        let ns = estimate["mean"]["point_estimate"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| format!("{label}/{id}: missing or invalid elapsed time"))?;
        let raw = read_json(&path.join("sample.json"))?;
        let iters = raw["iters"].as_array().ok_or("missing iterations")?;
        let times = raw["times"].as_array().ok_or("missing times")?;
        if times.len() < 10
            || iters.len() != times.len()
            || !iters
                .iter()
                .chain(times)
                .all(|n| n.as_f64().is_some_and(|v| v.is_finite() && v > 0.0))
        {
            return Err(format!("{label}/{id}: invalid or incomplete raw samples").into());
        }
        if samples
            .insert(
                id.into(),
                Sample {
                    ns,
                    throughput: metadata["throughput"].clone(),
                    allocations: None,
                    server_cpu: None,
                },
            )
            .is_some()
        {
            return Err(format!("{label}/{id}: duplicate workload").into());
        }
    }
    Ok(())
}

fn samples(home: &Path, label: &str, ids: &[&str]) -> Result<BTreeMap<String, Sample>> {
    let mut found = BTreeMap::new();
    read_samples(home, label, &mut found)?;
    let wanted: BTreeSet<_> = ids.iter().copied().collect();
    let actual: BTreeSet<_> = found.keys().map(String::as_str).collect();
    if wanted.is_empty() || actual != wanted {
        return Err(format!(
            "{label}: missing {:?}, unexpected {:?}",
            wanted.difference(&actual).collect::<Vec<_>>(),
            actual.difference(&wanted).collect::<Vec<_>>()
        )
        .into());
    }
    Ok(found)
}

/// The allocation counts a counting benchmark recorded for each of `ids` under
/// `label` (see `mssql_tds_bench::alloc::record_allocations`).
fn allocations(home: &Path, label: &str, ids: &[&str]) -> Result<BTreeMap<String, Value>> {
    let recorded = read_json(&home.join(format!("allocations-{label}.json")))?;
    ids.iter()
        .map(|&id| {
            let counts = &recorded[id];
            let valid = ["allocations_per_iteration", "bytes_per_iteration"]
                .iter()
                .all(|key| {
                    counts[key]
                        .as_f64()
                        .is_some_and(|v| v.is_finite() && v >= 0.0)
                });
            if !valid || !counts["iterations"].as_u64().is_some_and(|n| n > 0) {
                return Err(format!("{label}/{id}: missing or invalid allocation counts").into());
            }
            Ok((id.to_owned(), counts.clone()))
        })
        .collect()
}

/// The records a benchmark left for any of `ids` in `<kind>-<label>.json`
/// (see `mssql_tds_bench::record`). A workload without one is absent; an
/// invalid one fails the run.
fn records(
    home: &Path,
    kind: &str,
    label: &str,
    ids: &[&str],
    valid: fn(&Value) -> bool,
) -> Result<BTreeMap<String, Value>> {
    let path = home.join(format!("{kind}-{label}.json"));
    let recorded = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display()).into()),
    };
    let mut found = BTreeMap::new();
    for &id in ids {
        match recorded.get(id) {
            None => {}
            Some(record) if valid(record) => {
                found.insert(id.to_owned(), record.clone());
            }
            Some(_) => return Err(format!("{label}/{id}: invalid {kind} record").into()),
        }
    }
    Ok(found)
}

/// A counted pass of `mssql_tds_bench::server_cpu`: `iterations` runs that took
/// `wall_seconds` of their own time, and the CPU each counter SQL Server
/// reports advanced meanwhile.
fn valid_server_cpu(record: &Value) -> bool {
    let seconds = |key: &str| record[key].as_f64().filter(|v| v.is_finite() && *v >= 0.0);
    let counters: Vec<_> = SHARE_COUNTERS
        .into_iter()
        .filter(|&counter| record.get(counter).is_some())
        .collect();
    record["iterations"].as_u64().is_some_and(|n| n > 0)
        && seconds("wall_seconds").is_some_and(|v| v > 0.0)
        && !counters.is_empty()
        && counters
            .into_iter()
            .all(|counter| seconds(counter).is_some())
}

/// SQL Server's extra CPU per iteration with MARS on, as a percent of the MARS
/// off wall time per iteration, for each counter both legs measured: the ODBC
/// comparator's `server_share`, per iteration of the counted passes.
fn shares(off: &Value, on: &Value) -> BTreeMap<&'static str, f64> {
    let per_iteration = |record: &Value, key: &str| {
        Some(record.get(key)?.as_f64()? / record["iterations"].as_u64()? as f64)
    };
    SHARE_COUNTERS
        .into_iter()
        .filter_map(|counter| {
            let extra = per_iteration(on, counter)? - per_iteration(off, counter)?;
            Some((counter, extra / per_iteration(off, "wall_seconds")? * 100.0))
        })
        .collect()
}

/// The median, as the report shows a workload's SQL Server share.
fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        n if n % 2 == 1 => Some(values[middle]),
        _ => Some((values[middle - 1] + values[middle]) / 2.0),
    }
}

// The historical gate parses critcmp's displayed ratios. Check that *it* saw
// every requested ID too, including on each filtered confirmation run.
fn check_historical(
    home: &Path,
    suite: &str,
    left: &str,
    right: &str,
    table: &Path,
    filter: &[String],
) -> Result<()> {
    if left == right {
        return Err("comparison requires distinct sample labels".into());
    }
    let catalog: Vec<_> = match suite {
        "perf" => PERF.1.to_vec(),
        "fixed" => FIXED
            .iter()
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect(),
        _ => return Err(format!("unknown historical suite {suite}").into()),
    };
    let ids = if filter.is_empty() {
        catalog.clone()
    } else {
        filter.iter().map(String::as_str).collect()
    };
    if !ids.iter().all(|id| catalog.contains(id)) {
        return Err("unknown confirmation workload".into());
    }
    let a = samples(home, left, &ids)?;
    let b = samples(home, right, &ids)?;
    let comparison = fs::read_to_string(table)?;
    let mut seen = BTreeSet::new();
    for line in comparison.lines() {
        let cells: Vec<_> = line.split_whitespace().collect();
        if cells.len() >= 6
            && [cells[1], cells[5]]
                .iter()
                .all(|s| s.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0))
            && !seen.insert(cells[0])
        {
            return Err(format!("duplicate critcmp entry: {}", cells[0]).into());
        }
    }
    if seen != ids.iter().copied().collect()
        || ids.iter().any(|&id| a[id].throughput != b[id].throughput)
    {
        return Err(
            "critcmp did not report every matched workload with identical throughput units".into(),
        );
    }
    Ok(())
}

fn binaries(suites: &[Suite]) -> Result<BTreeMap<String, PathBuf>> {
    let mut compile = Command::new("cargo");
    compile.args([
        "bench",
        "--frozen",
        "--no-run",
        "--message-format=json-render-diagnostics",
        "-p",
        "mssql-tds-bench",
        "--features",
        "mars-workloads",
    ]);
    for (name, _) in suites {
        compile.args(["--bench", name]);
    }
    let output = compile.stderr(Stdio::inherit()).output()?;
    if !output.status.success() {
        return Err("benchmark compilation failed".into());
    }
    let mut bins = BTreeMap::new();
    for line in std::str::from_utf8(&output.stdout)?.lines() {
        let artifact: Value = serde_json::from_str(line)?;
        if artifact["target"]["kind"] == json!(["bench"])
            && let (Some(name), Some(path)) = (
                artifact["target"]["name"].as_str(),
                artifact["executable"].as_str(),
            )
        {
            bins.insert(name.into(), PathBuf::from(path));
        }
    }
    if !suites.iter().all(|(name, _)| bins.contains_key(*name)) {
        return Err("missing requested benchmark binary".into());
    }
    Ok(bins)
}

#[derive(Clone, Copy)]
struct Run {
    smoke: bool,
    mock: Option<SocketAddr>,
}

/// One benchmark process measuring `ids` in `mode`.
fn command(exe: &Path, home: &Path, mode: &str, ids: &[&str], filtered: bool, run: Run) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("CRITERION_HOME", home)
        .env("BENCH_MARS", mode)
        .env("BENCH_REQUIRE_SERVER", "1")
        // Only a full run records SQL Server's CPU. Set both ways, so neither an
        // inherited value nor `.env` turns the pass on in smoke.
        .env("BENCH_SERVER_CPU", if run.smoke { "0" } else { "1" })
        .env_remove("BENCH_NATIVE_FIXTURE")
        .args([
            "--bench",
            "--save-baseline",
            &format!("mars_{mode}"),
            "--noplot",
        ]);
    if let Some(address) = run.mock {
        cmd.env("BENCH_NATIVE_FIXTURE", "mock-smoke")
            .env("DB_HOST", address.ip().to_string())
            .env("DB_PORT", address.port().to_string())
            .env("DB_USERNAME", "sa")
            .env("SQL_PASSWORD", "MockPassword123!")
            .env("TRUST_SERVER_CERTIFICATE", "true")
            .env("BENCH_ENCRYPT", "off");
    }
    if filtered {
        cmd.arg(format!("^({})$", ids.join("|")));
    }
    if run.smoke {
        cmd.args([
            "--warm-up-time",
            "1",
            "--measurement-time",
            "1",
            "--sample-size",
            "10",
        ]);
    }
    cmd
}

fn measure(
    exe: &Path,
    home: &Path,
    mode: &str,
    ids: &[&str],
    filtered: bool,
    counted: bool,
    run: Run,
) -> Result<BTreeMap<String, Sample>> {
    let label = format!("mars_{mode}");
    let mut cmd = command(exe, home, mode, ids, filtered, run);
    println!(">>> {}: {label} {ids:?}", home.display());
    if !cmd.status()?.success() {
        return Err(format!("{label}: benchmark process failed").into());
    }
    let mut found = samples(home, &label, ids)?;
    if counted {
        for (id, counts) in allocations(home, &label, ids)? {
            found.get_mut(&id).expect("sampled").allocations = Some(counts);
        }
    }
    for (id, cpu) in records(home, "server-cpu", &label, ids, valid_server_cpu)? {
        found.get_mut(&id).expect("sampled").server_cpu = Some(cpu);
    }
    Ok(found)
}

fn pair(
    exe: &Path,
    home: &Path,
    ids: &[&str],
    on_first: bool,
    filtered: bool,
    counted: bool,
    run: Run,
) -> Result<BTreeMap<String, Value>> {
    let (a, b) = if on_first {
        ("on", "off")
    } else {
        ("off", "on")
    };
    let first = measure(exe, home, a, ids, filtered, counted, run)?;
    let second = measure(exe, home, b, ids, filtered, counted, run)?;
    let (off, on) = if on_first {
        (second, first)
    } else {
        (first, second)
    };
    let mut results = BTreeMap::new();
    for &id in ids {
        if off[id].throughput != on[id].throughput {
            return Err(format!("{id}: unmatched throughput").into());
        }
        let mut result = json!({
            "first_mode": a, "mars_off_ns": off[id].ns, "mars_on_ns": on[id].ns,
            "throughput_per_iteration": off[id].throughput, "on_over_off": on[id].ns / off[id].ns
        });
        if let (Some(off_counts), Some(on_counts)) = (&off[id].allocations, &on[id].allocations) {
            result["mars_off_allocations"] = off_counts.clone();
            result["mars_on_allocations"] = on_counts.clone();
        }
        if let (Some(off_cpu), Some(on_cpu)) = (&off[id].server_cpu, &on[id].server_cpu) {
            result["mars_off_server_cpu"] = off_cpu.clone();
            result["mars_on_server_cpu"] = on_cpu.clone();
            result["sql_server_share_percent"] = json!(shares(off_cpu, on_cpu));
        }
        results.insert(id.into(), result);
    }
    Ok(results)
}

fn knob<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match env::var(name) {
        Ok(raw) => raw
            .parse()
            .map_err(|_| format!("invalid {name}: {raw}").into()),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(e.into()),
    }
}

struct Gate {
    threshold: f64,
    runs: usize,
    quorum: usize,
}

impl Gate {
    fn verdict(
        &self,
        smoke: bool,
        screening: f64,
        confirmations: &[f64],
    ) -> Result<(&'static str, usize)> {
        let expected = if !smoke && screening > self.threshold {
            self.runs
        } else {
            0
        };
        if confirmations.len() != expected {
            return Err(format!(
                "expected {expected} confirmation pairs, got {}",
                confirmations.len()
            )
            .into());
        }
        let hits = confirmations
            .iter()
            .filter(|&&v| v > self.threshold)
            .count();
        let verdict = if smoke {
            "inconclusive"
        } else if hits >= self.quorum {
            "confirmed regression"
        } else {
            "no confirmed regression above threshold"
        };
        Ok((verdict, hits))
    }
}

fn run_modes(
    scope: &str,
    results: &Path,
    mock: Option<SocketAddr>,
    before_overlap: impl FnOnce(),
) -> Result<()> {
    let smoke = scope != "full";
    let run_args = Run { smoke, mock };
    let suites: Vec<Suite> = match (scope, mock.is_some()) {
        ("mock-smoke", true) => vec![
            ("tds_perf", &["connect_only"]),
            ("connection", &["connect_close"]),
        ],
        ("smoke", false) => SMOKE.to_vec(),
        ("full", false) => paired(),
        _ => {
            return Err(
                "expected smoke or full (mock-smoke requires the mock-smoke feature)".into(),
            );
        }
    };
    let threshold = knob("BENCH_REGRESSION_RATIO", 1.05f64)?;
    let runs = knob("BENCH_CONFIRM_RUNS", 4usize)?;
    let quorum = knob("BENCH_CONFIRM_QUORUM", runs / 2 + 1)?;
    if !threshold.is_finite() || threshold <= 1.0 || !(1..=runs).contains(&quorum) {
        return Err("invalid BENCH_REGRESSION_RATIO or confirmation quorum".into());
    }
    let gate = Gate {
        threshold,
        runs,
        quorum,
    };
    fs::create_dir_all(results)?;
    let home = fs::canonicalize(results)?.join("mars-criterion");
    fs::create_dir(&home)
        .map_err(|e| format!("need a fresh measurement directory {}: {e}", home.display()))?;
    let server = if mock.is_some() {
        "mssql-mock-tds".to_owned()
    } else {
        let rt = mssql_tds_bench::runtime();
        let env = mssql_tds_bench::bench_env()
            .ok_or("mode comparison requires configured TCP SQL Server")?;
        let client = rt.block_on(mssql_tds_bench::connect(&env));
        let version = client
            .server_version()
            .ok_or("server did not report a version")?;
        format!(
            "{}.{}.{}.{}",
            version.major, version.minor, version.build, version.revision
        )
    };
    let bins = binaries(&[suites.as_slice(), &[OVERLAP]].concat())?;
    let driver = DriverVersion::from_cargo_version();
    let rev = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .output()?;
    if !rev.status.success() {
        return Err("could not identify candidate revision".into());
    }
    let status = Command::new("git")
        .args([
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--",
            "mssql-tds",
            "mssql-tds-bench",
            "mssql-mock-tds",
        ])
        .output()?;
    if !status.status.success() {
        return Err("could not identify native source state".into());
    }
    let suite_ids = suites.iter().flat_map(|(_, ids)| ids.iter());
    let initial: BTreeMap<_, _> = suite_ids
        .map(|id| (*id, json!({"verdict": "not measured"})))
        .collect();
    let mut report = json!({
        "scope": scope, "os": env::consts::OS, "arch": env::consts::ARCH,
        "fixture": if mock.is_some() { "in-tree TCP loopback mock; not SQL Server performance" } else { "SQL Server over TCP" },
        "revision": std::str::from_utf8(&rev.stdout)?.trim(),
        "dirty_native_sources": !status.stdout.is_empty(),
        "driver_version": driver.to_string(),
        "server_version": server,
        "threshold": threshold, "confirmation_runs": runs, "quorum": quorum,
        "status": "incomplete", "workloads": initial, "overlap": {}
    });
    let write = |v: &Value| -> Result<()> {
        Ok(fs::write(
            results.join("mars-results.json"),
            serde_json::to_vec_pretty(v)?,
        )?)
    };
    write(&report)?;
    let mut regressions = Vec::new();
    for (index, (name, ids)) in suites.into_iter().enumerate() {
        let counted = COUNTED.contains(&name);
        let first = pair(
            &bins[name],
            &home.join("screen").join(name),
            ids,
            index % 2 == 1,
            smoke,
            counted,
            run_args,
        )?;
        let suspects: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| first[id]["on_over_off"].as_f64().unwrap() > threshold)
            .collect();
        for (id, screening) in &first {
            report["workloads"][id] = json!({"screening": screening, "verdict": "inconclusive"});
        }
        write(&report)?;
        let mut confirmations = Vec::new();
        if !smoke && !suspects.is_empty() {
            for run in 1..=runs {
                confirmations.push(pair(
                    &bins[name],
                    &home.join(format!("confirm-{run}")).join(name),
                    &suspects,
                    (index + run) % 2 == 1,
                    true,
                    counted,
                    run_args,
                )?);
            }
        }
        for (id, screening) in first {
            let repeated: Vec<_> = confirmations
                .iter()
                .filter_map(|pair| pair.get(&id))
                .collect();
            let ratios: Vec<_> = repeated
                .iter()
                .map(|p| p["on_over_off"].as_f64().unwrap())
                .collect();
            let ratio = screening["on_over_off"].as_f64().unwrap();
            let (verdict, hits) = gate.verdict(smoke, ratio, &ratios)?;
            if verdict == "confirmed regression" {
                regressions.push(id.clone());
            }
            println!(
                "{id}: {:.3}x ON/OFF; {verdict} ({hits}/{} confirmations)",
                screening["on_over_off"].as_f64().unwrap(),
                repeated.len()
            );
            let share_medians: BTreeMap<_, _> = SHARE_COUNTERS
                .into_iter()
                .filter_map(|counter| {
                    let pair_shares = std::iter::once(&screening)
                        .chain(repeated.iter().copied())
                        .filter_map(|p| p["sql_server_share_percent"][counter].as_f64())
                        .collect();
                    Some((counter, median(pair_shares)?))
                })
                .collect();
            if !share_medians.is_empty() {
                println!("{id}: SQL Server share {share_medians:?}");
            }
            let mut workload = json!({"screening": screening, "confirmations": repeated, "hits": hits, "verdict": verdict});
            if !share_medians.is_empty() {
                workload["sql_server_share_percent"] = json!(share_medians);
            }
            report["workloads"][id] = workload;
        }
        write(&report)?;
    }
    before_overlap();
    for (id, sample) in measure(
        &bins[OVERLAP.0],
        &home.join("overlap"),
        "on",
        OVERLAP.1,
        false,
        true,
        run_args,
    )? {
        report["overlap"][id] = json!({
            "mode": "mars_on", "mean_ns": sample.ns,
            "throughput_per_iteration": sample.throughput, "allocations": sample.allocations
        });
    }
    // The smoke fixture must verify independent server telemetry before completion.
    report["status"] = json!(if mock.is_some() {
        "awaiting mock telemetry"
    } else {
        "complete"
    });
    write(&report)?;
    if !regressions.is_empty() {
        return Err(format!("confirmed MARS overhead: {}", regressions.join(", ")).into());
    }
    Ok(())
}

/// Mock-smoke telemetry, counted per phase (#979): connections without MARS only from the
/// ordinary legs, and two- and four-SID connections only from the overlap benchmarks.
#[cfg(any(test, feature = "mock-smoke"))]
#[derive(Debug, PartialEq)]
struct MockEvidence {
    off: usize,
    two_sid: usize,
    four_sid: usize,
}

/// Takes `(MARS negotiated, SIDs opened)` for each connection of the ordinary legs and of
/// the overlap benchmarks. `opened_sids` records every SID a connection ever opened, so an
/// ordinary leg that opened sessions one after another could otherwise stand in for overlap.
#[cfg(any(test, feature = "mock-smoke"))]
fn mock_evidence<'a>(
    ordinary: impl IntoIterator<Item = (bool, &'a [u16])>,
    overlap: impl IntoIterator<Item = (bool, &'a [u16])>,
) -> Result<MockEvidence> {
    let off = ordinary.into_iter().filter(|&(mars, _)| !mars).count();
    let (mut two_sid, mut four_sid) = (0, 0);
    for (mars, sids) in overlap {
        if mars && sids.len() == 2 && sids[0] != sids[1] {
            two_sid += 1;
        }
        if mars && sids.iter().collect::<BTreeSet<_>>().len() >= 4 {
            four_sid += 1;
        }
    }
    if off == 0 {
        return Err("mock saw no connection without MARS in the ordinary legs".into());
    }
    if two_sid == 0 || four_sid == 0 {
        return Err(format!(
            "mock saw {two_sid} two-SID and {four_sid} four-SID connections in the overlap benchmarks"
        )
        .into());
    }
    Ok(MockEvidence {
        off,
        two_sid,
        four_sid,
    })
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        #[cfg(feature = "mock-smoke")]
        [cmd, scope, out] if cmd == "pairs" && scope == "mock-smoke" => mock::run(Path::new(out)),
        [cmd, scope, out] if cmd == "pairs" => run_modes(scope, Path::new(out), None, || {}),
        [cmd, home, suite, left, right, table, ids @ ..] if cmd == "check" =>
            check_historical(Path::new(home), suite, left, right, Path::new(table), ids),
        _ => Err("usage: native-perf pairs <smoke|full|mock-smoke> RESULTS | check HOME <fixed|perf> LEFT RIGHT CRITCMP [IDs...]".into()),
    }
}

#[cfg(test)]
#[path = "native-perf/tests.rs"]
mod tests;
