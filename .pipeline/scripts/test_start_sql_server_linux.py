# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Unit and pipeline-wiring tests for Linux SQL pull overlap and job timeouts.

Runs under `python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v`
in Build_Linux using Python stdlib only (no pytest or PyYAML required).
"""

from __future__ import annotations

import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

try:
    import yaml  # type: ignore[import-not-found]
except ImportError:
    yaml = None

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
TEMPLATES = REPO_ROOT / ".pipeline" / "templates"
VALIDATION_STAGES = TEMPLATES / "validation-stages.yml"
CONTAINER_TEMPLATE = TEMPLATES / "build-template-container.yml"
SCRIPT = HERE / "start-sql-server-linux.sh"
BACKGROUND_SCRIPT = HERE / "background-step.sh"
RUN_BOUNDED_SCRIPT = HERE / "run-bounded.sh"
DOCKER_CARGO_RUN_SCRIPT = HERE / "docker-cargo-run.sh"
BASH = shutil.which("bash")

PR_CONDITION = "and(succeeded(), eq(variables['Build.Reason'], 'PullRequest'))"
STATE_DIR_EXPR = '"$(Agent.TempDirectory)/linux-sql-pull"'


def _parse_job_blocks(yaml_text: str) -> dict[str, dict[str, str]]:
    """Extract top-level scalar fields of every `- job:` entry in a YAML file."""
    lines = yaml_text.splitlines()
    jobs: dict[str, dict[str, str]] = {}
    i = 0
    while i < len(lines):
        match = re.match(r"^(\s*)- job:\s*(\S+)\s*$", lines[i])
        if not match:
            i += 1
            continue
        indent = len(match.group(1))
        job_name = match.group(2)
        field_indent = indent + 2
        fields: dict[str, str] = {"job": job_name}
        i += 1
        while i < len(lines):
            line = lines[i]
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                i += 1
                continue
            cur_indent = len(line) - len(line.lstrip(" "))
            if cur_indent <= indent:
                break
            if cur_indent == field_indent:
                kv = re.match(r"^([A-Za-z0-9_]+):\s*(.*)$", stripped)
                if kv:
                    fields[kv.group(1)] = kv.group(2).strip().strip("'\"")
            i += 1
        jobs[job_name] = fields
    return jobs


def _parse_container_steps(yaml_text: str) -> list[dict[str, object]]:
    """Extract steps (including `${{ if ... }}:` branches) from build-template-container.yml."""
    lines = yaml_text.splitlines()
    steps_start = next(
        idx for idx, line in enumerate(lines) if line.strip() == "steps:"
    )
    steps: list[dict[str, object]] = []

    def parse_step_list(start: int, item_indent: int, branch: str | None) -> int:
        i = start
        while i < len(lines):
            line = lines[i]
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                i += 1
                continue
            cur_indent = len(line) - len(line.lstrip(" "))
            if cur_indent < item_indent:
                return i
            if cur_indent != item_indent or not stripped.startswith("- "):
                i += 1
                continue

            if_match = re.match(r"^- (\$\{\{\s*if\s+[^}]+\}\}):\s*$", stripped)
            if if_match:
                i = parse_step_list(i + 1, item_indent + 2, if_match.group(1))
                continue

            step: dict[str, object] = {"branch": branch, "env": {}}
            field_indent = item_indent + 2
            first = stripped[2:]
            i += 1
            first_kv = re.match(r"^([A-Za-z0-9_]+):\s*(.*)$", first)
            if first_kv:
                key, val = first_kv.group(1), first_kv.group(2)
                if val == "|":
                    block: list[str] = []
                    while i < len(lines):
                        bl = lines[i]
                        if bl.strip() == "":
                            block.append("")
                            i += 1
                            continue
                        bl_indent = len(bl) - len(bl.lstrip(" "))
                        if bl_indent <= field_indent:
                            break
                        block.append(bl[field_indent + 2 :])
                        i += 1
                    step[key] = "\n".join(block)
                else:
                    step[key] = val.strip().strip("'\"")

            while i < len(lines):
                bl = lines[i]
                bstripped = bl.strip()
                if not bstripped or bstripped.startswith("#"):
                    i += 1
                    continue
                bl_indent = len(bl) - len(bl.lstrip(" "))
                if bl_indent < field_indent:
                    break
                if bl_indent == field_indent:
                    kv = re.match(r"^([A-Za-z0-9_]+):\s*(.*)$", bstripped)
                    if kv:
                        key, val = kv.group(1), kv.group(2)
                        i += 1
                        if key == "env":
                            env_map: dict[str, str] = {}
                            while i < len(lines):
                                el = lines[i]
                                estripped = el.strip()
                                if not estripped or estripped.startswith("#"):
                                    i += 1
                                    continue
                                el_indent = len(el) - len(el.lstrip(" "))
                                if el_indent <= field_indent:
                                    break
                                ekv = re.match(r"^([A-Za-z0-9_]+):\s*(.*)$", estripped)
                                if ekv:
                                    env_map[ekv.group(1)] = ekv.group(2).strip().strip("'\"")
                                i += 1
                            step["env"] = env_map
                            continue
                        if val == "|":
                            block = []
                            while i < len(lines):
                                sl = lines[i]
                                if sl.strip() == "":
                                    block.append("")
                                    i += 1
                                    continue
                                sl_indent = len(sl) - len(sl.lstrip(" "))
                                if sl_indent <= field_indent:
                                    break
                                block.append(sl[field_indent + 2 :])
                                i += 1
                            step[key] = "\n".join(block)
                            continue
                        step[key] = val.strip().strip("'\"")
                        continue
                i += 1
            steps.append(step)
        return i

    parse_step_list(steps_start + 1, 0, None)
    return steps


def _script_default(name: str) -> int:
    text = SCRIPT.read_text(encoding="utf-8")
    match = re.search(rf"^{name}=\$\{{{name}:-([0-9]+)\}}$", text, re.MULTILINE)
    if not match:
        raise AssertionError(f"Default for {name} not found in {SCRIPT}")
    return int(match.group(1))


class PipelineTimeoutAndWiringTests(unittest.TestCase):
    def test_script_has_lf_line_endings(self) -> None:
        raw = SCRIPT.read_bytes()
        self.assertNotIn(b"\r", raw, "Bash script must use LF line endings")
        self.assertTrue(raw.startswith(b"#!/bin/bash\n"))

    def test_build_jobs_approaching_60m_have_explicit_timeouts(self) -> None:
        text = VALIDATION_STAGES.read_text(encoding="utf-8")
        jobs = _parse_job_blocks(text)
        expected = {
            "Build_Windows": 90,
            "Build_Linux": 90,
            "Build_Linux_ARM": 90,
            "Build_MacOS": 90,
        }
        for job_name, expected_minutes in expected.items():
            self.assertIn(job_name, jobs)
            self.assertIn(
                "timeoutInMinutes",
                jobs[job_name],
                f"{job_name} must not fall back to the default 60m timeout",
            )
            self.assertEqual(int(jobs[job_name]["timeoutInMinutes"]), expected_minutes)

        if yaml is not None:
            doc = yaml.safe_load(text)
            build_stage = next(s for s in doc["stages"] if s.get("stage") == "Build")
            yaml_jobs = {
                j["job"]: j for j in build_stage["jobs"] if isinstance(j, dict) and "job" in j
            }
            for job_name, expected_minutes in expected.items():
                self.assertEqual(yaml_jobs[job_name].get("timeoutInMinutes"), expected_minutes)

    def test_build_linux_discovers_pipeline_script_unittests_before_container_build(self) -> None:
        text = VALIDATION_STAGES.read_text(encoding="utf-8")
        build_linux_pos = text.index("- job: Build_Linux\n")
        build_arm_pos = text.index("- job: Build_Linux_ARM\n")
        linux_block = text[build_linux_pos:build_arm_pos]
        discover_cmd = "python3 -m unittest discover -s .pipeline/scripts -p 'test_*.py' -v"
        self.assertIn(discover_cmd, linux_block)
        self.assertLess(
            linux_block.index(discover_cmd),
            linux_block.index("template: build-template-container.yml"),
        )

    def test_x64_overlaps_sql_pull_and_skips_sql_on_non_pr(self) -> None:
        text = CONTAINER_TEMPLATE.read_text(encoding="utf-8")
        self.assertNotIn("Setup SQL Server in Docker", text)
        self.assertNotIn("sleep 10", text)

        steps = _parse_container_steps(text)
        if yaml is not None:
            # Anchor our stdlib parser against PyYAML when available.
            parsed_yaml = yaml.safe_load(text)
            yaml_flat: list[tuple[str | None, str | None, str | None]] = []
            for entry in parsed_yaml["steps"]:
                if len(entry) == 1 and next(iter(entry)).startswith("${{ if "):
                    br, inner = next(iter(entry.items()))
                    for item in inner:
                        yaml_flat.append((br, item.get("displayName"), item.get("condition")))
                else:
                    yaml_flat.append((None, entry.get("displayName"), entry.get("condition")))
            stdlib_flat = [
                (s.get("branch"), s.get("displayName"), s.get("condition")) for s in steps
            ]
            self.assertEqual(stdlib_flat, yaml_flat)

        def find_step(display_name: str, branch: str | None = None) -> tuple[int, dict[str, object]]:
            matches = [
                (idx, step)
                for idx, step in enumerate(steps)
                if step.get("displayName") == display_name
                and (branch is None or step.get("branch") == branch)
            ]
            self.assertEqual(
                len(matches),
                1,
                f"Expected 1 step {display_name!r} (branch={branch!r}), found {len(matches)}",
            )
            return matches[0]

        x64 = "${{ if ne(parameters.architecture, 'ARM64') }}"
        idx_relocate, _ = find_step("Relocate Docker storage to work folder disk")
        idx_pull_build, _ = find_step("Pull build image")
        idx_certs, certs = find_step("Prepare certs and docker network")
        idx_bg_start, bg_start = find_step("Start SQL Server image pull in background", x64)
        idx_build, _ = find_step("Build in Container")
        idx_clippy, _ = find_step("Run Clippy")
        idx_fmt, _ = find_step("Check Format")
        idx_bg_wait, bg_wait = find_step("Wait for SQL Server image pull", x64)
        idx_sql_start, sql_start = find_step("Start SQL Server in Docker", x64)
        idx_tests, _ = find_step("Run Tests and Coverage", x64)
        idx_odbc, _ = find_step("Run ODBC e2e tests (with msodbcsql parity comparison)", x64)
        idx_cleanup, cleanup = find_step("Cleanup Docker resources")

        order = [
            idx_relocate,
            idx_pull_build,
            idx_certs,
            idx_bg_start,
            idx_build,
            idx_clippy,
            idx_fmt,
            idx_bg_wait,
            idx_sql_start,
            idx_tests,
            idx_odbc,
            idx_cleanup,
        ]
        self.assertEqual(order, sorted(order))

        # Certs + network stay unconditional so non-PR Build in Container still works.
        self.assertIsNone(certs["branch"])
        self.assertNotIn("condition", certs)

        # Non-PR x64 runs skip SQL pull and startup altogether.
        for step in (bg_start, bg_wait, sql_start):
            self.assertEqual(step.get("condition"), PR_CONDITION)

        # Pull step never handles SQL_PASSWORD; start step passes it only via env:.
        self.assertEqual(bg_start["env"], {})
        self.assertNotIn("SQL_PASSWORD", str(bg_start.get("script", "")))
        self.assertEqual(sql_start["env"], {"SQL_PASSWORD": "$(SQL_PASSWORD)"})
        self.assertNotIn("$(SQL_PASSWORD)", str(sql_start.get("script", "")))

        # All three background-step.sh actions share the exact same state directory.
        self.assertIn(
            f"bash .pipeline/scripts/background-step.sh start {STATE_DIR_EXPR}",
            str(bg_start["script"]),
        )
        self.assertIn("bash .pipeline/scripts/start-sql-server-linux.sh pull", str(bg_start["script"]))
        self.assertIn("bash .pipeline/scripts/start-sql-server-linux.sh start", str(sql_start["script"]))

        wait_script = str(bg_wait["script"]).strip()
        wait_match = re.fullmatch(
            rf"bash \.pipeline/scripts/background-step\.sh wait {re.escape(STATE_DIR_EXPR)} ([0-9]+)",
            wait_script,
        )
        self.assertIsNotNone(wait_match, f"Unexpected wait command: {wait_script!r}")
        wait_seconds = int(wait_match.group(1))

        # Inner script budgets must nest cleanly inside background-step wait and step timeouts.
        pull_budget = _script_default("PULL_BUDGET_SECONDS")
        self.assertGreaterEqual(pull_budget, 1500)
        self.assertGreaterEqual(wait_seconds, pull_budget + 60)
        self.assertGreater(int(str(bg_wait["timeoutInMinutes"])) * 60, wait_seconds)

        ready_timeout = _script_default("READY_TIMEOUT_SECONDS")
        start_attempts = _script_default("MAX_START_ATTEMPTS")
        start_budget = _script_default("START_BUDGET_SECONDS")
        diag_timeout = _script_default("DIAGNOSTICS_TIMEOUT_SECONDS")
        cleanup_timeout = _script_default("CLEANUP_TIMEOUT_SECONDS")
        self.assertGreaterEqual(start_attempts, 2)
        self.assertGreaterEqual(start_budget, start_attempts * ready_timeout)
        # Outer step timeout must cover the full start budget plus bounded
        # final diagnostics (ps + inspect + logs) and cleanup (sqlserver + hold).
        self.assertGreater(
            int(str(sql_start["timeoutInMinutes"])) * 60,
            start_budget + 3 * diag_timeout + 2 * cleanup_timeout,
        )

        # Cleanup always stops any unfinished pull before tearing down containers/network.
        self.assertEqual(cleanup.get("condition"), "always()")
        cleanup_script = str(cleanup["script"])
        stop_cmd = f"bash .pipeline/scripts/background-step.sh stop {STATE_DIR_EXPR}"
        self.assertIn(stop_cmd, cleanup_script)
        self.assertIn("docker rm -f sqlserver-image-hold || true", cleanup_script)
        self.assertLess(cleanup_script.index(stop_cmd), cleanup_script.index("docker stop sqlserver"))
        self.assertLess(
            cleanup_script.index(stop_cmd),
            cleanup_script.index("docker rm -f sqlserver-image-hold"),
        )

    def test_arm64_overlaps_sql_host_poll_behind_build_clippy_format(self) -> None:
        steps = _parse_container_steps(CONTAINER_TEMPLATE.read_text(encoding="utf-8"))
        arm64 = "${{ if eq(parameters.architecture, 'ARM64') }}"

        def idx_of(display_name: str, branch: str | None = None) -> int:
            matches = [
                idx
                for idx, step in enumerate(steps)
                if step.get("displayName") == display_name
                and (branch is None or step.get("branch") == branch)
            ]
            self.assertEqual(len(matches), 1, f"Expected 1 {display_name!r} ({branch!r})")
            return matches[0]

        idx_certs = idx_of("Prepare certs and docker network")
        idx_build = idx_of("Build in Container")
        idx_clippy = idx_of("Run Clippy")
        idx_fmt = idx_of("Check Format")
        idx_poll = idx_of("Wait for cross-pool SQL host endpoint and credential", arm64)
        idx_tests = idx_of("Run Tests and Coverage", arm64)
        idx_teardown = idx_of("Publish teardown sentinel (release SQL host)", arm64)

        self.assertEqual(
            [idx_certs, idx_build, idx_clippy, idx_fmt, idx_poll, idx_tests, idx_teardown],
            sorted([idx_certs, idx_build, idx_clippy, idx_fmt, idx_poll, idx_tests, idx_teardown]),
        )
        self.assertEqual(steps[idx_poll].get("condition"), PR_CONDITION)


# Mock `docker` CLI driven by environment variables and state files under $MOCK_STATE.
# Tracks container references under $MOCK_STATE/containers/<name> so
# `docker image prune -af` truthfully deletes unreferenced images while
# preserving images pinned by a running or created container.
_MOCK_DOCKER = r"""#!/bin/bash
set -euo pipefail
state="${MOCK_STATE:?}"
mkdir -p "$state/containers"
printf '%s\0' "$@" >> "$state/calls.bin"
printf '\n' >> "$state/calls.bin"
printf '%s\n' "$*" >> "$state/calls.txt"

