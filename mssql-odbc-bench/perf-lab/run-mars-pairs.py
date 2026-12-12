# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Measure the same registered candidate in both MARS modes. Does not install drivers.

Rounds 1-4 pair every selected scenario. While the comparator's sequential rule
leaves a workload undecided, its whole scenario runs 4 more rounds, up to 12
(mssql-odbc-bench/perf-lab/mars-gate-policy.md#sequential-decision).
"""

import argparse
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import uuid

COMPARATOR = Path(__file__).resolve().parents[2] / ".pipeline" / "scripts" / "compare-odbc-benchmarks.py"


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
    parser.add_argument("--mars-allowances", type=Path,
                        help="per-workload MARS allowances that plan extensions (default: the repository's)")
    parser.add_argument("--max-pairs", type=int, choices=(4, 8, 12), default=12,
                        help="stop extending at this many pairs; 4 disables extension")
    parser.add_argument("--force-pairs", type=int, choices=(8, 12),
                        help="lab only: extend every scenario to this many pairs")
    args = parser.parse_args()
    if args.smoke and (args.scenario or args.repetitions is not None or args.collect_only
                       or args.mars_allowances or args.max_pairs != 12 or args.force_pairs):
        parser.error("--smoke fixes the scenario, repetitions and validation")
    if args.force_pairs and args.force_pairs > args.max_pairs:
        parser.error("--force-pairs cannot exceed --max-pairs")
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
    compare = runpy.run_path(str(COMPARATOR))
    host = compare["current_host_os"]()
    allowances = None if args.smoke else compare["load_mars_allowances"](
        args.mars_allowances or compare["DEFAULT_MARS_ALLOWANCES"])

    raw = args.output_dir / ("mars-smoke" if args.smoke else "mars")
    raw.mkdir(parents=True, exist_ok=True)
    run_id = uuid.uuid4().hex
    manifest = raw / "run.json"
    # Nothing an earlier run left here may count for this one: a failed run leaves no
    # manifest, and stale rounds cannot join this run's pairs.
    for owned in ("run.json", "run.json.tmp", "overlap-on.json", "smoke.json"):
        (raw / owned).unlink(missing_ok=True)
    for stale in raw.iterdir():
        if stale.is_dir() and re.fullmatch(r"round[0-9]+", stale.name):
            shutil.rmtree(stale)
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

    last_rounds = {scenario: 0 for scenario in selected}

    def measure(rounds, scenarios):
        # Round by round, so an extension stage interleaves its scenarios like rounds 1-4.
        for round_no in rounds:
            directory = raw / f"round{round_no}"
            directory.mkdir(exist_ok=True)
            for scenario in scenarios:
                index = selected.index(scenario)
                modes = ("off", "on") if (round_no + index) % 2 else ("on", "off")
                for position, mode in enumerate(modes, 1):
                    leg(scenario, mode, round_no, position, directory / f"{scenario}-{mode}.json")
                last_rounds[scenario] = round_no

    run = {"run": run_id, "driver": args.driver, "repetitions": args.repetitions, "catalog": catalog}
    stages = []
    if args.smoke:
        measure(range(1, 2), selected)
    else:
        step = compare["MARS_PAIR_STEP"]
        measure(range(1, step + 1), selected)
        while True:
            # The comparator's own rule, on this run's round files only.
            _, stages, _ = compare["mars_stages"](raw, run, selected, last_rounds,
                                                  allowances=allowances, host_os=host)
            stage = stages[-1]
            extending = compare["mars_extending"](stage, selected, args.max_pairs, args.force_pairs)
            print(f">>> after {stage['pairs']} pairs, undecided: {stage['extend'] or 'none'}; "
                  f"extending {extending or 'no scenario'}", flush=True)
            if not extending:
                break
            measure(range(stage["pairs"] + 1, stage["pairs"] + step + 1), extending)
    leg("mars_overlap", "on", 0, 1, raw / "overlap-on.json")
    document = dict(
        run, profile="smoke" if args.smoke else "lab", selected=selected,
        # Selects this host's per-workload MARS allowances when the comparator runs elsewhere.
        host_os=host,
    )
    if not args.smoke:
        document.update(
            rule={"name": compare["MARS_RULE_NAME"], "step": step, "max_pairs": args.max_pairs},
            force_pairs=args.force_pairs, rounds=last_rounds, stages=stages,
            allowances={"sha256": allowances["sha256"], "host": host},
        )
    # Written last and atomically: a manifest means every leg above completed.
    partial = raw / "run.json.tmp"
    partial.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    os.replace(partial, manifest)
    if args.collect_only:
        return 0
    if args.smoke:
        # Reuse the mandatory mode, catalog, counter and overlap checks without
        # feeding one PR sample into the regression classifier.
        report = compare["compare_mars"](raw, selected, args.repetitions, smoke=True)
        (raw / "smoke.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print("ODBC MARS smoke passed; no performance verdict.")
        return 0
    arguments = ["--mars-dir", str(raw), "--output-dir", str(args.output_dir),
                 "--repetitions", str(args.repetitions)]
    for scenario in selected:
        arguments.extend(["--mars-scenario", scenario])
    if args.mars_allowances:
        arguments.extend(["--mars-allowances", str(args.mars_allowances)])
    if args.no_fail_on_regression:
        arguments.append("--no-fail-on-regression")
    return subprocess.run([sys.executable, COMPARATOR, *arguments], check=False).returncode


if __name__ == "__main__":
    sys.exit(main())
