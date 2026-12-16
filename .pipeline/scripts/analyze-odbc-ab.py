#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
"""Paired A/B analysis for the ODBC perf lab's A/B mode.

Each round runs every selected scenario in a mirrored order (one ordering of
the arms forward, then backward), so each arm's two legs straddle the same
midpoint and linear drift within a round cancels. A leg is one harness
process; its value per benchmark is the median of its repetitions. A round's
effect is the difference of per-arm mean log values, and rounds are the
independent samples for a Student-t interval.

Arms: A = baseline mssql-odbc, B = candidate, A2 = baseline again (A/A
control), M = Microsoft ODBC (msodbcsql). The change and both msodbcsql gaps use
the pooled baseline (all A and A2 legs), so one drifting baseline arm moves
them by half as much, and the A/A interval (A2 vs A) shares no error with the
change. The A/A interval shows how large a difference this run would report
for identical drivers. Benchmarks named as primary get Holm-Bonferroni-adjusted verdicts;
every other row is unadjusted screening. Nothing here gates.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import statistics
import sys
from collections import defaultdict
from pathlib import Path

METRICS = {
    "wall": "Wall (manual time)",
    "cpu": "Process CPU",
}
TIME_TO_SECONDS = {"ns": 1e-9, "us": 1e-6, "ms": 1e-3, "s": 1.0}
Z_POWER_80 = 0.8416212335729143
ALPHA = 0.05
# Recorded in every report so a verdict can be traced to the rule that made it.
# v1 downgraded any significant change whose A/A interval excluded 0. That fires
# at the 5% chance rate (3 of 80 A/A rows across the first 11 runs) and cost a
# true detection in the positive control (Linux 201038), so v2 only warns on it.
# v2.1 computes the A/A control over exactly the rounds the change used.
# v2.3 fixes the enabled arms, so a round missing an arm's legs is skipped
# instead of comparing against a smaller baseline; v2.4 takes them from the whole
# run, as the runners choose them, rather than per scenario.
# v2.2 compares the change with the A/A control in log space, so the result
# does not depend on which baseline copy is labelled A and which A2.
VERDICT_LOGIC = "v2.4"
# key -> (arms, reference arms); each is a paired log ratio of the mean log
# value over the first group's legs to that over the second group's legs.
# Arms absent from a run drop out of a group; a comparison runs only when both
# groups keep an arm.
# The msodbcsql gap estimates (B vs M, baseline vs M and the change beside
# them) all come from rounds where B, the baseline and M are all complete, so
# the two gaps are never measured over different rounds.
# The third element names arms that must also be complete in a round, so the A/A
# control and the per-copy diagnostics use exactly the change's rounds: B, A and
# A2 all complete. A round outside that set would let unrelated data hide a bias,
# or make the vs-A and vs-A2 figures describe different rounds.
BASELINE = ("A", "A2")
COMPARISONS = {
    "ab": (("B",), BASELINE, ()),
    "aa": (("A2",), ("A",), ("B",)),
    "b_a": (("B",), ("A",), ("A2",)),
    "b_a2": (("B",), ("A2",), ("A",)),
}


def _betacf(a: float, b: float, x: float) -> float:
    # Lentz continued fraction for the regularized incomplete beta function.
    tiny = 1e-300
    qab, qap, qam = a + b, a + 1.0, a - 1.0
    c, d = 1.0, 1.0 - qab * x / qap
    d = 1.0 / (d if abs(d) > tiny else tiny)
    h = d
    for m in range(1, 300):
        m2 = 2 * m
        aa = m * (b - m) * x / ((qam + m2) * (a + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > tiny else tiny)
        c = 1.0 + aa / c
        c = c if abs(c) > tiny else tiny
        h *= d * c
        aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > tiny else tiny)
        c = 1.0 + aa / c
        c = c if abs(c) > tiny else tiny
        delta = d * c
        h *= delta
        if abs(delta - 1.0) < 1e-14:
            break
    return h


def _betai(a: float, b: float, x: float) -> float:
    if x <= 0.0:
        return 0.0
    if x >= 1.0:
        return 1.0
    front = math.exp(
        math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
        + a * math.log(x) + b * math.log1p(-x)
    )
    if x < (a + 1.0) / (a + b + 2.0):
        return front * _betacf(a, b, x) / a
    return 1.0 - front * _betacf(b, a, 1.0 - x) / b


def t_cdf(t: float, df: int) -> float:
    tail = 0.5 * _betai(df / 2.0, 0.5, df / (df + t * t))
    return 1.0 - tail if t >= 0 else tail


def t_quantile(p: float, df: int) -> float:
    """Two-sided critical values need p in (0.5, 1); bisection is plenty here."""
    lo, hi = 0.0, 1000.0
    for _ in range(200):
        mid = (lo + hi) / 2.0
        if t_cdf(mid, df) < p:
            lo = mid
        else:
            hi = mid
    return (lo + hi) / 2.0


def pct(log_ratio: float) -> float:
    return (math.exp(log_ratio) - 1.0) * 100.0


def summarize(diffs: list[float]) -> dict | None:
    n = len(diffs)
    if n < 2:
        return None
    mean = statistics.fmean(diffs)
    sd = statistics.stdev(diffs)
    se = sd / math.sqrt(n)
    tcrit = t_quantile(0.975, n - 1)
    lo, hi = mean - tcrit * se, mean + tcrit * se
    if se > 0:
        p_value = 2.0 * (1.0 - t_cdf(abs(mean) / se, n - 1))
    else:
        p_value = 0.0 if mean != 0 else 1.0
    return {
        "rounds": n,
        # Log-space values are symmetric under swapping the two sides; compare
        # these, and use the percentages only for display.
        "mean_log": mean,
        "half_width_log": tcrit * se,
        "mean_pct": pct(mean),
        "ci_low_pct": pct(lo),
        "ci_high_pct": pct(hi),
        "half_width_pct": (pct(hi) - pct(lo)) / 2.0,
        "mde_pct": pct((tcrit + Z_POWER_80) * se) if se > 0 else 0.0,
        "faster_rounds": sum(1 for d in diffs if d < 0),
        "median_pct": pct(statistics.median(diffs)),
        "p": min(1.0, max(0.0, p_value)),
    }


def holm(p_values: list[float]) -> list[float]:
    """Holm-Bonferroni step-down adjusted p-values, in input order."""
    m = len(p_values)
    adjusted = [1.0] * m
    running = 0.0
    for rank, index in enumerate(sorted(range(m), key=lambda i: p_values[i])):
        running = max(running, min(1.0, (m - rank) * p_values[index]))
        adjusted[index] = running
    return adjusted


def verdict(stats: dict | None, min_rounds: int) -> str:
    if stats is None or stats["rounds"] < min_rounds:
        return "insufficient rounds"
    if stats["ci_high_pct"] < 0:
        return "improved"
    if stats["ci_low_pct"] > 0:
        return "regressed"
    return "no detectable change"


def read_leg(path: Path) -> dict[str, dict[str, float]]:
    """Per benchmark, the median of each metric over the leg's repetitions."""
    data = json.loads(path.read_text(encoding="utf-8"))
    samples: dict[str, dict[str, list[float]]] = defaultdict(lambda: defaultdict(list))
    for record in data.get("benchmarks", []):
        if record.get("run_type", "iteration") != "iteration" or record.get("error_occurred"):
            continue
        name = record.get("run_name") or record.get("name")
        unit = TIME_TO_SECONDS.get(record.get("time_unit"))
        if not name or unit is None:
            raise ValueError(f"{path}: benchmark record has no usable name/time_unit")
        wall = float(record["real_time"]) * unit
        if wall > 0:
            samples[name]["wall"].append(wall)
        cpu = record.get("process_cpu")
        if cpu is not None and float(cpu) > 0:
            samples[name]["cpu"].append(float(cpu))
    return {
        name: {metric: statistics.median(values) for metric, values in metrics.items()}
        for name, metrics in samples.items()
    }


