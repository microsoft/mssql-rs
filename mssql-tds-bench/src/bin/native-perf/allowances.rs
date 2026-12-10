// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Per-workload MARS ON/OFF allowances. `perf-lab/mars-gate-policy.md` explains
//! the classes; this module rejects a file that breaks its rules, so a margin
//! nobody derived cannot hide a driver regression.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};

use super::{Result, SHARE_COUNTERS, Suite};

/// The ON/OFF margin of a workload without an allowance, in percent.
const BUDGET_PERCENT: u32 = 5;
const MIN_SHARE_PERCENT: f64 = 2.0;
const ALLOWED_PERCENT_CAP: u32 = 25;
const HOSTS: [&str; 3] = ["windows", "linux", "macos"];
/// Workloads that price one round trip of a MARS request and nothing else: a
/// one-row batch, and a one-value `sp_execute` for the prepared workloads.
const ROUND_TRIP_PROBES: [&str; 2] = ["mars_workloads/tiny_cmd", "prepared_execute"];
const ENTRY_KEYS: [&str; 5] = [
    "policy_section",
    "class",
    "share_counter",
    "model",
    "round_trip_probe",
];

#[derive(Debug, PartialEq)]
pub(super) enum Class {
    /// SQL Server's measured CPU share, in the counter the entry names, raises
    /// the limit.
    ServerCpu { counter: &'static str },
    /// Waits for `[MC-SMP]` send credit, predicted by the `send_window` model
    /// and priced by `probe`'s MARS ON round trip; the ON−OFF allocations are
    /// held to the recorded ones.
    ProtocolWait { probe: String },
}

#[derive(Debug, PartialEq)]
pub(super) enum Host {
    ServerCpu {
        share_percent: f64,
        allowed_percent: u32,
        provisional: bool,
    },
    ProtocolWait {
        allocations: f64,
        kib: f64,
        ceiling_ns: f64,
        provisional: bool,
    },
}

#[derive(Debug)]
pub(super) struct Allowance {
    pub(super) policy_section: String,
    pub(super) class: Class,
    pub(super) hosts: BTreeMap<String, Host>,
}

#[derive(Debug)]
pub(super) struct Allowances {
    pub(super) path: PathBuf,
    pub(super) document: Value,
    pub(super) entries: BTreeMap<String, Allowance>,
}

impl Allowances {
    pub(super) fn committed() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("perf-lab/mars-gate-allowances.json")
    }

    /// Reads `path`, accepting only allowances for workloads of `paired`; a
    /// protocol-wait allowance also needs its suite in `counted`.
    pub(super) fn load(path: &Path, paired: &[Suite], counted: &[&str]) -> Result<Self> {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let document: Value = serde_json::from_slice(
            &fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?,
        )
        .map_err(|e| format!("{file}: {e}"))?;
        let (Some(policy), Some(entries)) = (
            document["policy"].as_str(),
            document["allowances"].as_object(),
        ) else {
            return Err(
                format!("{file}: expected a 'policy' path and an 'allowances' object").into(),
            );
        };
        if document.as_object().map(Map::len) != Some(2) {
            return Err(
                format!("{file}: expected a 'policy' path and an 'allowances' object").into(),
            );
        }
        let policy = path.parent().unwrap_or(Path::new("")).join(policy);
        let anchors = if entries.is_empty() {
            BTreeSet::new()
        } else {
            markdown_anchors(
                &fs::read_to_string(&policy).map_err(|e| format!("{}: {e}", policy.display()))?,
            )
        };
        let policy_name = policy.file_name().unwrap_or_default().to_string_lossy();
        let mut parsed = BTreeMap::new();
        for (workload, entry) in entries {
            let at = format!("{file}: allowance for '{workload}'");
            let (fields, section) = entry
                .as_object()
                .and_then(|fields| Some((fields, fields.get("policy_section")?.as_str()?)))
                .ok_or_else(|| format!("{at} needs a 'policy_section'"))?;
            if !anchors.contains(section) {
                return Err(format!("{at} names no section of {policy_name}: #{section}").into());
            }
            let suite = paired
                .iter()
                .find(|(_, ids)| ids.contains(&workload.as_str()))
                .ok_or_else(|| format!("{at}: the MARS ON/OFF gate does not pair this workload"))?;
            let class = class(&at, workload, fields, suite, counted, entries)?;
            let hosts: Vec<_> = fields
                .iter()
                .filter(|(key, _)| !ENTRY_KEYS.contains(&key.as_str()))
                .collect();
            if hosts.is_empty() || hosts.iter().any(|(h, _)| !HOSTS.contains(&h.as_str())) {
                return Err(format!("{at} needs entries keyed by host, from {HOSTS:?}").into());
            }
            let hosts = hosts
                .into_iter()
                .map(|(host, value)| {
                    Ok((
                        host.clone(),
                        self::host(&format!("{at} on {host}"), &class, value)?,
                    ))
                })
                .collect::<Result<_>>()?;
            parsed.insert(
                workload.clone(),
                Allowance {
                    policy_section: section.to_owned(),
                    class,
                    hosts,
                },
            );
        }
        Ok(Self {
            path: path.to_owned(),
            document,
            entries: parsed,
        })
    }
}

