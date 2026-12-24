# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import importlib.util
import json
import itertools
import math
import random
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "analyze_odbc_ab", Path(__file__).with_name("analyze-odbc-ab.py"))
ab = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ab)


def leg(path: Path, values: dict[str, list[tuple[float, float | None]]]) -> None:
    records = []
    for name, samples in values.items():
        for wall_ms, cpu in samples:
            record = {"run_name": name, "run_type": "iteration", "time_unit": "ms",
                      "real_time": wall_ms}
            if cpu is not None:
                record["process_cpu"] = cpu
            records.append(record)
        records.append({"run_name": name, "run_type": "aggregate", "aggregate_name": "mean",
                        "time_unit": "ms", "real_time": 1e9})
    path.write_text(json.dumps({"benchmarks": records}), encoding="utf-8")


class StudentT(unittest.TestCase):
    def test_critical_values_match_tables(self):
        for df, expected in ((1, 12.7062), (4, 2.7764), (9, 2.2622), (29, 2.0452)):
            self.assertAlmostEqual(ab.t_quantile(0.975, df), expected, places=3)


class Holm(unittest.TestCase):
    def test_step_down_adjustment_matches_hand_computation(self):
        # Sorted 0.01, 0.03, 0.04 -> 3*0.01, max(0.03, 2*0.03), max(0.06, 1*0.04).
        self.assertEqual([round(p, 6) for p in ab.holm([0.04, 0.01, 0.03])],
                         [0.06, 0.03, 0.06])
        self.assertEqual(ab.holm([0.6, 0.5]), [1.0, 1.0])


