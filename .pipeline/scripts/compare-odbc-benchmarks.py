# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Repo policy and reporting wrapper around Google Benchmark's own comparator.

Google Benchmark v1.9.1 ships ``tools/compare.py`` and ``gbench.report``; the
fetched copy in the CMake build tree owns the pairwise math. Pass
``--gbench-compare`` and this script only supplies what the official tool does
not: exact benchmark-set validation, the combined three-way report, custom
throughput counters and pins, the regression gate, targeted confirmation
overrides, and Azure DevOps Markdown.

The Mann-Whitney U test is disabled explicitly (``--no-utest``). The lab runs
five repetitions, which is below the nine that Google Benchmark documents as the
minimum for a meaningful U test, so its p-values would be reported without being
trustworthy. Reproduction is established by the targeted confirmation rounds
instead.
"""

import argparse
from decimal import Decimal
import hashlib
import json
import math
import re
import statistics
import subprocess
import sys
from pathlib import Path


TIME_TO_SECONDS = {
    "ns": 1e-9,
    "us": 1e-6,
    "ms": 1e-3,
    "s": 1.0,
}

RATE_FIELDS = ("rows_per_second", "cells_per_second", "logical_bytes_per_second")
BAR_PERCENT_PER_SQUARE = 5.0
BAR_MAX_SQUARES = 20
DEFAULT_REGRESSION_RATIO = 1.05
DEFAULT_IMPROVEMENT_MAX = 3
GEOMEAN_ENTRY = "OVERALL_GEOMEAN"
MARS_OVERLAP = "mars_overlap"
MANUAL_TIME = "/iterations:1/manual_time"
WORK_FIELDS = ("rows", "cells", "logical_bytes", "calls", "execute_calls", "connect_packet_size")
# SQL Server CPU during one sample: what its schedulers' workers used, to the
# millisecond, and what every thread of its process used, which includes the
# socket I/O the schedulers do not count but advances in clock ticks. Evidence
# only: it explains a MARS ON cost and never decides a verdict.
SERVER_CPU_FIELD = "server_cpu_seconds"
SERVER_PROCESS_CPU_FIELD = "server_process_cpu_seconds"
SHARE_COUNTERS = (SERVER_CPU_FIELD, SERVER_PROCESS_CPU_FIELD)
MARS_BUDGET_PERCENT = 5
MARS_MIN_SHARE_PERCENT = 2
MARS_ALLOWED_PERCENT_CAP = 25
MARS_SHARE_DRIFT_POINTS = 2
MARS_HOSTS = ("windows", "linux", "macos")
# The MARS gate decides each workload from its adjacent ON/OFF pairs, 4 at a time,
# up to 12 (mssql-odbc-bench/perf-lab/mars-gate-policy.md#sequential-decision).
MARS_RULE_NAME = "sequential-t90-median-cap"
MARS_PAIR_STEP = 4
MARS_MAX_PAIRS = 12
# One-sided 90% Student t quantiles for 3, 7 and 11 degrees of freedom, keyed by
# pair count. The two one-sided bounds together form an 80% interval.
MARS_T90 = {4: Decimal("1.638"), 8: Decimal("1.415"), 12: Decimal("1.363")}
DEFAULT_MARS_ALLOWANCES = (
    Path(__file__).resolve().parents[2] / "mssql-odbc-bench" / "perf-lab" / "mars-gate-allowances.json"
)


def read_samples(path, document=None, exact_time=False):
    """Read only raw iteration records so aggregate rows cannot skew the median."""
    if document is None:
        with path.open(encoding="utf-8-sig") as stream:
            document = json.load(stream)
    grouped = {}
    for record in document.get("benchmarks", []):
        if record.get("error_occurred") or record.get("error_message") or record.get("skipped"):
            raise ValueError(f"{path}: failed or skipped benchmark {record.get('name')}")
        if record.get("aggregate_name") is not None:
            continue
        if record.get("run_type", "iteration") != "iteration":
            continue

        name = record.get("run_name") or record.get("name")
        unit = record.get("time_unit")
        if not name or unit not in TIME_TO_SECONDS:
            raise ValueError(f"{path}: benchmark record has no usable name/time_unit")

        duration = record["real_time"]
        if type(duration) not in (int, float) or not math.isfinite(duration) or duration <= 0:
            raise ValueError(f"{path}: '{name}' duration must be finite and positive")
        seconds = (Decimal(str(duration)) * Decimal(str(TIME_TO_SECONDS[unit]))
                   if exact_time else float(duration) * TIME_TO_SECONDS[unit])
        sample = {
            "real_seconds": seconds,
            "repetition_index": record.get("repetition_index"),
        }
        if not math.isfinite(seconds) or seconds <= 0:
            raise ValueError(f"{path}: '{name}' duration must be finite and positive")
        for field in RATE_FIELDS + WORK_FIELDS:
            value = record.get(field)
            if isinstance(value, (int, float)) and math.isfinite(value):
                sample[field] = float(value)
        for counter in SHARE_COUNTERS:
            cpu = record.get(counter)
            if type(cpu) in (int, float) and math.isfinite(cpu) and cpu >= 0:
                sample[counter] = float(cpu)
        grouped.setdefault(name, []).append(sample)
    if not grouped:
        raise ValueError(f"{path}: no raw benchmark iteration samples found")
    return grouped


def load_samples(paths):
    """Merge scenario files into one benchmark-keyed sample set."""
    grouped = {}
    for path in paths:
        for name, samples in read_samples(path).items():
            grouped.setdefault(name, []).extend(samples)
    if not grouped:
        joined = ", ".join(str(path) for path in paths)
        raise ValueError(f"{joined}: no raw benchmark iteration samples found")
    return grouped


def merge_scenario_documents(paths, destination):
    """Join per-scenario JSON into the single document the official tool expects.

    The harness runs one scenario per process, so every file restarts
    ``family_index`` at zero. Renumbering by first appearance keeps the merged
    document shaped like a single multi-family run and keeps the merge
    reproducible for a given input order.
    """
    context = None
    records = []
    families = {}
    for path in paths:
        with path.open(encoding="utf-8-sig") as stream:
            document = json.load(stream)
        if context is None:
            context = document.get("context", {})
        for record in document.get("benchmarks", []):
            name = record.get("run_name") or record.get("name")
            if not name:
                raise ValueError(f"{path}: benchmark record has no usable name")
            merged = dict(record)
            merged["family_index"] = families.setdefault(name, len(families))
            records.append(merged)
    if not records:
        joined = ", ".join(str(path) for path in paths)
        raise ValueError(f"{joined}: no benchmark records found")
    destination.write_text(
        json.dumps({"context": context or {}, "benchmarks": records}, indent=1) + "\n",
        encoding="utf-8",
    )
    return destination


def run_official_compare(compare_script, baseline_path, candidate_path, output_dir, slug):
    """Run Google Benchmark's comparator and keep its text and JSON output."""
    dump_path = output_dir / f"gbench-{slug}.json"
    text_path = output_dir / f"gbench-{slug}.txt"
    command = [
        sys.executable,
        str(compare_script),
        "--no-color",
        "--no-utest",
        "--dump_to_json",
        str(dump_path),
        "benchmarks",
        str(baseline_path),
        str(candidate_path),
    ]
    completed = subprocess.run(
        command,
        capture_output=True,
        text=True,
        check=False,
    )
    text_path.write_text(completed.stdout + completed.stderr, encoding="utf-8")
    if completed.returncode != 0:
        raise ValueError(
            f"{compare_script}: official comparison failed "
            f"(exit {completed.returncode}); see {text_path.name}"
        )
    with dump_path.open(encoding="utf-8") as stream:
        return json.load(stream)


def official_medians(diff_report, source):
    """Take medians and ratios from the official report instead of recomputing.

    Google Benchmark emits a ``_median`` aggregate whenever a run has more than
    one repetition, and the official report carries its ratio as ``time``
    (candidate/baseline - 1). A single-repetition run has no aggregate, so fall
    back to the per-repetition entries the same report already paired up.
    """
    medians = {}
    fallback = {}
    for entry in diff_report:
        name = entry.get("name", "")
        if name == GEOMEAN_ENTRY:
            continue
        measurements = entry.get("measurements") or []
        if not measurements:
            continue
        unit = TIME_TO_SECONDS.get(entry.get("time_unit"))
        if unit is None:
            raise ValueError(f"{source}: '{name}' has an unusable time_unit")
        if entry.get("run_type") == "aggregate":
            aggregate = entry.get("aggregate_name") or ""
            if aggregate != "median":
                continue
            suffix = f"_{aggregate}"
            if not name.endswith(suffix):
                raise ValueError(f"{source}: aggregate '{name}' has an unexpected name")
            medians[name[: -len(suffix)]] = {
                "baseline_seconds": float(measurements[0]["real_time"]) * unit,
                "candidate_seconds": float(measurements[0]["real_time_other"]) * unit,
                "ratio": 1.0 + float(measurements[0]["time"]),
            }
        else:
            fallback[name] = {
                "baseline_seconds": statistics.median(
                    float(item["real_time"]) for item in measurements
                )
                * unit,
                "candidate_seconds": statistics.median(
                    float(item["real_time_other"]) for item in measurements
                )
                * unit,
                "ratio": statistics.median(
                    1.0 + float(item["time"]) for item in measurements
                ),
            }
    for name, value in fallback.items():
        medians.setdefault(name, value)
    if not medians:
        raise ValueError(f"{source}: official report contained no comparable benchmarks")
    return medians