fn class(
    at: &str,
    workload: &str,
    fields: &Map<String, Value>,
    (suite, ids): &Suite,
    counted: &[&str],
    entries: &Map<String, Value>,
) -> Result<Class> {
    match fields.get("class").map(Value::as_str) {
        None | Some(Some("server_cpu")) => {
            if fields.contains_key("model") || fields.contains_key("round_trip_probe") {
                return Err(format!(
                    "{at}: 'model' and 'round_trip_probe' belong to protocol_wait"
                )
                .into());
            }
            // No default: MARS moves SQL Server's socket I/O off the workers the
            // first counter counts, so each entry names the counter its cost
            // shows in (mars-gate-policy.md, SQL Server CPU).
            let counter = fields
                .get("share_counter")
                .and_then(Value::as_str)
                .and_then(|name| SHARE_COUNTERS.into_iter().find(|&counter| counter == name))
                .ok_or_else(|| {
                    format!(
                        "{at}: a server_cpu allowance names its 'share_counter', one of \
                         {SHARE_COUNTERS:?}"
                    )
                })?;
            Ok(Class::ServerCpu { counter })
        }
        Some(Some("protocol_wait")) => {
            if fields.contains_key("share_counter") {
                return Err(format!("{at}: 'share_counter' belongs to server_cpu").into());
            }
            if fields.get("model").and_then(Value::as_str) != Some("send_window") {
                return Err(format!(
                    "{at}: a protocol_wait allowance needs the 'send_window' model"
                )
                .into());
            }
            if !counted.contains(suite) {
                return Err(
                    format!("{at}: {suite} does not count allocations for the ratchet").into(),
                );
            }
            let probe = fields
                .get("round_trip_probe")
                .and_then(Value::as_str)
                .filter(|&probe| probe != workload && ids.contains(&probe))
                .ok_or_else(|| {
                    format!("{at}: 'round_trip_probe' must be another workload of {suite}")
                })?;
            if !ROUND_TRIP_PROBES.contains(&probe) {
                return Err(format!(
                    "{at}: '{probe}' is not a round-trip probe: {ROUND_TRIP_PROBES:?}"
                )
                .into());
            }
            if entries.contains_key(probe) {
                return Err(
                    format!("{at}: its round-trip probe '{probe}' must have no allowance").into(),
                );
            }
            Ok(Class::ProtocolWait {
                probe: probe.to_owned(),
            })
        }
        _ => Err(format!("{at}: 'class' must be server_cpu or protocol_wait").into()),
    }
}

fn host(at: &str, class: &Class, value: &Value) -> Result<Host> {
    let keys: &[&str] = match class {
        Class::ServerCpu { .. } => &[
            "sql_server_share_percent",
            "allowed_percent",
            "provisional",
            "evidence",
        ],
        Class::ProtocolWait { .. } => &[
            "allocations_delta_per_iteration",
            "kib_delta_per_iteration",
            "round_trip_probe_ceiling_ns",
            "provisional",
            "evidence",
        ],
    };
    let fields = value
        .as_object()
        .filter(|fields| fields.keys().all(|key| keys.contains(&key.as_str())))
        .ok_or_else(|| format!("{at}: expected only {keys:?}"))?;
    let provisional = match fields.get("provisional") {
        None => false,
        Some(Value::Bool(provisional)) => *provisional,
        Some(_) => return Err(format!("{at}: 'provisional' must be true or false").into()),
    };
    let evidence = fields.get("evidence");
    if evidence.is_some_and(|e| !e.is_string())
        || (!provisional
            && !evidence
                .and_then(Value::as_str)
                .is_some_and(|e| !e.trim().is_empty()))
    {
        return Err(format!("{at}: a measured allowance must cite its 'evidence'").into());
    }
    let number = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("{at}: '{key}' must be a number"))
    };
    Ok(match class {
        Class::ServerCpu { .. } => {
            let share = number("sql_server_share_percent")?;
            if share < MIN_SHARE_PERCENT {
                return Err(format!(
                    "{at}: a SQL Server share below {MIN_SHARE_PERCENT}% needs no allowance"
                )
                .into());
            }
            let expected =
                ((share + f64::from(BUDGET_PERCENT)).ceil() as u32).min(ALLOWED_PERCENT_CAP);
            if fields.get("allowed_percent").and_then(Value::as_u64) != Some(u64::from(expected)) {
                return Err(format!(
                    "{at}: 'allowed_percent' must be {BUDGET_PERCENT}% plus the {share}% SQL Server \
                     share, rounded up, at most {ALLOWED_PERCENT_CAP}%: {expected}"
                )
                .into());
            }
            Host::ServerCpu {
                share_percent: share,
                allowed_percent: expected,
                provisional,
            }
        }
        Class::ProtocolWait { .. } => {
            let ceiling_ns = number("round_trip_probe_ceiling_ns")?;
            if ceiling_ns <= 0.0 {
                return Err(format!("{at}: 'round_trip_probe_ceiling_ns' must be positive").into());
            }
            Host::ProtocolWait {
                allocations: number("allocations_delta_per_iteration")?,
                kib: number("kib_delta_per_iteration")?,
                ceiling_ns,
                provisional,
            }
        }
    })
}

/// GitHub-style heading anchors, as the ODBC comparator derives them
/// (`markdown_anchors` in `.pipeline/scripts/compare-odbc-benchmarks.py`).
fn markdown_anchors(text: &str) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        let title = line.trim_start_matches('#');
        let level = line.len() - title.len();
        if fenced || !(1..=6).contains(&level) || !title.starts_with(char::is_whitespace) {
            continue;
        }
        let title = title.trim().trim_end_matches('#').trim_end();
        if !title.is_empty() {
            anchors.insert(
                title
                    .to_lowercase()
                    .chars()
                    .filter(|&c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' '))
                    .collect::<String>()
                    .replace(' ', "-"),
            );
        }
    }
    anchors
}

#[cfg(test)]
#[path = "allowances/tests.rs"]
mod tests;