class Analysis(unittest.TestCase):
    BENCHES = ("orm/django_get", "orm/select1")

    def run_rounds(self, candidate_factor: float, rounds: int = 8, primary=(),
                   damage=None, order=("A", "B", "A2", "A2", "B", "A"),
                   ms_factor: float = 1.0, keep=None, scenarios=("orm",)) -> dict:
        """damage(round, position, arm, samples) may rewrite a leg's samples;
        keep(scenario, round, arm) returning False leaves that leg out of the
        manifest. Each scenario runs the BENCHES suffixes under its own name."""
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            rows = ["round\tscenario\tarm\tposition\tpath"]
            for r in range(1, rounds + 1):
                drift = 1.0 + 0.01 * r
                for scenario, (position, arm) in itertools.product(scenarios,
                                                                    enumerate(order)):
                    # Linear drift within the round must cancel in the mirrored order;
                    # seeded per-leg noise stands in for real run-to-run jitter.
                    noise = math.exp(random.Random(f"{r}-{position}").gauss(0.0, 0.003))
                    factor = drift * (1.0 + 0.002 * position) * noise
                    if arm == "B":
                        factor *= candidate_factor
                    elif arm == "M":
                        factor *= ms_factor
                    samples = {f"{scenario}/{name.split('/', 1)[1]}":
                               [(100 * factor, 50 * factor)] * 3 for name in self.BENCHES}
                    if damage:
                        damage(r, position, arm, samples)
                    if keep and not keep(scenario, r, arm):
                        continue
                    rel = f"r{r}-{scenario}-{position}-{arm}.json"
                    leg(base / rel, samples)
                    rows.append(f"{r}\t{scenario}\t{arm}\t{position}\t{rel}")
            manifest = base / "ab-legs.tsv"
            manifest.write_text("\n".join(rows) + "\n", encoding="utf-8")
            return ab.analyze(ab.load_manifest(manifest), base, min_rounds=4,
                              primary=tuple(primary))

    @staticmethod
    def bench(result: dict, name: str) -> dict:
        return next(b for b in result["benchmarks"] if b["name"] == name)

    def test_two_percent_gain_is_detected_on_both_metrics(self):
        result = self.run_rounds(0.98)
        metrics = self.bench(result, "orm/django_get")["metrics"]
        for metric in ("wall", "cpu"):
            self.assertEqual(metrics[metric]["verdict"], "improved")
            self.assertAlmostEqual(metrics[metric]["ab"]["mean_pct"], -2.0, delta=0.2)
            self.assertLess(metrics[metric]["aa"]["half_width_pct"], 0.5)

    def test_identical_drivers_report_no_change(self):
        result = self.run_rounds(1.0)
        self.assertEqual(result["rounds_completed"], 8)
        self.assertEqual(result["benchmarks"][0]["metrics"]["wall"]["verdict"],
                         "no detectable change")

    def test_too_few_rounds_is_not_a_verdict(self):
        result = self.run_rounds(0.9, rounds=3)
        self.assertEqual(result["benchmarks"][0]["metrics"]["wall"]["verdict"],
                         "insufficient rounds")

    def test_msodbcsql_arm_reports_the_gap_before_and_after(self):
        # msodbcsql is 10% faster than the baseline; the candidate closes 2% of it.
        result = self.run_rounds(0.98, order=("A", "B", "A2", "M", "M", "A2", "B", "A"),
                                 ms_factor=1 / 1.10)
        wall = self.bench(result, "orm/django_get")["metrics"]["wall"]
        self.assertAlmostEqual(wall["am"]["mean_pct"], 10.0, delta=0.2)
        self.assertAlmostEqual(wall["bm"]["mean_pct"], 7.8, delta=0.2)
        self.assertAlmostEqual(wall["ab"]["mean_pct"], -2.0, delta=0.2)
        self.assertEqual(wall["verdict"], "improved")
        text = ab.render_summary(result, {})
        self.assertIn("### Gap to msodbcsql: wall time", text)
        self.assertRegex(text, r"\| `orm/django_get` \| \+(9\.9|10\.0)% \| \+7\.[5-9]% \(1\.08×\) \| 🟥🟥 \|")
        self.assertRegex(text, r"\| orm/django_get \| wall \| 8 \| \+(9\.9|10\.0)\d%")
        self.assertRegex(text, r"\| \+7\.[5-9]\d% \[")

    def test_an_arm_missing_from_some_rounds_skips_those_rounds(self):
        # A2 and msodbcsql ran only in round 1. The other rounds must not fall back
        # to an A-only baseline or a gap without the pooled baseline.
        result = self.run_rounds(0.98, primary=("django_get",),
                                 order=("A", "B", "A2", "M", "M", "A2", "B", "A"),
                                 keep=lambda scenario, r, arm: r == 1 or arm not in ("A2", "M"))
        wall = self.bench(result, "orm/django_get")["metrics"]["wall"]
        self.assertEqual(wall["rounds"], 1)
        self.assertEqual(wall["verdict"], "insufficient rounds")
        self.assertEqual(wall["skipped"], {"change": 7, "A/A": 7, "msodbcsql gap": 7})
        self.assertEqual(wall["gap_rounds"], 1)

    def test_an_arm_missing_from_one_whole_scenario_skips_that_scenario(self):
        # Both runners choose arms for the whole run, so a scenario without A2 or
        # msodbcsql legs is incomplete, not a scenario with an A-only baseline.
        result = self.run_rounds(0.98, scenarios=("orm", "latency"),
                                 order=("A", "B", "A2", "M", "M", "A2", "B", "A"),
                                 keep=lambda scenario, r, arm: (scenario == "orm"
                                                               or arm not in ("A2", "M")))
        self.assertEqual(self.bench(result, "orm/django_get")["metrics"]["wall"]["verdict"],
                         "improved")
        wall = self.bench(result, "latency/django_get")["metrics"]["wall"]
        self.assertEqual(wall["rounds"], 0)
        self.assertEqual(wall["verdict"], "insufficient rounds")
        self.assertEqual(wall["skipped"], {"change": 8, "A/A": 8, "msodbcsql gap": 8})

    def test_a_metric_missing_from_every_leg_of_a_round_is_counted_as_skipped(self):
        # Round 3 loses select1, round 4 loses every benchmark and round 5 loses
        # django_get's CPU counter, in every arm.
        def damage(r, position, arm, samples):
            if r == 3:
                del samples["orm/select1"]
            elif r == 4:
                samples.clear()
            elif r == 5:
                samples["orm/django_get"] = [(w, None) for w, _ in samples["orm/django_get"]]

        result = self.run_rounds(0.98, damage=damage,
                                 order=("A", "B", "A2", "M", "M", "A2", "B", "A"))
        select1 = self.bench(result, "orm/select1")["metrics"]
        django = self.bench(result, "orm/django_get")["metrics"]
        both = {"change": 2, "A/A": 2, "msodbcsql gap": 2}
        one = {"change": 1, "A/A": 1, "msodbcsql gap": 1}
        for metrics, metric, skipped in ((select1, "wall", both), (select1, "cpu", both),
                                         (django, "cpu", both), (django, "wall", one)):
            self.assertEqual(metrics[metric]["skipped"], skipped, metric)
            self.assertEqual(metrics[metric]["rounds"], 8 - sum(skipped.values()) // 3, metric)

    def test_a_drifting_baseline_arm_moves_the_change_by_half_and_flags_aa(self):
        # Identical drivers, but every A leg runs 2% slow, as one arm did on Windows.
        def damage(r, position, arm, samples):
            if arm == "A":
                for name in samples:
                    samples[name] = [(w * 1.02, c * 1.02) for w, c in samples[name]]

        wall = self.bench(self.run_rounds(1.0, damage=damage), "orm/django_get")["metrics"]["wall"]
        self.assertAlmostEqual(wall["aa"]["mean_pct"], -1.96, delta=0.3)
        self.assertTrue(wall["aa_biased"])
        self.assertAlmostEqual(wall["ab"]["mean_pct"], -0.99, delta=0.3)
        self.assertEqual(wall["verdict"], "unreliable (improved, A/A larger than change)")

    def test_a_biased_aa_smaller_than_the_change_warns_without_downgrading(self):
        # Every A leg runs 1% slow; the candidate is 3% faster than the baseline.
        def damage(r, position, arm, samples):
            if arm == "A":
                for name in samples:
                    samples[name] = [(w * 1.01, c * 1.01) for w, c in samples[name]]

        result = self.run_rounds(0.97, damage=damage, primary=("django_get",))
        wall = self.bench(result, "orm/django_get")["metrics"]["wall"]
        self.assertTrue(wall["aa_biased"])
        self.assertTrue(wall["aa_warning"])
        self.assertEqual(wall["verdict"], "improved")
        self.assertAlmostEqual(wall["b_a"]["mean_pct"], -3.96, delta=0.3)
        self.assertAlmostEqual(wall["b_a2"]["mean_pct"], -3.0, delta=0.3)
        text = ab.render_summary(result, {})
        self.assertIn("| 🟩 faster ⚠️ |", text)
        self.assertRegex(text.split("### ")[0],
                         r"- 🟩 faster: `orm/django_get` wall time -\d\.\d% ±\d\.\d ⚠️ \(the two "
                         r"baseline copies differed")
        self.assertRegex(text, r"⚠️ `orm/django_get` wall time: the two baseline copies differed "
                               r"\(A2 vs A -(0\.9|1\.\d)% ±0\.\d\)\. Change against each copy: vs A "
                               r"-(3\.\d|4\.0)% ±0\.\d, vs A2 -(2\.\d|3\.\d)% ±0\.\d\.")
        self.assertIn("verdict logic v2.4", text)
        self.assertEqual(result["verdict_logic"], "v2.4")

    def test_a_significant_change_inside_the_aa_noise_is_not_reported(self):
        # A2 alternates +/-3% by round, so A/A is wide (about +/-2.7%) but unbiased.
        # The pooled baseline carries half of that, so a 2% gain is significant
        # yet still inside the A/A half-width.
        def damage(r, position, arm, samples):
            if arm == "A2":
                f = 1.03 if r % 2 else 0.97
                for name in samples:
                    samples[name] = [(w * f, c * f) for w, c in samples[name]]

        wall = self.bench(self.run_rounds(0.98, damage=damage), "orm/django_get")["metrics"]["wall"]
        self.assertFalse(wall["aa_biased"])
        self.assertGreater(wall["aa"]["half_width_pct"], 1.0)
        self.assertLess(wall["ab"]["ci_high_pct"], 0)
        self.assertEqual(wall["verdict"], "below A/A noise (improved)")

    def test_both_msodbcsql_gaps_come_from_the_same_rounds(self):
        # B and the baseline are identical. msodbcsql is 50% faster only in rounds
        # 5-8, which are exactly the rounds where B lost its CPU counter.
        def damage(r, position, arm, samples):
            for name in samples:
                if arm == "M" and r > 4:
                    samples[name] = [(w / 1.5, c / 1.5) for w, c in samples[name]]
                elif arm == "B" and r > 4:
                    samples[name] = [(w, None) for w, _ in samples[name]]

        cpu = self.bench(self.run_rounds(1.0, damage=damage,
                                         order=("A", "B", "A2", "M", "M", "A2", "B", "A")),
                         "orm/django_get")["metrics"]["cpu"]
        self.assertEqual(cpu["gap_rounds"], 4)
        self.assertAlmostEqual(cpu["am"]["mean_pct"], cpu["bm"]["mean_pct"], delta=0.3)
        self.assertAlmostEqual(cpu["am"]["mean_pct"], 0.0, delta=0.3)
        self.assertEqual(cpu["skipped"], {"change": 4, "A/A": 4, "msodbcsql gap": 4})

    def test_labels_follow_the_baseline_and_the_arms_that_ran(self):
        result = self.run_rounds(1.0)
        text = ab.render_summary(result, {"baseline_source": "pinned (baseline-commit.txt)",
                                          "msodbcsql_arm": "0"})
        self.assertIn("# ODBC perf A/B: your change vs the pinned baseline\n", text)
        self.assertIn("### Your change vs the pinned baseline", text)
        self.assertIn("Each round ran mssql-odbc from the pinned baseline (baseline) and "
                      "mssql-odbc from your branch (candidate) back to back", text)
        self.assertNotIn("Microsoft ODBC", text)
        self.assertNotIn("from main", text)
        sha = ab.render_summary(result, {"baseline_source": "explicit",
                                         "baseline_commit": "0123456789abcdef"})
        self.assertIn("your change vs baseline 01234567", sha)

    def test_aa_uses_only_the_rounds_the_change_was_measured_on(self):
        # The candidate is 2% faster but loses its CPU counter in even rounds.
        # In odd rounds every A2 leg is 6% slow: in the change's own rounds the
        # baseline copies differ by more than the change (about -4.8%). The even
        # rounds, where A2 is clean, must not dilute that to +3%.
        def damage(r, position, arm, samples):
            for name in samples:
                if arm == "B" and r % 2 == 0:
                    samples[name] = [(w, None) for w, _ in samples[name]]
                elif arm == "A2" and r % 2:
                    samples[name] = [(w * 1.06, c * 1.06) for w, c in samples[name]]

        cpu = self.bench(self.run_rounds(0.98, rounds=16, damage=damage,
                                         primary=("django_get",)),
                         "orm/django_get")["metrics"]["cpu"]
        self.assertEqual((cpu["rounds"], cpu["aa"]["rounds"]), (8, 8))
        self.assertAlmostEqual(cpu["ab"]["mean_pct"], -4.8, delta=0.3)
        self.assertAlmostEqual(cpu["aa"]["mean_pct"], 6.0, delta=0.3)
        self.assertEqual(cpu["verdict"], "unreliable (improved, A/A larger than change)")
        self.assertEqual(cpu["skipped"]["A/A"], 8)

    def test_per_copy_diagnostics_use_the_change_rounds(self):
        # A2 loses its CPU counter in even rounds, where every A leg is 10% slow.
        def damage(r, position, arm, samples):
            for name in samples:
                if r % 2 == 0 and arm == "A2":
                    samples[name] = [(w, None) for w, _ in samples[name]]
                elif r % 2 == 0 and arm == "A":
                    samples[name] = [(w * 1.10, c * 1.10) for w, c in samples[name]]

        cpu = self.bench(self.run_rounds(0.98, rounds=16, damage=damage),
                         "orm/django_get")["metrics"]["cpu"]
        self.assertEqual([cpu[k]["rounds"] for k in ("ab", "aa", "b_a", "b_a2")], [8, 8, 8, 8])
        self.assertAlmostEqual(cpu["b_a"]["mean_pct"], -2.0, delta=0.3)
        self.assertAlmostEqual(cpu["b_a2"]["mean_pct"], -2.0, delta=0.3)

    def test_swapping_the_baseline_copies_does_not_change_the_verdict(self):
        # Eight rounds of A=100, A2=102, B=99. In percent, A/A reads +2% one way
        # and -1.96% the other, straddling the -1.98% change; in log space the
        # change (0.01995) is just larger than the A/A difference (0.01980)
        # whichever copy is labelled A, so both read the same.
        def runs(slow_arm):
            def damage(r, position, arm, samples):
                for name in samples:
                    level = {"B": 0.99, slow_arm: 1.02}.get(arm, 1.0)
                    samples[name] = [(100 * level, 50 * level)] * 3
            return self.bench(self.run_rounds(1.0, damage=damage), "orm/django_get")
        for metric in ("wall", "cpu"):
            a2_slow = runs("A2")["metrics"][metric]
            a_slow = runs("A")["metrics"][metric]
            self.assertAlmostEqual(a2_slow["ab"]["mean_pct"], a_slow["ab"]["mean_pct"])
            self.assertEqual(a2_slow["verdict"], a_slow["verdict"])
            self.assertEqual(a2_slow["verdict"], "improved")

    def test_no_change_headline_labels_the_mde_as_per_row_sensitivity(self):
        text = ab.render_summary(self.run_rounds(1.0, primary=("django_get",)), {})
        self.assertIn("no primary benchmark changed measurably.** Approximate per-row "
                      "sensitivity: about", text)
        self.assertIn("the Holm correction and A/A checks make primary verdicts less "
                      "sensitive than this", text)

    def test_one_round_keeps_the_row_with_insufficient_rounds(self):
        result = self.run_rounds(0.9, rounds=1)
        wall = self.bench(result, "orm/django_get")["metrics"]["wall"]
        self.assertIsNone(wall["ab"])
        self.assertEqual((wall["rounds"], wall["verdict"]), (1, "insufficient rounds"))
        text = ab.render_summary(result, {})
        self.assertIn("| orm/django_get | n/a | n/a | n/a | 1/1 | insufficient rounds |", text)

    def test_metric_missing_from_one_mirrored_leg_skips_that_round(self):
        # Round 2's second B leg (position 4) loses its CPU counter, while its first
        # B leg (position 1) carries a value that alone would read as 30% faster.
        def damage(r, position, arm, samples):
            if r == 2 and arm == "B":
                if position == 4:
                    samples["orm/django_get"] = [(w, None) for w, _ in samples["orm/django_get"]]
                else:
                    samples["orm/django_get"] = [(w, c * 0.7) for w, c in samples["orm/django_get"]]

        cpu = self.bench(self.run_rounds(1.0, damage=damage), "orm/django_get")["metrics"]["cpu"]
        self.assertEqual((cpu["rounds"], cpu["incomplete_rounds"]), (7, 1))
        self.assertTrue(all(abs(d) < 0.01 for d in cpu["round_log_diffs"]))
        self.assertEqual(cpu["verdict"], "no detectable change")

    def test_benchmark_missing_from_one_leg_skips_that_round_for_both_metrics(self):
        def damage(r, position, arm, samples):
            if r == 3 and position == 0:
                del samples["orm/select1"]

        bench = self.bench(self.run_rounds(1.0, damage=damage), "orm/select1")
        for metric in ("wall", "cpu"):
            self.assertEqual(bench["metrics"][metric]["rounds"], 7)
            self.assertEqual(bench["metrics"][metric]["incomplete_rounds"], 1)

    def test_primary_verdict_is_holm_adjusted_and_the_rest_is_screening(self):
        result = self.run_rounds(0.98, primary=("django_get",))
        primary = self.bench(result, "orm/django_get")
        other = self.bench(result, "orm/select1")
        self.assertTrue(primary["primary"])
        self.assertFalse(other["primary"])
        wall, cpu = primary["metrics"]["wall"], primary["metrics"]["cpu"]
        # The p-values are around 1e-8, below assertAlmostEqual's absolute
        # tolerance, so compare the Holm step as a ratio: the smaller of the two
        # primary tests is multiplied by the family size.
        smallest = min(wall["ab"]["p"], cpu["ab"]["p"])
        self.assertGreater(smallest, 0.0)
        self.assertAlmostEqual(min(wall["p_holm"], cpu["p_holm"]) / smallest, 2.0, places=9)
        self.assertEqual(wall["verdict"], "improved")
        self.assertNotIn("p_holm", other["metrics"]["wall"])
        text = ab.render_summary(result, {})
        self.assertIn("### Primary (2 tests, Holm-Bonferroni at 5%)", text)
        self.assertIn("**Verdict:**", text)
        self.assertRegex(text, r"- 🟩 faster: `orm/django_get` wall time -(1\.9|2\.0)% ±")
        self.assertRegex(text, r"\| ◆ `orm/django_get` \| wall time \| 🟩🟩🟩🟩 \| -(1\.9|2\.0)% ±")
        self.assertRegex(text, r"\| `orm/select1` \| wall time \| 🟩🟩🟩🟩 \| .* \| 🟩 faster \(screening\) \|")
        self.assertRegex(text, r"\| orm/django_get \| wall \| -(1\.9|2\.0)\d% \[")
        self.assertIn("### Screening: Wall (manual time)", text)
        self.assertRegex(text, r"\| orm/select1 \| -(1\.9|2\.0)\d% \[")

    def test_primary_without_enough_rounds_is_not_adjusted_away(self):
        result = self.run_rounds(0.98, rounds=3, primary=("django_get", "select1"))
        for name in self.BENCHES:
            for m in self.bench(result, name)["metrics"].values():
                self.assertEqual((m["verdict"], m["p_holm"]), ("insufficient rounds", 1.0))

    def test_unmatched_primary_term_is_reported(self):
        result = self.run_rounds(1.0, primary=("django_gte",))
        self.assertEqual(result["unmatched_primary_terms"], ["django_gte"])
        text = ab.render_summary(result, {})
        self.assertIn("matched no benchmark:** `django_gte`", text)
        head = text.split("### ")[0]
        self.assertIn("> ⚠️ **Primary terms matched no benchmark:** `django_gte`.", head)
        self.assertIn("**Verdict: ℹ️ none.** No `primary` term matched a benchmark", head)
        self.assertNotIn("No `primary` benchmark was named", text)
        # A misspelt term next to a matching one is still flagged above a real verdict.
        mixed = ab.render_summary(self.run_rounds(0.98, primary=("django_get", "selct1")), {})
        head = mixed.split("### ")[0]
        self.assertIn("> ⚠️ **Primary terms matched no benchmark:** `selct1`.", head)
        self.assertIn("- 🟩 faster: `orm/django_get` wall time", head)

    def test_summary_renders_signed_percentages(self):
        result = self.run_rounds(0.98)
        text = ab.render_summary(result, {"candidate_commit": "abc"})
        self.assertRegex(text, r"\| orm/django_get \| -(1\.9|2\.0)\d% \[")
        self.assertIn("| improved |", text)
        self.assertIn("With 4 screening tests at 95%", text)
        self.assertNotIn("Gap to msodbcsql", text)
        self.assertIn("**Verdict: ℹ️ none.**", text)
        self.assertTrue(math.isfinite(result["benchmarks"][0]["metrics"]["wall"]["ab"]["mde_pct"]))


if __name__ == "__main__":
    unittest.main()
