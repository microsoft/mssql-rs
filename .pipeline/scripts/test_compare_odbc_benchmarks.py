# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Synthetic tests for the ODBC benchmark comparator's policy and reporting.

The comparator decides whether a perf run passes, so the parts worth testing are
the ones that can be wrong without anything crashing: a benchmark silently
dropped from one leg, a confirmed regression that fails to gate, an unconfirmed
one that gates anyway, and a report that omits a whole workload family.

No SQL Server, ODBC driver or C++ build is required. The official-tool check
requires the source and Python packages documented in mssql-odbc-bench/README.md.

Run with ``python -m unittest discover .pipeline/scripts``.
"""

from __future__ import annotations

from decimal import Decimal
import hashlib
import json
import importlib.util
import shutil
import statistics
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from prepare_odbc_comparator import check_checkout, comparator_path, pinned_revision


REPO_ROOT = Path(__file__).resolve().parents[2]
COMPARATOR = REPO_ROOT / ".pipeline" / "scripts" / "compare-odbc-benchmarks.py"

# Stable fetch workloads used by the legacy comparator fixtures.
BENCHMARKS = (
    "fetch/narrow_2m_c15_fixed/bound_rowset_1000",
    "fetch/wide_40k_c600_fixed/bound_rowset_1000",
    "fetch/rowset_100k_c15_fixed/bound_rowset_1",
    "fetch/rowset_100k_c15_fixed/bound_rowset_64",
    "fetch/rowset_100k_c15_fixed/bound_rowset_1000",
    "fetch/rowset_100k_c15_fixed/bind_cycle_rowset_64",
    "fetch/rowset_200k_c15_fixed/bind_cycle_rowset_1",
    "fetch/varwidth_100k_c7_nullable/bound_rowset_1000",
    "fetch/varwidth_100k_c7_nullable/bound_rowset_64",
    "getdata/rowwise_200k_c15_fixed/inline_values",
    "getdata/rowwise_10k_c3_lob_max/chunked_8192",
    "getdata/rowwise_200k_c16_mixed_lob/whole_result_rowwise",
    "getdata/rowwise_20k_c4_variant/probe_colattribute",
)

GETDATA_BENCHMARKS = tuple(
    name for name in BENCHMARKS if name.startswith("getdata/")
)

NAME_SUFFIX = "/iterations:1/manual_time"
REPETITIONS = 5
OVERLAP = "mars/overlap_2x32768_int/interleaved_fetch"
NATIVE_CATALOG = {
    "narrow": BENCHMARKS[:1], "wide": BENCHMARKS[1:2], "rowset": BENCHMARKS[2:7],
    "varwidth": BENCHMARKS[7:9], "getdata": BENCHMARKS[9:],
    "write": ["write/insert_2000_c3/executemany"],
    "pywrite": ["write/insert_1000_rows_c3_33kb/prepare_bind_execute",
                "write/insert_1000_rows_c10_128kb/prepare_bind_execute"],
    "latency": ["latency/exec_direct_select1", "latency/exec_direct_16k_text"],
    "params": ["param/bind_1_int_4b/execute_fetchone", "param/bind_100_int_400b/execute_fetchone",
               "param/bind_1000_int_4kb/execute_fetchone", "param/bind_100_nvarchar20_4kb/execute_fetchone",
               "param/bind_10_mixed_types_100b/execute_fetchone"],
    "lobwrite": ["write/stream_varbinary_1mb/insert_putdata", "write/stream_nvarchar_1mb/insert_putdata"],
    "cursorfetch": ["fetch/mixed_1k_rows_c4_63kb/fetchmany_100"],
    "orm": ["orm/select1_4b/sqlalchemy_checkout_rollback", "orm/get_by_pk_1_row_c2_8b/django_get"],
    "connect": ["connect/sql_login_tls/connect_close"],
}
SHIPPED_ALLOWANCES = REPO_ROOT / "mssql-odbc-bench" / "perf-lab" / "mars-gate-allowances.json"
RUNNER = REPO_ROOT / "mssql-odbc-bench" / "perf-lab" / "run-mars-pairs.py"
RULE = {"name": "sequential-t90-median-cap", "step": 4, "max_pairs": 12}
# ON milliseconds against OFF's 100: pair ratios 1.03, 1.07, 1.04, 1.06, whose
# geometric mean is 4.99%, so their bounds straddle a 5% margin at 4, 8 and 12 pairs.
STRADDLE = [103, 107, 104, 106]
CLEAR_PASS = [99, 100, 101, 100]


def load_module(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def allowances_sha256(document):
    """What the runner records of its allowances: canonical JSON, so formatting
    and line endings are not a change."""
    canonical = json.dumps(document, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def run_name(benchmark_id):
    """Google Benchmark's manual-timing run name, which is the comparison key."""
    return benchmark_id + NAME_SUFFIX


def make_document(benchmark_ids, milliseconds, rows=1000):
    """Build a Google Benchmark document with the shape both harnesses emit.

    ``milliseconds`` maps a benchmark id to its per-repetition time, or to a list
    of one time per repetition; a scalar applies to every id. Aggregates are
    included because a real run has them and the comparator prefers them.
    """
    benchmarks = []
    for family_index, benchmark_id in enumerate(benchmark_ids):
        name = run_name(benchmark_id)
        value = (
            milliseconds[benchmark_id]
            if isinstance(milliseconds, dict)
            else milliseconds
        )
        values = list(value) if isinstance(value, (list, tuple)) else [value] * REPETITIONS
        for repetition_index, sample in enumerate(values):
            benchmarks.append(
                {
                    "name": name,
                    "family_index": family_index,
                    "per_family_instance_index": 0,
                    "run_name": name,
                    "run_type": "iteration",
                    "repetitions": REPETITIONS,
                    "repetition_index": repetition_index,
                    "threads": 1,
                    "iterations": 1,
                    "real_time": sample,
                    "cpu_time": sample,
                    "time_unit": "ms",
                    "rows": float(rows),
                    "cells": float(rows * 15),
                    "logical_bytes": float(rows * 100),
                    "rows_per_second": rows / (sample / 1000.0),
                    "cells_per_second": rows * 15 / (sample / 1000.0),
                    "logical_bytes_per_second": rows * 100 / (sample / 1000.0),
                }
            )
        benchmarks.append(
            {
                "name": f"{name}_median",
                "family_index": family_index,
                "per_family_instance_index": 0,
                "run_name": name,
                "run_type": "aggregate",
                "repetitions": REPETITIONS,
                "threads": 1,
                "aggregate_name": "median",
                "aggregate_unit": "time",
                "iterations": REPETITIONS,
                "real_time": statistics.median(values),
                "cpu_time": statistics.median(values),
                "time_unit": "ms",
            }
        )
    return {"context": {"host_name": "synthetic"}, "benchmarks": benchmarks}


class ComparatorTestCase(unittest.TestCase):
    """Shared plumbing: write synthetic legs and invoke the comparator."""

    def setUp(self):
        self.assertTrue(COMPARATOR.is_file(), f"comparator not found at {COMPARATOR}")
        self._temp = tempfile.TemporaryDirectory()
        self.root = Path(self._temp.name)
        self.addCleanup(self._temp.cleanup)

    def write(self, name, document):
        path = self.root / name
        path.write_text(json.dumps(document), encoding="utf-8")
        return path

    def compare(self, arguments, output_dir=None):
        """Run the comparator and return (exit code, stdout+stderr, output dir)."""
        output_dir = output_dir or (self.root / "out")
        completed = subprocess.run(
            [sys.executable, str(COMPARATOR), *arguments, "--output-dir", str(output_dir)],
            capture_output=True,
            text=True,
            check=False,
        )
        return completed.returncode, completed.stdout + completed.stderr, output_dir

    def three_way(self, baseline_ms, candidate_ms, reference_ms, ids=BENCHMARKS):
        """Write one full three-driver pass and return its comparator arguments."""
        baseline = self.write("baseline.json", make_document(ids, baseline_ms))
        candidate = self.write("candidate.json", make_document(ids, candidate_ms))
        reference = self.write("reference.json", make_document(ids, reference_ms))
        return [
            "--baseline",
            str(baseline),
            "--candidate",
            str(candidate),
            "--reference",
            str(reference),
            "--reference-label",
            "Microsoft ODBC 18.6.2.1",
            "--reference-version",
            "18.6.2.1",
            "--baseline-commit",
            "0" * 40,
            "--repetitions",
            str(REPETITIONS),
        ]


