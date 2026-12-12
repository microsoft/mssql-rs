# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Run the existing Rust, Python and JS binding workloads on the same TCP endpoint."""

import argparse
from contextlib import nullcontext
import json
import math
import os
from pathlib import Path
import platform
import secrets
import statistics
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
# The mock records a connection's last frames, such as its FINs, after the client exits.
CLOSE_TIMEOUT_SECONDS = 30
WORKLOADS = {
    "rust": ({"stream_100k_rows", "buffered_100k_rows", "into_row_stream_100k_rows"},
             {"mars_overlap_two_50k_rows"}),
    "python": ({"fetchone", "fetchmany"}, {"overlap_two_fetchmany"}),
    "js": ({"SQL Server Query"}, {"SQL Server overlapping requests"}),
}


def rust_binary():
    cmd = ["cargo", "bench", "--frozen", "-p", "mssql-rs", "--features", "_bench",
           "--bench", "row_streaming", "--no-run", "--message-format=json-render-diagnostics"]
    output = subprocess.check_output(cmd, cwd=ROOT, text=True)
    paths = [
        obj["executable"] for obj in map(json.loads, output.splitlines())
        if obj.get("target", {}).get("name") == "row_streaming" and obj.get("executable")
    ]
    if len(paths) != 1:
        raise ValueError(f"expected one row_streaming benchmark binary, found {len(paths)}")
    return paths[0]


def valid_samples(samples):
    return bool(samples) and all(type(x) in (float, int) and math.isfinite(x) and x > 0 for x in samples)


def criterion_samples(directory):
    result = {}
    for path in directory.glob("**/measured/benchmark.json"):
        name = json.loads(path.read_text(encoding="utf-8"))["full_id"]
        raw = json.loads(path.with_name("sample.json").read_text(encoding="utf-8"))
        times, iters = raw["times"], raw["iters"]
        if (name in result or len(times) < 10 or len(times) != len(iters)
                or not valid_samples(times) or not valid_samples(iters)):
            raise ValueError(f"invalid or duplicate Criterion samples for {name}")
        result[name] = [t / n / 1e9 for t, n in zip(times, iters)]
    return result


def measure(binding, mode, directory, smoke, rust):
    directory.mkdir(parents=True, exist_ok=False)
    expected = WORKLOADS[binding][mode == "overlap"]
    env = os.environ.copy()
    if binding == "rust":
        env.update(BENCH_MARS=mode, CRITERION_HOME=str(directory / "criterion"))
        cmd = [rust, "--test"] if smoke else [rust, "--bench", "--save-baseline", "measured", "--noplot"]
    elif binding == "python":
        cmd = [sys.executable, ROOT / "mssql-py-core" / "benchmarks" / "fetchone_delivery.py",
               "--mars", mode]
        if smoke:
            cmd += ["--rows", "8", "--samples", "1", "--warmups", "0", "--batch-size", "2"]
    else:
        cmd = ["node", ROOT / "mssql-js" / "perf" / "query.mjs", mode]
        if smoke:
            cmd.append("--smoke")

    log = directory / "stdout.txt"
    print(f"{binding}: {mode} -> {directory}", flush=True)
    with log.open("w", encoding="utf-8") as output:
        subprocess.run(cmd, cwd=ROOT, env=env, stdout=output, check=True)
    lines = log.read_text(encoding="utf-8").splitlines()
    if binding == "rust":
        if smoke:
            ids = [line.removeprefix("Testing ") for line in lines if line.startswith("Testing ")]
            if len(ids) != len(set(ids)) or set(ids) != expected:
                raise ValueError(f"{binding}/{mode}: unexpected Criterion smoke IDs: {ids}")
            return dict.fromkeys(ids)
        samples = criterion_samples(directory / "criterion")
    else:
        if not lines:
            raise ValueError(f"{binding}/{mode}: no benchmark output")
        raw = json.loads(lines[-1])
        if binding == "python":
            if raw["configuration"]["mars"] != mode:
                raise ValueError("Python reported the wrong MARS mode")
            samples = {name: data["seconds"] for name, data in raw["results"].items()}
        else:
            if raw["mode"] != mode or {raw["workload"]} != expected:
                raise ValueError("JS reported the wrong MARS mode or workload")
            if smoke:
                if raw.get("smoke") is not True:
                    raise ValueError("missing JS smoke result")
                return dict.fromkeys(expected)
            samples = {raw["workload"]: raw["seconds"]}
    if set(samples) != expected:
        raise ValueError(f"{binding}/{mode}: expected {expected}, received {set(samples)}")
    for name, values in samples.items():
        if not valid_samples(values):
            raise ValueError(f"{binding}/{mode}/{name}: missing or invalid samples")
    return {name: None if smoke else statistics.median(values) for name, values in samples.items()}


