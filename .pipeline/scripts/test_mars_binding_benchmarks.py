# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Check binding benchmark evidence handling without a database."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


path = Path(__file__).resolve().parents[2] / "scripts" / "run_mars_binding_benchmarks.py"
spec = importlib.util.spec_from_file_location("mars_binding_runner", path)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class BindingEvidenceTests(unittest.TestCase):
    def test_matched_ids_and_direction_of_overhead(self):
        pair = runner.summarize_pair({"stream": 2, "fetch": 10}, {"fetch": 5, "stream": 3}, False)
        self.assertEqual(pair["stream"], {"off_seconds": 2, "on_seconds": 3, "on_over_off": 1.5})
        self.assertEqual(pair["fetch"]["on_over_off"], 0.5)
        for off, on in [({}, {}), ({"fetch": 1}, {"stream": 1})]:
            with self.subTest(off=off, on=on), self.assertRaisesRegex(ValueError, "unmatched"):
                runner.summarize_pair(off, on, True)

    def test_smoke_is_evidence_of_work_not_a_performance_verdict(self):
        self.assertEqual(runner.summarize_pair({"fetch": None}, {"fetch": None}, True),
                         {"completed": ["fetch"]})

    def test_criterion_consumes_actual_iterations_and_rejects_partial_data(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            sample = root / "stream" / "measured"
            sample.mkdir(parents=True)
            (sample / "benchmark.json").write_text('{"full_id":"stream"}', encoding="utf-8")
            raw = sample / "sample.json"
            raw.write_text(json.dumps({"times": [6e9] * 10, "iters": [3] * 10}), encoding="utf-8")
            self.assertEqual(runner.criterion_samples(root), {"stream": [2.0] * 10})
            for times, iters in [([1] * 9, [1] * 9), ([1] * 10, [1] * 9),
                                 ([1] * 10, [0] * 10), ([-1] * 10, [1] * 10)]:
                raw.write_text(json.dumps({"times": times, "iters": iters}), encoding="utf-8")
                with self.subTest(times=times, iters=iters), self.assertRaisesRegex(ValueError, "invalid"):
                    runner.criterion_samples(root)