def load_manifest(path: Path) -> list[dict[str, str]]:
    with path.open(encoding="utf-8-sig", newline="") as handle:
        rows = list(csv.DictReader(handle, delimiter="\t"))
    required = {"round", "scenario", "arm", "position", "path"}
    if not rows or not required.issubset(rows[0]):
        raise ValueError(f"{path}: manifest needs columns {sorted(required)}")
    return rows


def analyze(rows: list[dict[str, str]], base_dir: Path, min_rounds: int,
            primary: tuple[str, ...] = ()) -> dict:
    # values[(scenario, round)][arm][benchmark][metric] -> list of leg values
    values: dict = defaultdict(lambda: defaultdict(lambda: defaultdict(lambda: defaultdict(list))))
    legs_per_arm: dict = defaultdict(lambda: defaultdict(int))
    # ab.sh/ab.ps1 choose the arms for the whole run, so a round or scenario
    # missing an arm's legs counts zero legs and is skipped, rather than switching
    # its comparisons to a smaller baseline.
    enabled: set[str] = set()
    # measured[scenario][benchmark] -> metrics seen in any leg of the scenario, so a
    # round where one vanished from every leg is still counted as skipped.
    measured: dict = defaultdict(lambda: defaultdict(set))
    scenario_of: dict[str, str] = {}
    scenario_order: list[str] = []
    for row in rows:
        leg_path = Path(row["path"])
        if not leg_path.is_absolute():
            leg_path = base_dir / leg_path
        scenario = row["scenario"]
        if scenario not in scenario_order:
            scenario_order.append(scenario)
        legs_per_arm[(scenario, int(row["round"]))][row["arm"]] += 1
        enabled.add(row["arm"])
        for name, metrics in read_leg(leg_path).items():
            scenario_of.setdefault(name, scenario)
            for metric, value in metrics.items():
                measured[scenario][name].add(metric)
                values[(scenario, int(row["round"]))][row["arm"]][name][metric].append(value)

    def arm_log(arms: dict, expected: dict, group: tuple[str, ...], name: str,
                metric: str) -> float | None:
        # Drift cancels only when every mirrored leg of every arm contributes; a
        # value from one leg alone would carry that leg's position in the round.
        legs = []
        for arm in group:
            values = arms.get(arm, {}).get(name, {}).get(metric, [])
            if expected.get(arm, 0) < 2 or len(values) != expected[arm]:
                return None
            legs += values
        return statistics.fmean(math.log(v) for v in legs)

    diffs: dict = defaultdict(lambda: defaultdict(lambda: defaultdict(list)))
    incomplete: dict = defaultdict(lambda: defaultdict(lambda: defaultdict(int)))
    for key_round, expected in sorted(legs_per_arm.items(), key=lambda item: item[0][1]):
        arms = values.get(key_round, {})
        for name, metrics in measured[key_round[0]].items():
            for metric in (m for m in METRICS if m in metrics):
                for key, groups in COMPARISONS.items():
                    group, ref, also = (tuple(a for a in g if a in enabled) for g in groups)
                    if not group or not ref:
                        continue
                    value = arm_log(arms, expected, group, name, metric)
                    base = arm_log(arms, expected, ref, name, metric)
                    present = all(arm_log(arms, expected, (x,), name, metric) is not None
                                  for x in also)
                    if value is not None and base is not None and present:
                        diffs[name][metric][key].append(value - base)
                    else:
                        incomplete[name][metric][key] += 1
                if "M" not in enabled:
                    continue
                pool = tuple(a for a in BASELINE if a in enabled)
                logs = [arm_log(arms, expected, g, name, metric) for g in (("B",), pool, ("M",))]
                if None not in logs:
                    b, a, m = logs
                    diffs[name][metric]["bm"].append(b - m)
                    diffs[name][metric]["am"].append(a - m)
                    diffs[name][metric]["gap_ab"].append(b - a)
                else:
                    incomplete[name][metric]["gap"] += 1

    benchmarks = []
    seen = set(diffs) | set(incomplete)
    for name in sorted(seen, key=lambda n: (scenario_order.index(scenario_of[n]), n)):
        entry = {"name": name, "scenario": scenario_of[name],
                 "primary": is_primary(name, primary), "metrics": {}}
        for metric in METRICS:
            ab_diffs = diffs[name][metric]["ab"]
            ab = summarize(ab_diffs)
            aa = summarize(diffs[name][metric]["aa"])
            entry["metrics"][metric] = {
                "rounds": len(ab_diffs),
                "faster_rounds": sum(1 for d in ab_diffs if d < 0),
                "incomplete_rounds": incomplete[name][metric]["ab"],
                "ab": ab,
                "aa": aa,
                "b_a": summarize(diffs[name][metric]["b_a"]),
                "b_a2": summarize(diffs[name][metric]["b_a2"]),
                "aa_warning": False,
                "bm": summarize(diffs[name][metric]["bm"]),
                "am": summarize(diffs[name][metric]["am"]),
                "gap_ab": summarize(diffs[name][metric]["gap_ab"]),
                "gap_rounds": len(diffs[name][metric]["bm"]),
                "skipped": {label: incomplete[name][metric][key]
                            for key, label in (("ab", "change"), ("aa", "A/A"),
                                               ("gap", "msodbcsql gap"))
                            if incomplete[name][metric][key]},
                "verdict": verdict(ab, min_rounds),
                "aa_biased": bool(aa and (aa["ci_high_pct"] < 0 or aa["ci_low_pct"] > 0)),
                "round_log_diffs": ab_diffs,
            }
        benchmarks.append(entry)
    apply_holm(benchmarks, min_rounds)
    apply_aa_guard(benchmarks)
    rounds = sorted({int(row["round"]) for row in rows})
    unmatched = [term for term in primary
                 if not any(term in display_name(b["name"]) for b in benchmarks)]
    return {"verdict_logic": VERDICT_LOGIC,
            "rounds_completed": len(rounds), "scenarios": scenario_order,
            "primary_terms": list(primary), "unmatched_primary_terms": unmatched,
            "benchmarks": benchmarks}