def describe_inputs(paths):
    """Render artifact basenames without leaking agent-specific directories."""
    return ", ".join(f"`{path.name}`" for path in paths)


def median_field(samples, field):
    """Return a median only when the benchmark emitted the requested counter."""
    values = [sample[field] for sample in samples if field in sample]
    return statistics.median(values) if values else None


def format_rate(value):
    """Keep high-volume throughput columns compact enough for the Summary tab."""
    if value is None:
        return "-"
    for scale, suffix in ((1e9, "G"), (1e6, "M"), (1e3, "K")):
        if abs(value) >= scale:
            return f"{value / scale:.2f}{suffix}"
    return f"{value:.2f}"


def format_speedup(ratio):
    """Express comparator/candidate wall time as a direction-neutral speedup factor."""
    return f"{1.0 / ratio:.2f}x"


def format_time_multiple(ratio):
    """State how many times as long the candidate took when it is slower."""
    if ratio >= 1.0:
        return f"{ratio:.2f}x as long"
    return f"{1.0 / ratio:.2f}x less time"


def format_wall_time_change(change_percent):
    """Name the wall-time direction explicitly; 'percent faster' is ambiguous."""
    if change_percent < -0.005:
        return f"{abs(change_percent):.2f}% lower wall time"
    if change_percent > 0.005:
        return f"{change_percent:.2f}% higher wall time"
    return "0.00% wall-time change"


def bar_squares(change_percent):
    """Scale large ODBC deltas to a readable chart instead of flooding the report."""
    if abs(change_percent) < 0.05:
        return 0
    rounded = math.floor(abs(change_percent) / BAR_PERCENT_PER_SQUARE + 0.5)
    return min(BAR_MAX_SQUARES, rounded)


def require_matching_benchmarks(baseline, other, other_name):
    """Reject partial comparisons because missing workloads can hide regressions."""
    baseline_names = set(baseline)
    other_names = set(other)
    if baseline_names != other_names:
        missing_other = sorted(baseline_names - other_names)
        missing_baseline = sorted(other_names - baseline_names)
        raise ValueError(
            "benchmark sets differ: "
            f"missing from {other_name}={missing_other}, "
            f"missing from baseline={missing_baseline}"
        )


def medians_from_samples(baseline, candidate):
    """Compute the pairwise medians used when the official comparator is absent."""
    medians = {}
    for name, base_samples in baseline.items():
        base_seconds = median_field(base_samples, "real_seconds")
        candidate_seconds = median_field(candidate[name], "real_seconds")
        if base_seconds <= 0 or candidate_seconds <= 0:
            raise ValueError(f"{name}: benchmark duration must be greater than zero")
        medians[name] = {
            "baseline_seconds": base_seconds,
            "candidate_seconds": candidate_seconds,
            "ratio": candidate_seconds / base_seconds,
        }
    return medians


def read_mars_leg(path, run, scenario, mode, round_no, position):
    with path.open(encoding="utf-8-sig") as stream:
        document = json.load(stream)
    context = document.get("context", {})
    expected = {
        "odbc_driver": run["driver"], "odbc_run": run["run"], "odbc_mars": mode,
        "odbc_round": str(round_no), "odbc_position": str(position), "odbc_scenario": scenario,
        "odbc_write_mode": "parameter_array",
    }
    for key, value in expected.items():
        if context.get(key) != value:
            raise ValueError(f"{path}: expected {key}={value!r}, found {context.get(key)!r}")
    packet = int(context["odbc_packet_size"])
    calls = int(context["odbc_calls_override"])
    if not 512 <= packet <= 32767 or not 0 <= calls <= 1_000_000:
        raise ValueError(f"{path}: invalid packet size or calls override")
    samples = read_samples(path, document, exact_time=True)
    names = {name + MANUAL_TIME for name in run["catalog"][scenario]}
    require_matching_benchmarks(names, samples, path.name)

    shape = {}
    repetitions = run["repetitions"]
    for name, records in samples.items():
        indices = {r["repetition_index"] for r in records}
        if len(records) != repetitions or not (
            indices == set(range(repetitions)) or (repetitions == 1 and indices == {None})
        ):
            raise ValueError(f"{path}: missing or duplicate repetitions for {name}")
        measured = {tuple(r.get(key) for key in WORK_FIELDS) for r in records}
        if len(measured) != 1 or any(records[0].get(key, -1) < 0 for key in WORK_FIELDS[:3]):
            raise ValueError(f"{path}: missing or inconsistent work counters for {name}")
        if scenario == "connect" and not 512 <= records[0].get("connect_packet_size", 0) <= 32767:
            raise ValueError(f"{path}: missing or invalid login packet size")
        shape[name] = measured.pop()
    return samples, (packet, calls), shape


def current_host_os():
    """Name this host's OS the way the MARS allowances file keys its entries."""
    if sys.platform == "win32":
        return "windows"
    if sys.platform.startswith("linux"):
        return "linux"
    return "macos" if sys.platform == "darwin" else sys.platform


def markdown_anchors(text):
    """GitHub-style heading anchors, so an allowance can name the section explaining it."""
    anchors = set()
    fenced = False
    for line in text.splitlines():
        if line.lstrip().startswith("```"):
            fenced = not fenced
            continue
        heading = None if fenced else re.match(r"#{1,6}\s+(.+?)\s*#*\s*$", line)
        if heading:
            anchors.add(re.sub(r"[^\w\- ]", "", heading.group(1).lower()).replace(" ", "-"))
    return anchors


def parse_host_allowance(where, value):
    fields = {"sql_server_share_percent", "allowed_percent", "provisional", "evidence"}
    if not isinstance(value, dict) or set(value) - fields:
        raise ValueError(f"{where}: expected only {sorted(fields)}")
    share, allowed = value.get("sql_server_share_percent"), value.get("allowed_percent")
    provisional, evidence = value.get("provisional", False), value.get("evidence")
    if type(share) not in (int, float) or not math.isfinite(share):
        raise ValueError(f"{where}: 'sql_server_share_percent' must be a number")
    if share < MARS_MIN_SHARE_PERCENT:
        raise ValueError(
            f"{where}: a SQL Server share below {MARS_MIN_SHARE_PERCENT}% needs no allowance"
        )
    expected = min(math.ceil(Decimal(str(share)) + MARS_BUDGET_PERCENT), MARS_ALLOWED_PERCENT_CAP)
    if type(allowed) is not int or allowed != expected:
        raise ValueError(
            f"{where}: 'allowed_percent' must be {MARS_BUDGET_PERCENT}% plus the {share}% "
            f"SQL Server share, rounded up, at most {MARS_ALLOWED_PERCENT_CAP}%: {expected}"
        )
    if type(provisional) is not bool:
        raise ValueError(f"{where}: 'provisional' must be true or false")
    if not provisional and not (isinstance(evidence, str) and evidence.strip()):
        raise ValueError(f"{where}: a measured allowance must cite its 'evidence'")
    return {"sql_server_share_percent": share, "allowed_percent": allowed,
            "provisional": provisional, "evidence": evidence}


