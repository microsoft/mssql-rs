# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Measure the same registered candidate in both MARS modes. Does not install drivers."""

import argparse
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--benchmark", type=Path, required=True)
    parser.add_argument("--driver", default=os.environ.get("ODBC_BENCH_DRIVER"))
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--scenario", action="append", help="repeat to select paired scenarios")
    parser.add_argument("--repetitions", type=int)
    parser.add_argument("--smoke", action="store_true",
                        help="one short latency OFF/ON pair and ON-only overlap; no timing verdict")
    parser.add_argument("--collect-only", action="store_true", help="lab writes one combined report")
    parser.add_argument("--no-fail-on-regression", action="store_true")
    args = parser.parse_args()
    if args.smoke and (args.scenario or args.repetitions is not None or args.collect_only):
        parser.error("--smoke fixes the scenario, repetitions and validation")
    if args.repetitions is None:
        args.repetitions = 1 if args.smoke else 5
    if not args.driver or args.repetitions < 1:
        parser.error("a registered --driver and positive --repetitions are required")
    exe = args.benchmark.resolve()
    catalog = {}
    for line in subprocess.check_output([exe, "--odbc-list-workloads"], text=True).splitlines():
        scenario, name = line.split("\t")
        catalog.setdefault(scenario, []).append(name)
    if len(catalog.get("mars_overlap", [])) != 1:
        parser.error("native catalog must contain exactly one mars_overlap workload")
    paired = [s for s in catalog if s != "mars_overlap"]
    selected = ["latency"] if args.smoke else args.scenario or paired
    if not selected or len(set(selected)) != len(selected) or set(selected) - set(paired):
        parser.error(f"select distinct paired scenarios from {paired}")

    raw = args.output_dir / ("mars-smoke" if args.smoke else "mars")
    raw.mkdir(parents=True, exist_ok=True)
    run_id = uuid.uuid4().hex
    manifest = raw / "run.json"
    # A failed run must not leave the previous run's completion manifest usable.
    manifest.unlink(missing_ok=True)
    if args.smoke:
        (raw / "smoke.json").unlink(missing_ok=True)
    env = dict(os.environ, ODBC_BENCH_DRIVER=args.driver, ODBC_BENCH_WRITE_MODE="parameter_array",
               ODBC_BENCH_PACKET_SIZE_KEYWORD="PacketSize")
    if args.smoke:
        env["ODBC_BENCH_CALLS"] = "4"

    def leg(scenario, mode, round_no, position, path):
        print(f">>> {scenario}: {args.driver}, MARS {mode}, round {round_no}, "
              f"position {position}", flush=True)
        path.unlink(missing_ok=True)
        subprocess.run(
            [exe, f"--benchmark_repetitions={args.repetitions}",
             f"--benchmark_context=odbc_run={run_id},odbc_round={round_no},odbc_position={position}",
             f"--benchmark_out={path}", "--benchmark_out_format=json"],
            env=dict(env, ODBC_BENCH_SCENARIO=scenario, ODBC_BENCH_MARS=mode),
            check=True,
        )
        if not path.is_file() or path.stat().st_size == 0:
            raise RuntimeError(f"native benchmark produced no raw results: {path}")

    for round_no in range(1, 2 if args.smoke else 5):
        directory = raw / f"round{round_no}"
        directory.mkdir(exist_ok=True)
        for index, scenario in enumerate(selected):
            modes = ("off", "on") if (round_no + index) % 2 else ("on", "off")
            for position, mode in enumerate(modes, 1):
                leg(scenario, mode, round_no, position, directory / f"{scenario}-{mode}.json")
    leg("mars_overlap", "on", 0, 1, raw / "overlap-on.json")
    manifest.write_text(json.dumps({
        "run": run_id, "driver": args.driver, "repetitions": args.repetitions, "catalog": catalog,
        "profile": "smoke" if args.smoke else "lab",
        # Selects this host's per-workload MARS allowances when the comparator runs elsewhere.
        "host_os": {"win32": "windows", "darwin": "macos"}.get(
            sys.platform, "linux" if sys.platform.startswith("linux") else sys.platform),
    }, indent=2) + "\n", encoding="utf-8")
    if args.collect_only:
        return 0
    comparator = Path(__file__).resolve().parents[2] / ".pipeline" / "scripts" / "compare-odbc-benchmarks.py"
    if args.smoke:
        # Reuse the mandatory mode, catalog, counter and overlap checks without
        # feeding one PR sample into the four-pair regression classifier.
        compare_mars = runpy.run_path(str(comparator))["compare_mars"]
        report = compare_mars(raw, selected, args.repetitions, smoke=True)
        (raw / "smoke.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print("ODBC MARS smoke passed; no performance verdict.")
        return 0
    arguments = ["--mars-dir", str(raw), "--output-dir", str(args.output_dir),
                 "--repetitions", str(args.repetitions)]
    for scenario in selected:
        arguments.extend(["--mars-scenario", scenario])
    if args.no_fail_on_regression:
        arguments.append("--no-fail-on-regression")
    return subprocess.run([sys.executable, comparator, *arguments], check=False).returncode


if __name__ == "__main__":
    sys.exit(main())