def is_primary(name: str, primary: tuple[str, ...]) -> bool:
    return any(term in display_name(name) for term in primary)


def apply_holm(benchmarks: list[dict], min_rounds: int) -> None:
    """One family: every primary benchmark x metric that was measured at all.

    A primary test without enough rounds stays in the family with p = 1, so a
    short run cannot shrink the correction.
    """
    family = [m for b in benchmarks if b["primary"] for m in b["metrics"].values()
              if m["rounds"] or m["incomplete_rounds"]]
    raw = [m["ab"]["p"] if m["ab"] and m["rounds"] >= min_rounds else 1.0 for m in family]
    for m, adjusted in zip(family, holm(raw)):
        m["p_holm"] = adjusted
        if m["verdict"] == "insufficient rounds":
            continue
        if adjusted < ALPHA:
            m["verdict"] = "improved" if m["ab"]["mean_pct"] < 0 else "regressed"
        else:
            m["verdict"] = "no detectable change"


def apply_aa_guard(benchmarks: list[dict]) -> None:
    """Verdict logic v2: the A/A control downgrades a significant change only
    when identical drivers differed by as much as the change did.

    - The A/A mean is at least the change in magnitude: "A/A larger than change".
    - The change is inside the A/A half-width: "below A/A noise".
    - An A/A interval that excludes 0 alone is a warning, shown with the change
      against each baseline copy, since it happens at the 5% chance rate.
    """
    for bench in benchmarks:
        for m in bench["metrics"].values():
            if m["verdict"] not in ("improved", "regressed") or m["aa"] is None:
                continue
            change = abs(m["ab"]["mean_log"])
            if abs(m["aa"]["mean_log"]) >= change:
                m["verdict"] = f"unreliable ({m['verdict']}, A/A larger than change)"
            elif change < m["aa"]["half_width_log"]:
                m["verdict"] = f"below A/A noise ({m['verdict']})"
            else:
                m["aa_warning"] = m["aa_biased"]