def load_mars_allowances(path):
    """Read the per-workload MARS allowances, each of which the policy must explain.

    An allowance is the 5% budget plus SQL Server's measured share of the MARS ON
    cost, rounded up to a whole percent and capped. A margin that is not derived that
    way, or that no policy section explains, could hide a client regression.
    """
    with path.open(encoding="utf-8") as stream:
        document = json.load(stream)
    if (not isinstance(document, dict) or set(document) != {"policy", "allowances"}
            or not isinstance(document["policy"], str) or not isinstance(document["allowances"], dict)):
        raise ValueError(f"{path}: expected exactly a 'policy' path and an 'allowances' object")
    entries = document["allowances"]
    policy = path.parent / document["policy"]
    anchors = markdown_anchors(policy.read_text(encoding="utf-8")) if entries else set()
    parsed = {}
    for benchmark, entry in entries.items():
        where = f"{path.name}: allowance for '{benchmark}'"
        if not isinstance(entry, dict) or not isinstance(entry.get("policy_section"), str):
            raise ValueError(f"{where} needs a 'policy_section'")
        if entry["policy_section"] not in anchors:
            raise ValueError(f"{where} names no section of {policy.name}: #{entry['policy_section']}")
        counter = entry.get("share_counter")
        if counter is None:
            # No default: each mechanism shows in one counter, which the policy
            # section names (mars-gate-policy.md, Allowance rules).
            raise ValueError(f"{where} needs a 'share_counter', one of {list(SHARE_COUNTERS)}")
        if counter not in SHARE_COUNTERS:
            raise ValueError(f"{where}: 'share_counter' must be one of {list(SHARE_COUNTERS)}")
        hosts = {key: value for key, value in entry.items()
                 if key not in ("policy_section", "share_counter")}
        if not hosts or set(hosts) - set(MARS_HOSTS):
            raise ValueError(f"{where} needs entries keyed by host, from {list(MARS_HOSTS)}")
        parsed[benchmark] = {
            "policy_section": entry["policy_section"],
            "share_counter": counter,
            "hosts": {host: parse_host_allowance(f"{where} on {host}", value)
                      for host, value in hosts.items()},
        }
    # The runner plans its extension stages with these allowances; the hash lets the
    # final comparison refuse different ones. Canonical JSON, so line endings and
    # formatting of a checkout do not count as a change.
    canonical = json.dumps(document, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return {"policy": str(policy), "allowances": parsed, "sha256": hashlib.sha256(canonical).hexdigest()}


def server_share(off_samples, on_samples, counter=SERVER_CPU_FIELD):
    """SQL Server's extra CPU under MARS ON, as a percent of the OFF wall time.

    Means, not medians: SQL Server reports CPU in whole milliseconds, and
    averaging a leg's samples averages out the rounding.
    """
    if any(counter not in sample for sample in off_samples + on_samples):
        return None
    off_cpu = statistics.fmean(sample[counter] for sample in off_samples)
    on_cpu = statistics.fmean(sample[counter] for sample in on_samples)
    off_time = statistics.fmean(float(sample["real_seconds"]) for sample in off_samples)
    return (on_cpu - off_cpu) / off_time * 100


def read_mars_pairs(directory, run, scenarios, last_rounds, *, smoke=False, allowances=None, host_os=None):
    """Read each scenario's rounds 1 to ``last_rounds[scenario]`` into per-workload pairs.

    Every leg is checked against the run, its round and its position: OFF runs first
    in a round when the round and the scenario's index in the selection differ in
    parity, so each mode runs first twice in every 4 rounds.
    """
    catalog = run["catalog"]
    entries = (allowances or {}).get("allowances", {})
    unknown = sorted(set(entries) - {name for scenario, names in catalog.items()
                                     if scenario != MARS_OVERLAP for name in names})
    if unknown:
        raise ValueError(f"MARS allowances name workloads this run does not pair: {unknown}")
    host = host_os or current_host_os()
    rows = {}
    config = None
    for index, scenario in enumerate(scenarios):
        initial_shape = None
        for number in range(1, last_rounds[scenario] + 1):
            first = "off" if (number + index) % 2 else "on"
            samples = {}
            for mode in ("off", "on"):
                path = directory / f"round{number}" / f"{scenario}-{mode}.json"
                samples[mode], observed, shape = read_mars_leg(
                    path, run, scenario, mode, number, 1 if first == mode else 2
                )
                if smoke and any(
                    (sample.get("calls"), sample["rows"], sample["cells"], sample["logical_bytes"])
                    != (4, 4, 4, 16)
                    for records in samples[mode].values() for sample in records
                ):
                    raise ValueError(f"{path}: each smoke latency workload must deliver four INTs")
                if config is not None and config != observed:
                    raise ValueError(f"{path}: MARS packet size or calls override changed")
                if initial_shape is not None and initial_shape != shape:
                    raise ValueError(f"{path}: MARS workload counters differ across paired legs")
                config, initial_shape = observed, shape
            for name, pair in medians_from_samples(samples["off"], samples["on"]).items():
                benchmark = name[: -len(MANUAL_TIME)]
                entry = entries.get(benchmark, {})
                allowance = entry.get("hosts", {}).get(host)
                allowed = allowance["allowed_percent"] if allowance else MARS_BUDGET_PERCENT
                counter = entry.get("share_counter", SERVER_CPU_FIELD)
                row = rows.setdefault(name, {
                    "name": name, "scenario": scenario, "pairs": [], "allowed_percent": allowed,
                    "share_counter": counter,
                    "allowance": allowance and {
                        "policy_section": entry["policy_section"],
                        "sql_server_share_percent": allowance["sql_server_share_percent"],
                        "provisional": allowance["provisional"],
                    },
                })
                off, on = pair["baseline_seconds"], pair["candidate_seconds"]
                row["pairs"].append({
                    "round": number, "first": first, "ratio": pair["ratio"],
                    "off_seconds": off, "on_seconds": on,
                    # Exact decimals: binary unit conversions can move an exact 5%
                    # change above the threshold.
                    "above_threshold": on > off * (1 + Decimal(allowed) / 100),
                    "sql_server_share_percent": server_share(
                        samples["off"][name], samples["on"][name], counter
                    ),
                })
    return rows, config


def mars_decision(ratios, allowed):
    """Decide a workload from its first 4, 8 or 12 pairs: pass, fail or extend.

    The unit is the pair, each ratio ON's median over OFF's from adjacent legs, so
    the bounds are on the geometric mean of the pair ratios. The ratios are exact
    Decimal quotients: comparing one with the allowance is exact, and equal ratios
    are really equal.
    """
    count = len(ratios)
    limit = 1 + Decimal(allowed) / 100
    equal = len(set(ratios)) == 1
    if equal:
        geo = low = high = ratios[0]
    else:
        logs = [ratio.ln() for ratio in ratios]
        mean = sum(logs) / count
        deviation = (sum((log - mean) ** 2 for log in logs) / (count - 1)).sqrt()
        margin = MARS_T90[count] * deviation / Decimal(count).sqrt()
        geo, low, high = mean.exp(), (mean - margin).exp(), (mean + margin).exp()
    decision = {"pairs_used": count, "geo": geo, "low": low, "high": high, "cap": False}
    if low > limit:
        return dict(decision, verdict="fail", reason="lower bound above the allowance")
    if high < limit:
        return dict(decision, verdict="pass", reason="upper bound below the allowance")
    if equal:
        # Not strictly more than the allowance, and more identical pairs add nothing.
        return dict(decision, verdict="pass", reason="every pair exactly at the allowance")
    if count < MARS_MAX_PAIRS:
        return dict(decision, verdict="extend", reason="bounds straddle the allowance")
    # A heuristic, not a confidence-backed verdict: the median keeps one disturbed
    # round from deciding a workload the bounds could not.
    median = statistics.median(ratios)
    return dict(decision, verdict="fail" if median > limit else "pass", cap=True,
                reason=f"decided at the {MARS_MAX_PAIRS}-pair cap by the median {median:.4f}; "
                       f"bounds {low:.4f}–{high:.4f}")


def mars_stages(directory, run, scenarios, last_rounds, *, allowances=None, host_os=None):
    """Replay the sequential rule on the rounds measured so far.

    The runner calls this between stages with the rounds it has measured and the
    comparator with the rounds on disk, so both decide with the same code. A
    workload decided at a stage keeps that verdict: the pairs measured after it,
    because another workload of its scenario was undecided, are evidence only.
    Returns the workload rows, the plan after each stage (the workloads still
    undecided, by scenario) and the run's packet size and calls override.
    """
    rows, config = read_mars_pairs(directory, run, scenarios, last_rounds,
                                   allowances=allowances, host_os=host_os)
    stages = []
    for pairs in range(MARS_PAIR_STEP, MARS_MAX_PAIRS + 1, MARS_PAIR_STEP):
        if all(last_rounds[scenario] < pairs for scenario in scenarios):
            break
        undecided = set()
        for row in rows.values():
            decision = row.get("decision")
            if (decision and decision["verdict"] != "extend") or len(row["pairs"]) < pairs:
                continue
            row["decision"] = mars_decision([pair["ratio"] for pair in row["pairs"][:pairs]],
                                            row["allowed_percent"])
            if row["decision"]["verdict"] == "extend":
                undecided.add(row["name"])
        extend = {scenario: [name for name in run["catalog"][scenario] if name + MANUAL_TIME in undecided]
                  for scenario in scenarios}
        stages.append({"pairs": pairs, "extend": {key: names for key, names in extend.items() if names}})
    return rows, stages, config


def mars_extending(stage, scenarios, max_pairs, force_pairs=None):
    """The scenarios that run the next 4 rounds after a stage, in their selected order.

    Whole scenarios, so an extension leg repeats the first rounds' experiment: the
    same preflight and workload order.
    """
    if stage["pairs"] >= max_pairs:
        return []
    return [scenario for scenario in scenarios
            if scenario in stage["extend"] or (force_pairs or 0) > stage["pairs"]]


def mars_round_files(directory, scenarios):
    """Each selected scenario's last round, once its files are exactly both modes of
    rounds 1 to 4, 8 or 12. A missing, gapped or stray leg fails the comparison."""
    found = {scenario: {} for scenario in scenarios}
    for entry in sorted(directory.iterdir()):
        if not entry.name.startswith("round"):
            continue
        match = re.fullmatch(r"round([1-9][0-9]?)", entry.name)
        if not entry.is_dir() or not match or int(match.group(1)) > MARS_MAX_PAIRS:
            raise ValueError(f"{entry}: unexpected entry in a MARS measurement")
        for path in sorted(entry.iterdir()):
            leg = re.fullmatch(r"([a-z][a-z0-9_]*)-(off|on)\.json", path.name)
            if not leg or leg.group(1) not in found or not path.is_file():
                raise ValueError(f"{path}: unexpected file in a MARS round")
            found[leg.group(1)].setdefault(int(match.group(1)), set()).add(leg.group(2))
    last_rounds = {}
    for scenario, rounds in found.items():
        last = max([MARS_PAIR_STEP, *rounds])
        for number in range(1, last + 1):
            for mode in ("off", "on"):
                if mode not in rounds.get(number, ()):
                    path = directory / f"round{number}" / f"{scenario}-{mode}.json"
                    raise ValueError(f"{path}: missing MARS leg")
        if last % MARS_PAIR_STEP:
            raise ValueError(f"MARS scenario {scenario!r} has {last} pairs; stages add "
                             f"{MARS_PAIR_STEP} at a time, up to {MARS_MAX_PAIRS}")
        last_rounds[scenario] = last
    return last_rounds


def mars_row(row):
    """A workload's JSON row: its verdict from the pairs used for it, and every pair."""
    decision = row["decision"]
    used = row["pairs"][: decision["pairs_used"]]
    verdict, reason = decision["verdict"], decision["reason"]
    if verdict == "extend":
        # The runner stopped before the cap, so nothing decided this workload.
        verdict = "inconclusive"
        reason = (f"bounds straddle the allowance after {decision['pairs_used']} pairs, and the "
                  f"run stopped before the {MARS_MAX_PAIRS}-pair cap")
    shares = [pair["sql_server_share_percent"] for pair in used]
    measured = None not in shares
    share = statistics.median(shares) if measured else None
    basis = (row["allowance"] or {}).get("sql_server_share_percent")
    return {
        "name": row["name"], "scenario": row["scenario"], "allowed_percent": row["allowed_percent"],
        "share_counter": row["share_counter"], "allowance": row["allowance"],
        "pairs": [dict(pair, ratio=float(pair["ratio"]), off_seconds=float(pair["off_seconds"]),
                       on_seconds=float(pair["on_seconds"]), used=number < decision["pairs_used"])
                  for number, pair in enumerate(row["pairs"])],
        "pairs_used": decision["pairs_used"],
        "geo_mean_ratio": float(decision["geo"]),
        "ci_low_ratio": float(decision["low"]),
        "ci_high_ratio": float(decision["high"]),
        "median_ratio": float(statistics.median(pair["ratio"] for pair in used)),
        "verdict": verdict,
        "reason": reason,
        "decided_at_cap": decision["cap"],
        "regression": verdict != "pass",
        "regression_hits": sum(pair["above_threshold"] for pair in used),
        "sql_server_share_percent": share,
        "sql_server_share_max_percent": max(shares) if measured else None,
        "share_drift": bool(measured and basis is not None and share > basis + MARS_SHARE_DRIFT_POINTS),
    }


def compare_mars(directory, selected, repetitions, *, smoke=False, allowances=None, host_os=None):
    """Validate a finished MARS measurement and decide every workload.

    The plans the runner made between stages are recomputed from the round files
    and must match its manifest. A workload the run left undecided before the cap
    is inconclusive, which fails the gate.
    """
    with (directory / "run.json").open(encoding="utf-8") as stream:
        run = json.load(stream)
    catalog = run["catalog"]
    profile = "smoke" if smoke else "lab"
    if run.get("profile", "lab") != profile:
        raise ValueError(f"{directory}: expected a {profile} measurement")
    if not run["run"] or not run["driver"] or type(run["repetitions"]) is not int or run["repetitions"] < 1:
        raise ValueError("invalid MARS run identity, driver, or repetitions")
    if repetitions is not None and run["repetitions"] != repetitions:
        raise ValueError("MARS repetitions do not match the requested measurement")
    ids = set()
    for scenario, names in catalog.items():
        if not re.fullmatch(r"[a-z][a-z0-9_]*", scenario) or not isinstance(names, list) or not names:
            raise ValueError(f"invalid or empty MARS catalog scenario: {scenario!r}")
        for name in names:
            if not isinstance(name, str) or not name or name in ids:
                raise ValueError(f"missing or duplicate MARS catalog id: {name!r}")
            ids.add(name)
    if len(catalog.get(MARS_OVERLAP, [])) != 1:
        raise ValueError("MARS catalog must contain exactly one ON-only overlap workload")
    paired = [s for s in catalog if s != MARS_OVERLAP]
    scenarios = selected or run.get("selected")
    if (not isinstance(scenarios, list) or not scenarios or len(scenarios) != len(set(scenarios))
            or set(scenarios) - set(paired)):
        raise ValueError("MARS measurement requires distinct paired catalog scenarios")
    if scenarios != run.get("selected"):
        raise ValueError(f"MARS scenarios {scenarios} are not the run's selection {run.get('selected')}")
    host = host_os or run.get("host_os") or current_host_os()
    if smoke:
        if scenarios != ["latency"] or run["repetitions"] != 1:
            raise ValueError("MARS smoke requires one latency sample per mode")
        rows, config = read_mars_pairs(directory, run, scenarios, {"latency": 1}, smoke=True,
                                       allowances=allowances, host_os=host)
    else:
        rule = run.get("rule")
        if (not isinstance(rule, dict) or set(rule) != {"name", "step", "max_pairs"}
                or rule["name"] != MARS_RULE_NAME or rule["step"] != MARS_PAIR_STEP
                or type(rule["max_pairs"]) is not int or rule["max_pairs"] not in MARS_T90):
            raise ValueError(f"{directory}: the run does not record the {MARS_RULE_NAME} rule")
        force = run.get("force_pairs")
        if force is not None and (type(force) is not int or force not in MARS_T90
                                  or force > rule["max_pairs"]):
            raise ValueError(f"{directory}: invalid forced pair count {force!r}")
        identity = {"sha256": (allowances or {}).get("sha256"), "host": host}
        if run.get("allowances") != identity:
            raise ValueError(f"MARS allowances {identity} are not the ones the run was planned "
                             f"with: {run.get('allowances')}")
        last_rounds = mars_round_files(directory, scenarios)
        rows, stages, config = mars_stages(directory, run, scenarios, last_rounds,
                                           allowances=allowances, host_os=host)
        planned = {scenario: MARS_PAIR_STEP for scenario in scenarios}
        for stage in stages:
            for scenario in mars_extending(stage, scenarios, rule["max_pairs"], force):
                planned[scenario] = stage["pairs"] + MARS_PAIR_STEP
        if last_rounds != planned:
            raise ValueError(f"MARS rounds {last_rounds} do not follow the sequential plan {planned}")
        if run.get("rounds") != last_rounds or run.get("stages") != stages:
            raise ValueError(f"MARS stage plans {stages} differ from the run's manifest "
                             f"{run.get('stages')}")
    overlap, observed, _ = read_mars_leg(directory / "overlap-on.json", run, MARS_OVERLAP, "on", 0, 1)
    if observed != config:
        raise ValueError("ON-only overlap used different connection or operation settings")
    name, records = next(iter(overlap.items()))
    if records[0]["rows"] != 65536 or records[0]["cells"] != 65536:
        raise ValueError("ON-only overlap must consume both 32768-row streams")
    if smoke:
        if config[1] != 4:
            raise ValueError("MARS smoke requires four calls per latency sample")
        return {"driver": run["driver"], "checked_off_and_on": list(rows),
                "on_only": name, "overlap_rows": records[0]["rows"],
                "performance_verdict": "not measured"}
    return {
        "driver": run["driver"], "repetitions": run["repetitions"], "host_os": host,
        "regression_ratio": DEFAULT_REGRESSION_RATIO, "budget_percent": MARS_BUDGET_PERCENT,
        "allowance_policy": (allowances or {}).get("policy"),
        "rule": dict(rule, bounds="one-sided 90% (80% interval)"), "force_pairs": force,
        "stages": stages,
        "benchmarks": [mars_row(row) for row in rows.values()],
        "overlap": {"name": name, "median_seconds": float(median_field(records, "real_seconds")),
                    "rows": records[0]["rows"]},
    }


def mars_summary(report):
    rows = report["benchmarks"]
    failed = sum(row["verdict"] == "fail" for row in rows)
    inconclusive = sum(row["verdict"] == "inconclusive" for row in rows)
    counts = f"{failed} regression(s)" + (f", {inconclusive} inconclusive" if inconclusive else "")
    lines = [
        "### Same candidate: MARS ON vs explicit OFF", "",
        f"**{'FAIL' if failed or inconclusive else 'PASS'}: {counts}** on `{report['driver']}` "
        f"({report['host_os']}). A workload fails when the lower one-sided 90% bound on its "
        "geometric-mean ON/OFF pair ratio is above its allowed margin, and passes when the upper "
        "bound is below it; otherwise it runs 4 more adjacent pairs, and at "
        f"{MARS_MAX_PAIRS} the median pair decides "
        "(`mssql-odbc-bench/perf-lab/mars-gate-policy.md#sequential-decision`). The two bounds "
        "form an 80% interval.", "",
    ]
    if report["rule"]["max_pairs"] < MARS_MAX_PAIRS:
        lines.extend([f"This run stopped at {report['rule']['max_pairs']} pairs, so a workload "
                      "still undecided there is inconclusive and fails.", ""])
    lines.extend([
        f"The margin is {report['budget_percent']}%, unless "
        "`mssql-odbc-bench/perf-lab/mars-gate-policy.md` allows a workload more for measured "
        "SQL Server cost. Each mode runs first in every other pair. Neither the pinned baseline "
        "nor Microsoft votes. SQL Server share is the extra CPU SQL Server spent with MARS ON, as "
        "a share of the OFF time: its schedulers' workers, or every thread of its process where "
        "marked (process), for a workload whose MARS cost the policy finds in SQL Server's "
        "socket I/O.", "",
        "| Workload | Pairs | ON/OFF (geo-mean) | One-sided 90% bounds | Allowed "
        "| SQL Server share | Verdict |",
        "|---|---:|---:|---:|---:|---:|---|",
    ])
    drift, details = [], []
    for row in rows:
        allowed = f"+{row['allowed_percent']}%"
        if row["allowance"] and row["allowance"]["provisional"]:
            allowed += " (provisional)"
        share = row["sql_server_share_percent"]
        process = " (process)" if row["share_counter"] == SERVER_PROCESS_CPU_FIELD else ""
        verdict = row["verdict"] if row["verdict"] == "pass" else f"**{row['verdict']}**"
        if row["decided_at_cap"]:
            verdict += ", by the median at the cap"
        lines.append(
            f"| `{row['name']}` | {row['pairs_used']} | {(row['geo_mean_ratio'] - 1) * 100:+.2f}% "
            f"| {(row['ci_low_ratio'] - 1) * 100:+.2f}% to {(row['ci_high_ratio'] - 1) * 100:+.2f}% "
            f"| {allowed} | {'not measured' if share is None else f'{share:+.1f}%{process}'} "
            f"| {verdict} |"
        )
        if row["pairs_used"] > MARS_PAIR_STEP or row["verdict"] != "pass":
            ratios = " ".join(f"{pair['ratio']:.4f}" for pair in row["pairs"] if pair["used"])
            details.append(f"- `{row['name']}`: {ratios} ({row['reason']})")
        if row["share_drift"]:
            drift.append(f"- `{row['name']}`: measured {share:+.1f}%, allowance basis "
                         f"{row['allowance']['sql_server_share_percent']:.1f}% "
                         f"(`#{row['allowance']['policy_section']}`)")
    if details:
        lines.extend(["", "Pair ratios (ON/OFF) of the workloads that needed more than "
                      f"{MARS_PAIR_STEP} pairs or did not pass; `comparison.json` has every pair:",
                      "", *details])
    if drift:
        lines.extend(["", f"**Warning:** SQL Server share is more than {MARS_SHARE_DRIFT_POINTS} "
                      "points above the basis of these allowances; re-derive them as the policy "
                      "describes.", "", *drift])
    overlap = report["overlap"]
    lines.extend(["", f"ON only: `{overlap['name']}` — {overlap['median_seconds']*1000:.2f} ms, "
                  f"{int(overlap['rows'])} checked rows on one HDBC; no OFF ratio.",
                  "Raw samples: `mars/round<N>/<scenario>-{off,on}.json`, rounds 1–4 and up to "
                  f"{MARS_MAX_PAIRS} for an extended scenario, and `mars/overlap-on.json`."])
    return "\n".join(lines) + "\n"


def require_official_coverage(medians, expected, source):
    """The official report must cover the exact validated set, or the gate is blind."""
    missing = sorted(set(expected) - set(medians))
    if missing:
        raise ValueError(f"{source}: official report is missing benchmarks {missing}")


def compare(
    baseline,
    candidate,
    threshold,
    reference=None,
    baseline_medians=None,
    reference_medians=None,
    improvement_ratio=None,
    confirmations=None,
    confirm_runs=None,
    confirm_quorum=None,
):
    """Compare median wall time, then let confirmation rounds own the verdict."""
    require_matching_benchmarks(baseline, candidate, "candidate")
    if reference is not None:
        require_matching_benchmarks(baseline, reference, "reference")

    if baseline_medians is None:
        baseline_medians = medians_from_samples(baseline, candidate)
    require_official_coverage(baseline_medians, baseline, "baseline vs candidate")
    if reference is not None and reference_medians is None:
        reference_medians = medians_from_samples(reference, candidate)
    if reference_medians is not None:
        require_official_coverage(reference_medians, baseline, "reference vs candidate")

    improvement_ratio = improvement_ratio or threshold
    confirmations = confirmations or {}
    unknown = sorted(set(confirmations) - set(baseline))
    if unknown:
        raise ValueError(f"confirmation results name unknown benchmarks: {unknown}")

    results = []
    for name in sorted(baseline):
        base_samples = baseline[name]
        candidate_samples = candidate[name]
        pair = baseline_medians[name]
        initial_ratio = pair["ratio"]
        if not math.isfinite(initial_ratio) or initial_ratio <= 0:
            raise ValueError(f"{name}: benchmark duration must be greater than zero")
        initial_regression = initial_ratio >= threshold
        initial_improvement = initial_ratio <= 1.0 / improvement_ratio
        confirmation = confirmations.get(name)
        headline_ratio = (
            confirmation["ratio"] if confirmation is not None else initial_ratio
        )
        if confirm_runs is not None:
            regression = (
                confirmation is not None
                and confirmation["regression_hits"] >= confirm_quorum
            )
        else:
            regression = initial_regression
        result = {
            "name": name,
            "baseline_samples": len(base_samples),
            "candidate_samples": len(candidate_samples),
            "baseline_median_seconds": pair["baseline_seconds"],
            "candidate_median_seconds": pair["candidate_seconds"],
            "candidate_ratio": headline_ratio,
            "change_percent": (headline_ratio - 1.0) * 100.0,
            "initial_ratio": initial_ratio,
            "initial_change_percent": (initial_ratio - 1.0) * 100.0,
            "initial_regression": initial_regression,
            "initial_improvement": initial_improvement,
            "regression": regression,
            **{field: median_field(candidate_samples, field) for field in RATE_FIELDS},
        }
        if confirmation is not None:
            result.update(
                {
                    "confirmation_hits": confirmation["hits"],
                    "confirmation_regression_hits": confirmation["regression_hits"],
                    "confirmation_runs": confirm_runs,
                    "confirmation_ratio": confirmation["ratio"],
                    "confirmed": confirmation["hits"] >= confirm_quorum,
                    "confirmed_regression": regression,
                }
            )
        if reference is not None:
            reference_samples = reference[name]
            reference_pair = reference_medians[name]
            reference_ratio = reference_pair["ratio"]
            if not math.isfinite(reference_ratio) or reference_ratio <= 0:
                raise ValueError(f"{name}: benchmark duration must be greater than zero")
            result.update(
                {
                    "reference_samples": len(reference_samples),
                    "reference_median_seconds": reference_pair["baseline_seconds"],
                    "candidate_vs_reference_ratio": reference_ratio,
                    "candidate_vs_reference_change_percent": (reference_ratio - 1.0)
                    * 100.0,
                    **{
                        f"reference_{field}": median_field(reference_samples, field)
                        for field in RATE_FIELDS
                    },
                }
            )
        results.append(result)
    if confirm_runs is not None:
        # An initial regression with no confirmation data would otherwise clear the
        # gate silently, which is the one failure mode this flow must not have.
        missing = sorted(
            result["name"]
            for result in results
            if result["initial_regression"] and "confirmation_hits" not in result
        )
        if missing:
            raise ValueError(f"confirmation results are missing for {missing}")
    return results


def confirmation_plan(results, improvement_max):
    """List what the runner must re-measure: every regression, capped improvements.

    Regressions are self-limiting because they fail the run, but a single hot-path
    change can turn every benchmark green at once, and each verified entry costs a
    full set of paired re-runs. Keep the largest apparent wins and report the rest
    unverified.
    """
    plan = [
        ("regression", result["name"], result["initial_ratio"])
        for result in results
        if result["initial_regression"]
    ]
    improvements = sorted(
        (result for result in results if result["initial_improvement"]),
        key=lambda result: result["initial_ratio"],
    )
    kept = improvements[:improvement_max]
    plan.extend(
        ("improvement", result["name"], result["initial_ratio"]) for result in kept
    )
    return plan, len(improvements) - len(kept)


def comparison_text(results, reference_label=None):
    """Produce a compact plain-text artifact suited to step logs and downloads."""
    if reference_label is not None:
        lines = [
            f"Benchmark comparison (baseline / {reference_label} / candidate)",
            "",
            (
                f"{'benchmark':56} {'base ms':>12} {'reference ms':>14} "
                f"{'candidate ms':>14} {'vs base':>10} {'vs reference':>13}"
            ),
        ]
        for result in results:
            lines.append(
                f"{result['name'][:56]:56} "
                f"{result['baseline_median_seconds'] * 1000:12.2f} "
                f"{result['reference_median_seconds'] * 1000:14.2f} "
                f"{result['candidate_median_seconds'] * 1000:14.2f} "
                f"{result['initial_change_percent']:+9.2f}% "
                f"{result['candidate_vs_reference_change_percent']:+12.2f}%"
            )
        return "\n".join(lines) + "\n"

    lines = [
        "Benchmark comparison (baseline -> candidate)",
        "",
        f"{'benchmark':68} {'base ms':>12} {'candidate ms':>14} {'change':>10}",
    ]
    for result in results:
        lines.append(
            f"{result['name'][:68]:68} "
            f"{result['baseline_median_seconds'] * 1000:12.2f} "
            f"{result['candidate_median_seconds'] * 1000:14.2f} "
            f"{result['initial_change_percent']:+9.2f}%"
        )
    return "\n".join(lines) + "\n"


def diverging_bar_table(results, change_key, ratio_key, mark_confirmed=False):
    """Render lower wall time left/green and higher wall time right/red."""
    lines = [
        "| Benchmark | lower wall time ◄ | Wall-time change | ► higher wall time | Speedup factor |",
        "|---|--:|:--:|:--|--:|",
    ]
    for result in sorted(results, key=lambda item: item[change_key]):
        change = result[change_key]
        squares = bar_squares(change)
        lower = "🟩" * squares if change < -0.05 else ""
        higher = "🟥" * squares if change > 0.05 else ""
        mark = ""
        if mark_confirmed and "confirmation_ratio" in result:
            if result.get("confirmed_regression"):
                status = "confirmed regression"
                hits = result["confirmation_regression_hits"]
            elif result.get("confirmed"):
                status = "verified improvement"
                hits = result["confirmation_hits"]
            else:
                status = "not confirmed"
                hits = result["confirmation_hits"]
            mark = (
                f" ⟳ ({hits}/"
                f"{result['confirmation_runs']}; {status})"
            )
        lines.append(
            f"| `{result['name']}`{mark} | {lower} | "
            f"{format_wall_time_change(change)} | {higher} | "
            f"{format_speedup(result[ratio_key])} |"
        )
    return lines


def add_section_spacing(lines):
    """Keep Azure DevOps from visually collapsing adjacent report sections."""
    spaced = []
    for line in lines:
        if line.startswith("### "):
            while spaced and spaced[-1] == "":
                spaced.pop()
            spaced.extend(["", "<br>", "", line])
        else:
            spaced.append(line)
    return spaced


def confirmation_section(
    results,
    threshold,
    improvement_ratio,
    repetitions,
    confirm_runs,
    confirm_quorum,
    skipped,
):
    """Explain what the initial pass flagged and what the re-runs actually held."""
    lines = []
    initial_regressions = [r for r in results if r["initial_regression"]]
    initial_improvements = [r for r in results if r["initial_improvement"]]
    confirmed = [r for r in results if r.get("confirmed_regression")]
    verified = [
        r
        for r in results
        if r.get("confirmed") and r["initial_improvement"] and not r["regression"]
    ]
    cleared_regressions = [
        r
        for r in initial_regressions
        if "confirmation_hits" in r and not r["regression"]
    ]
    cleared_improvements = [
        r
        for r in initial_improvements
        if "confirmation_hits" in r and not r["confirmed"] and not r["regression"]
    ]
    improvement_percent = (1.0 - 1.0 / improvement_ratio) * 100
    sample_description = (
        f"{repetitions}-sample" if repetitions is not None else "raw-sample"
    )

    lines.extend(["", "### Initial pass vs confirmation", ""])
    lines.append(
        f"The initial {sample_description} median flagged **{len(initial_regressions)} "
        f"regression(s)** and **{len(initial_improvements)} large apparent "
        "improvement(s)**."
    )
    if confirm_runs is None:
        lines.extend(["", "_No confirmation rounds were run for this comparison._"])
        return lines
    lines.append("")
    lines.append(
        f"Each flagged benchmark was then re-measured with the candidate and the "
        f"pinned mssql-odbc baseline back-to-back for **{confirm_runs} confirmation "
        f"rounds**. A result counts only when it reproduces in at least "
        f"**{confirm_quorum} of {confirm_runs}** rounds. The headline wall-time "
        f"change for a re-measured benchmark (⟳) is the median of those "
        f"{confirm_runs} confirmation ratios; the initial pass that triggered the "
        "re-measurement is deliberately excluded so the outlier under test does "
        "not vote on its own verdict."
    )
    lines.append("")
    lines.append(
        f"**{len(confirmed)} confirmed regression(s)** and "
        f"**{len(verified)} verified improvement(s)**; "
        f"{len(cleared_regressions)} initial regression(s) and "
        f"{len(cleared_improvements)} apparent improvement(s) did "
        "not reproduce and are treated as transient noise."
    )
    if skipped:
        lines.append("")
        lines.append(
            f"_{skipped} further benchmark(s) had at least "
            f"{improvement_percent:.2f}% lower wall time but were outside the "
            "re-measurement cap; they keep their initial numbers, unverified._"
        )
    if not (initial_regressions or initial_improvements):
        return lines

    lines.extend(
        [
            "",
            "| Benchmark | Flagged as | Initial change | Initial direction reproduced | Regression rounds | Confirmed change |",
            "|---|:--:|--:|:--:|:--:|--:|",
        ]
    )
    for result in sorted(
        initial_regressions + initial_improvements, key=lambda item: item["name"]
    ):
        kind = "regression" if result["initial_regression"] else "improvement"
        hits = result.get("confirmation_hits")
        rounds = "—" if hits is None else f"{hits}/{confirm_runs}"
        regression_hits = result.get("confirmation_regression_hits")
        regression_rounds = (
            "—" if regression_hits is None else f"{regression_hits}/{confirm_runs}"
        )
        confirmed_change = (
            "—"
            if "confirmation_ratio" not in result
            else format_wall_time_change((result["confirmation_ratio"] - 1.0) * 100.0)
        )
        lines.append(
            f"| `{result['name']}` | {kind} | "
            f"{format_wall_time_change(result['initial_change_percent'])} | "
            f"{rounds} | {regression_rounds} | {confirmed_change} |"
        )
    return lines


def summary_markdown(
    results,
    threshold,
    improvement_ratio,
    baseline_paths,
    candidate_paths,
    reference_paths=None,
    reference_label=None,
    baseline_commit=None,
    reference_version=None,
    repetitions=None,
    confirm_runs=None,
    confirm_quorum=None,
    improvements_skipped=0,
    official_compare=False,
):
    """Build the single rich report uploaded by the shared PerfTest template."""
    regressions = [result for result in results if result["regression"]]
    gated = "confirmed " if confirm_runs is not None else ""
    if regressions:
        verdict = (
            f"❌ {len(regressions)} {gated}benchmark(s) had at least "
            f"{(threshold - 1.0) * 100:.0f}% higher wall time than the pinned "
            "mssql-odbc baseline."
        )
    else:
        verdict = (
            f"✅ No {gated}benchmark had at least "
            f"{(threshold - 1.0) * 100:.0f}% higher wall time than the pinned "
            "mssql-odbc baseline."
        )

    lines = [
        "# ODBC performance comparison",
        "",
        "Historical driver comparisons (MARS off):",
        "",
        "1. **Regression gate — candidate vs pinned mssql-odbc baseline.** "
        "This compares the current Rust driver with the pinned older Rust driver "
        "and can fail the run.",
    ]
    if reference_paths:
        lines.append(
            f"2. **Reference gap — candidate vs {reference_label}.** This shows "
            "the performance gap to the production Microsoft driver. "
            "**Informational means it does not fail this regression run; it does "
            "not mean the difference is insignificant.**"
        )
    lines.extend(["", f"**Regression-gate verdict: {verdict}**", ""])
    if reference_paths:
        lines.extend(
            [
                "### Median complete-result wall time",
                "",
                (
                    f"| Benchmark | Pinned mssql-odbc baseline | "
                    f"{reference_label} (non-gating reference) | Candidate | "
                    "Candidate rows/s | "
                    "Candidate cells/s |"
                ),
                "|---|---:|---:|---:|---:|---:|",
            ]
        )
        for result in results:
            lines.append(
                "| `{name}` | {base:.2f} ms | {reference:.2f} ms | "
                "{candidate:.2f} ms | {rows} | {cells} |".format(
                    name=result["name"],
                    base=result["baseline_median_seconds"] * 1000,
                    reference=result["reference_median_seconds"] * 1000,
                    candidate=result["candidate_median_seconds"] * 1000,
                    rows=format_rate(result["rows_per_second"]),
                    cells=format_rate(result["cells_per_second"]),
                )
            )
        lines.extend(
            [
                "",
                "_Medians measured in the initial pass. Re-measured benchmarks "
                "carry their confirmation median into the chart below._",
            ]
        )
        lines.extend(
            [
                "",
                "### Candidate vs pinned mssql-odbc baseline",
                "",
                (
                    "_🟩 lower wall time · 🟥 higher wall time · "
                    f"1 square ≈ {BAR_PERCENT_PER_SQUARE:.0f} percentage points · "
                    f"capped at {BAR_MAX_SQUARES} squares · ⟳ re-measured (median "
                    "of the confirmation rounds). Speedup factor is baseline wall "
                    "time / candidate wall time._"
                ),
                "",
            ]
        )
        lines.extend(
            diverging_bar_table(
                results, "change_percent", "candidate_ratio", mark_confirmed=True
            )
        )
        lines.extend(
            [
                "",
                f"### Reference gap: candidate vs {reference_label} (non-gating)",
                "",
                (
                    "_🟩 lower wall time · 🟥 higher wall time · "
                    f"1 square ≈ {BAR_PERCENT_PER_SQUARE:.0f} percentage points · "
                    f"capped at {BAR_MAX_SQUARES} squares. Speedup factor is "
                    f"{reference_label} wall time / candidate wall time._"
                ),
                "",
            ]
        )
        lines.append(
            "**How to read this table:** red means the candidate took longer than "
            "the Microsoft driver—not that it regressed from the pinned Rust "
            "baseline. For this run:"
        )
        for result in results:
            lines.append(
                f"- `{result['name']}`: candidate took "
                f"**{format_time_multiple(result['candidate_vs_reference_ratio'])}** "
                f"({format_wall_time_change(result['candidate_vs_reference_change_percent'])})."
            )
        lines.append("")
        lines.extend(
            diverging_bar_table(
                results,
                "candidate_vs_reference_change_percent",
                "candidate_vs_reference_ratio",
            )
        )
    else:
        lines.extend(
            [
                "| Benchmark | Baseline median | Candidate median | Initial change | Headline change | Speedup factor | Candidate rows/s | Candidate cells/s |",
                "|---|---:|---:|---|---|---:|---:|---:|",
            ]
        )
        for result in results:
            mark = ""
            if "confirmation_ratio" in result:
                if result.get("confirmed_regression"):
                    status = "confirmed regression"
                    hits = result["confirmation_regression_hits"]
                elif result.get("confirmed"):
                    status = "verified improvement"
                    hits = result["confirmation_hits"]
                else:
                    status = "not confirmed"
                    hits = result["confirmation_hits"]
                mark = (
                    f" ⟳ ({hits}/"
                    f"{result['confirmation_runs']}; {status})"
                )
            lines.append(
                "| `{name}`{mark} | {base:.2f} ms | {candidate:.2f} ms | "
                "{initial_change} | {headline_change} | {speedup} | {rows} | "
                "{cells} |".format(
                    name=result["name"],
                    mark=mark,
                    base=result["baseline_median_seconds"] * 1000,
                    candidate=result["candidate_median_seconds"] * 1000,
                    initial_change=format_wall_time_change(
                        result["initial_change_percent"]
                    ),
                    headline_change=format_wall_time_change(result["change_percent"]),
                    speedup=format_speedup(result["candidate_ratio"]),
                    rows=format_rate(result["rows_per_second"]),
                    cells=format_rate(result["cells_per_second"]),
                )
            )
    lines.extend(
        confirmation_section(
            results,
            threshold,
            improvement_ratio,
            repetitions,
            confirm_runs,
            confirm_quorum,
            improvements_skipped,
        )
    )
    if repetitions is None:
        sample_counts = {result["candidate_samples"] for result in results}
        repetitions = sample_counts.pop() if len(sample_counts) == 1 else None
    lines.extend(
        [
            "",
            "### Method and artifacts",
            "",
        ]
    )
    if repetitions is not None:
        lines.append(
            f"Each driver/workload was measured with **{repetitions} repetitions**; "
            "the tables compare the median complete-result wall time."
        )
    else:
        lines.append(
            "The tables compare the median complete-result wall time from the raw "
            "iteration samples."
        )
    if official_compare:
        lines.append("")
        lines.append(
            "Ratios and medians come from Google Benchmark's own "
            "`tools/compare.py`; its pairwise text and JSON output is retained "
            "alongside this report. The Mann-Whitney U test is disabled because "
            "the run uses fewer repetitions than the nine Google Benchmark "
            "documents as meaningful for it."
        )
    lines.extend(
        [
            "",
            f"- Pinned mssql-odbc baseline commit: `{baseline_commit or 'not provided'}`",
            f"- Baseline samples: {describe_inputs(baseline_paths)}",
            f"- Candidate samples: {describe_inputs(candidate_paths)}",
        ]
    )
    if any(result["name"].startswith("write/insert_2000_c3/") for result in results):
        lines.append(
            "- Write workload modes: for `write/insert_2000_c3/executemany`, candidate "
            "and Microsoft use one parameter-array `SQLExecute`; the pinned Rust "
            "baseline runs the runner-selected sequential mode (2,000 prepared "
            "`SQLExecute` calls). The `write/insert_1000_rows_*` workloads use one "
            "parameter-array `SQLExecute` on every driver."
        )
    if reference_paths:
        lines.extend(
            [
                f"- Microsoft ODBC Driver version: `{reference_version or reference_label}`",
                f"- Microsoft samples: {describe_inputs(reference_paths)}",
            ]
        )
    lines.append("")
    if reference_paths:
        lines.append(
            f"Only candidate vs pinned mssql-odbc baseline controls the historical "
            f"{(threshold - 1.0) * 100:.0f}% regression gate, and only after "
            f"confirmation. The {reference_label} comparison quantifies the "
            "non-gating reference gap."
        )
    else:
        lines.append(
            "The gate is based on median complete-result wall time. Throughput "
            "counters come from the candidate samples."
        )
    return "\n".join(add_section_spacing(lines)) + "\n"


def parse_args():
    """Define additive policy flags without changing the legacy two-way contract."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--baseline", type=Path, action="append")
    parser.add_argument("--candidate", type=Path, action="append")
    parser.add_argument("--mars-dir", type=Path,
                        help="run-mars-pairs.py output: balanced ON/OFF pairs, 4 to 12 per scenario")
    parser.add_argument("--mars-scenario", action="append",
                        help="the run's selected scenarios, in order (default: the run's selection)")
    parser.add_argument("--mars-allowances", type=Path,
                        help="per-workload MARS allowances, as the run used them (default: the repository's)")
    parser.add_argument("--mars-host-os", choices=MARS_HOSTS,
                        help="host whose MARS allowances apply, as the run used them (default: the run's)")
    parser.add_argument("--reference", type=Path, action="append")
    parser.add_argument("--reference-label", default="Reference")
    parser.add_argument("--baseline-commit")
    parser.add_argument("--reference-version")
    parser.add_argument("--repetitions", type=int)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument(
        "--regression-ratio", type=float, default=DEFAULT_REGRESSION_RATIO
    )
    parser.add_argument("--improvement-ratio", type=float)
    parser.add_argument("--improvement-max", type=int, default=DEFAULT_IMPROVEMENT_MAX)
    parser.add_argument("--gbench-compare", type=Path)
    parser.add_argument("--plan-out", type=Path)
    parser.add_argument("--ratios-out", type=Path)
    # The perf template attaches Markdown from the results tree, so the screening
    # and per-round invocations skip summary.md and leave one report to attach.
    parser.add_argument("--no-summary", action="store_true")
    parser.add_argument("--confirm-runs", type=int)
    parser.add_argument("--confirm-quorum", type=int)
    parser.add_argument(
        "--confirmation",
        nargs=4,
        action="append",
        metavar=("NAME", "DIRECTION_HITS", "REGRESSION_HITS", "RATIO"),
        default=[],
    )
    # The gate is on by default; --fail-on-regression stays accepted so existing
    # callers keep working, and --no-fail-on-regression is the way to opt out.
    parser.add_argument("--fail-on-regression", action="store_true")
    parser.add_argument("--no-fail-on-regression", action="store_true")
    return parser.parse_args()


def parse_confirmations(raw):
    """Turn repeated direction/regression hit counts and ratios into a lookup."""
    confirmations = {}
    for name, hits, regression_hits, ratio in raw:
        if name in confirmations:
            raise ValueError(f"duplicate confirmation result for '{name}'")
        try:
            parsed_hits = int(hits)
            parsed_regression_hits = int(regression_hits)
            parsed_ratio = float(ratio)
        except ValueError:
            raise ValueError(
                f"confirmation for '{name}' needs integer direction/regression "
                f"hit counts and a numeric ratio (got '{hits}', "
                f"'{regression_hits}', '{ratio}')"
            ) from None
        if parsed_hits < 0 or parsed_regression_hits < 0:
            raise ValueError(f"confirmation hits for '{name}' must not be negative")
        if not math.isfinite(parsed_ratio) or parsed_ratio <= 0:
            raise ValueError(f"confirmation ratio for '{name}' must be positive")
        confirmations[name] = {
            "hits": parsed_hits,
            "regression_hits": parsed_regression_hits,
            "ratio": parsed_ratio,
        }
    return confirmations


def validate_args(args):
    """Reject settings that would silently publish an unusable verdict."""
    if bool(args.baseline) != bool(args.candidate) or not (args.baseline or args.mars_dir):
        raise ValueError("supply both --baseline and --candidate, or a --mars-dir")
    if args.reference and not args.candidate:
        raise ValueError("--reference requires --baseline and --candidate")
    if args.mars_scenario and not args.mars_dir:
        raise ValueError("--mars-scenario requires --mars-dir")
    if (args.mars_allowances or args.mars_host_os) and not args.mars_dir:
        raise ValueError("--mars-allowances and --mars-host-os require --mars-dir")
    if args.fail_on_regression and args.no_fail_on_regression:
        raise ValueError(
            "--fail-on-regression and --no-fail-on-regression are mutually exclusive"
        )
    if not math.isfinite(args.regression_ratio) or args.regression_ratio <= 1.0:
        raise ValueError("--regression-ratio must be a finite value greater than 1")
    if args.improvement_ratio is not None and (
        not math.isfinite(args.improvement_ratio) or args.improvement_ratio <= 1.0
    ):
        raise ValueError("--improvement-ratio must be a finite value greater than 1")
    if args.improvement_max < 0:
        raise ValueError("--improvement-max must not be negative")
    if args.reference and not args.reference_label.strip():
        raise ValueError("--reference-label must not be empty")
    if args.repetitions is not None and args.repetitions < 1:
        raise ValueError("--repetitions must be a positive integer")
    if args.confirm_runs is not None and args.confirm_runs < 1:
        raise ValueError("--confirm-runs must be a positive integer")
    if args.confirmation and args.confirm_runs is None:
        raise ValueError("--confirmation requires --confirm-runs")
    if args.confirm_runs is not None:
        if args.confirm_quorum is None:
            args.confirm_quorum = args.confirm_runs // 2 + 1
        if not 1 <= args.confirm_quorum <= args.confirm_runs:
            raise ValueError("--confirm-quorum must be between 1 and --confirm-runs")
    elif args.confirm_quorum is not None:
        raise ValueError("--confirm-quorum requires --confirm-runs")


def official_pairwise(args, output_dir):
    """Delegate both pairwise comparisons to Google Benchmark's own tool."""
    if args.gbench_compare is None:
        return None, None
    if not args.gbench_compare.is_file():
        raise ValueError(f"--gbench-compare not found: {args.gbench_compare}")
    merged_baseline = merge_scenario_documents(
        args.baseline, output_dir / "gbench-merged-baseline.json"
    )
    merged_candidate = merge_scenario_documents(
        args.candidate, output_dir / "gbench-merged-candidate.json"
    )
    baseline_medians = official_medians(
        run_official_compare(
            args.gbench_compare,
            merged_baseline,
            merged_candidate,
            output_dir,
            "baseline-vs-candidate",
        ),
        "baseline vs candidate",
    )
    reference_medians = None
    if args.reference:
        merged_reference = merge_scenario_documents(
            args.reference, output_dir / "gbench-merged-reference.json"
        )
        reference_medians = official_medians(
            run_official_compare(
                args.gbench_compare,
                merged_reference,
                merged_candidate,
                output_dir,
                "reference-vs-candidate",
            ),
            "reference vs candidate",
        )
    return baseline_medians, reference_medians


def pinned_report(args):
    confirmations = parse_confirmations(args.confirmation)
    if args.confirm_runs is not None:
        excessive_hits = sorted(
            name
            for name, confirmation in confirmations.items()
            if confirmation["hits"] > args.confirm_runs
            or confirmation["regression_hits"] > args.confirm_runs
        )
        if excessive_hits:
            raise ValueError(
                f"confirmation hits exceed --confirm-runs for {excessive_hits}"
            )

    baseline_medians, reference_medians = official_pairwise(args, args.output_dir)

    baseline = load_samples(args.baseline)
    candidate = load_samples(args.candidate)
    reference = load_samples(args.reference) if args.reference else None
    results = compare(
        baseline,
        candidate,
        args.regression_ratio,
        reference,
        baseline_medians,
        reference_medians,
        args.improvement_ratio,
        confirmations,
        args.confirm_runs,
        args.confirm_quorum,
    )
    plan, improvements_skipped = confirmation_plan(results, args.improvement_max)

    reference_label = args.reference_label.strip() if reference else None
    text = comparison_text(results, reference_label)
    summary = ""
    if not args.no_summary:
        summary = summary_markdown(
            results, args.regression_ratio, args.improvement_ratio or args.regression_ratio,
            args.baseline, args.candidate, args.reference, reference_label, args.baseline_commit,
            args.reference_version, args.repetitions, args.confirm_runs, args.confirm_quorum,
            improvements_skipped, args.gbench_compare is not None,
        )
    output = {
        "regression_ratio": args.regression_ratio,
        "improvement_ratio": args.improvement_ratio or args.regression_ratio,
        "improvements_skipped": improvements_skipped,
        "benchmarks": results,
    }
    if reference_label is not None:
        output["reference_label"] = reference_label
    if args.baseline_commit is not None:
        output["baseline_commit"] = args.baseline_commit
    if args.reference_version is not None:
        output["reference_version"] = args.reference_version
    if args.repetitions is not None:
        output["repetitions"] = args.repetitions
    if args.confirm_runs is not None:
        output["confirm_runs"] = args.confirm_runs
        output["confirm_quorum"] = args.confirm_quorum
    if args.plan_out is not None:
        args.plan_out.parent.mkdir(parents=True, exist_ok=True)
        args.plan_out.write_text(
            "".join(f"{kind}\t{name}\t{ratio:.6f}\n" for kind, name, ratio in plan),
            encoding="utf-8",
        )
    if args.ratios_out is not None:
        args.ratios_out.parent.mkdir(parents=True, exist_ok=True)
        args.ratios_out.write_text(
            "".join(
                f"{result['name']}\t{result['initial_ratio']:.6f}\n"
                for result in results
            ),
            encoding="utf-8",
        )
    return output, text, summary


def main():
    args = parse_args()
    validate_args(args)
    args.output_dir.mkdir(parents=True, exist_ok=True)
    output, text, summary = pinned_report(args) if args.baseline else ({}, "", "# ODBC MARS comparison\n")
    regressions = any(row["regression"] for row in output.get("benchmarks", []))
    if args.mars_dir:
        allowances = load_mars_allowances(args.mars_allowances or DEFAULT_MARS_ALLOWANCES)
        mars = compare_mars(args.mars_dir, args.mars_scenario, args.repetitions,
                            allowances=allowances, host_os=args.mars_host_os)
        if args.baseline:
            require_matching_benchmarks(
                {row["name"] for row in output["benchmarks"]},
                {row["name"] for row in mars["benchmarks"]}, "MARS pairs",
            )
            for paths, modes, driver in (
                (args.candidate, {"off"}, mars["driver"]),
                (args.baseline, {"off", "legacy-default"}, None),
                (args.reference or [], {"off", "legacy-default"}, None),
            ):
                for path in paths:
                    with path.open(encoding="utf-8-sig") as stream:
                        context = json.load(stream).get("context", {})
                    if context.get("odbc_mars") not in modes or (
                        driver is not None and context.get("odbc_driver") != driver
                    ):
                        raise ValueError(f"{path}: wrong historical driver or MARS mode")
        output["mars"] = mars
        regressions |= any(row["regression"] for row in mars["benchmarks"])
        report = mars_summary(mars)
        summary += "\n" + report
        text += "\n" + report
    (args.output_dir / "comparison.json").write_text(json.dumps(output, indent=2) + "\n", encoding="utf-8")
    (args.output_dir / "comparison.txt").write_text(text, encoding="utf-8")
    if not args.no_summary:
        (args.output_dir / "summary.md").write_text(summary, encoding="utf-8")
    sys.stdout.write(text)
    return 2 if regressions and not args.no_fail_on_regression else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        sys.exit(1)