class ThreeWayReportTests(ComparatorTestCase):
    """The whole workload catalog must reach the report and the gate."""

    def test_clean_run_passes_and_reports_every_benchmark(self):
        code, _, out = self.compare(self.three_way(100.0, 100.0, 40.0))
        self.assertEqual(code, 0)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        for benchmark_id in BENCHMARKS:
            self.assertIn(f"`{run_name(benchmark_id)}`", summary)
        report = json.loads((out / "comparison.json").read_text(encoding="utf-8"))
        self.assertEqual(len(report["benchmarks"]), len(BENCHMARKS))

    def test_getdata_rows_carry_throughput_and_the_reference_column(self):
        code, _, out = self.compare(self.three_way(100.0, 100.0, 40.0))
        self.assertEqual(code, 0)
        report = json.loads((out / "comparison.json").read_text(encoding="utf-8"))
        getdata_rows = [
            row
            for row in report["benchmarks"]
            if row["name"].startswith("getdata/")
        ]
        self.assertEqual(len(getdata_rows), len(GETDATA_BENCHMARKS))
        for row in getdata_rows:
            self.assertGreater(row["rows_per_second"], 0)
            self.assertGreater(row["cells_per_second"], 0)
            self.assertIn("candidate_vs_reference_ratio", row)
            self.assertAlmostEqual(row["candidate_vs_reference_ratio"], 2.5, places=6)

    def test_microsoft_gap_is_reported_but_never_gates(self):
        # Candidate is 5x the Microsoft reference and identical to the baseline:
        # informational, so the run still passes.
        code, _, out = self.compare(self.three_way(100.0, 100.0, 20.0))
        self.assertEqual(code, 0)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("Informational means it does not fail this regression run", summary)
        self.assertIn("✅", summary)


class GateAndConfirmationTests(ComparatorTestCase):
    """The gate is the whole point: it has to fire on a confirmed regression and
    stay quiet on one that did not reproduce."""

    def regressed_candidate(self, benchmark_id, ratio=1.30):
        candidate = {name: 100.0 for name in BENCHMARKS}
        candidate[benchmark_id] = 100.0 * ratio
        return candidate

    def test_initial_regression_without_confirmation_data_is_rejected(self):
        target = BENCHMARKS[0]
        arguments = self.three_way(100.0, self.regressed_candidate(target), 40.0)
        code, output, _ = self.compare(arguments + ["--confirm-runs", "4"])
        self.assertEqual(code, 1)
        self.assertIn("confirmation results are missing", output)

    def test_confirmed_regression_fails_the_run(self):
        target = BENCHMARKS[2]
        arguments = self.three_way(100.0, self.regressed_candidate(target), 40.0)
        code, _, out = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirm-quorum",
                "3",
                "--confirmation",
                run_name(target),
                "4",
                "4",
                "1.28",
            ]
        )
        self.assertEqual(code, 2)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("❌", summary)
        self.assertIn("confirmed regression", summary)

    def test_unconfirmed_regression_clears_the_gate(self):
        target = BENCHMARKS[2]
        arguments = self.three_way(100.0, self.regressed_candidate(target), 40.0)
        code, _, out = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirm-quorum",
                "3",
                "--confirmation",
                run_name(target),
                "1",
                "1",
                "1.01",
            ]
        )
        self.assertEqual(code, 0)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("✅", summary)
        self.assertIn("not confirmed", summary)

    def test_a_getdata_regression_gates_exactly_like_a_bound_fetch_one(self):
        target = GETDATA_BENCHMARKS[0]
        arguments = self.three_way(100.0, self.regressed_candidate(target), 40.0)
        code, _, out = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirm-quorum",
                "3",
                "--confirmation",
                run_name(target),
                "3",
                "3",
                "1.27",
            ]
        )
        self.assertEqual(code, 2)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn(f"`{run_name(target)}`", summary)
        self.assertIn("confirmed regression", summary)

    def test_apparent_improvement_that_reverses_still_fails(self):
        # Flagged as an improvement by the initial pass, then regressed in three
        # of four confirmation rounds. Regression hits are counted independently
        # of the initial direction precisely so this cannot slip through.
        target = BENCHMARKS[4]
        candidate = {name: 100.0 for name in BENCHMARKS}
        candidate[target] = 50.0
        arguments = self.three_way(100.0, candidate, 40.0)
        code, _, out = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirm-quorum",
                "3",
                "--confirmation",
                run_name(target),
                "0",
                "3",
                "1.20",
            ]
        )
        self.assertEqual(code, 2)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("confirmed regression", summary)

    def test_gate_can_be_disabled_without_changing_the_report(self):
        target = BENCHMARKS[2]
        arguments = self.three_way(100.0, self.regressed_candidate(target), 40.0)
        confirmation = [
            "--confirm-runs",
            "4",
            "--confirm-quorum",
            "3",
            "--confirmation",
            run_name(target),
            "4",
            "4",
            "1.28",
        ]
        code, _, out = self.compare(
            arguments + confirmation + ["--no-fail-on-regression"],
            output_dir=self.root / "ungated",
        )
        self.assertEqual(code, 0)
        self.assertIn("❌", (out / "summary.md").read_text(encoding="utf-8"))