def closed_connections(server, prior, leg):
    """The mock connections this leg opened, once the mock has closed each one."""
    deadline = time.monotonic() + CLOSE_TIMEOUT_SECONDS
    while True:
        opened = [c for c in server.get_connections() if c.addr not in prior]
        still_open = [c.addr for c in opened if not c.transport_closed]
        if not still_open:
            return opened
        if time.monotonic() >= deadline:
            raise ValueError(f"{leg}: mock connections still open after the leg ended: {still_open}")
        time.sleep(0.05)


def measure_leg(server, contacts, binding, mode, directory, smoke, rust):
    """measure(), recording (MARS negotiated, distinct SIDs) for each mock connection this leg opened.

    The mock answers some client protocol violations as a server may and only records them,
    so each of the leg's connections must also have none. It records a connection's last
    frames after the client exits, so the check waits until the mock has closed each one.
    """
    prior = {c.addr for c in server.get_connections()} if server is not None else set()
    result = measure(binding, mode, directory, smoke, rust)
    if server is not None:
        opened = closed_connections(server, prior, f"{binding}/{mode}")
        broken = {c.addr: list(c.protocol_violations) for c in opened if c.protocol_violations}
        if broken:
            raise ValueError(f"{binding}/{mode}: mock recorded client protocol violations: {broken}")
        contacts[mode] += sorted((c.mars_negotiated, len(set(c.opened_sids))) for c in opened)
    return result


def summarize_pair(off, on, smoke):
    if not off or off.keys() != on.keys():
        raise ValueError("cannot compare empty or unmatched OFF/ON workload IDs")
    if smoke:
        return {"completed": sorted(off)}
    return {name: {"off_seconds": value, "on_seconds": on[name], "on_over_off": on[name] / value}
            for name, value in off.items()}


def sql_version():
    import mssql_py_core
    sys.path.insert(0, str(ROOT / "mssql-py-core" / "tests"))
    from conftest import get_client_context

    conn = mssql_py_core.PyCoreConnection(get_client_context())
    try:
        cursor = conn.cursor()
        cursor.execute("SELECT CONVERT(varchar(128), SERVERPROPERTY('ProductVersion'))")
        row = cursor.fetchone()
        if not row or not isinstance(row[0], str) or not row[0].strip():
            raise ValueError("benchmark server did not return a SQL Server product version")
        return row[0]
    finally:
        conn.close()