def fmt_ci(stats: dict | None) -> str:
    if stats is None:
        return "n/a"
    return (f"{stats['mean_pct']:+.2f}% [{stats['ci_low_pct']:+.2f}, "
            f"{stats['ci_high_pct']:+.2f}]")


def fmt_hw(stats: dict | None) -> str:
    return "n/a" if stats is None else f"+/-{stats['half_width_pct']:.2f}%"


def display_name(name: str) -> str:
    for suffix in ("/manual_time", "/iterations:1"):
        if name.endswith(suffix):
            name = name[: -len(suffix)]
    return name


def fmt_p(value: float | None) -> str:
    return "n/a" if value is None else f"{value:.3f}"


def row_cells(m: dict) -> list[str]:
    ab = m["ab"]
    flag = " (A/A biased)" if m["aa_biased"] else ""
    return [fmt_ci(ab), f"{fmt_hw(m['aa'])}{flag}",
            "n/a" if ab is None else f"{ab['mde_pct']:.2f}%",
            f"{m['faster_rounds']}/{m['rounds']}"]


def reported(m: dict) -> bool:
    return bool(m["rounds"] or m["incomplete_rounds"])


METRIC_LABEL = {"wall": "wall time", "cpu": "process CPU"}
SETTINGS = (
    ("platform", "Platform"),
    ("candidate_commit", "Candidate: mssql-odbc from your branch"),
    ("baseline_commit", "Baseline mssql-odbc commit"),
    ("baseline_source", "Baseline chosen as"),
    ("msodbcsql", "Microsoft ODBC (msodbcsql)"),
    ("scenarios", "Scenarios run"),
    ("filter", "Benchmark filter: only benchmarks whose name contains one of these ran"),
    ("primary", "Primary benchmarks: the ones this run gives a verdict on"),
    ("repetitions_per_leg", "Repetitions per leg"),
    ("aa_control", "A/A noise check (baseline run twice)"),
    ("round_order", "Round order"),
    ("process_cpu_unit", "Process CPU unit"),
    ("measurement_minutes", "Measurement minutes"),
)
VERDICT_BADGE = {
    "improved": "🟩 faster",
    "regressed": "🟥 slower",
    "no detectable change": "✅ no measurable change",
    "insufficient rounds": "⏳ too few rounds",
}


