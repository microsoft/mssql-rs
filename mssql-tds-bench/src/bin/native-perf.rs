// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Collect matched Criterion samples; never infer a zero delta from a missing row.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use mssql_tds::connection::client_context::DriverVersion;
use serde_json::{Value, json};

use allowances::Allowances;
use limits::{Dec, Kind, Pair, Rule, judge};

#[path = "native-perf/allowances.rs"]
mod allowances;
#[path = "native-perf/limits.rs"]
mod limits;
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
const COUNTED: [&str; 3] = [MARS_WORKLOADS.0, OVERLAP.0, "query_prepared"];
/// SQL Server CPU counters `mssql_tds_bench::server_cpu` records: its
/// schedulers' workers' and its whole process's. Each SQL Server CPU allowance
/// names the one its cost shows in.
const SHARE_COUNTERS: [&str; 2] = ["server_cpu_seconds", "server_process_cpu_seconds"];
/// The client's own CPU in the same passes, reported but not gated: seconds,
/// and on Windows also cycles.
const CLIENT_COUNTERS: [&str; 2] = ["client_cpu_seconds", "client_cpu_cycles"];
/// The ON/OFF margin of a workload without an allowance; every allowance is
/// derived from it.
const DEFAULT_THRESHOLD: &str = "1.05";
/// How far a measured SQL Server share may exceed an allowance's basis before
/// the report asks for a re-derivation, as in the ODBC comparator.
const SHARE_DRIFT_POINTS: f64 = 2.0;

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
    model: Option<Value>,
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
                    model: None,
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
/// `wall_seconds` of their own time, and the CPU each counter SQL Server or the
/// client reports advanced meanwhile.
fn valid_server_cpu(record: &Value) -> bool {
    let seconds = |key: &str| record[key].as_f64().filter(|v| v.is_finite() && *v >= 0.0);
    let counters: Vec<_> = SHARE_COUNTERS
        .into_iter()
        .chain(CLIENT_COUNTERS)
        .filter(|&counter| record.get(counter).is_some())
        .collect();
    record["iterations"].as_u64().is_some_and(|n| n > 0)
        && seconds("wall_seconds").is_some_and(|v| v > 0.0)
        && !counters.is_empty()
        && counters
            .into_iter()
            .all(|counter| seconds(counter).is_some())
}

/// The facts the send-window model needs from a MARS ON leg: the negotiated
/// packet size (512 to 32767, `MS-TDS 2.2.7.9`) and the request's bytes after
/// its `ALL_HEADERS`.
fn valid_model(record: &Value) -> bool {
    record["packet_size"]
        .as_u64()
        .is_some_and(|size| (512..=32767).contains(&size))
        && record["request_bytes"].as_u64().is_some_and(|n| n > 0)
}

/// SQL Server's extra CPU per iteration with MARS on, as a percent of the MARS
/// off wall time per iteration, for each counter both legs measured: the ODBC
/// comparator's `server_share`, per iteration of the counted passes.
fn shares(off: &Value, on: &Value) -> BTreeMap<&'static str, f64> {
    SHARE_COUNTERS
        .into_iter()
        .filter_map(|counter| {
            let extra = per_iteration(on, counter)? - per_iteration(off, counter)?;
            Some((counter, extra / per_iteration(off, "wall_seconds")? * 100.0))
        })
        .collect()
}

/// The client's extra CPU per iteration with MARS on, for each counter both
/// legs measured: seconds as a percent of the MARS off wall time, as SQL
/// Server's share is, and cycles as a percent of MARS off's own cycles.
fn client_cpu(off: &Value, on: &Value) -> BTreeMap<&'static str, f64> {
    let [seconds, cycles] = CLIENT_COUNTERS;
    let mut extra = BTreeMap::new();
    if let (Some(off_cpu), Some(on_cpu), Some(wall)) = (
        per_iteration(off, seconds),
        per_iteration(on, seconds),
        per_iteration(off, "wall_seconds"),
    ) {
        extra.insert(seconds, (on_cpu - off_cpu) / wall * 100.0);
    }
    if let (Some(off_cycles), Some(on_cycles)) =
        (per_iteration(off, cycles), per_iteration(on, cycles))
        && off_cycles > 0.0
    {
        extra.insert(cycles, (on_cycles - off_cycles) / off_cycles * 100.0);
    }
    extra
}