def smoke_fixture(bindings):
    from mssql_mock_tds import PyMockTdsServer

    server = PyMockTdsServer(port=0, tls=True)

    def ints(sql, values):
        server.register_int_rows(sql, ["id"], [[n] for n in values])

    if "rust" in bindings:
        # Preserve the benchmark's row count and four-column shape, not SQL Server timings.
        server.register_int_rows(
            "SELECT id, name, value, created_at FROM #bench_rows",
            ["id", "name", "value", "created_at"], [[n] * 4 for n in range(1, 100001)],
        )
        ints("SELECT id FROM #bench_rows WHERE id <= 50000", range(1, 50001))
        ints("SELECT id FROM #bench_rows WHERE id > 50000", range(50001, 100001))
    if "python" in bindings:
        ints(
            "SELECT TOP (8) CONVERT(int, ROW_NUMBER() OVER (ORDER BY (SELECT NULL))) AS n "
            "FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b ORDER BY n OPTION (MAXDOP 1)",
            range(1, 9),
        )
        for offset in (0, 8):
            ints(f"SELECT TOP (8) {offset} + ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n "
                 "FROM sys.all_objects a CROSS JOIN sys.all_objects b ORDER BY n OPTION (MAXDOP 1)",
                 range(1 + offset, 9 + offset))
    if "js" in bindings:
        ints("SELECT top(4) * FROM sys.columns", range(1, 5))
        for tag, n in (("a", 11), ("b", 21)):
            ints(f"SELECT n FROM (VALUES ({n}),({n+1})) AS {tag}(n) ORDER BY n", [n, n+1])
    return server


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="new directory for raw and summarized results")
    parser.add_argument("--binding", choices=WORKLOADS, action="append", help="repeat to select bindings; default: all")
    parser.add_argument("--smoke", action="store_true", help="check the workloads without a performance verdict")
    parser.add_argument("--fixture", choices=("sql-server", "mock"), default="sql-server",
                        help="start an ephemeral in-tree TLS mock for a driver-independent smoke run")
    args = parser.parse_args()
    if args.fixture == "mock" and not args.smoke:
        parser.error("mock smoke outputs are not SQL Server performance measurements")
    bindings = args.binding or list(WORKLOADS)
    if len(set(bindings)) != len(bindings):
        parser.error("duplicate binding")
    fixture = smoke_fixture(bindings) if args.fixture == "mock" else nullcontext()
    with fixture as server:
        if server is not None:
            os.environ.update(DB_HOST="127.0.0.1", DB_PORT=str(server.port), DB_USERNAME="fixture",
                              SQL_PASSWORD=secrets.token_urlsafe(24), TRUST_SERVER_CERTIFICATE="true",
                              SMOKE_AUTH_MODE="sql_auth", DB_INTEGRATED_SECURITY="false", DB_ENCRYPT="true")
            os.environ.pop("DB_NAMED_PIPE", None)
        run(args, bindings, server)


def run(args, bindings, server):
    if not os.environ.get("DB_HOST"):
        raise ValueError("set DB_HOST to the test TCP endpoint")
    port = os.environ.get("DB_PORT", "1433")
    if not port.isascii() or not port.isdecimal() or not 1 <= int(port) <= 65535:
        raise ValueError("DB_PORT must be from 1 to 65535")
    if os.environ.get("DB_NAMED_PIPE") or os.environ.get("DB_INTEGRATED_SECURITY", "false").lower() != "false":
        raise ValueError("binding comparisons require the shared SQL-auth TCP fixture")
    os.environ["SQL_SERVER"] = f"tcp:{os.environ['DB_HOST']},{port}"
    os.environ["DB_USER"] = os.environ.get("DB_USERNAME", "sa")

    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    report = {
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "dirty": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT)),
        "platform": platform.platform(), "architecture": platform.machine(), "fixture": args.fixture,
        "smoke": args.smoke, "status": "incomplete", "bindings": {},
    }
    summary = out / "summary.json"
    summary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.fixture == "sql-server":
        report["server_version"] = sql_version()
    rust = rust_binary() if "rust" in bindings else None
    # Legs run one at a time: the Python and JS workloads read master's catalog
    # (sys.all_objects, sys.columns) as a row source, which another session's DDL could
    # deadlock (Msg 1205). Keeping that row source keeps earlier baselines comparable.
    for binding in bindings:
        # Per leg, so sessions an ON leg opened one after another cannot stand in for the overlap.
        contacts = {"off": [], "on": [], "overlap": []}
        pairs = []
        orders = [("off", "on")] if args.smoke else [("off", "on"), ("on", "off")]
        for index, order in enumerate(orders, start=1):
            legs = {mode: measure_leg(server, contacts, binding, mode, out / binding / f"pair{index}" / mode,
                                      args.smoke, rust) for mode in order}
            pairs.append({"order": order, "workloads": summarize_pair(legs["off"], legs["on"], args.smoke)})
        overlap = measure_leg(server, contacts, binding, "overlap", out / binding / "overlap", args.smoke, rust)
        report["bindings"][binding] = {"pairs": pairs, "overlap_seconds": overlap}
        if server is not None:
            if (False, 0) not in contacts["off"] or (True, 1) not in contacts["on"] or not any(
                enabled and distinct >= 2 for enabled, distinct in contacts["overlap"]
            ):
                raise ValueError(f"{binding}: mock did not observe OFF, ON and distinct sessions: {contacts}")
            report["bindings"][binding]["mock_negotiated_and_distinct_sids"] = contacts
        summary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    report["status"] = "smoke passed" if args.smoke else "measured (informational)"
    summary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