def bar(pct: float, per_square: float, cap: int) -> str:
    squares = min(cap, max(1, int(abs(pct) / per_square + 0.5)))
    return ("🟥" if pct > 0 else "🟩") * squares


def badge(verdict: str) -> str:
    return VERDICT_BADGE.get(verdict, f"⚠️ {verdict}")


def excludes_zero(stats: dict | None) -> bool:
    return bool(stats) and (stats["ci_high_pct"] < 0 or stats["ci_low_pct"] > 0)


def fmt_pm(stats: dict | None) -> str:
    if stats is None:
        return "n/a"
    half = (stats["ci_high_pct"] - stats["ci_low_pct"]) / 2.0
    return f"{stats['mean_pct']:+.1f}% ±{half:.1f}"


def headline(result: dict) -> list[str]:
    rows = [(b, metric, m) for b in result["benchmarks"] if b["primary"]
            for metric, m in b["metrics"].items() if reported(m)]
    unmatched = result.get("unmatched_primary_terms") or []
    warning = ([f"> ⚠️ **Primary terms matched no benchmark:** "
                + ", ".join(f"`{t}`" for t in unmatched)
                + ". Those benchmarks have no verdict in this run.", ""] if unmatched else [])
    if not rows:
        moved = sum(1 for b in result["benchmarks"] for m in b["metrics"].values()
                    if m["verdict"] in ("improved", "regressed"))
        why = ("No `primary` term matched a benchmark" if unmatched
               else "No `primary` benchmark was named")
        return warning + [f"**Verdict: ℹ️ none.** {why}, so every change row below is "
                          f"screening only ({moved} moved beyond its noise, which at 5% "
                          "per row can happen by chance)."]
    hits = [(b, metric, m) for b, metric, m in rows if m["verdict"] != "no detectable change"]
    if not hits:
        mdes = [m["ab"]["mde_pct"] for _, _, m in rows if m["ab"]]
        floor = (f" Approximate per-row sensitivity: about {min(mdes):.1f}–{max(mdes):.1f}% "
                 "(80% power at an unadjusted 5% level; the Holm correction and A/A "
                 "checks make primary verdicts less sensitive than this).") if mdes else ""
        return warning + [f"**Verdict: ✅ no primary benchmark changed measurably.**{floor}"]
    lines = warning + ["**Verdict:**", ""]
    for bench, metric, m in hits:
        mark = " ⚠️ (the two baseline copies differed; see the note under the change table)" \
            if m["aa_warning"] else ""
        lines.append(f"- {badge(m['verdict'])}: `{display_name(bench['name'])}` "
                     f"{METRIC_LABEL[metric]} {fmt_pm(m['ab'])}{mark}")
    return lines