class PlanTests(ComparatorTestCase):
    """The plan is what the runner re-measures, so an id missing from it is a
    benchmark that silently skips confirmation."""

    def test_plan_lists_regressions_and_caps_improvements(self):
        candidate = {name: 100.0 for name in BENCHMARKS}
        candidate[BENCHMARKS[0]] = 130.0
        for benchmark_id in BENCHMARKS[8:13]:
            candidate[benchmark_id] = 50.0
        arguments = self.three_way(100.0, candidate, 40.0)
        plan_path = self.root / "plan.txt"
        code, _, _ = self.compare(
            arguments
            + ["--plan-out", str(plan_path), "--no-summary", "--no-fail-on-regression"]
        )
        self.assertEqual(code, 0)
        entries = [
            line.split("\t")
            for line in plan_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        kinds = [entry[0] for entry in entries]
        names = [entry[1] for entry in entries]
        self.assertEqual(kinds.count("regression"), 1)
        # Five apparent improvements, capped at the default three.
        self.assertEqual(kinds.count("improvement"), 3)
        self.assertIn(run_name(BENCHMARKS[0]), names)

    def test_ratios_output_covers_every_benchmark(self):
        arguments = self.three_way(100.0, 100.0, 40.0)
        ratios_path = self.root / "ratios.txt"
        code, _, _ = self.compare(
            arguments
            + ["--ratios-out", str(ratios_path), "--no-summary"]
        )
        self.assertEqual(code, 0)
        names = [
            line.split("\t")[0]
            for line in ratios_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(sorted(names), sorted(run_name(x) for x in BENCHMARKS))


class MismatchTests(ComparatorTestCase):
    """A partial comparison can hide a regression, so it must be refused."""

    def test_candidate_missing_a_benchmark_is_rejected(self):
        baseline = self.write("baseline.json", make_document(BENCHMARKS, 100.0))
        candidate = self.write(
            "candidate.json", make_document(BENCHMARKS[:-1], 100.0)
        )
        code, output, _ = self.compare(
            ["--baseline", str(baseline), "--candidate", str(candidate)]
        )
        self.assertEqual(code, 1)
        self.assertIn("benchmark sets differ", output)

    def test_reference_missing_a_whole_family_is_rejected(self):
        baseline = self.write("baseline.json", make_document(BENCHMARKS, 100.0))
        candidate = self.write("candidate.json", make_document(BENCHMARKS, 100.0))
        reference = self.write(
            "reference.json",
            make_document(
                tuple(n for n in BENCHMARKS if not n.startswith("getdata/")), 40.0
            ),
        )
        code, output, _ = self.compare(
            [
                "--baseline",
                str(baseline),
                "--candidate",
                str(candidate),
                "--reference",
                str(reference),
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("benchmark sets differ", output)

    def test_confirmation_for_an_unknown_benchmark_is_rejected(self):
        arguments = self.three_way(100.0, 100.0, 40.0)
        code, output, _ = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirmation",
                "fetch/does_not_exist/bound_rowset_1000",
                "4",
                "4",
                "1.2",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("unknown benchmarks", output)

    def test_confirmation_hits_above_the_round_count_are_rejected(self):
        arguments = self.three_way(100.0, 100.0, 40.0)
        code, output, _ = self.compare(
            arguments
            + [
                "--confirm-runs",
                "4",
                "--confirmation",
                run_name(BENCHMARKS[0]),
                "9",
                "9",
                "1.2",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("exceed --confirm-runs", output)

    def test_conflicting_gate_flags_are_rejected(self):
        arguments = self.three_way(100.0, 100.0, 40.0)
        code, output, _ = self.compare(
            arguments + ["--fail-on-regression", "--no-fail-on-regression"]
        )
        self.assertEqual(code, 1)
        self.assertIn("mutually exclusive", output)


class LegacyTwoWayTests(ComparatorTestCase):
    """The per-round confirmation comparison still runs without a reference leg,
    so the two-way contract has to keep working."""

    def test_two_way_report_is_produced(self):
        baseline = self.write("baseline.json", make_document(BENCHMARKS, 100.0))
        candidate = self.write("candidate.json", make_document(BENCHMARKS, 90.0))
        code, _, out = self.compare(
            [
                "--baseline",
                str(baseline),
                "--candidate",
                str(candidate),
                "--repetitions",
                str(REPETITIONS),
            ]
        )
        self.assertEqual(code, 0)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("Baseline median", summary)
        self.assertNotIn("Reference gap", summary)
        self.assertIn("10.00% lower wall time", summary)

    def test_two_way_gate_still_fires(self):
        baseline = self.write("baseline.json", make_document(BENCHMARKS, 100.0))
        candidate = self.write("candidate.json", make_document(BENCHMARKS, 130.0))
        code, _, _ = self.compare(
            ["--baseline", str(baseline), "--candidate", str(candidate)]
        )
        self.assertEqual(code, 2)


class SameCandidateMarsTests(ComparatorTestCase):
    POLICY = "# MARS gate policy\n\n## Allowances\n\n### executemany\n\n### prepare-bind-execute\n"
    # The mode that runs first in rounds 1-12, by the parity of the scenario's index.
    FIRST = {0: ("off", "on") * 6, 1: ("on", "off") * 6}

    def write_matrix(self, catalog=None, on_times=None, server_cpu=None, allowances=None,
                     process_cpu=None, rounds=None, stages=None, max_pairs=12, host_os="windows",
                     off_times=None):
        """Write a finished run the way run-mars-pairs.py leaves it.

        ``rounds`` maps a scenario to its last round (default 4). ``on_times`` and
        ``off_times`` map an id to its milliseconds per round (default 100), each a
        number or one value per repetition. ``stages`` is the plan the test expects
        the rule to make (default: every workload decided after 4 pairs).
        ``allowances`` is the file's map, or "shipped" to use the repository's file.
        ``server_cpu`` and ``process_cpu`` map an id to its per-sample SQL Server
        milliseconds by mode, from its schedulers' workers and from its whole process.
        """
        catalog = catalog or NATIVE_CATALOG
        rounds = {scenario: (rounds or {}).get(scenario, 4) for scenario in catalog}
        directory = self.root / "mars"
        shutil.rmtree(directory, ignore_errors=True)
        directory.mkdir()
        if allowances == "shipped":
            document = json.loads(SHIPPED_ALLOWANCES.read_text(encoding="utf-8"))
        else:
            document = {"policy": "policy.md", "allowances": allowances or {}}
            (self.root / "policy.md").write_text(self.POLICY, encoding="utf-8")
            (self.root / "allowances.json").write_text(json.dumps(document), encoding="utf-8")
        manifest = {
            "run": "run42", "driver": "registered candidate", "repetitions": REPETITIONS,
            "catalog": dict(catalog, mars_overlap=[OVERLAP]), "profile": "lab", "host_os": host_os,
            "selected": list(catalog), "rule": dict(RULE, max_pairs=max_pairs), "force_pairs": None,
            "rounds": rounds, "stages": stages or [{"pairs": 4, "extend": {}}],
            "allowances": {"sha256": allowances_sha256(document), "host": host_os},
        }
        (directory / "run.json").write_text(json.dumps(manifest), encoding="utf-8")

        def raw(path, scenario, mode, number, position, times):
            ids = manifest["catalog"][scenario]
            doc = make_document(ids, times)
            doc["context"] = {
                "odbc_driver": "registered candidate", "odbc_run": "run42", "odbc_mars": mode,
                "odbc_round": str(number), "odbc_position": str(position), "odbc_scenario": scenario,
                "odbc_write_mode": "parameter_array", "odbc_packet_size": "16192", "odbc_calls_override": "0",
            }
            for record in doc["benchmarks"]:
                if scenario == "connect":
                    record.update(connect_packet_size=4096, calls=100, rows=0, cells=0, logical_bytes=0)
                elif scenario == "mars_overlap":
                    record.update(rows=65536, cells=65536, logical_bytes=262144)
                cpu = (server_cpu or {}).get(record["run_name"][: -len(NAME_SUFFIX)])
                if cpu is not None and record["run_type"] == "iteration":
                    record["server_cpu_seconds"] = cpu[mode] / 1000
                process = (process_cpu or {}).get(record["run_name"][: -len(NAME_SUFFIX)])
                if process is not None and record["run_type"] == "iteration":
                    record["server_process_cpu_seconds"] = process[mode] / 1000
            path.write_text(json.dumps(doc), encoding="utf-8")

        for index, scenario in enumerate(catalog):
            for number in range(1, rounds[scenario] + 1):
                group = directory / f"round{number}"
                group.mkdir(exist_ok=True)
                for mode, times in (("off", off_times), ("on", on_times)):
                    milliseconds = {name: (times or {}).get(name, [100] * 12)[number - 1]
                                    for name in catalog[scenario]}
                    position = 1 if self.FIRST[index % 2][number - 1] == mode else 2
                    raw(group / f"{scenario}-{mode}.json", scenario, mode, number, position, milliseconds)
        raw(directory / "overlap-on.json", "mars_overlap", "on", 0, 1, 200.0)
        arguments = ["--mars-dir", str(directory), "--repetitions", str(REPETITIONS)]
        if allowances == "shipped":
            return arguments
        return arguments + ["--mars-allowances", str(self.root / "allowances.json")]

    def mars_rows(self, out):
        report = json.loads((out / "comparison.json").read_text(encoding="utf-8"))["mars"]
        return {row["name"]: row for row in report["benchmarks"]}

    def manifest(self):
        return json.loads((self.root / "mars" / "run.json").read_text(encoding="utf-8"))

    @staticmethod
    def allowance(share, allowed, section="executemany", **extra):
        host = {"sql_server_share_percent": share, "allowed_percent": allowed,
                "evidence": "lab run 42 on 0123abcd"}
        return {"policy_section": section, "share_counter": "server_cpu_seconds",
                "windows": dict(host, **extra)}

    def test_an_allowance_raises_only_its_own_workloads_threshold(self):
        allowed, plain = NATIVE_CATALOG["write"][0], NATIVE_CATALOG["pywrite"][0]
        # Pair ratios 1.09, 1.10, 1.08, 1.09: bounds of about +8.3% and +9.6%.
        times = [109, 110, 108, 109]
        arguments = self.write_matrix(
            {"write": NATIVE_CATALOG["write"], "pywrite": NATIVE_CATALOG["pywrite"]},
            on_times={allowed: times, plain: times},
            allowances={allowed: self.allowance(4.5, 10)},
        )
        code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 2, message)
        rows = self.mars_rows(out)
        self.assertEqual(
            [(rows[run_name(n)]["verdict"], rows[run_name(n)]["reason"], rows[run_name(n)]["allowed_percent"],
              rows[run_name(n)]["regression_hits"]) for n in (allowed, plain)],
            [("pass", "upper bound below the allowance", 10, 0),
             ("fail", "lower bound above the allowance", 5, 4)],
        )
        self.assertEqual(rows[run_name(allowed)]["allowance"]["policy_section"], "executemany")
        self.assertIn("| +10% |", (out / "summary.md").read_text(encoding="utf-8"))

    def test_a_workload_over_its_allowance_still_fails(self):
        allowed = NATIVE_CATALOG["write"][0]
        for times, verdict, hits in (([112, 113, 111, 112], "fail", 4), ([110] * 4, "pass", 0)):
            with self.subTest(times=times):
                arguments = self.write_matrix(
                    {"write": NATIVE_CATALOG["write"]}, on_times={allowed: times},
                    allowances={allowed: self.allowance(4.5, 10)},
                )
                code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
                self.assertEqual(code, 2 if verdict == "fail" else 0, message)
                row = self.mars_rows(out)[run_name(allowed)]
                self.assertEqual((row["verdict"], row["regression_hits"]), (verdict, hits))

    def test_an_allowance_stops_at_the_cap(self):
        allowed = NATIVE_CATALOG["write"][0]
        arguments = self.write_matrix(
            {"write": NATIVE_CATALOG["write"]}, on_times={allowed: [126] * 4},
            allowances={allowed: self.allowance(30.2, 25)},
        )
        code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 2, message)
        row = self.mars_rows(out)[run_name(allowed)]
        self.assertEqual((row["allowed_percent"], row["verdict"]), (25, "fail"))

    def test_each_host_uses_its_own_allowance(self):
        allowed = NATIVE_CATALOG["write"][0]
        entry = self.allowance(4.5, 10)
        entry["linux"] = {"sql_server_share_percent": 6.2, "allowed_percent": 12, "provisional": True}
        for host, code_expected, percent, provisional in (
            ("windows", 2, 10, False), ("linux", 0, 12, True), ("macos", 2, 5, None),
        ):
            with self.subTest(host=host):
                arguments = self.write_matrix({"write": NATIVE_CATALOG["write"]}, on_times={allowed: [111] * 4},
                                              allowances={allowed: entry}, host_os=host)
                code, message, out = self.compare(arguments)
                self.assertEqual(code, code_expected, message)
                row = self.mars_rows(out)[run_name(allowed)]
                self.assertEqual(row["allowed_percent"], percent)
                self.assertEqual(row["allowance"] and row["allowance"]["provisional"], provisional)
                summary = (out / "summary.md").read_text(encoding="utf-8")
                self.assertEqual("+12% (provisional)" in summary, host == "linux")
        # Linux's allowances planned this run's extensions; Windows' could want others.
        arguments = self.write_matrix({"write": NATIVE_CATALOG["write"]}, on_times={allowed: [111] * 4},
                                      allowances={allowed: entry}, host_os="linux")
        code, message, _ = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 1, message)
        self.assertIn("not the ones the run was planned with", message)

    def test_allowances_that_the_policy_does_not_explain_are_rejected(self):
        allowed = NATIVE_CATALOG["write"][0]
        for entries, error in [
            ({"write/insert_9999_c3/executemany": self.allowance(4.5, 10)}, "does not pair"),
            ({allowed: self.allowance(4.5, 9)}, "rounded up, at most 25%: 10"),
            ({allowed: self.allowance(20.5, 26)}, "rounded up, at most 25%: 25"),
            ({allowed: self.allowance(1.5, 7)}, "needs no allowance"),
            ({allowed: self.allowance(4.5, 10, section="bulk-insert")}, "names no section"),
            ({allowed: self.allowance(4.5, 10, evidence="")}, "must cite its 'evidence'"),
            ({allowed: dict(self.allowance(4.5, 10), share_counter="real_seconds")},
             "'share_counter' must be one of"),
            ({allowed: {key: value for key, value in self.allowance(4.5, 10).items()
                        if key != "share_counter"}},
             "needs a 'share_counter'"),
            ({allowed: dict(self.allowance(4.5, 10), solaris={})}, "keyed by host"),
            ({allowed: {"share_counter": "server_cpu_seconds",
                        "windows": self.allowance(4.5, 10)["windows"]}}, "needs a 'policy_section'"),
        ]:
            with self.subTest(error=error):
                arguments = self.write_matrix({"write": NATIVE_CATALOG["write"]}, allowances=entries)
                code, message, _ = self.compare(arguments)
                self.assertEqual(code, 1, message)
                self.assertIn(error, message)

    def test_sql_server_share_comes_from_server_cpu_and_drift_is_flagged(self):
        allowed, unmeasured = NATIVE_CATALOG["pywrite"]
        arguments = self.write_matrix(
            {"pywrite": NATIVE_CATALOG["pywrite"]}, on_times={allowed: [104] * 4},
            server_cpu={allowed: {"off": 50, "on": 58}},
            allowances={allowed: self.allowance(4.5, 10, section="prepare-bind-execute")},
        )
        code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 0, message)
        rows = self.mars_rows(out)
        self.assertAlmostEqual(rows[run_name(allowed)]["sql_server_share_percent"], 8.0)
        self.assertTrue(rows[run_name(allowed)]["share_drift"])
        self.assertIsNone(rows[run_name(unmeasured)]["sql_server_share_percent"])
        self.assertFalse(rows[run_name(unmeasured)]["share_drift"])
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("| +8.0% |", summary)
        self.assertIn("| not measured |", summary)
        self.assertIn("measured +8.0%, allowance basis 4.5%", summary)

        path = self.root / "mars" / "round3" / "pywrite-on.json"
        doc = json.loads(path.read_text(encoding="utf-8"))
        del next(r for r in doc["benchmarks"] if r["run_name"] == run_name(allowed))["server_cpu_seconds"]
        path.write_text(json.dumps(doc), encoding="utf-8")
        code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 0, message)
        row = self.mars_rows(out)[run_name(allowed)]
        self.assertEqual((row["sql_server_share_percent"], row["share_drift"]), (None, False))

    def test_an_allowance_can_take_its_share_from_sql_servers_process_cpu(self):
        allowed, plain = NATIVE_CATALOG["pywrite"]
        entry = dict(self.allowance(9.5, 15, section="prepare-bind-execute"),
                     share_counter="server_process_cpu_seconds")
        cpu = {"off": 50, "on": 50}
        arguments = self.write_matrix(
            {"pywrite": NATIVE_CATALOG["pywrite"]}, on_times={allowed: [104] * 4},
            server_cpu={allowed: cpu, plain: cpu},
            process_cpu={allowed: {"off": 60, "on": 72}, plain: {"off": 60, "on": 72}},
            allowances={allowed: entry},
        )
        code, message, out = self.compare(arguments + ["--mars-host-os", "windows"])
        self.assertEqual(code, 0, message)
        rows = self.mars_rows(out)
        self.assertAlmostEqual(rows[run_name(allowed)]["sql_server_share_percent"], 12.0)
        self.assertTrue(rows[run_name(allowed)]["share_drift"])
        self.assertAlmostEqual(rows[run_name(plain)]["sql_server_share_percent"], 0.0)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn("| +12.0% (process) |", summary)
        self.assertIn("| +0.0% |", summary)

    def test_shipped_allowances_are_valid_for_the_catalog_and_policy(self):
        shipped = json.loads(SHIPPED_ALLOWANCES.read_text(encoding="utf-8"))
        for host in ("windows", "linux"):
            with self.subTest(host=host):
                arguments = self.write_matrix(allowances="shipped", host_os=host)
                code, message, out = self.compare(arguments)
                self.assertEqual(code, 0, message)
                rows = self.mars_rows(out)
                self.assertEqual(len(rows), 29)
                for benchmark in (n for ids in NATIVE_CATALOG.values() for n in ids):
                    entry = shipped["allowances"].get(benchmark, {}).get(host)
                    self.assertEqual(rows[run_name(benchmark)]["allowed_percent"],
                                     entry["allowed_percent"] if entry else 5, benchmark)

    def test_bounds_match_an_independent_computation(self):
        # Expected geometric mean and bounds from float logarithms and
        # scipy.stats.t.ppf(0.9, n - 1) = 1.63774, 1.41492, 1.36343, computed outside
        # the comparator. Its 3-decimal quantiles move them by less than 5e-6.
        comparator = load_module(COMPARATOR, "odbc_comparator")
        straddle = [1.03, 1.07, 1.04, 1.06]
        for ratios, verdict, expected in (
            ([0.99, 1.00, 1.01, 1.00], "pass", (0.999975, 0.993311, 1.006684)),
            (straddle, "extend", (1.049881, 1.035036, 1.064938)),
            (straddle * 2, "extend", (1.049881, 1.041459, 1.058371)),
            (straddle * 3, "pass", (1.049881, 1.043401, 1.056401)),
        ):
            with self.subTest(pairs=len(ratios), first=ratios[0]):
                decision = comparator.mars_decision([Decimal(str(ratio)) for ratio in ratios], 5)
                self.assertEqual((decision["pairs_used"], decision["verdict"]), (len(ratios), verdict))
                for key, value in zip(("geo", "low", "high"), expected):
                    self.assertAlmostEqual(float(decision[key]), value, delta=1e-5, msg=key)

    def test_four_pairs_pass_fail_or_leave_a_workload_undecided(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "wide": NATIVE_CATALOG["wide"],
                   "latency": NATIVE_CATALOG["latency"]}
        passing, failing = catalog["narrow"][0], catalog["wide"][0]
        undecided, flat = catalog["latency"]
        on_times = {passing: CLEAR_PASS, failing: [109, 110, 111, 110], undecided: STRADDLE}
        plan = [{"pairs": 4, "extend": {"latency": [undecided]}}]
        # The rule wanted 4 more latency pairs, so a run that stopped short is refused.
        arguments = self.write_matrix(catalog, on_times=on_times, stages=plan)
        code, message, _ = self.compare(arguments)
        self.assertEqual(code, 1, message)
        self.assertIn("do not follow the sequential plan", message)

        # The runner's planner sees the undecided workload.
        comparator = load_module(COMPARATOR, "odbc_comparator")
        rows, stages, _ = comparator.mars_stages(self.root / "mars", self.manifest(), list(catalog),
                                                 dict.fromkeys(catalog, 4), host_os="windows")
        self.assertEqual(stages, plan)
        self.assertEqual({name: row["decision"]["verdict"] for name, row in rows.items()},
                         {run_name(passing): "pass", run_name(failing): "fail",
                          run_name(undecided): "extend", run_name(flat): "pass"})

        # A run capped at 4 pairs (--max-pairs 4) leaves it inconclusive, which fails.
        arguments = self.write_matrix(catalog, on_times=on_times, stages=plan, max_pairs=4)
        for flags, code_expected in (([], 2), (["--no-fail-on-regression"], 0)):
            with self.subTest(flags=flags):
                code, message, out = self.compare(arguments + flags)
                self.assertEqual(code, code_expected, message)
                rows = self.mars_rows(out)
                self.assertEqual(
                    {name: (row["verdict"], row["regression"], row["pairs_used"]) for name, row in rows.items()},
                    {run_name(passing): ("pass", False, 4), run_name(failing): ("fail", True, 4),
                     run_name(undecided): ("inconclusive", True, 4), run_name(flat): ("pass", False, 4)},
                )
                self.assertEqual([rows[run_name(n)]["reason"] for n in (passing, failing)],
                                 ["upper bound below the allowance", "lower bound above the allowance"])
                summary = (out / "summary.md").read_text(encoding="utf-8")
                self.assertIn("FAIL: 1 regression(s), 1 inconclusive", summary)
                self.assertIn("This run stopped at 4 pairs", summary)

    def test_equal_pairs_at_the_allowance_pass_and_just_above_it_fail(self):
        at, above = NATIVE_CATALOG["narrow"][0], NATIVE_CATALOG["wide"][0]
        below = NATIVE_CATALOG["cursorfetch"][0]
        arguments = self.write_matrix({"narrow": [at], "wide": [above], "cursorfetch": [below]}, on_times={
            at: [105] * 4, above: [105.000001] * 4, below: [104.999999] * 4,
        })
        code, message, out = self.compare(arguments)
        self.assertEqual(code, 2, message)
        rows = self.mars_rows(out)
        self.assertEqual(
            {name: (row["verdict"], row["reason"]) for name, row in rows.items()},
            {run_name(at): ("pass", "every pair exactly at the allowance"),
             run_name(above): ("fail", "lower bound above the allowance"),
             run_name(below): ("pass", "upper bound below the allowance")},
        )
        self.assertEqual((rows[run_name(at)]["ci_low_ratio"], rows[run_name(at)]["ci_high_ratio"]), (1.05, 1.05))

    def test_stages_decide_at_8_and_12_and_keep_earlier_verdicts(self):
        at_8, early = NATIVE_CATALOG["narrow"][0], NATIVE_CATALOG["wide"][0]
        frozen_pass, frozen_fail, capped = NATIVE_CATALOG["params"][:3]
        catalog = {"narrow": [at_8], "params": [frozen_pass, frozen_fail, capped], "wide": [early]}
        on_times = {
            at_8: STRADDLE + CLEAR_PASS,
            # Passes at 4; the pairs measured later for its scenario would fail it.
            frozen_pass: CLEAR_PASS + [150] * 8,
            frozen_fail: STRADDLE + [110, 111, 109, 110] + [100] * 4,
            capped: STRADDLE * 3,
        }
        stages = [{"pairs": 4, "extend": {"narrow": [at_8], "params": [frozen_fail, capped]}},
                  {"pairs": 8, "extend": {"params": [capped]}},
                  {"pairs": 12, "extend": {}}]
        arguments = self.write_matrix(catalog, on_times=on_times, rounds={"narrow": 8, "params": 12},
                                      stages=stages)
        code, message, out = self.compare(arguments)
        self.assertEqual(code, 2, message)
        rows = self.mars_rows(out)
        self.assertEqual(
            {name: (row["verdict"], row["pairs_used"], len(row["pairs"])) for name, row in rows.items()},
            {run_name(at_8): ("pass", 8, 8), run_name(frozen_pass): ("pass", 4, 12),
             run_name(frozen_fail): ("fail", 8, 12), run_name(capped): ("pass", 12, 12),
             run_name(early): ("pass", 4, 4)},
        )
        self.assertEqual([(pair["round"], pair["used"]) for pair in rows[run_name(frozen_pass)]["pairs"]],
                         [(number, number <= 4) for number in range(1, 13)])
        self.assertEqual(rows[run_name(capped)]["decided_at_cap"], True)
        self.assertTrue(rows[run_name(capped)]["reason"].startswith(
            "decided at the 12-pair cap by the median 1.0500;"))
        self.assertEqual(json.loads((out / "comparison.json").read_text(encoding="utf-8"))["mars"]["stages"],
                         stages)
        summary = (out / "summary.md").read_text(encoding="utf-8")
        self.assertIn(f"| `{run_name(frozen_fail)}` | 8 |", summary)
        self.assertIn("| pass, by the median at the cap |", summary)

    def test_the_cap_decides_by_the_median_not_the_mean(self):
        above, below = NATIVE_CATALOG["narrow"][0], NATIVE_CATALOG["wide"][0]
        # Median pair 1.051 but geometric mean 1.0429: one fast round must not pass it.
        # Median pair 1.049 but geometric mean 1.0564: one slow round must not fail it.
        on_times = {above: STRADDLE + [105.1, 105.2, 105.1, 105.2, 96, 105.1, 105.1, 105.1],
                    below: STRADDLE + [104.9, 104.8, 104.9, 104.8, 114, 104.9, 104.9, 104.9]}
        undecided = {"narrow": [above], "wide": [below]}
        stages = [{"pairs": 4, "extend": undecided}, {"pairs": 8, "extend": undecided},
                  {"pairs": 12, "extend": {}}]
        arguments = self.write_matrix({"narrow": [above], "wide": [below]}, on_times=on_times,
                                      rounds={"narrow": 12, "wide": 12}, stages=stages)
        code, message, out = self.compare(arguments)
        self.assertEqual(code, 2, message)
        rows = self.mars_rows(out)
        fail, ok = rows[run_name(above)], rows[run_name(below)]
        self.assertEqual((fail["verdict"], fail["decided_at_cap"], ok["verdict"], ok["decided_at_cap"]),
                         ("fail", True, "pass", True))
        self.assertTrue(fail["reason"].startswith("decided at the 12-pair cap by the median 1.0510;"))
        self.assertTrue(ok["reason"].startswith("decided at the 12-pair cap by the median 1.0490;"))
        self.assertAlmostEqual(fail["geo_mean_ratio"], 1.042893, delta=1e-5)
        self.assertAlmostEqual(ok["geo_mean_ratio"], 1.056425, delta=1e-5)

    def test_pairs_not_repetitions_are_the_unit(self):
        workload = NATIVE_CATALOG["narrow"][0]
        # Every leg spreads its 5 repetitions by up to 50% around medians that give the
        # pair ratios 0.99, 1.00, 1.01 and 1.00; only those 4 ratios count.
        on = [[150, 90, 99, 112, 50], [40, 95, 100, 130, 160], [160, 101, 70, 120, 95], [100, 60, 140, 99, 105]]
        arguments = self.write_matrix({"narrow": [workload]}, on_times={workload: on},
                                      off_times={workload: [[50, 90, 100, 110, 150]] * 4})
        code, message, out = self.compare(arguments)
        self.assertEqual(code, 0, message)
        row = self.mars_rows(out)[run_name(workload)]
        self.assertEqual((row["verdict"], row["pairs_used"]), ("pass", 4))
        self.assertEqual([pair["ratio"] for pair in row["pairs"]], [0.99, 1.0, 1.01, 1.0])
        self.assertAlmostEqual(row["ci_low_ratio"], 0.993311, delta=1e-5)
        self.assertAlmostEqual(row["ci_high_ratio"], 1.006684, delta=1e-5)

    def test_extension_rounds_must_follow_the_plan(self):
        undecided, decided = NATIVE_CATALOG["latency"]
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "latency": [undecided, decided],
                   "wide": NATIVE_CATALOG["wide"]}
        on_times = {undecided: STRADDLE + CLEAR_PASS + [100] * 4}
        stages = [{"pairs": 4, "extend": {"latency": [undecided]}}, {"pairs": 8, "extend": {}}]
        mars = self.root / "mars"

        def matrix(rounds=None):
            return self.write_matrix(catalog, on_times=on_times, rounds=rounds or {"latency": 8}, stages=stages)

        def edit(path, change):
            doc = json.loads(path.read_text(encoding="utf-8"))
            change(doc)
            path.write_text(json.dumps(doc), encoding="utf-8")

        def drop_decided(doc):
            doc["benchmarks"] = [r for r in doc["benchmarks"] if r["run_name"] != run_name(decided)]

        def gap():
            for path in (mars / "round7").glob("latency-*.json"):
                path.unlink()

        # Latency, second in the selection, alone runs rounds 5-8; ON is first in round 5.
        code, message, out = self.compare(matrix())
        self.assertEqual(code, 0, message)
        rows = self.mars_rows(out)
        self.assertEqual({name: (row["pairs_used"], len(row["pairs"])) for name, row in rows.items()},
                         {run_name(catalog["narrow"][0]): (4, 4), run_name(undecided): (8, 8),
                          run_name(decided): (4, 8), run_name(catalog["wide"][0]): (4, 4)})
        other_allowances = {"policy": "policy.md",
                            "allowances": {catalog["narrow"][0]: self.allowance(4.5, 10)}}
        for label, change, flags, error in [
            ("a scenario with every workload decided", lambda: matrix({"latency": 8, "wide": 8}), [],
             "do not follow the sequential plan"),
            ("stale rounds 9-12", lambda: matrix({"latency": 12}), [], "do not follow the sequential plan"),
            ("5 pairs", lambda: matrix({"latency": 8, "narrow": 5}), [], "has 5 pairs"),
            ("a missing ON leg", lambda: (mars / "round6" / "latency-on.json").unlink(), [],
             "latency-on.json: missing MARS leg"),
            ("gapped rounds", gap, [], "round7"),
            ("ON's position in round 5",
             lambda: edit(mars / "round5" / "latency-on.json", lambda d: d["context"].update(odbc_position="2")),
             [], "expected odbc_position='1'"),
            ("a subset of the scenario's workloads",
             lambda: [edit(mars / "round5" / f"latency-{mode}.json", drop_decided) for mode in ("off", "on")]
             and None, [], "benchmark sets differ"),
            ("a stray file", lambda: (mars / "round2" / "notes.txt").write_text("x", encoding="utf-8") and None,
             [], "unexpected file in a MARS round"),
            ("the recorded plan", lambda: edit(mars / "run.json", lambda d: d["stages"][0]["extend"].update(
                latency=[undecided, decided])), [], "differ from the run's manifest"),
            ("the recorded rounds", lambda: edit(mars / "run.json", lambda d: d["rounds"].update(latency=4)), [],
             "differ from the run's manifest"),
            ("a manifest without the rule", lambda: edit(mars / "run.json", lambda d: d.pop("rule")), [],
             "does not record the sequential-t90-median-cap rule"),
            ("other allowances", lambda: (self.root / "allowances.json").write_text(
                json.dumps(other_allowances), encoding="utf-8") and None, [],
             "not the ones the run was planned with"),
            ("another host", lambda: None, ["--mars-host-os", "linux"], "not the ones the run was planned with"),
            ("another selection order", lambda: None,
             ["--mars-scenario", "latency", "--mars-scenario", "narrow", "--mars-scenario", "wide"],
             "are not the run's selection"),
            ("an interrupted run", lambda: (mars / "run.json").unlink(), [], "run.json"),
        ]:
            with self.subTest(label):
                arguments = matrix()
                arguments = change() or arguments
                code, message, _ = self.compare(arguments + flags)
                self.assertEqual(code, 1, message)
                self.assertIn(error, message)

    def test_incomplete_or_mislabelled_evidence_cannot_be_a_clean_result(self):
        arguments = self.write_matrix({"latency": NATIVE_CATALOG["latency"]})
        path = self.root / "mars" / "round4" / "latency-on.json"
        original = path.read_text(encoding="utf-8")
        for changes, error in [
            ({"odbc_mars": "off"}, "expected odbc_mars"),
            ({"odbc_driver": "other driver"}, "expected odbc_driver"),
            ({"odbc_round": "3"}, "expected odbc_round"),
            ({"odbc_position": "2"}, "expected odbc_position"),
            ({"odbc_run": "stale"}, "expected odbc_run"),
            ({"odbc_packet_size": "4096"}, "packet size or calls override changed"),
        ]:
            with self.subTest(changes=changes):
                doc = json.loads(original)
                doc["context"].update(changes)
                path.write_text(json.dumps(doc), encoding="utf-8")
                code, msg, _ = self.compare(arguments)
                self.assertEqual(code, 1)
                self.assertIn(error, msg)
        for transform, error in [
            (lambda rows: [], "no raw benchmark iteration"),
            (lambda rows: [r for r in rows if r["run_type"] == "aggregate"], "no raw benchmark iteration"),
            (lambda rows: rows[1:], "missing or duplicate repetitions"),
            (lambda rows: [dict(rows[0], error_occurred=True)] + rows[1:], "failed or skipped"),
        ]:
            doc = json.loads(original)
            doc["benchmarks"] = transform(doc["benchmarks"])
            path.write_text(json.dumps(doc), encoding="utf-8")
            code, msg, _ = self.compare(arguments)
            self.assertEqual(code, 1)
            self.assertIn(error, msg)
        path.unlink()
        code, msg, _ = self.compare(arguments)
        self.assertEqual(code, 1)
        self.assertIn(path.name, msg)

    def test_both_modes_omitting_the_same_id_still_fails(self):
        arguments = self.write_matrix({"latency": NATIVE_CATALOG["latency"]})
        missing = run_name("latency/exec_direct_16k_text")
        for mode in ("off", "on"):
            path = self.root / "mars" / "round1" / f"latency-{mode}.json"
            doc = json.loads(path.read_text(encoding="utf-8"))
            doc["benchmarks"] = [r for r in doc["benchmarks"] if r["run_name"] != missing]
            path.write_text(json.dumps(doc), encoding="utf-8")
        code, msg, _ = self.compare(arguments)
        self.assertEqual(code, 1)
        self.assertIn(missing, msg)

    def test_changed_physical_login_packet_size_and_short_overlap_fail(self):
        arguments = self.write_matrix({"connect": NATIVE_CATALOG["connect"]})
        path = self.root / "mars" / "round4" / "connect-on.json"
        original = path.read_text(encoding="utf-8")
        doc = json.loads(original)
        for record in doc["benchmarks"]:
            record["connect_packet_size"] = 8192
        path.write_text(json.dumps(doc), encoding="utf-8")
        code, msg, _ = self.compare(arguments)
        self.assertEqual(code, 1)
        self.assertIn("workload counters differ", msg)
        path.write_text(original, encoding="utf-8")
        path = self.root / "mars" / "overlap-on.json"
        doc = json.loads(path.read_text(encoding="utf-8"))
        for record in doc["benchmarks"]:
            record["rows"] = 1
        path.write_text(json.dumps(doc), encoding="utf-8")
        code, msg, _ = self.compare(arguments)
        self.assertEqual(code, 1)
        self.assertIn("both 32768-row streams", msg)

    def test_combined_gate_does_not_compare_on_with_an_older_driver(self):
        ids = NATIVE_CATALOG["latency"]
        historical = self.three_way(100, 100, 10, ids)
        for filename, driver, mode in [("candidate.json", "registered candidate", "off"),
                                       ("baseline.json", "pre-MARS baseline", "legacy-default"),
                                       ("reference.json", "pinned Microsoft", "off")]:
            path = self.root / filename
            doc = json.loads(path.read_text(encoding="utf-8"))
            doc["context"].update(odbc_driver=driver, odbc_mars=mode)
            path.write_text(json.dumps(doc), encoding="utf-8")
        args = historical + self.write_matrix({"latency": ids})
        code, msg, out = self.compare(args)
        self.assertEqual(code, 0, msg)
        report = json.loads((out / "comparison.json").read_text(encoding="utf-8"))
        self.assertEqual(report["benchmarks"][0]["candidate_vs_reference_ratio"], 10)
        self.assertEqual(report["mars"]["benchmarks"][0]["median_ratio"], 1)
        path = self.root / "candidate.json"
        doc = json.loads(path.read_text(encoding="utf-8"))
        doc["context"]["odbc_mars"] = "on"
        path.write_text(json.dumps(doc), encoding="utf-8")
        code, msg, _ = self.compare(args)
        self.assertEqual(code, 1)
        self.assertIn("wrong historical driver or MARS mode", msg)

    def collect(self, catalog, on_ms=None, flags=(), fail_at=None):
        """Run run-mars-pairs.py in process against a fake benchmark executable.

        The fake writes the Google Benchmark JSON and contexts the harness would;
        ``on_ms(benchmark_id, round)`` is ON's time in milliseconds and OFF's is 100.
        When the runner calls the comparator, it really runs. Returns the runner's
        exit code, the (scenario, mode, round) of every leg and the comparator calls.
        """
        runner = load_module(RUNNER, "mars_collector")
        real_run = subprocess.run
        legs, comparisons = [], []
        listing = "".join(f"{scenario}\t{name}\n" for scenario, names in
                          dict(catalog, mars_overlap=[OVERLAP]).items() for name in names)
        (self.root / "policy.md").write_text(self.POLICY, encoding="utf-8")
        allowances = self.root / "allowances.json"
        allowances.write_text(json.dumps({"policy": "policy.md", "allowances": {}}), encoding="utf-8")

        def benchmark(argv, env=None, check=False):
            if argv[0] == sys.executable:
                comparisons.append(argv)
                return real_run(argv, capture_output=True, text=True, check=False)
            self.assertTrue(check)
            self.assertEqual(env["ODBC_BENCH_DRIVER"], "my candidate")
            self.assertEqual(env["ODBC_BENCH_WRITE_MODE"], "parameter_array")
            options = dict(a[2:].split("=", 1) for a in argv[1:])
            context = dict(item.split("=") for item in options["benchmark_context"].split(","))
            scenario, mode = env["ODBC_BENCH_SCENARIO"], env["ODBC_BENCH_MARS"]
            number = int(context["odbc_round"])
            legs.append((scenario, mode, number))
            if fail_at == (scenario, number):
                raise subprocess.CalledProcessError(1, argv)
            ids = [OVERLAP] if scenario == "mars_overlap" else catalog[scenario]
            doc = make_document(ids, {name: on_ms(name, number) if on_ms and mode == "on" else 100
                                      for name in ids})
            doc["context"] = dict(context, odbc_driver=env["ODBC_BENCH_DRIVER"], odbc_mars=mode,
                                  odbc_scenario=scenario, odbc_write_mode="parameter_array",
                                  odbc_packet_size="16192", odbc_calls_override="0")
            for record in doc["benchmarks"]:
                if scenario == "mars_overlap":
                    record.update(rows=65536, cells=65536, logical_bytes=262144)
            Path(options["benchmark_out"]).write_text(json.dumps(doc), encoding="utf-8")

        argv = ["collector", "--benchmark", "bench", "--driver", "my candidate", "--output-dir", str(self.root),
                "--mars-allowances", str(allowances), *flags]
        with mock.patch.object(sys, "argv", argv), mock.patch("builtins.print"), \
             mock.patch.object(runner.subprocess, "check_output", return_value=listing), \
             mock.patch.object(runner.subprocess, "run", side_effect=benchmark):
            code = runner.main()
        return code, legs, comparisons

    def compare_collected(self):
        return self.compare(["--mars-dir", str(self.root / "mars"),
                             "--mars-allowances", str(self.root / "allowances.json")],
                            output_dir=self.root / "out")

    def test_collector_invokes_only_the_configured_candidate_in_balanced_order(self):
        code, legs, comparisons = self.collect({"narrow": ["work/a"], "write": ["work/b"]},
                                               flags=["--collect-only"])
        self.assertEqual((code, comparisons), (0, []))
        odd = [("narrow", "off"), ("narrow", "on"), ("write", "on"), ("write", "off")]
        even = [("narrow", "on"), ("narrow", "off"), ("write", "off"), ("write", "on")]
        self.assertEqual(legs, [(scenario, mode, number) for number, order in enumerate((odd, even, odd, even), 1)
                                for scenario, mode in order] + [("mars_overlap", "on", 0)])
        manifest = self.manifest()
        self.assertEqual((manifest["stages"], manifest["rounds"], manifest["selected"]),
                         ([{"pairs": 4, "extend": {}}], {"narrow": 4, "write": 4}, ["narrow", "write"]))
        code, message, _ = self.compare_collected()
        self.assertEqual(code, 0, message)

    def test_collector_extends_only_the_scenarios_of_undecided_workloads(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "latency": NATIVE_CATALOG["latency"],
                   "wide": NATIVE_CATALOG["wide"]}
        undecided, decided = catalog["latency"]
        times = STRADDLE + CLEAR_PASS
        code, legs, _ = self.collect(
            catalog, lambda name, number: times[number - 1] if name == undecided else 100, ["--collect-only"])
        self.assertEqual(code, 0)
        # Latency is second in the selection, so ON runs first in rounds 5 and 7.
        self.assertEqual([leg for leg in legs if leg[2] > 4], [
            ("latency", "on", 5), ("latency", "off", 5), ("latency", "off", 6), ("latency", "on", 6),
            ("latency", "on", 7), ("latency", "off", 7), ("latency", "off", 8), ("latency", "on", 8),
        ])
        self.assertEqual(legs[-1], ("mars_overlap", "on", 0))
        manifest = self.manifest()
        self.assertEqual(manifest["stages"], [{"pairs": 4, "extend": {"latency": [undecided]}},
                                              {"pairs": 8, "extend": {}}])
        self.assertEqual((manifest["rounds"], manifest["rule"], manifest["force_pairs"]),
                         ({"narrow": 4, "latency": 8, "wide": 4}, RULE, None))
        code, message, out = self.compare_collected()
        self.assertEqual(code, 0, message)
        rows = self.mars_rows(out)
        used = [(rows[run_name(n)]["pairs_used"], len(rows[run_name(n)]["pairs"])) for n in (undecided, decided)]
        self.assertEqual(used, [(8, 8), (4, 8)])

    def test_collector_replans_after_every_stage(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "wide": NATIVE_CATALOG["wide"],
                   "write": NATIVE_CATALOG["write"]}
        at_8, at_12 = catalog["narrow"][0], catalog["wide"][0]
        times = {at_8: STRADDLE + CLEAR_PASS, at_12: STRADDLE * 3}
        code, legs, _ = self.collect(catalog, lambda name, number: times.get(name, [100] * 12)[number - 1],
                                     ["--collect-only"])
        self.assertEqual(code, 0)
        self.assertEqual(sorted({(scenario, number) for scenario, _, number in legs if number > 4}),
                         [("narrow", n) for n in range(5, 9)] + [("wide", n) for n in range(5, 13)])
        manifest = self.manifest()
        self.assertEqual(manifest["stages"], [{"pairs": 4, "extend": {"narrow": [at_8], "wide": [at_12]}},
                                              {"pairs": 8, "extend": {"wide": [at_12]}},
                                              {"pairs": 12, "extend": {}}])
        self.assertEqual(manifest["rounds"], {"narrow": 8, "wide": 12, "write": 4})
        code, message, out = self.compare_collected()
        self.assertEqual(code, 0, message)
        rows = self.mars_rows(out)
        decisions = [(rows[run_name(n)]["pairs_used"], rows[run_name(n)]["decided_at_cap"])
                     for n in (at_8, at_12)]
        self.assertEqual(decisions, [(8, False), (12, True)])

    def test_collector_can_force_every_scenario_to_12_pairs(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "wide": NATIVE_CATALOG["wide"]}
        code, legs, _ = self.collect(catalog, flags=["--collect-only", "--force-pairs", "12"])
        self.assertEqual(code, 0)
        self.assertEqual(sorted({(scenario, number) for scenario, _, number in legs if number}),
                         [(scenario, n) for scenario in catalog for n in range(1, 13)])
        manifest = self.manifest()
        self.assertEqual((manifest["force_pairs"], manifest["rounds"]), (12, {"narrow": 12, "wide": 12}))
        self.assertEqual(manifest["stages"], [{"pairs": pairs, "extend": {}} for pairs in (4, 8, 12)])
        code, message, out = self.compare_collected()
        self.assertEqual(code, 0, message)
        row = self.mars_rows(out)[run_name(catalog["narrow"][0])]
        self.assertEqual((row["pairs_used"], len(row["pairs"])), (4, 12))

    def test_collector_clears_stale_rounds_and_a_failed_run_leaves_no_manifest(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "wide": NATIVE_CATALOG["wide"]}
        mars = self.root / "mars"
        for number in range(1, 13):
            (mars / f"round{number}").mkdir(parents=True)
            (mars / f"round{number}" / "narrow-on.json").write_text("{}", encoding="utf-8")
        for name in ("run.json", "overlap-on.json"):
            (mars / name).write_text("{}", encoding="utf-8")
        with self.assertRaises(subprocess.CalledProcessError):
            self.collect(catalog, flags=["--collect-only"], fail_at=("wide", 2))
        self.assertEqual(sorted(path.name for path in mars.iterdir()), ["round1", "round2"])
        code, message, _ = self.compare_collected()
        self.assertEqual(code, 1, message)
        self.assertIn("run.json", message)

        code, _, _ = self.collect(catalog, flags=["--collect-only"])
        self.assertEqual(code, 0)
        self.assertEqual(sorted(path.name for path in mars.iterdir()),
                         ["overlap-on.json", "round1", "round2", "round3", "round4", "run.json"])
        code, message, _ = self.compare_collected()
        self.assertEqual(code, 0, message)

    def test_collector_max_pairs_collect_only_and_no_fail_on_regression(self):
        catalog = {"narrow": NATIVE_CATALOG["narrow"], "latency": NATIVE_CATALOG["latency"]}
        undecided = catalog["latency"][0]
        for flags, code_expected, compared in (
            (["--collect-only"], 0, False), ([], 2, True), (["--no-fail-on-regression"], 0, True),
        ):
            with self.subTest(flags=flags):
                code, legs, comparisons = self.collect(
                    catalog, lambda name, number: STRADDLE[number - 1] if name == undecided else 100,
                    ["--max-pairs", "4", *flags])
                self.assertEqual((code, len(comparisons)), (code_expected, int(compared)))
                self.assertEqual(max(number for _, _, number in legs), 4)
                manifest = self.manifest()
                self.assertEqual((manifest["rule"], manifest["stages"]),
                                 (dict(RULE, max_pairs=4), [{"pairs": 4, "extend": {"latency": [undecided]}}]))
                if compared:
                    row = self.mars_rows(self.root)[run_name(undecided)]
                    self.assertEqual((row["verdict"], row["regression"]), ("inconclusive", True))

    def test_smoke_checks_one_pair_and_overlap_but_cannot_be_a_lab_verdict(self):
        runner = load_module(RUNNER, "mars_collector")
        ids = {"latency": NATIVE_CATALOG["latency"], "mars_overlap": [OVERLAP]}
        catalog = "".join(f"{s}\t{n}\n" for s, names in ids.items() for n in names)
        seen = []

        def produce(argv, env, check):
            scenario, mode = env["ODBC_BENCH_SCENARIO"], env["ODBC_BENCH_MARS"]
            options = dict(a[2:].split("=", 1) for a in argv[1:])
            self.assertEqual(options["benchmark_repetitions"], "1")
            self.assertEqual(env["ODBC_BENCH_CALLS"], "4")
            seen.append((scenario, mode))
            doc = make_document(ids[scenario], 100 if mode == "off" else 400)
            doc["context"] = dict(item.split("=") for item in options["benchmark_context"].split(","))
            doc["context"].update(
                odbc_driver=env["ODBC_BENCH_DRIVER"], odbc_mars=mode, odbc_scenario=scenario,
                odbc_write_mode="parameter_array", odbc_packet_size="16192", odbc_calls_override="4",
            )
            samples = [r for r in doc["benchmarks"] if r.get("repetition_index") == 0]
            for record in samples:
                record["repetitions"] = 1
                if scenario == "mars_overlap":
                    record.update(rows=65536, cells=65536, logical_bytes=262144)
                else:
                    record.update(calls=4, rows=4, cells=4, logical_bytes=16)
            doc["benchmarks"] = samples
            Path(options["benchmark_out"]).write_text(json.dumps(doc), encoding="utf-8")

        argv = ["collector", "--benchmark", "bench", "--driver", "my candidate",
                "--output-dir", str(self.root), "--smoke"]
        with mock.patch.object(sys, "argv", argv), mock.patch("builtins.print"), \
             mock.patch.object(runner.subprocess, "check_output", return_value=catalog), \
             mock.patch.object(runner.subprocess, "run", side_effect=produce):
            self.assertEqual(runner.main(), 0)
        self.assertEqual(seen, [("latency", "off"), ("latency", "on"), ("mars_overlap", "on")])
        raw = self.root / "mars-smoke"
        report = json.loads((raw / "smoke.json").read_text(encoding="utf-8"))
        self.assertEqual(report["performance_verdict"], "not measured")
        self.assertEqual(report["checked_off_and_on"], [run_name(n) for n in ids["latency"]])
        self.assertEqual(report["overlap_rows"], 65536)
        code, message, _ = self.compare(["--mars-dir", str(raw)])
        self.assertEqual(code, 1)
        self.assertIn("expected a lab measurement", message)


