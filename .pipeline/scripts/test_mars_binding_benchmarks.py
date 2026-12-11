# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Check binding benchmark evidence handling without a database."""

import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest import mock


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


class MockSmokeEvidenceTests(unittest.TestCase):
    """Each mock check must be met by the connections of the leg it describes."""

    def run_smoke(self, opened):
        """Run one binding's mock smoke; opened maps each leg to its connections' (negotiated, SIDs[, violations])."""
        server = SimpleNamespace(connections=[])
        server.get_connections = lambda: list(server.connections)

        def measure(binding, mode, directory, smoke, rust):
            for negotiated, sids, *violations in opened[mode]:
                server.connections.append(SimpleNamespace(
                    addr=f"127.0.0.1:{50000 + len(server.connections)}",
                    mars_negotiated=negotiated, opened_sids=sids,
                    protocol_violations=violations[0] if violations else [], transport_closed=True))
            return {"fetchone": None}

        env = {"DB_HOST": "127.0.0.1", "DB_PORT": "1433", "DB_INTEGRATED_SECURITY": "false"}
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(runner, "measure", measure), \
                mock.patch.dict(os.environ, env):
            os.environ.pop("DB_NAMED_PIPE", None)
            out = Path(temp) / "out"
            runner.run(SimpleNamespace(out=out, smoke=True, fixture="mock"), ["python"], server)
            return json.loads((out / "summary.json").read_text(encoding="utf-8"))

    def test_each_check_needs_its_own_leg(self):
        cases = {
            # An ON connection that opened a second session after the first, and an overlap that never did.
            "overlap": {"off": [(False, [])], "on": [(True, [0]), (True, [0, 1])], "overlap": [(True, [0])]},
            # The only one-session MARS connection came from the overlap run.
            "on": {"off": [(False, [])], "on": [(True, [0, 1])], "overlap": [(True, [0]), (True, [0, 1])]},
            # The OFF leg negotiated MARS; the ON leg supplied the connection without it.
            "off": {"off": [(True, [0])], "on": [(False, []), (True, [0])], "overlap": [(True, [0, 1])]},
        }
        for leg, opened in cases.items():
            with self.subTest(leg=leg), self.assertRaisesRegex(ValueError, "did not observe"):
                self.run_smoke(opened)

    def test_contacts_are_reported_per_leg(self):
        summary = self.run_smoke({"off": [(False, [])], "on": [(True, [0])], "overlap": [(True, [0, 1])]})
        self.assertEqual(summary["status"], "smoke passed")
        self.assertEqual(summary["bindings"]["python"]["mock_negotiated_and_distinct_sids"],
                         {"off": [[False, 0]], "on": [[True, 1]], "overlap": [[True, 2]]})

    def test_each_leg_fails_on_a_protocol_violation_the_mock_tolerated(self):
        # The mock records a FIN with the wrong SEQNUM and keeps the connection, so
        # the leg's mode and SIDs still look right.
        fin = "SMP FIN SEQNUM 0 on SID 1 is not the last DATA SEQNUM 2 (MC-SMP 2.2.1, 3.1.5.1.3)"
        clean = {"off": [(False, [])], "on": [(True, [0])], "overlap": [(True, [0, 1])]}
        for leg, port in (("off", 50000), ("on", 50001), ("overlap", 50002)):
            opened = dict(clean)
            negotiated, sids = clean[leg][0]
            opened[leg] = [(negotiated, sids, [fin])]
            expected = f"python/{leg}: mock recorded client protocol violations: {{'127.0.0.1:{port}': ['{fin}']}}"
            with self.subTest(leg=leg):
                with self.assertRaises(ValueError) as raised:
                    self.run_smoke(opened)
                self.assertEqual(str(raised.exception), expected)

    def test_each_leg_waits_until_the_mock_closed_its_connections(self):
        # The mock records a connection's last frames, here a FIN with the wrong SEQNUM, after the
        # client process exits: the leg's first two looks find the connection still open.
        fin = "SMP FIN SEQNUM 0 on SID 1 is not the last DATA SEQNUM 2 (MC-SMP 2.2.1, 3.1.5.1.3)"
        connection = SimpleNamespace(addr="127.0.0.1:50000", mars_negotiated=True, opened_sids=[0, 1],
                                     protocol_violations=[], transport_closed=False)
        looks = []

        def get_connections():
            looks.append(None)
            if len(looks) == 4:
                connection.protocol_violations, connection.transport_closed = [fin], True
            return [connection] if len(looks) > 1 else []

        server = SimpleNamespace(get_connections=get_connections)
        with mock.patch.object(runner, "measure", lambda *args: {"overlap_two_fetchmany": None}), \
                self.assertRaises(ValueError) as raised:
            runner.measure_leg(server, {"overlap": []}, "python", "overlap", None, True, None)
        self.assertEqual(str(raised.exception),
                         f"python/overlap: mock recorded client protocol violations: {{'127.0.0.1:50000': ['{fin}']}}")
        self.assertEqual(len(looks), 4)

    def test_a_leg_fails_when_the_mock_never_closes_its_connection(self):
        connection = SimpleNamespace(addr="127.0.0.1:50000", mars_negotiated=False, opened_sids=[],
                                     protocol_violations=[], transport_closed=False)
        server = SimpleNamespace(get_connections=lambda: [connection] if server.looked else [])

        def measure(*args):
            server.looked = True
            return {"fetchone": None}

        server.looked = False
        with mock.patch.object(runner, "measure", measure), mock.patch.object(runner, "CLOSE_TIMEOUT_SECONDS", 0), \
                self.assertRaises(ValueError) as raised:
            runner.measure_leg(server, {"off": []}, "python", "off", None, True, None)
        self.assertEqual(str(raised.exception),
                         "python/off: mock connections still open after the leg ended: ['127.0.0.1:50000']")

    def test_legs_run_one_at_a_time(self):
        # The workloads' catalog row sources deadlock beside another session's DDL.
        server = SimpleNamespace(connections=[])
        server.get_connections = lambda: list(server.connections)
        running, legs = threading.Lock(), []
        opened = {"off": (False, []), "on": (True, [0]), "overlap": (True, [0, 1])}

        def measure(binding, mode, directory, smoke, rust):
            if not running.acquire(blocking=False):
                raise AssertionError(f"{binding}/{mode} started while another leg ran")
            try:
                time.sleep(0.01)
                negotiated, sids = opened[mode]
                server.connections.append(SimpleNamespace(
                    addr=f"127.0.0.1:{50000 + len(server.connections)}",
                    mars_negotiated=negotiated, opened_sids=sids, protocol_violations=[],
                    transport_closed=True))
                legs.append((binding, mode))
                return dict.fromkeys(runner.WORKLOADS[binding][mode == "overlap"])
            finally:
                running.release()

        env = {"DB_HOST": "127.0.0.1", "DB_PORT": "1433", "DB_INTEGRATED_SECURITY": "false"}
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(runner, "measure", measure), \
                mock.patch.object(runner, "rust_binary", lambda: "row_streaming"), \
                mock.patch.dict(os.environ, env):
            os.environ.pop("DB_NAMED_PIPE", None)
            runner.run(SimpleNamespace(out=Path(temp) / "out", smoke=True, fixture="mock"),
                       list(runner.WORKLOADS), server)
        self.assertEqual(legs, [(binding, mode) for binding in runner.WORKLOADS
                                for mode in ("off", "on", "overlap")])