def baseline_label(context: dict[str, str]) -> str:
    source = context.get("baseline_source", "")
    if source.startswith("pinned"):
        return "the pinned baseline"
    if source == "explicit":
        return f"baseline {context.get('baseline_commit', '')[:8]}"
    return "main"


def render_front(result: dict, context: dict[str, str]) -> list[str]:
    base = baseline_label(context)
    has_gap = any(m["bm"] for b in result["benchmarks"] for m in b["metrics"].values())
    title = f"# ODBC perf A/B: your change vs {base}"
    lines = [title + (", and the gap to msodbcsql" if has_gap else ""), ""]
    lines += headline(result) + [""]
    facts = [context.get("platform", "").capitalize(),
             f"{result['rounds_completed']} rounds",
             f"msodbcsql {context['msodbcsql']}" if "msodbcsql" in context else "",
             f"verdict logic {result.get('verdict_logic', VERDICT_LOGIC)}"]
    lines += [" · ".join(f for f in facts if f), ""]
    ran = [f"mssql-odbc from {base} (baseline)", "mssql-odbc from your branch (candidate)"]
    if context.get("msodbcsql_arm", "1" if has_gap else "0") != "0":
        ran.append("Microsoft ODBC")
    lines += [f"Each round ran {', '.join(ran[:-1])} and {ran[-1]} back to back, in a "
              "mirrored random order. "
              "**±** is the 95% interval. **Noise** is how far two identical baseline runs "
              "drifted apart in this run: trust a change only when it is bigger.", ""]

    for metric in METRICS:
        gap = [b for b in result["benchmarks"] if b["metrics"][metric]["bm"]]
        if not gap:
            continue
        lines += [f"### Gap to msodbcsql: {METRIC_LABEL[metric]}", "",
                  "_How much longer mssql-odbc takes than Microsoft ODBC. 🟥 slower · 🟩 "
                  "faster · 1 square = 5 percentage points, capped at 20._", "",
                  f"| Benchmark | Baseline ({base}) | Candidate (yours) | Candidate gap |",
                  "|---|--:|--:|:--|"]
        for bench in gap:
            m = bench["metrics"][metric]
            before = "n/a" if m["am"] is None else f"{m['am']['mean_pct']:+.1f}%"
            after = m["bm"]["mean_pct"]
            lines.append(f"| `{display_name(bench['name'])}` | {before} | "
                         f"{after:+.1f}% ({1 + after / 100:.2f}×) | "
                         f"{bar(after, 5.0, 20)} |")
        lines.append("")

    lines += [f"### Your change vs {base}", "",
              "_🟩 faster · 🟥 slower · 1 square = 0.5 percentage points, capped at 10 · "
              "bars only where the interval excludes 0 · ◆ primary._", "",
              "| Benchmark | Metric | faster ◄ | Change | ► slower | Noise | Verdict |",
              "|---|---|--:|:--:|:--|--:|---|"]
    for bench in result["benchmarks"]:
        for metric, m in bench["metrics"].items():
            if not reported(m):
                continue
            ab = m["ab"]
            drawn = bar(ab["mean_pct"], 0.5, 10) if excludes_zero(ab) else ""
            left, right = (drawn, "") if ab and ab["mean_pct"] < 0 else ("", drawn)
            noise = "n/a" if m["aa"] is None else f"±{m['aa']['half_width_pct']:.1f}%"
            mark = "◆ " if bench["primary"] else ""
            verdict = badge(m["verdict"]) if bench["primary"] or m["verdict"] not in (
                "improved", "regressed") else f"{badge(m['verdict'])} (screening)"
            if m["aa_warning"]:
                verdict += " ⚠️"
            lines.append(f"| {mark}`{display_name(bench['name'])}` | {METRIC_LABEL[metric]} | "
                         f"{left} | {fmt_pm(ab)} | {right} | {noise} | {verdict} |")
    lines.append("")
    for bench in result["benchmarks"]:
        for metric, m in bench["metrics"].items():
            if m["aa_warning"]:
                lines.append(
                    f"⚠️ `{display_name(bench['name'])}` {METRIC_LABEL[metric]}: the two "
                    f"baseline copies differed (A2 vs A {fmt_pm(m['aa'])}). Change against "
                    f"each copy: vs A {fmt_pm(m['b_a'])}, vs A2 {fmt_pm(m['b_a2'])}.<br>")
    lines += ["", "<br>", ""]
    return lines