fn per_iteration(record: &Value, key: &str) -> Option<f64> {
    Some(record.get(key)?.as_f64()? / record["iterations"].as_u64()? as f64)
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
    for (id, model) in records(home, "model", &label, ids, valid_model)? {
        found.get_mut(&id).expect("sampled").model = Some(model);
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
    ids.iter()
        .map(|&id| Ok((id.to_owned(), pair_result(id, a, &off[id], &on[id])?)))
        .collect()
}

/// One workload's pair: both legs' times, and what each leg recorded.
fn pair_result(id: &str, first_mode: &str, off: &Sample, on: &Sample) -> Result<Value> {
    if off.throughput != on.throughput {
        return Err(format!("{id}: unmatched throughput").into());
    }
    let mut result = json!({
        "first_mode": first_mode, "mars_off_ns": off.ns, "mars_on_ns": on.ns,
        "throughput_per_iteration": off.throughput, "on_over_off": on.ns / off.ns
    });
    if let (Some(off_counts), Some(on_counts)) = (&off.allocations, &on.allocations) {
        result["mars_off_allocations"] = off_counts.clone();
        result["mars_on_allocations"] = on_counts.clone();
    }
    if let (Some(off_cpu), Some(on_cpu)) = (&off.server_cpu, &on.server_cpu) {
        result["mars_off_server_cpu"] = off_cpu.clone();
        result["mars_on_server_cpu"] = on_cpu.clone();
        let shares = shares(off_cpu, on_cpu);
        if !shares.is_empty() {
            result["sql_server_share_percent"] = json!(shares);
        }
        let client = client_cpu(off_cpu, on_cpu);
        if !client.is_empty() {
            result["client_cpu_percent"] = json!(client);
        }
    }
    // The send-window model describes the MARS ON leg's own request.
    if let Some(model) = &on.model {
        result["send_window"] = model.clone();
    }
    Ok(result)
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
    runs: usize,
    quorum: usize,
}

impl Gate {
    /// `screening` and `confirmations` say whether each pair exceeded the
    /// workload's limit; only a suspect has confirmation pairs.
    fn verdict(
        &self,
        smoke: bool,
        screening: bool,
        confirmations: &[bool],
    ) -> Result<(&'static str, usize)> {
        let expected = if !smoke && screening { self.runs } else { 0 };
        if confirmations.len() != expected {
            return Err(format!(
                "expected {expected} confirmation pairs, got {}",
                confirmations.len()
            )
            .into());
        }
        let hits = confirmations.iter().filter(|&&exceeded| exceeded).count();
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

/// The rules that apply to this run: none outside `full`, where the gate does
/// not decide, and only with the 5% budget every allowance is derived from.
fn applied_rules(
    allowances: &Allowances,
    host: &str,
    smoke: bool,
    threshold: Dec,
) -> Result<BTreeMap<String, Rule>> {
    if smoke {
        return Ok(BTreeMap::new());
    }
    let rules = limits::rules(allowances, host)?;
    if !rules.is_empty() && threshold.cmp(Dec::parse(DEFAULT_THRESHOLD)?)? != Ordering::Equal {
        return Err(format!(
            "BENCH_REGRESSION_RATIO must stay {DEFAULT_THRESHOLD} while MARS gate allowances \
             apply on {host}: each is derived from that 5% budget"
        )
        .into());
    }
    Ok(rules)
}

/// The workloads whose screening pair exceeded their limit.
fn suspects<'a>(
    ids: &[&'a str],
    screening: &Pair,
    rules: &BTreeMap<String, Rule>,
    threshold: Dec,
) -> Result<Vec<&'a str>> {
    let mut suspects = Vec::new();
    for &id in ids {
        if judge(id, rules.get(id), threshold, screening)?.exceeded {
            suspects.push(id);
        }
    }
    Ok(suspects)
}

/// What each confirmation pair measures: the suspects, and the round-trip probe
/// a suspect's send-window budget is priced by.
fn confirmation_ids<'a>(suspects: &[&'a str], rules: &'a BTreeMap<String, Rule>) -> Vec<&'a str> {
    let mut ids = suspects.to_vec();
    for id in suspects {
        if let Some(Rule {
            kind: Kind::SendWindow { probe, .. },
            ..
        }) = rules.get(*id)
            && !ids.contains(&probe.as_str())
        {
            ids.push(probe);
        }
    }
    ids
}

/// Each workload's verdict and report, from the suite's screening pair and the
/// confirmation pairs of its suspects. A probe measured only to price a
/// suspect's budget has no votes of its own.
fn decide(
    ids: &[&str],
    screening: &Pair,
    confirmations: &[Pair],
    rules: &BTreeMap<String, Rule>,
    threshold: Dec,
    gate: &Gate,
    smoke: bool,
) -> Result<Vec<(String, &'static str, Value)>> {
    let suspects = suspects(ids, screening, rules, threshold)?;
    let mut decided = Vec::new();
    for &id in ids {
        let rule = rules.get(id);
        let screened = judge(id, rule, threshold, screening)?;
        let mut pairs = vec![(screening, screened.exceeded, screened.check)];
        if suspects.contains(&id) {
            for pair in confirmations {
                let judged = judge(id, rule, threshold, pair)?;
                pairs.push((pair, judged.exceeded, judged.check));
            }
        }
        let votes: Vec<_> = pairs[1..]
            .iter()
            .map(|(_, exceeded, _)| *exceeded)
            .collect();
        let (verdict, hits) = gate.verdict(smoke, pairs[0].1, &votes)?;
        let reports: Vec<_> = pairs
            .into_iter()
            .map(|(pair, _, check)| {
                let mut result = pair[id].clone();
                result["check"] = check;
                result
            })
            .collect();
        let medians = |key: &str, counters: [&'static str; 2]| -> BTreeMap<_, _> {
            counters
                .into_iter()
                .filter_map(|counter| {
                    let pair_values = reports
                        .iter()
                        .filter_map(|p| p[key][counter].as_f64())
                        .collect();
                    Some((counter, median(pair_values)?))
                })
                .collect()
        };
        let share_medians = medians("sql_server_share_percent", SHARE_COUNTERS);
        let client_medians = medians("client_cpu_percent", CLIENT_COUNTERS);
        let mut workload = json!({
            "screening": reports[0], "confirmations": reports[1..], "hits": hits, "verdict": verdict
        });
        if !share_medians.is_empty() {
            workload["sql_server_share_percent"] = json!(share_medians);
        }
        if !client_medians.is_empty() {
            workload["client_cpu_percent"] = json!(client_medians);
        }
        if let Some(Rule {
            kind: Kind::ServerCpu { counter, basis, .. },
            ..
        }) = rule
            && let Some(&share) = share_medians.get(counter)
            && share > basis + SHARE_DRIFT_POINTS
        {
            workload["warnings"] = json!([format!(
                "SQL Server's {counter} share {share:.1} is more than {SHARE_DRIFT_POINTS} points \
                 above the allowance's basis {basis}: re-derive it (mars-gate-policy.md)"
            )]);
        }
        decided.push((id.to_owned(), verdict, workload));
    }
    Ok(decided)
}

/// The native sources' changes from the revision in `repo`, one
/// `git status --porcelain` line each. A Linux clone copied to a Windows perf
/// VM keeps `core.filemode = true` while Windows reports no executable bit, so
/// a mode alone is not an edit.
fn native_source_changes(repo: &Path) -> Result<Vec<String>> {
    let status = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "core.filemode=false",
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
    Ok(std::str::from_utf8(&status.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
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
    let threshold_text = match env::var("BENCH_REGRESSION_RATIO") {
        Ok(raw) => raw,
        Err(env::VarError::NotPresent) => DEFAULT_THRESHOLD.to_owned(),
        Err(e) => return Err(e.into()),
    };
    let threshold = Dec::parse(&threshold_text)
        .map_err(|_| format!("invalid BENCH_REGRESSION_RATIO: {threshold_text}"))?;
    let runs = knob("BENCH_CONFIRM_RUNS", 4usize)?;
    let quorum = knob("BENCH_CONFIRM_QUORUM", runs / 2 + 1)?;
    if !threshold.exceeds(Dec::int(1))? || !(1..=runs).contains(&quorum) {
        return Err("invalid BENCH_REGRESSION_RATIO or confirmation quorum".into());
    }
    let gate = Gate { runs, quorum };
    // Validated in every scope, so a PR's smoke run rejects a broken file.
    let allowances = Allowances::load(&Allowances::committed(), &paired(), &COUNTED)?;
    let host = env::consts::OS;
    let rules = applied_rules(&allowances, host, smoke, threshold)?;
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
        // LOGINACK's ProgVersion carries no revision (MS-TDS 2.2.7.14).
        format!("{}.{}.{}", version.major, version.minor, version.build)
    };
    let bins = binaries(&[suites.as_slice(), &[OVERLAP]].concat())?;
    let driver = DriverVersion::from_cargo_version();
    let rev = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .output()?;
    if !rev.status.success() {
        return Err("could not identify candidate revision".into());
    }
    let dirty = native_source_changes(Path::new("."))?;
    if !dirty.is_empty() {
        println!(">>> Native sources differ from the revision: {dirty:?}");
    }
    let suite_ids = suites.iter().flat_map(|(_, ids)| ids.iter());
    let initial: BTreeMap<_, _> = suite_ids
        .map(|id| (*id, json!({"verdict": "not measured"})))
        .collect();
    let mut report = json!({
        "scope": scope, "os": env::consts::OS, "arch": env::consts::ARCH,
        "fixture": if mock.is_some() { "in-tree TCP loopback mock; not SQL Server performance" } else { "SQL Server over TCP" },
        "revision": std::str::from_utf8(&rev.stdout)?.trim(),
        "dirty_native_sources": !dirty.is_empty(), "dirty_native_files": dirty,
        "driver_version": driver.to_string(),
        "server_version": server,
        "threshold": threshold.to_f64(), "confirmation_runs": runs, "quorum": quorum,
        "allowances": {
            "path": allowances.path, "host": host, "applied": !smoke,
            "document": allowances.document,
        },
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
        let suspects = suspects(ids, &first, &rules, threshold)?;
        for (id, screening) in &first {
            report["workloads"][id] = json!({"screening": screening, "verdict": "inconclusive"});
        }
        write(&report)?;
        let mut confirmations = Vec::new();
        if !smoke && !suspects.is_empty() {
            let measured = confirmation_ids(&suspects, &rules);
            for run in 1..=runs {
                confirmations.push(pair(
                    &bins[name],
                    &home.join(format!("confirm-{run}")).join(name),
                    &measured,
                    (index + run) % 2 == 1,
                    true,
                    counted,
                    run_args,
                )?);
            }
        }
        for (id, verdict, workload) in
            decide(ids, &first, &confirmations, &rules, threshold, &gate, smoke)?
        {
            if verdict == "confirmed regression" {
                regressions.push(id.clone());
            }
            println!(
                "{id}: {:.3}x ON/OFF, limit {:.3}x; {verdict} ({}/{} confirmations)",
                workload["screening"]["on_over_off"]
                    .as_f64()
                    .unwrap_or(f64::NAN),
                workload["screening"]["check"]["limit"]
                    .as_f64()
                    .unwrap_or(f64::NAN),
                workload["hits"],
                workload["confirmations"].as_array().map_or(0, Vec::len)
            );
            if let Some(shares) = workload.get("sql_server_share_percent") {
                let [workers, process] = SHARE_COUNTERS.map(|counter| {
                    shares[counter]
                        .as_f64()
                        .map_or("not measured".to_owned(), |share| format!("{share:.1}"))
                });
                println!(
                    "{id}: SQL Server share, median of pairs: its schedulers' workers {workers} \
                     ({}), its whole process {process} ({})",
                    SHARE_COUNTERS[0], SHARE_COUNTERS[1]
                );
            }
            if let Some(client) = workload.get("client_cpu_percent") {
                println!("{id}: client CPU with MARS on, not gated {client}");
            }
            if let Some(warnings) = workload.get("warnings") {
                println!("WARNING {id}: {warnings}");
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

/// Takes `(connection id, client protocol violations)` for every mock connection. The mock
/// answers the deviations a server may tolerate and only records them, so a run whose SIDs
/// look right can still have broken the protocol.
#[cfg(any(test, feature = "mock-smoke"))]
fn mock_conformance<'a>(connections: impl IntoIterator<Item = (u64, &'a [String])>) -> Result<()> {
    let broken: Vec<_> = connections
        .into_iter()
        .filter(|(_, violations)| !violations.is_empty())
        .collect();
    if broken.is_empty() {
        return Ok(());
    }
    Err(format!("mock recorded client protocol violations: {broken:?}").into())
}

/// Polls `open`, the mock connections whose handlers are still running, until none is. The mock
/// records a connection's last frames, such as its FINs, after the benchmark process exits, and
/// stopping the server does not wait for its handlers.
#[cfg(any(test, feature = "mock-smoke"))]
fn wait_until_closed(
    mut open: impl FnMut() -> Vec<u64>,
    timeout: std::time::Duration,
) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let still_open = open();
        if still_open.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "mock connections {still_open:?} were still open after their benchmarks exited"
            )
            .into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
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