cmd="${1:-}"
shift || true

next_count() {
  local f="$state/count_$1" n=0
  if [ -f "$f" ]; then n=$(cat "$f"); fi
  n=$((n + 1))
  echo "$n" > "$f"
  echo "$n"
}

advance_clock() {
  local delta=$1 cur
  if [ "$delta" -gt 0 ] && [ -f "$state/clock" ]; then
    cur=$(cat "$state/clock")
    printf '%s\n' $((cur + delta)) > "$state/clock.tmp.$$"
    mv -f "$state/clock.tmp.$$" "$state/clock"
  fi
}

case "$cmd" in
  info)
    printf '/mock-docker-root\n'
    exit 0
    ;;
  pull)
    n=$(next_count pull)
    if [ "${MOCK_PULL_HANG_SECONDS:-0}" -gt 0 ]; then
      bash -c "
        trap '' TERM
        echo \$\$ > '$state/pull-child.pid.tmp'
        mv '$state/pull-child.pid.tmp' '$state/pull-child.pid'
        sleep '${MOCK_PULL_HANG_SECONDS}'
        echo escaped > '$state/escaped'
      " &
      wait
    fi
    if [ "${MOCK_PULL_SLEEP_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_PULL_SLEEP_SECONDS}"
    fi
    fail_before="${MOCK_PULL_FAIL_BEFORE:-0}"
    if [ "$n" -le "$fail_before" ]; then
      echo "Error response from daemon: transient pull failure #$n" >&2
      exit "${MOCK_PULL_FAIL_EXIT:-1}"
    fi
    echo "Status: Downloaded newer image for $1"
    touch "$state/image_present"
    exit 0
    ;;
  create)
    n=$(next_count create)
    if [ "${MOCK_CREATE_TIMEOUT_ADVANCE:-0}" -gt 0 ]; then
      advance_clock "$MOCK_CREATE_TIMEOUT_ADVANCE"
      exit 124
    fi
    cname=""
    pull_policy=""
    args=("$@")
    idx=0
    while [ "$idx" -lt "${#args[@]}" ]; do
      case "${args[$idx]}" in
        --name)
          cname="${args[$((idx + 1))]}"
          idx=$((idx + 2))
          ;;
        --pull=*)
          pull_policy="${args[$idx]#--pull=}"
          idx=$((idx + 1))
          ;;
        *)
          idx=$((idx + 1))
          ;;
      esac
    done
    if [ "${MOCK_CREATE_FAIL_BEFORE:-0}" -ge "$n" ]; then
      echo "Error response from daemon: create failed #$n" >&2
      exit 1
    fi
    if [ "$pull_policy" = "never" ] && [ ! -f "$state/image_present" ]; then
      echo "Unable to find image locally" >&2
      exit 125
    fi
    img="${args[$((${#args[@]} - 1))]}"
    [ -n "$cname" ] && echo "$img" > "$state/containers/$cname"
    echo "mock-created-$cname"
    exit 0
    ;;
  version)
    if [ "${MOCK_VERSION_TIMEOUT_ADVANCE:-0}" -gt 0 ]; then
      advance_clock "$MOCK_VERSION_TIMEOUT_ADVANCE"
      sleep 30
    fi
    echo "28.1.0"
    exit 0
    ;;
  image)
    if [ "${1:-}" = "inspect" ]; then
      if [ "${MOCK_IMAGE_INSPECT_HANG_SECONDS:-0}" -gt 0 ]; then
        sleep "${MOCK_IMAGE_INSPECT_HANG_SECONDS}"
        exit 1
      fi
      [ -f "$state/image_present" ] && exit 0
      echo "Error: No such image: ${2:-}" >&2
      exit 1
    elif [ "${1:-}" = "prune" ]; then
      touch "$state/prune_called"
      sql_pinned=0
      for ref in "$state"/containers/*; do
        if [ -f "$ref" ] && grep -Fq "mcr.microsoft.com/mssql/server" "$ref"; then
          sql_pinned=1
          break
        fi
      done
      if [ "$sql_pinned" -eq 0 ]; then
        rm -f "$state/image_present"
      fi
      exit 0
    fi
    ;;
  network)
    if [ "${1:-}" = "inspect" ]; then
      [ -f "$state/network_present" ] && exit 0
      echo "Error: No such network: ${2:-}" >&2
      exit 1
    fi
    ;;
  rm)
    if [ "${MOCK_RM_HANG_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_RM_HANG_SECONDS}"
      exit 1
    fi
    if [ "${MOCK_CLEANUP_RM_HANG_SECONDS:-0}" -gt 0 ] && [ -f "$state/run_attempt" ]; then
      sleep "${MOCK_CLEANUP_RM_HANG_SECONDS}"
      exit 1
    fi
    target=""
    for arg in "$@"; do
      case "$arg" in
        -f|--force) ;;
        *) target="$arg" ;;
      esac
    done
    if [ -n "$target" ]; then
      rm -f "$state/containers/$target"
      if [ "$target" = "sqlserver" ]; then
        rm -f "$state/container_running"
        touch "$state/container_removed"
      fi
    fi
    exit 0
    ;;
  run)
    # Non-SQL container runs (e.g. from real docker-cargo-run.sh) succeed cleanly.
    is_sql=0
    cname=""
    pull_policy=""
    args=("$@")
    idx=0
    while [ "$idx" -lt "${#args[@]}" ]; do
      case "${args[$idx]}" in
        --name)
          cname="${args[$((idx + 1))]}"
          idx=$((idx + 2))
          ;;
        --pull=*)
          pull_policy="${args[$idx]#--pull=}"
          idx=$((idx + 1))
          ;;
        *mcr.microsoft.com/mssql/server*)
          is_sql=1
          idx=$((idx + 1))
          ;;
        *)
          idx=$((idx + 1))
          ;;
      esac
    done
    if [ "$is_sql" -eq 0 ]; then
      exit 0
    fi
    n=$(next_count run)
    if [ "${MOCK_RUN_HANG_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_RUN_HANG_SECONDS}"
      exit 1
    fi
    if [ "${MOCK_RUN_SLEEP_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_RUN_SLEEP_SECONDS}"
    fi
    advance_clock "${MOCK_RUN_CLOCK_ADVANCE:-0}"
    if [ "$pull_policy" = "never" ] && [ ! -f "$state/image_present" ]; then
      echo "Unable to find image locally" >&2
      exit 125
    fi
    if [ "${MOCK_RUN_FAIL_ATTEMPTS:-0}" -ge "$n" ]; then
      echo "docker: Error response from daemon: run failed #$n" >&2
      exit 125
    fi
    rm -f "$state/container_removed"
    [ -n "$cname" ] && echo "mcr.microsoft.com/mssql/server:2025-latest" > "$state/containers/$cname"
    echo "$n" > "$state/run_attempt"
    echo "true" > "$state/container_running"
    echo "mock-container-id-$n"
    exit 0
    ;;
  inspect)
    if [ "${1:-}" = "-f" ] && [ "${2:-}" = "{{.State.Running}}" ]; then
      run_attempt=$(cat "$state/run_attempt" 2>/dev/null || echo 0)
      crash_until="${MOCK_CRASH_UNTIL_ATTEMPT:-0}"
      if [ "$run_attempt" -le "$crash_until" ] && [ "$run_attempt" -gt 0 ]; then
        echo "false"
        exit 0
      fi
      cat "$state/container_running" 2>/dev/null || echo "false"
      exit 0
    fi
    echo "status=exited exit=1 oom=false error=mock"
    exit 0
    ;;
  exec)
    n=$(next_count exec)
    if [ "${MOCK_EXEC_HANG_SECONDS:-0}" -gt 0 ]; then
      hang_until="${MOCK_EXEC_HANG_UNTIL:-0}"
      if [ "$hang_until" -eq 0 ] || [ "$n" -le "$hang_until" ]; then
        sleep "${MOCK_EXEC_HANG_SECONDS}"
        exit 1
      fi
    fi
    if [ "${MOCK_EXEC_SLEEP_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_EXEC_SLEEP_SECONDS}"
    fi
    advance_clock "${MOCK_EXEC_CLOCK_ADVANCE:-0}"
    fail_probes="${MOCK_EXEC_FAIL_BEFORE:-0}"
    if [ "$n" -le "$fail_probes" ]; then
      echo "Sqlcmd: Error: Connection refused (probe #$n)" >&2
      exit 1
    fi
    echo "1"
    exit 0
    ;;
  ps)
    echo "CONTAINER ID   IMAGE   STATUS   NAMES"
    exit 0
    ;;
  logs)
    if [ "${MOCK_LOGS_HANG_SECONDS:-0}" -gt 0 ]; then
      sleep "${MOCK_LOGS_HANG_SECONDS}"
      exit 1
    fi
    echo "SQL Server mock log output"
    exit 0
    ;;
esac
echo "Unexpected mock docker invocation: $cmd $*" >&2
exit 99
"""


def _require_bash(test: unittest.TestCase) -> str:
    if BASH is None:
        if sys.platform.startswith("linux"):
            test.fail("Bash is required on Linux CI to verify start-sql-server-linux.sh")
        test.skipTest("Bash is required")
    return BASH


def _test_password() -> str:
    return "Aa1!" + secrets.token_hex(11)


class StartSqlServerLinuxScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="sql-linux-test-")
        self.root = Path(self._tmp.name)
        self.scripts = self.root / "scripts"
        self.scripts.mkdir()
        for src in (SCRIPT, BACKGROUND_SCRIPT, RUN_BOUNDED_SCRIPT, DOCKER_CARGO_RUN_SCRIPT):
            dst = self.scripts / src.name
            shutil.copyfile(src, dst)
            dst.chmod(0o755)

        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        mock_docker = self.bin_dir / "docker"
        mock_docker.write_text(_MOCK_DOCKER, encoding="utf-8", newline="\n")
        mock_docker.chmod(0o755)

        self.state = self.root / "mock-state"
        self.state.mkdir()

        self.workspace = self.root / "workspace"
        (self.workspace / "conf").mkdir(parents=True)
        (self.workspace / "conf" / "mssql.conf").write_text("[network]\n", encoding="utf-8")
        (self.workspace / "mssql.pem").write_text("CERT", encoding="utf-8")
        (self.workspace / "mssql.key").write_text("KEY", encoding="utf-8")

    def _enable_mock_clock(self, initial_epoch: int = 1000) -> None:
        """Install a deterministic `date +%s` shim backed by $MOCK_STATE/clock."""
        (self.state / "clock").write_text(f"{initial_epoch}\n", encoding="utf-8", newline="\n")
        mock_date = self.bin_dir / "date"
        mock_date.write_text(
            "#!/bin/bash\n"
            'if [ "${1:-}" = "+%s" ] && [ -f "${MOCK_STATE:?}/clock" ]; then\n'
            '  for _ in 1 2 3 4 5; do\n'
            '    val=$(cat "$MOCK_STATE/clock" 2>/dev/null || true)\n'
            '    if [[ "$val" =~ ^[0-9]+$ ]]; then\n'
            '      printf "%s\\n" "$val"\n'
            '      exit 0\n'
            '    fi\n'
            '    sleep 0.01\n'
            '  done\n'
            '  exit 1\n'
            'fi\n'
            'exec /usr/bin/date "$@"\n',
            encoding="utf-8",
            newline="\n",
        )
        mock_date.chmod(0o755)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_bash(
        self,
        command: str,
        *,
        extra_env: dict[str, str] | None = None,
        timeout: int = 60,
    ) -> subprocess.CompletedProcess[str]:
        bash = _require_bash(self)
        env = dict(os.environ)
        for key in list(env):
            if key.startswith((
                "SQL_", "PULL_", "READY_", "MAX_", "MIN_", "START_", "PROBE_",
                "DOCKER_OP_", "DIAGNOSTICS_", "CLEANUP_", "MOCK_", "RUN_BOUNDED_",
            )):
                env.pop(key, None)
        # Keep mocked docker calls off run_bounded's production 2s poll / 5s kill-grace
        # floors so Build_Linux's serial helper-test step completes in seconds.
        env["RUN_BOUNDED_POLL_SECONDS"] = "0.05"
        env["RUN_BOUNDED_KILL_GRACE_SECONDS"] = "0.2"
        if extra_env:
            env.update(extra_env)
        wrapper = self.root / f"invoke-{secrets.token_hex(4)}.sh"
        # Use $PWD inside Bash so Windows Git Bash / WSL avoid drive-letter colons in PATH.
        wrapper.write_text(
            'export PATH="$PWD/bin:$PATH"\n'
            'export MOCK_STATE="$PWD/mock-state"\n'
            'export SQL_WORKSPACE="$PWD/workspace"\n'
            f"{command}\n",
            encoding="utf-8",
            newline="\n",
        )
        return subprocess.run(
            [bash, wrapper.name],
            cwd=self.root,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )

    def _docker_calls(self) -> list[list[str]]:
        calls_file = self.state / "calls.bin"
        if not calls_file.exists():
            return []
        records = []
        for raw_line in calls_file.read_bytes().split(b"\n"):
            if not raw_line:
                continue
            parts = [p.decode("utf-8") for p in raw_line.split(b"\0") if p]
            if parts:
                records.append(parts)
        return records

    def test_usage_rejects_invalid_arguments(self) -> None:
        for args in ("", "unknown", "pull extra"):
            res = self._run_bash(f"bash scripts/start-sql-server-linux.sh {args}")
            self.assertEqual(res.returncode, 2, (args, res.stdout, res.stderr))
            self.assertIn("usage:", res.stderr)
            self.assertEqual(self._docker_calls(), [])

    def test_rejects_invalid_numeric_env_overrides(self) -> None:
        cases = [
            ("pull", {"PULL_BUDGET_SECONDS": "0"}),
            ("pull", {"MAX_PULL_ATTEMPTS": "abc"}),
            ("pull", {"PULL_RETRY_DELAY_SECONDS": "-1"}),
            ("pull", {"SQL_CONTAINER": "sqlserver", "SQL_IMAGE_HOLD_CONTAINER": "sqlserver"}),
            ("pull", {"DOCKER_OP_TIMEOUT_SECONDS": "0"}),
            ("start", {"SQL_PASSWORD": _test_password(), "SQL_HOST_PORT": "0"}),
            ("start", {"SQL_PASSWORD": _test_password(), "SQL_HOST_PORT": "65536"}),
            ("start", {"SQL_PASSWORD": _test_password(), "READY_TIMEOUT_SECONDS": "10s"}),
            ("start", {"SQL_PASSWORD": _test_password(), "DIAGNOSTICS_TIMEOUT_SECONDS": "0"}),
            ("start", {"SQL_PASSWORD": _test_password(), "CLEANUP_TIMEOUT_SECONDS": "0"}),
        ]
        for action, overrides in cases:
            res = self._run_bash(
                f"bash scripts/start-sql-server-linux.sh {action}",
                extra_env=overrides,
            )
            self.assertEqual(res.returncode, 2, (action, overrides, res.stdout, res.stderr))
            self.assertEqual(self._docker_calls(), [])

    def test_pull_succeeds_first_attempt(self) -> None:
        res = self._run_bash("bash scripts/start-sql-server-linux.sh pull")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        calls = self._docker_calls()
        self.assertEqual(calls[0], ["pull", "mcr.microsoft.com/mssql/server:2025-latest"])
        self.assertIn(
            [
                "create",
                "--pull=never",
                "--name",
                "sqlserver-image-hold",
                "mcr.microsoft.com/mssql/server:2025-latest",
            ],
            calls,
        )
        self.assertIn("attempt 1/5", res.stdout)
        self.assertFalse(any(call[0] == "version" for call in calls))
        self.assertTrue((self.state / "image_present").exists())
        self.assertTrue((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_pull_pin_timeout_logs_docker_daemon_response_without_retrying(self) -> None:
        for create, version, expected in (("3", "0", 0), ("3", "3", 124), ("59", "1", 124), ("60", "0", None)):
            with self.subTest(create_seconds=create, probe_exit=expected):
                (self.state / "calls.bin").unlink(missing_ok=True)
                self._enable_mock_clock()
                res = self._run_bash(
                    "bash scripts/start-sql-server-linux.sh pull",
                    extra_env={
                        "MOCK_CREATE_TIMEOUT_ADVANCE": create,
                        "MOCK_VERSION_TIMEOUT_ADVANCE": version,
                        "DOCKER_OP_TIMEOUT_SECONDS": "3",
                        "PULL_BUDGET_SECONDS": "60",
                    },
                    timeout=20,
                )
                self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
                self.assertIn("docker create hit its 3s timeout", res.stdout)
                calls = self._docker_calls()
                probes = [call for call in calls if call[0] == "version"]
                if expected is None:
                    self.assertEqual(probes, [])
                    self.assertNotIn("Docker server version probe", res.stdout)
                else:
                    self.assertEqual(probes, [["version", "--format", "{{.Server.Version}}"]])
                    self.assertIn(f"Docker server version probe after pin timeout: exit {expected}", res.stdout)
                self.assertEqual(sum(call[0] == "create" for call in calls), 1)

    def test_pull_retries_when_concurrent_prune_races_before_docker_create(self) -> None:
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh pull",
            extra_env={
                "MOCK_CREATE_FAIL_BEFORE": "1",
                "PULL_RETRY_DELAY_SECONDS": "0",
                "MIN_PULL_ATTEMPT_SECONDS": "1",
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        pulls = [c for c in self._docker_calls() if c[0] == "pull"]
        self.assertEqual(len(pulls), 2)
        self.assertIn("Pinning", res.stdout)
        self.assertTrue((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_pull_retries_transient_failures_and_succeeds(self) -> None:
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh pull",
            extra_env={
                "MOCK_PULL_FAIL_BEFORE": "2",
                "PULL_RETRY_DELAY_SECONDS": "0",
                "MIN_PULL_ATTEMPT_SECONDS": "1",
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        pulls = [c for c in self._docker_calls() if c[0] == "pull"]
        self.assertEqual(len(pulls), 3)
        self.assertEqual(res.stdout.count("##[warning]docker pull"), 2)
        self.assertIn("attempt 3/5", res.stdout)

    def test_pull_fails_fast_when_max_attempts_exhausted(self) -> None:
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh pull",
            extra_env={
                "MOCK_PULL_FAIL_BEFORE": "10",
                "MAX_PULL_ATTEMPTS": "3",
                "PULL_RETRY_DELAY_SECONDS": "0",
                "MIN_PULL_ATTEMPT_SECONDS": "1",
            },
        )
        self.assertEqual(res.returncode, 1)
        pulls = [c for c in self._docker_calls() if c[0] == "pull"]
        self.assertEqual(len(pulls), 3)
        self.assertIn("##[error]Unable to pull", res.stdout)
        self.assertIn("after 3 attempts", res.stdout)

    def test_pull_stops_retrying_when_remaining_budget_is_too_small(self) -> None:
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh pull",
            extra_env={
                "MOCK_PULL_FAIL_BEFORE": "5",
                "PULL_BUDGET_SECONDS": "10",
                "PULL_RETRY_DELAY_SECONDS": "5",
                "MIN_PULL_ATTEMPT_SECONDS": "8",
            },
        )
        self.assertEqual(res.returncode, 1)
        pulls = [c for c in self._docker_calls() if c[0] == "pull"]
        self.assertEqual(len(pulls), 1)
        self.assertIn("budget left after attempt 1", res.stdout)

    def test_pull_bounds_hung_docker_pull_and_kills_process_group(self) -> None:
        started = time.monotonic()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh pull",
            extra_env={
                "MOCK_PULL_HANG_SECONDS": "15",
                "PULL_BUDGET_SECONDS": "2",
                "MAX_PULL_ATTEMPTS": "3",
            },
            timeout=15,
        )
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertLess(time.monotonic() - started, 10.0)
        self.assertIn("timed out", res.stdout)
        self.assertIn("'docker' exceeded", res.stdout)
        pulls = [c for c in self._docker_calls() if c[0] == "pull"]
        self.assertEqual(len(pulls), 1)
        time.sleep(0.3)
        self.assertFalse((self.state / "escaped").exists())

    def test_start_requires_sql_password_before_touching_docker(self) -> None:
        res = self._run_bash("bash scripts/start-sql-server-linux.sh start")
        self.assertEqual(res.returncode, 2)
        self.assertIn("SQL_PASSWORD must be set", res.stderr)
        self.assertEqual(self._docker_calls(), [])

    def test_start_fails_fast_when_required_files_are_missing(self) -> None:
        for rel in ("conf/mssql.conf", "mssql.pem", "mssql.key"):
            with self.subTest(missing=rel):
                target = self.workspace / rel
                backup = target.read_text(encoding="utf-8")
                target.unlink()
                try:
                    res = self._run_bash(
                        "bash scripts/start-sql-server-linux.sh start",
                        extra_env={"SQL_PASSWORD": _test_password()},
                    )
                    self.assertEqual(res.returncode, 1)
                    self.assertIn(rel, res.stdout)
                    self.assertEqual(self._docker_calls(), [])
                finally:
                    target.write_text(backup, encoding="utf-8")

    def test_start_fails_when_image_or_network_missing(self) -> None:
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={"SQL_PASSWORD": _test_password()},
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("not present locally", res.stdout)
        self.assertFalse(any(c[0] == "run" for c in self._docker_calls()))

        (self.state / "image_present").touch()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={"SQL_PASSWORD": _test_password()},
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("does not exist", res.stdout)
        self.assertFalse(any(c[0] == "run" for c in self._docker_calls()))

    def test_start_launches_with_pull_never_verifies_sqlcmd_and_hides_password(self) -> None:
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        password = _test_password()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_EXEC_FAIL_BEFORE": "2",
                "PROBE_INTERVAL_SECONDS": "0",
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertIn("is ready after", res.stdout)
        self.assertIn("probe 3", res.stdout)

        calls = self._docker_calls()
        run_calls = [c for c in calls if c[0] == "run"]
        self.assertEqual(len(run_calls), 1)
        run_args = run_calls[0]
        self.assertIn("--pull=never", run_args)
        self.assertIn("ACCEPT_EULA=Y", run_args)
        self.assertIn(f"MSSQL_SA_PASSWORD={password}", run_args)
        self.assertIn("1433:1433", run_args)
        self.assertIn("sql1", run_args)
        self.assertIn("testnet", run_args)
        self.assertIn("sqlserver", run_args)
        mounts = [run_args[i + 1] for i, arg in enumerate(run_args) if arg == "-v"]
        self.assertEqual(len(mounts), 3)
        self.assertTrue(mounts[0].endswith("/workspace/conf/mssql.conf:/var/opt/mssql/mssql.conf"), mounts)
        self.assertTrue(mounts[1].endswith("/workspace/mssql.pem:/etc/ssl/certs/mssql.pem"), mounts)
        self.assertTrue(mounts[2].endswith("/workspace/mssql.key:/etc/ssl/private/mssql.key"), mounts)
        self.assertEqual(run_args[-2:], ["-d", "mcr.microsoft.com/mssql/server:2025-latest"])

        exec_calls = [c for c in calls if c[0] == "exec"]
        self.assertEqual(len(exec_calls), 3)
        for exec_args in exec_calls:
            self.assertEqual(exec_args[1:3], ["sqlserver", "/opt/mssql-tools18/bin/sqlcmd"])
            self.assertIn("-C", exec_args)
            self.assertIn("-b", exec_args)
            self.assertIn("SELECT 1", exec_args)
            self.assertIn(password, exec_args)

    def test_start_retries_after_container_exit_and_dumps_diagnostics(self) -> None:
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        password = _test_password()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_CRASH_UNTIL_ATTEMPT": "1",
                "PROBE_INTERVAL_SECONDS": "0",
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertIn("no longer running", res.stdout)
        self.assertIn("SQL Server mock log output", res.stdout)
        self.assertIn("attempt 2, probe 1", res.stdout)
        run_calls = [c for c in self._docker_calls() if c[0] == "run"]
        self.assertEqual(len(run_calls), 2)

    def test_start_cleans_up_container_after_exhausting_attempts(self) -> None:
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        password = _test_password()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_CRASH_UNTIL_ATTEMPT": "5",
                "MAX_START_ATTEMPTS": "2",
                "PROBE_INTERVAL_SECONDS": "0",
            },
        )
        self.assertEqual(res.returncode, 1)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertIn("##[error]SQL Server (sqlserver) did not become ready after 2 attempts", res.stdout)
        self.assertIn("SQL Server mock log output", res.stdout)
        self.assertTrue((self.state / "container_removed").exists())

    def test_start_bounds_hung_sqlcmd_probe(self) -> None:
        # Probe #1 hangs and must be killed by PROBE_EXEC_TIMEOUT_SECONDS (3s),
        # while probe #2 succeeds immediately under a generous attempt deadline so
        # neither probe #2's spawn/reap latency nor an adjacent `docker inspect`
        # can cross a 1s whole-second boundary under Windows Git Bash load.
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        (self.state / "containers").mkdir(exist_ok=True)
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        password = _test_password()
        started = time.monotonic()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_EXEC_HANG_SECONDS": "25",
                "MOCK_EXEC_HANG_UNTIL": "1",
                "PROBE_EXEC_TIMEOUT_SECONDS": "3",
                "READY_TIMEOUT_SECONDS": "20",
                "START_BUDGET_SECONDS": "30",
                "DOCKER_OP_TIMEOUT_SECONDS": "25",
                "MAX_START_ATTEMPTS": "1",
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=25,
        )
        duration = time.monotonic() - started
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertLess(duration, 14.0)
        self.assertIn("probe 1 failed", res.stdout)
        self.assertIn("is ready after", res.stdout)
        self.assertIn("(attempt 1, probe 2)", res.stdout)
        self.assertEqual(len([c for c in self._docker_calls() if c[0] == "exec"]), 2)
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_start_enforces_ready_timeout_and_cleans_up(self) -> None:
        # Deterministic clock advances only inside `docker exec`, proving
        # READY_TIMEOUT_SECONDS (4s = 2 probes) stops readiness well before
        # START_BUDGET_SECONDS (30s = 15 probes) without racing `docker inspect`.
        self._enable_mock_clock(1000)
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        (self.state / "containers").mkdir(exist_ok=True)
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        password = _test_password()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "READY_TIMEOUT_SECONDS": "4",
                "START_BUDGET_SECONDS": "30",
                "MAX_START_ATTEMPTS": "1",
                "MOCK_EXEC_FAIL_BEFORE": "100",
                "MOCK_EXEC_CLOCK_ADVANCE": "2",
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=20,
        )
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertIn("probe 1 failed, 2s left for attempt 1...", res.stdout)
        self.assertIn("did not answer before attempt 1 deadline", res.stdout)
        self.assertEqual(len([c for c in self._docker_calls() if c[0] == "exec"]), 2)
        self.assertTrue((self.state / "container_removed").exists())
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_start_charges_launch_delay_against_absolute_start_budget(self) -> None:
        # Deterministic clock advances only inside `docker run` (+6s) and
        # `docker exec` (+5s): 6 + 5 = 11s > 10s START_BUDGET_SECONDS must fail,
        # while a freshly reset 10s READY_TIMEOUT_SECONDS would accept 5s < 10s.
        self._enable_mock_clock(1000)
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        (self.state / "containers").mkdir(exist_ok=True)
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        password = _test_password()

        over_budget = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "START_BUDGET_SECONDS": "10",
                "READY_TIMEOUT_SECONDS": "10",
                "MAX_START_ATTEMPTS": "1",
                "MOCK_RUN_CLOCK_ADVANCE": "6",
                "MOCK_EXEC_CLOCK_ADVANCE": "5",
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=20,
        )
        self.assertEqual(over_budget.returncode, 1, over_budget.stdout + over_budget.stderr)
        self.assertIn("Waiting for SQL Server", over_budget.stdout)
        self.assertNotIn("is ready after", over_budget.stdout)
        self.assertEqual(len([c for c in self._docker_calls() if c[0] == "exec"]), 1)
        self.assertNotIn(password, over_budget.stdout + over_budget.stderr)
        self.assertTrue((self.state / "container_removed").exists())
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

        # Within-budget delayed launch (+3s) + probe (+2s) = 5s < 10s succeeds.
        (self.state / "clock").write_text("1000\n", encoding="utf-8", newline="\n")
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        within_budget = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "START_BUDGET_SECONDS": "10",
                "READY_TIMEOUT_SECONDS": "10",
                "MAX_START_ATTEMPTS": "1",
                "MOCK_RUN_CLOCK_ADVANCE": "3",
                "MOCK_EXEC_CLOCK_ADVANCE": "2",
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=20,
        )
        self.assertEqual(within_budget.returncode, 0, within_budget.stdout + within_budget.stderr)
        self.assertIn("is ready after", within_budget.stdout)
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_start_bounds_hung_preflight(self) -> None:
        password = _test_password()
        (self.state / "containers").mkdir(exist_ok=True)
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        started = time.monotonic()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_IMAGE_INSPECT_HANG_SECONDS": "18",
                "DOCKER_OP_TIMEOUT_SECONDS": "1",
                "START_BUDGET_SECONDS": "14",
            },
            timeout=16,
        )
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertLess(time.monotonic() - started, 10.0)
        self.assertIn("image inspect", res.stdout)
        self.assertIn("timed out", res.stdout)
        self.assertFalse(any(c[0] == "run" for c in self._docker_calls()))
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_start_bounds_hung_launch(self) -> None:
        password = _test_password()
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        (self.state / "containers").mkdir(exist_ok=True)
        (self.state / "containers" / "sqlserver-image-hold").write_text(
            "mcr.microsoft.com/mssql/server:2025-latest\n", encoding="utf-8"
        )
        started = time.monotonic()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_RUN_HANG_SECONDS": "25",
                "READY_TIMEOUT_SECONDS": "4",
                "START_BUDGET_SECONDS": "20",
                "MAX_START_ATTEMPTS": "1",
            },
            timeout=22,
        )
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertLess(time.monotonic() - started, 16.0)
        self.assertIn("docker run timed out", res.stdout)
        self.assertTrue((self.state / "container_removed").exists())
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())

    def test_start_bounds_hung_diagnostics_and_cleanup(self) -> None:
        password = _test_password()
        (self.state / "image_present").touch()
        (self.state / "network_present").touch()
        started = time.monotonic()
        res = self._run_bash(
            "bash scripts/start-sql-server-linux.sh start",
            extra_env={
                "SQL_PASSWORD": password,
                "MOCK_CRASH_UNTIL_ATTEMPT": "1",
                "MOCK_LOGS_HANG_SECONDS": "25",
                "MOCK_CLEANUP_RM_HANG_SECONDS": "25",
                "DOCKER_OP_TIMEOUT_SECONDS": "18",
                "DIAGNOSTICS_TIMEOUT_SECONDS": "2",
                "CLEANUP_TIMEOUT_SECONDS": "1",
                "START_BUDGET_SECONDS": "20",
                "MAX_START_ATTEMPTS": "1",
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=20,
        )
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertLess(time.monotonic() - started, 15.0)
        self.assertIn("no longer running", res.stdout)
        self.assertIn("'docker' exceeded", res.stdout)

    def test_disk_pressure_prune_during_docker_cargo_run_preserves_pulled_sql_image(self) -> None:
        (self.state / "network_present").touch()
        # Simulate >75% disk usage so real docker-cargo-run.sh triggers `docker image prune -af`.
        mock_df = self.bin_dir / "df"
        mock_df.write_text(
            "#!/bin/bash\n"
            "printf 'Filesystem 1K-blocks Used Available Use%% Mounted\\n"
            "mock 100 82 18 82%% /\\n'\n",
            encoding="utf-8",
            newline="\n",
        )
        mock_df.chmod(0o755)
        password = _test_password()
        res = self._run_bash(
            """
            set -euo pipefail
            bash scripts/background-step.sh start bg-sql bash scripts/start-sql-server-linux.sh pull
            # Wait for the pull to finish BEFORE the intervening build step runs prune.
            deadline=$(( $(date +%s) + 15 ))
            while [ ! -f bg-sql/status ] && [ "$(date +%s)" -lt "$deadline" ]; do
              sleep 0.05
            done
            [ -f bg-sql/status ]
            BUILD_REASON=PullRequest bash scripts/docker-cargo-run.sh --rm \
              ghcr.io/microsoft/mssql-rs/build/ubuntu:22.04 true
            bash scripts/background-step.sh wait bg-sql 20
            bash scripts/start-sql-server-linux.sh start
            """,
            extra_env={
                "SQL_PASSWORD": password,
                "PROBE_INTERVAL_SECONDS": "0",
            },
            timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertTrue((self.state / "prune_called").exists(), "docker-cargo-run.sh must have pruned")
        self.assertIn("Pruning Docker images", res.stdout)
        self.assertIn("SQL Server (sqlserver) is ready after", res.stdout)
        # Hold container was released once sqlserver took ownership of the image reference.
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())
        self.assertTrue((self.state / "containers" / "sqlserver").exists())

    def test_cleanup_releases_image_hold_so_later_prune_reclaims_sql_image(self) -> None:
        res = self._run_bash(
            """
            set -euo pipefail
            bash scripts/background-step.sh start bg-sql bash scripts/start-sql-server-linux.sh pull
            bash scripts/background-step.sh wait bg-sql 20
            # Simulate failure before `start` runs: Cleanup Docker resources runs instead.
            bash scripts/background-step.sh stop bg-sql || true
            docker rm -f sqlserver || true
            docker rm -f sqlserver-image-hold || true
            docker image prune -af
            """,
            timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertTrue((self.state / "prune_called").exists())
        self.assertFalse((self.state / "containers" / "sqlserver-image-hold").exists())
        self.assertFalse(
            (self.state / "image_present").exists(),
            "After cleanup removes the hold container, pruning must be able to reclaim the SQL image",
        )

    def test_background_step_overlaps_pull_and_hands_off_to_start(self) -> None:
        (self.state / "network_present").touch()
        password = _test_password()
        res = self._run_bash(
            """
            set -euo pipefail
            bash scripts/background-step.sh start bg-sql bash scripts/start-sql-server-linux.sh pull
            echo "simulated-build-step-finished"
            bash scripts/background-step.sh wait bg-sql 20
            bash scripts/start-sql-server-linux.sh start
            bash scripts/background-step.sh stop bg-sql
            """,
            extra_env={
                "SQL_PASSWORD": password,
                "PROBE_INTERVAL_SECONDS": "0",
            },
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertNotIn(password, res.stdout + res.stderr)
        self.assertIn("simulated-build-step-finished", res.stdout)
        self.assertIn("The background command ran for", res.stdout)
        self.assertIn("SQL Server (sqlserver) is ready after", res.stdout)
        self.assertIn("already finished", res.stdout)

    def test_background_step_propagates_pull_failure_before_start(self) -> None:
        res = self._run_bash(
            """
            set -euo pipefail
            bash scripts/background-step.sh start bg-sql bash scripts/start-sql-server-linux.sh pull
            bash scripts/background-step.sh wait bg-sql 20
            """,
            extra_env={
                "MOCK_PULL_FAIL_BEFORE": "5",
                "MAX_PULL_ATTEMPTS": "2",
                "PULL_RETRY_DELAY_SECONDS": "0",
                "MIN_PULL_ATTEMPT_SECONDS": "1",
            },
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("##[error]Unable to pull", res.stdout)

    def test_background_step_stop_aborts_in_flight_pull_on_build_failure(self) -> None:
        res = self._run_bash(
            """
            set -euo pipefail
            bash scripts/background-step.sh start bg-sql bash scripts/start-sql-server-linux.sh pull
            deadline=$(( $(date +%s) + 10 ))
            while [ ! -f "$MOCK_STATE/pull-child.pid" ] && [ "$(date +%s)" -lt "$deadline" ]; do
              sleep 0.05
            done
            [ -f "$MOCK_STATE/pull-child.pid" ]
            bash scripts/background-step.sh stop bg-sql
            """,
            extra_env={"MOCK_PULL_HANG_SECONDS": "15"},
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("Stopped background process group", res.stdout)
        child_pid = (self.state / "pull-child.pid").read_text(encoding="utf-8").strip()
        probe = self._run_bash(f'kill -0 "{child_pid}" 2>/dev/null')
        self.assertNotEqual(probe.returncode, 0, "Nested docker pull child survived stop")
        time.sleep(0.5)
        self.assertFalse((self.state / "escaped").exists())

    def test_background_step_stop_is_safe_when_pull_never_started(self) -> None:
        res = self._run_bash("bash scripts/background-step.sh stop bg-never-started")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("No background command was started", res.stdout)


if __name__ == "__main__":
    unittest.main()