def render_gap(result: dict) -> list[str]:
    rows = [(b, metric, m) for b in result["benchmarks"]
            for metric, m in b["metrics"].items() if m["bm"] or m["am"]]
    if not rows:
        return []
    lines = ["### Gap to msodbcsql (95% intervals)", "",
             "Each cell is mssql-odbc relative to Microsoft ODBC, with a 95% interval;",
             "positive means slower than msodbcsql. All three columns of a row come from",
             "the same rounds (those where the baseline, the candidate and msodbcsql were",
             "all complete), so the change here can differ slightly from the verdict",
             "tables, which use every round complete for the baseline and candidate.", "",
             "| Benchmark | Metric | Rounds | Baseline vs msodbcsql | Candidate vs msodbcsql "
             "| Change |",
             "|---|---|---|---|---|---|"]
    for bench, metric, m in rows:
        lines.append("| " + " | ".join([display_name(bench["name"]), metric,
                                       str(m["gap_rounds"]), fmt_ci(m["am"]), fmt_ci(m["bm"]),
                                       fmt_ci(m["gap_ab"])]) + " |")
    lines.append("")
    return lines


def render_summary(result: dict, context: dict[str, str]) -> str:
    lines = render_front(result, context)
    lines += ["## Details", ""]
    lines += [
        "Delta is candidate vs baseline (A and A2 legs pooled): the mean of per-round",
        "paired log ratios, with a 95% Student-t interval over rounds; negative is",
        "faster. The A/A column is the half-width the same protocol produced for",
        "baseline (A2) vs baseline (A); an effect smaller than it is not credible even",
        "when its own interval excludes 0. MDE is the effect detectable with 80% power",
        "at this run's noise.",
        "",
    ]
    unmatched = result.get("unmatched_primary_terms") or []
    if unmatched:
        lines += ["> **Primary terms matched no benchmark:** "
                  + ", ".join(f"`{t}`" for t in unmatched) + ".", ""]
    biased = [f"{display_name(b['name'])} ({metric})" for b in result["benchmarks"]
              for metric, m in b["metrics"].items() if m["aa_biased"]]
    if biased:
        lines += ["> **A/A interval excludes 0** for: " + ", ".join(biased)
                  + ". Verdict logic v2 downgrades such a row only when the A/A difference "
                  "is at least as large as the change; otherwise it is a warning.", ""]
    short = [f"{display_name(b['name'])} {metric} ("
             + ", ".join(f"{label}: {n}" for label, n in m["skipped"].items()) + ")"
             for b in result["benchmarks"] for metric, m in b["metrics"].items()
             if m["skipped"]]
    if short:
        lines += ["> Rounds skipped because a mirrored leg lacked the value, per comparison: "
                  + "; ".join(short) + ".", ""]
    lines += render_gap(result)

    primary = [(b, metric, m) for b in result["benchmarks"] if b["primary"]
               for metric, m in b["metrics"].items() if reported(m)]
    if primary:
        lines += [f"### Primary ({len(primary)} tests, Holm-Bonferroni at {ALPHA:.0%})", "",
                  "The verdict uses the Holm-adjusted p; the interval is unadjusted.", "",
                  "| Benchmark | Metric | Delta [95% CI] | A/A | MDE | Faster rounds | p | "
                  "p (Holm) | Verdict |",
                  "|---|---|---|---|---|---|---|---|---|"]
        for bench, metric, m in primary:
            v = m["verdict"]
            v = f"**{v}**" if v in ("improved", "regressed") else v
            cells = [display_name(bench["name"]), metric, *row_cells(m),
                     fmt_p(m["ab"]["p"] if m["ab"] else None), fmt_p(m.get("p_holm")), v]
            lines.append("| " + " | ".join(cells) + " |")
        lines.append("")

    screening = [b for b in result["benchmarks"] if not b["primary"]]
    tested = sum(1 for b in screening for m in b["metrics"].values() if m["ab"])
    if screening:
        lines += ["Screening rows are unadjusted: **improved** / **regressed** means the",
                  f"interval excludes 0. With {tested} screening tests at 95%, about "
                  f"{tested * ALPHA:.1f} are expected to do so by chance alone.", ""]
    for metric, title in METRICS.items():
        rows = [b for b in screening if reported(b["metrics"][metric])]
        if not rows:
            continue
        lines += [f"### Screening: {title}", "",
                  "| Benchmark | Delta [95% CI] | A/A | MDE | Faster rounds | Verdict |",
                  "|---|---|---|---|---|---|"]
        for bench in rows:
            m = bench["metrics"][metric]
            cells = [display_name(bench["name"]), *row_cells(m), m["verdict"]]
            lines.append("| " + " | ".join(cells) + " |")
        lines.append("")
    lines += ["## Run settings", ""]
    for key, label in SETTINGS:
        if key in context:
            lines.append(f"- **{label}:** `{context[key]}`")
    lines.append(f"- **Rounds completed:** `{result['rounds_completed']}`")
    lines.append(f"- **Verdict logic:** `{result.get('verdict_logic', VERDICT_LOGIC)}`")
    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--context", type=Path,
                        help="key=value file copied into the report header")
    parser.add_argument("--min-rounds", type=int, default=4)
    parser.add_argument("--primary", default="",
                        help="'+'-separated benchmark-name substrings tested with Holm")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    rows = load_manifest(args.manifest)
    primary = tuple(t for t in args.primary.split("+") if t and t != "none")
    result = analyze(rows, args.manifest.parent, args.min_rounds, primary)
    if not result["benchmarks"]:
        print("ERROR: no paired benchmark results in the manifest", file=sys.stderr)
        return 1
    context: dict[str, str] = {}
    if args.context and args.context.exists():
        for line in args.context.read_text(encoding="utf-8-sig").splitlines():
            key, sep, value = line.partition("=")
            if sep:
                context[key.strip()] = value.strip()
    result["context"] = context
    args.output_dir.mkdir(parents=True, exist_ok=True)
    (args.output_dir / "ab-results.json").write_text(
        json.dumps(result, indent=2) + "\n", encoding="utf-8")
    (args.output_dir / "summary.md").write_text(
        render_summary(result, context) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