class OfficialComparatorTests(ComparatorTestCase):
    """Same policy, with Google Benchmark's own tool doing the pairwise math."""

    def test_official_medians_cover_the_whole_set(self):
        script = comparator_path()
        check_checkout(script, pinned_revision())
        arguments = self.three_way(100.0, 110.0, 40.0)
        code, output, out = self.compare(
            arguments
            + ["--gbench-compare", str(script), "--no-fail-on-regression"]
        )
        if code:
            logs = "\n".join(p.read_text(encoding="utf-8") for p in out.glob("gbench-*.txt"))
            self.fail(f"{output}\n{logs}\nInstall .pipeline/scripts/requirements-odbc-comparator.txt "
                      "with this Python interpreter.")
        report = json.loads((out / "comparison.json").read_text(encoding="utf-8"))
        self.assertCountEqual(
            (row["name"] for row in report["benchmarks"]), map(run_name, BENCHMARKS)
        )
        for row in report["benchmarks"]:
            self.assertAlmostEqual(row["initial_ratio"], 1.1, places=3)
            self.assertAlmostEqual(row["candidate_vs_reference_ratio"], 2.75, places=3)
        self.assertTrue((out / "gbench-baseline-vs-candidate.json").is_file())
        self.assertTrue((out / "gbench-reference-vs-candidate.txt").is_file())


if __name__ == "__main__":
    unittest.main()
